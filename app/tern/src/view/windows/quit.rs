//! Quitting: ⌘Q (Quit Tern), and on macOS every way the system has, from
//! the app menu's and the Dock's Quit to logging out, restarting and
//! shutting down ([`requested`]).
//!
//! No window quits before every window agreed. The one asked goes first,
//! with the questions about what quitting would lose in it (databases,
//! notebooks, files edited in a git block, conflicts) and the one about its
//! busy programs ([`guard::quit`](crate::view::guard::quit)); then each other window
//! comes forward with its own questions about what it would lose, the quick
//! terminal too ([`turn`]). Once all agreed they tear down
//! ([`quitting`](super::quitting)). Until then a window that agreed is
//! looked at again whenever it changes: an edit made meanwhile, in it or
//! under another window's question, has its turn come again. A cancelled
//! question anywhere, or closing the window that asks, drops the quit, and
//! every window stays as it is. Quitting again meanwhile, in any window,
//! goes on with the quit already asking.
//!
//! Closing the last window while the quick terminal is open quits the same
//! way ([`instead_of_closing`]), so the window (and the hotkeys it
//! registers) stays when the quick terminal's question is cancelled.

use std::collections::BTreeMap;

use super::{REGISTRY, Registry, slot_of};
use crate::view::{Tern, ask, git::dialog as git, guard, notebook, sqlite};

/// A quit whose windows are being asked.
pub(super) struct Review {
	/// The window that was asked to quit: it alone asks about busy programs,
	/// and it quits last.
	asker:   u64,
	/// The window whose turn it is.
	turn:    u64,
	/// Where its turn stands.
	stage:   Stage,
	/// The windows that had a turn, and whether each still agrees.
	agreed:  BTreeMap<u64, bool>,
	/// Don't ask again, pending until every window agrees.
	opt_out: bool,
}

/// Where a window's turn stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
	/// Its next sync begins it.
	Due,
	/// It asks.
	Asking,
	/// It asks, or waits for work, and was brought forward for it.
	Shown,
	/// It agreed, as every other window did.
	Done,
}

impl Review {
	/// A quit window `asker` was asked for, its turn begun.
	const fn new(asker: u64) -> Self {
		Self { asker, turn: asker, stage: Stage::Asking, agreed: BTreeMap::new(), opt_out: false }
	}

	/// Whether the quit goes on without window `slot`, which closed.
	pub(super) fn goes_on_without(&mut self, slot: u64) -> bool {
		self.agreed.remove(&slot);
		self.turn != slot && self.asker != slot
	}

	/// The window that quits last, once every window agreed.
	pub(super) fn last(&self) -> Option<u64> {
		(self.stage == Stage::Done).then_some(self.asker)
	}
}

/// What a window does about a quit being asked about ([`turn`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
	/// Nothing.
	Idle,
	/// It began to ask, or to wait for work before it can: it comes forward.
	/// Out of sight it may get no frames, which its timers need.
	Asks,
	/// The system waits to hear that Tern stays.
	Declined,
}

/// The system asked Tern to quit, through window `app`
/// ([`Event::QuitRequested`](stencil_platform::Event::QuitRequested)): Quit
/// Tern, and the system hears when it is declined.
pub fn requested(app: &mut Tern) {
	REGISTRY.with_borrow_mut(|r| r.waits = true);
	crate::view::commands::Command::Quit.run(app);
}

/// Quit Tern in window `app`, its answers to an earlier quit forgotten. One
/// already asking goes on instead, its question coming forward: starting
/// over would skip what its asker has yet to be asked.
pub fn ask(app: &mut Tern) {
	if let Some(id) = slot_of(app) {
		// Its questions closed since it last synced: that quit is over.
		let over = !waits(app);
		let goes_on = REGISTRY.with_borrow_mut(|r| {
			let asking = r.review.as_ref().is_some_and(|review| {
				review.turn != id || !over || matches!(review.stage, Stage::Due | Stage::Done)
			});
			// Under way: every window agreed already.
			let goes_on = r.quitting.is_some() || asking;
			if !goes_on {
				r.review = Some(Review::new(id));
			}
			goes_on
		});
		if goes_on {
			forward();
			return;
		}
	}
	app.windows.certain = false;
	start(app);
}

/// Has the window whose turn it is come forward with its question.
fn forward() {
	let wake = REGISTRY.with_borrow_mut(|r| {
		let review = r.review.as_mut()?;
		if review.stage == Stage::Shown {
			review.stage = Stage::Asking;
		}
		let turn = review.turn;
		r.wake_of(turn)
	});
	if let Some(wake) = wake {
		wake.wake();
	}
}

/// Whether window `app`'s quit waits for an answer, or for work an answer
/// started.
fn waits(app: &Tern) -> bool {
	ask::any_open(app)
		|| sqlite::quit_waits(app)
		|| notebook::quit_waits(app)
		|| git::quit_waits(app)
}

/// Whether window `app` may go on with a quit, and if so whether it is the
/// one that was asked. None of its business (`None`) once the quit was
/// dropped, or while another window has its turn: an answer to a question
/// left open by an earlier quit counts for nothing.
fn asker(app: &Tern) -> Option<bool> {
	// A window that can't be woken is on its own.
	let Some(id) = slot_of(app) else {
		return Some(true);
	};
	REGISTRY.with_borrow(|r| {
		r.review
			.as_ref()
			.filter(|review| review.turn == id)
			.map(|review| review.asker == id)
	})
}

/// The question about busy programs was answered with Quit in window `app`.
pub fn confirmed(app: &mut Tern, checked: bool) {
	if asker(app).is_some() {
		app.windows.certain = true;
		go_on(app);
		if cfg!(desktop) && checked && app.session.attached() {
			opt_out(app);
		}
	}
}

/// Remember “Don't ask again” only once the close or quit goes ahead.
/// Another window (including the quick terminal) can still cancel a quit.
pub fn opt_out(app: &mut Tern) {
	if app.close_window || app.quit {
		// The closing turn can skip windows::sync. Take on any newer
		// settings before saving the whole snapshot.
		let _ = app.session.follow_saved();
		app.session.settings.confirm_quit = false;
		app.session.save_settings();
	} else if let Some(id) = slot_of(app) {
		REGISTRY.with_borrow_mut(|r| {
			if let Some(review) = r.review.as_mut().filter(|review| review.asker == id) {
				review.opt_out = true;
			}
		});
	}
}

/// Begins window `app`'s questions.
fn start(app: &mut Tern) {
	sqlite::start_quit(app);
	notebook::start_quit(app);
	git::start_quit(app);
	go_on(app);
}

/// Goes on with the quit in window `app` once a question of its was
/// answered: asks the next one, or agrees. Everything is looked at as it is
/// now, so what was edited since it was asked about asks again.
pub fn go_on(app: &mut Tern) {
	let Some(asker) = asker(app) else {
		return;
	};
	if sqlite::guard_quit(app) || notebook::guard_quit(app) || git::guard_quit(app) {
		return;
	}
	if asker && !app.windows.certain && guard::quit(app) {
		return;
	}
	agree(app);
}

/// Window `app` agrees to quit: the next window that has not has its turn,
/// and after the last one Tern quits.
fn agree(app: &mut Tern) {
	let Some(id) = slot_of(app) else {
		app.quit = true;
		return;
	};
	let mut remember = false;
	let wake = REGISTRY.with_borrow_mut(|r| {
		let Registry { review: Some(review), open, .. } = r else {
			return None;
		};
		review.agreed.insert(id, true);
		// Another window's turn (this one was to close): it goes on from
		// there.
		if review.turn != id {
			return None;
		}
		let next = open
			.iter()
			.find(|(slot, _)| review.agreed.get(slot) != Some(&true));
		if let Some((slot, wake)) = next {
			review.turn = *slot;
			review.stage = Stage::Due;
			return Some(wake.clone());
		}
		review.stage = Stage::Done;
		remember = review.opt_out;
		app.quit = true;
		None
	});
	if remember {
		opt_out(app);
	}
	if let Some(wake) = wake {
		wake.wake();
	}
}

/// Brings window `app`'s part in a quit being asked about in step, each time
/// it syncs: begins its turn, takes its word back once it changed, and drops
/// the quit once its questions closed without it agreeing.
pub fn turn(app: &mut Tern) -> Turn {
	if app.quit {
		return Turn::Idle;
	}
	let id = slot_of(app);
	// Whether this window has its turn, and since now.
	let (mine, begins) = REGISTRY.with_borrow_mut(|r| {
		let Some(review) = r.review.as_mut().filter(|review| Some(review.turn) == id) else {
			return (false, false);
		};
		let begins = review.stage == Stage::Due;
		if begins {
			review.stage = Stage::Asking;
		}
		(true, begins)
	});
	if begins {
		if id.is_some_and(|id| agreed(id).is_none()) {
			start(app);
		} else {
			go_on(app);
		}
	} else if !mine
		&& let Some(id) = id
		&& agreed(id) == Some(true)
		&& (sqlite::quit_loses(app) || notebook::quit_loses(app) || git::quit_loses(app))
	{
		REGISTRY.with_borrow_mut(|r| {
			if let Some(review) = &mut r.review {
				review.agreed.insert(id, false);
			}
		});
	}
	if mine && !app.quit {
		// The saves it waited for ended without a word here: their block
		// closed.
		notebook::poll_close(app);
	}
	if app.quit {
		return Turn::Idle;
	}
	let open = waits(app);
	REGISTRY.with_borrow_mut(|r| {
		if let Some(review) = r.review.as_mut().filter(|review| Some(review.turn) == id) {
			match review.stage {
				Stage::Asking if open => {
					review.stage = Stage::Shown;
					return Turn::Asks;
				},
				Stage::Asking | Stage::Shown if !open => {
					tracing::info!("quit canceled");
					r.review = None;
				},
				_ => {},
			}
		}
		if r.review.is_none() && r.quitting.is_none() && std::mem::take(&mut r.waits) {
			Turn::Declined
		} else {
			Turn::Idle
		}
	})
}

/// Whether window `slot` agrees to the quit being asked about: `None` before
/// its turn.
fn agreed(slot: u64) -> Option<bool> {
	REGISTRY.with_borrow(|r| r.review.as_ref()?.agreed.get(&slot).copied())
}

/// Whether window `app` asks about quitting now.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub fn asks(app: &Tern) -> bool {
	let id = slot_of(app);
	REGISTRY.with_borrow(|r| {
		r.review
			.as_ref()
			.is_some_and(|review| Some(review.turn) == id)
	})
}

/// Whether closing window `app`, its own questions answered, quits Tern
/// instead: it is the last but for the quick terminal, which goes with it
/// once its questions are answered too. The window stays until then.
pub fn instead_of_closing(app: &mut Tern) -> bool {
	let Some(id) = slot_of(app).filter(|_| !app.is_quick() && super::alone(app)) else {
		return false;
	};
	let quits = REGISTRY.with_borrow_mut(|r| {
		let quits = r.quick_slot().is_some() && r.quitting.is_none();
		if quits {
			r.review.get_or_insert_with(|| Review::new(id));
		}
		quits
	});
	if quits {
		app.windows.certain = true;
		agree(app);
		forward();
	}
	quits
}

#[cfg(all(test, desktop))]
mod tests {
	use stencil_window::system::DialogResult;

	use super::*;
	use crate::{
		session::Session,
		settings::{ConfirmClose, Settings},
		view::{
			notebook::tests::{add_cell, collapse_cell, draft},
			windows::{Quit, attach, quitting},
		},
	};

	/// An open window under `policy`, its folder `dir`.
	fn window(dir: &tempfile::TempDir, policy: ConfirmClose) -> Tern {
		let mut app = unopened(dir, policy);
		attach(&mut app, stencil_thread::Wake::Noop);
		app
	}

	/// [`window`] before it is among the open ones.
	fn unopened(dir: &tempfile::TempDir, policy: ConfirmClose) -> Tern {
		let settings =
			Settings { shell: String::from("/bin/sh"), confirm_close: policy, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, dir.path().to_path_buf(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.session.set_wake(stencil_thread::Wake::Noop);
		app
	}

	/// What a window's turn does about quitting.
	fn sync(app: &mut Tern) -> (Turn, Quit) {
		let turn = turn(app);
		let asked = std::mem::take(&mut app.quit);
		(turn, quitting(app, asked))
	}

	/// Presses `button` of the one question window `app` has open.
	#[track_caller]
	fn answer(app: &mut Tern, button: usize) {
		let [question] = app.system.dialogs().collect::<Vec<_>>()[..] else {
			panic!("one question is open");
		};
		let result = DialogResult::Message { button, checked: false };
		stencil_window::system::answer_dialog(app, question, result);
	}

	/// The buttons of a notebook's question.
	const DONT_SAVE: usize = 1;
	const CANCEL: usize = 2;

	/// Quit in a window with nothing to lose asks about the unsaved notebook
	/// of another before either quits; Cancel there keeps both and tells the
	/// system, and Don't Save quits both, the window that was asked last.
	#[test]
	fn every_window_is_asked_before_any_quits() {
		let dir = tempfile::tempdir().expect("tmp");
		let mut asked = window(&dir, ConfirmClose::Never);
		let mut beside = window(&dir, ConfirmClose::Never);
		draft(&mut beside);

		requested(&mut asked);
		assert_eq!(sync(&mut asked), (Turn::Idle, Quit::No), "the other window goes first");
		assert_eq!(sync(&mut beside), (Turn::Asks, Quit::No));
		answer(&mut beside, CANCEL);
		assert_eq!(sync(&mut beside), (Turn::Declined, Quit::No));
		assert_eq!(sync(&mut asked), (Turn::Idle, Quit::No));

		requested(&mut asked);
		assert_eq!(sync(&mut beside), (Turn::Asks, Quit::No), "it asks again");
		answer(&mut beside, DONT_SAVE);
		assert_eq!(sync(&mut beside), (Turn::Idle, Quit::Own));
		assert_eq!(sync(&mut asked), (Turn::Idle, Quit::Last));
	}

	/// A notebook edited after Don't Save, while another window asks, is
	/// asked about again rather than lost.
	#[test]
	fn an_edit_under_another_windows_question_asks_again() {
		let dir = tempfile::tempdir().expect("tmp");
		let mut first = window(&dir, ConfirmClose::Never);
		let mut second = window(&dir, ConfirmClose::Never);
		let notebook = draft(&mut first);
		draft(&mut second);

		requested(&mut first);
		answer(&mut first, DONT_SAVE);
		assert_eq!(sync(&mut second), (Turn::Asks, Quit::No));
		add_cell(&mut first, notebook);
		assert_eq!(sync(&mut first), (Turn::Idle, Quit::No));
		answer(&mut second, DONT_SAVE);
		assert_eq!(sync(&mut second), (Turn::Idle, Quit::No), "the first has a say again");
		assert_eq!(sync(&mut first), (Turn::Asks, Quit::No));
		answer(&mut first, DONT_SAVE);
		assert_eq!(sync(&mut first), (Turn::Idle, Quit::No), "it quits last");
		assert_eq!(sync(&mut second), (Turn::Idle, Quit::Own));
		assert_eq!(sync(&mut first), (Turn::Idle, Quit::Last));
	}

	/// What was edited while Quit Tern's own question is open is asked about
	/// once it is answered, and Quit is not asked twice.
	#[test]
	fn an_edit_under_the_quit_question_is_asked_about() {
		let dir = tempfile::tempdir().expect("tmp");
		let mut app = window(&dir, ConfirmClose::Always);
		requested(&mut app);
		assert_eq!(sync(&mut app), (Turn::Asks, Quit::No));
		draft(&mut app);
		answer(&mut app, 0);
		assert_eq!(sync(&mut app).1, Quit::No, "the notebook would be lost");
		answer(&mut app, DONT_SAVE);
		assert_eq!(sync(&mut app), (Turn::Idle, Quit::Last));
	}

	/// Don't Save counts for the quit it was answered for: cancelled later on,
	/// the next one asks about the notebook again.
	#[test]
	fn a_canceled_quit_forgets_its_answers() {
		let dir = tempfile::tempdir().expect("tmp");
		let mut app = window(&dir, ConfirmClose::Always);
		draft(&mut app);
		requested(&mut app);
		answer(&mut app, DONT_SAVE);
		// Quit Tern's question: Cancel.
		answer(&mut app, 1);
		assert_eq!(sync(&mut app), (Turn::Declined, Quit::No));
		requested(&mut app);
		answer(&mut app, DONT_SAVE);
		assert_eq!(sync(&mut app).1, Quit::No, "it was the notebook's question");
		answer(&mut app, 0);
		assert_eq!(sync(&mut app), (Turn::Idle, Quit::Last));
	}

	/// Quit in a second window while the first asks about its busy programs
	/// goes on with that quit: its question stays the one to answer.
	#[test]
	fn quitting_again_elsewhere_keeps_the_question_open() {
		let dir = tempfile::tempdir().expect("tmp");
		let mut busy = window(&dir, ConfirmClose::Always);
		let mut idle = window(&dir, ConfirmClose::Never);
		requested(&mut busy);
		assert_eq!(sync(&mut busy), (Turn::Asks, Quit::No));
		requested(&mut idle);
		assert_eq!(sync(&mut idle), (Turn::Idle, Quit::No), "the first has not agreed");
		assert_eq!(sync(&mut busy).1, Quit::No);
		// Quit Tern's question: Cancel.
		answer(&mut busy, 1);
		assert_eq!(sync(&mut busy), (Turn::Declined, Quit::No));
		assert_eq!(sync(&mut idle), (Turn::Idle, Quit::No), "the system heard once");
	}

	/// Save on two notebooks without a file asks where for one and drops the
	/// quit: nothing goes on waiting for the other.
	#[test]
	fn save_as_of_one_notebook_strands_no_quit() {
		let dir = tempfile::tempdir().expect("tmp");
		let mut app = window(&dir, ConfirmClose::Never);
		draft(&mut app);
		draft(&mut app);
		requested(&mut app);
		assert_eq!(sync(&mut app), (Turn::Asks, Quit::No));
		// Save.
		answer(&mut app, 0);
		assert_eq!(sync(&mut app), (Turn::Declined, Quit::No));
	}

	/// Collapsing a cell after Don't Save changes what a save would keep: the
	/// notebook is asked about again.
	#[test]
	fn collapsing_a_cell_after_dont_save_asks_again() {
		let dir = tempfile::tempdir().expect("tmp");
		let mut app = window(&dir, ConfirmClose::Always);
		let notebook = draft(&mut app);
		requested(&mut app);
		answer(&mut app, DONT_SAVE);
		collapse_cell(&mut app, notebook);
		// Quit Tern's question: Quit.
		answer(&mut app, 0);
		assert_eq!(sync(&mut app).1, Quit::No);
		answer(&mut app, DONT_SAVE);
		assert_eq!(sync(&mut app), (Turn::Idle, Quit::Last));
	}

	/// The window that asks closing drops the quit: the others stay, and the
	/// system hears so.
	#[test]
	fn closing_the_window_that_asks_drops_the_quit() {
		let dir = tempfile::tempdir().expect("tmp");
		let mut asked = window(&dir, ConfirmClose::Never);
		let mut beside = window(&dir, ConfirmClose::Never);
		draft(&mut beside);
		requested(&mut asked);
		assert_eq!(sync(&mut beside), (Turn::Asks, Quit::No));
		drop(beside);
		assert_eq!(sync(&mut asked), (Turn::Declined, Quit::No));
	}

	/// Closing the last window asks about what the quick terminal holds while
	/// that window is still open: cancelled, it stays, so the hotkeys it
	/// registers for the process do.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	#[test]
	fn closing_the_last_window_waits_for_the_quick_terminal() {
		let dir = tempfile::tempdir().expect("tmp");
		let mut last = window(&dir, ConfirmClose::Never);
		let mut quick = unopened(&dir, ConfirmClose::Never);
		crate::view::quick::mount(&mut quick);
		attach(&mut quick, stencil_thread::Wake::Noop);
		draft(&mut quick);

		assert_eq!(guard::close(&mut last, guard::Target::Window), guard::Closing::Asking);
		assert_eq!(sync(&mut quick), (Turn::Asks, Quit::No));
		answer(&mut quick, CANCEL);
		assert_eq!(sync(&mut quick), (Turn::Idle, Quit::No));
		assert_eq!(sync(&mut last), (Turn::Idle, Quit::No));
		assert!(!last.close_window);
		assert_eq!(REGISTRY.with_borrow(Registry::holder), slot_of(&last));

		assert_eq!(guard::close(&mut last, guard::Target::Window), guard::Closing::Asking);
		assert_eq!(sync(&mut quick), (Turn::Asks, Quit::No));
		answer(&mut quick, DONT_SAVE);
		assert_eq!(sync(&mut quick), (Turn::Idle, Quit::Own));
		assert_eq!(sync(&mut last), (Turn::Idle, Quit::Last));
	}
}
