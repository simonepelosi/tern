//! Run again on a finished command's page in the phone's Attention sheet,
//! pressed after the pane changed under it: the command goes to a shell at its
//! prompt alone, and a toast says why it did not run.

use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};

use parking_lot::Mutex;
use stencil_term::{Inbox, Link, Screen, Terminal};
use stencil_ui::{InputEvent, Modifiers, Pointer, PointerButton};
use stencil_window::Doc;
use tern::{
	inbox::done_detail,
	session::{Alert, HibernatedMeta, Pane, Session},
	settings::Settings,
	view::{Tern, attention, phone, phone_sheet},
};

/// A shell at its prompt.
const PROMPT: &str = "\x1b]133;A\x07$ ";

/// A pane's far end: what it was written, and whether its link is lost.
#[derive(Clone, Default)]
struct Far {
	written:  Arc<Mutex<Vec<u8>>>,
	lost:     Arc<AtomicBool>,
	password: Arc<AtomicBool>,
}

impl Link for Far {
	fn write(&mut self, bytes: &[u8]) {
		self.written.lock().extend_from_slice(bytes);
	}

	fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

	fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

	fn exit_status(&mut self) -> Option<i32> {
		None
	}

	fn clear(&mut self) {}

	fn password_input(&self) -> bool {
		self.password.load(Ordering::Relaxed)
	}

	fn holds_input(&self) -> bool {
		self.lost.load(Ordering::Relaxed)
	}
}

/// The page of `make check`, finished in a pane out of sight that is back at
/// its prompt.
struct EntryPage {
	app:   Tern,
	pane:  u64,
	far:   Far,
	inbox: Inbox,
	now:   f64,
}

impl EntryPage {
	fn open() -> Self {
		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(390.0, 844.0, 3.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone shell");
		let pane = app.session.focus_id().expect("a pane");
		app.session.new_tab();
		let far = Far::default();
		let inbox = Inbox::new();
		let mut page = Self { app, pane, far, inbox, now: 0.0 };
		page.show(Screen::new(80, 24));
		page.print(PROMPT);
		let detail = done_detail("make check", 1, None);
		page.app.session.record(pane, Alert::Done(1), detail);
		attention::open(&mut page.app, false);
		page.pass(20);
		page.click(".at-face");
		page.pass(20);
		page
	}

	/// The pane shows `screen`, fed by the far end.
	fn show(&mut self, screen: Screen) {
		let term = Terminal::remote(screen, self.far.clone(), &self.inbox);
		self.pane().term = Some(term);
	}

	fn pane(&mut self) -> &mut Pane {
		self.app.session.pane_mut(self.pane).expect("the pane")
	}

	/// The pane's program prints `output`.
	fn print(&mut self, output: &str) {
		self.inbox.push(output.as_bytes());
		self.app.session.poll();
	}

	/// Lets `frames` frames pass, 50 ms apart.
	fn pass(&mut self, frames: u32) {
		for _ in 0..frames {
			self.now += 50.0;
			Doc::tick(&mut self.app, self.now);
			stencil_window::update(&mut self.app, self.now);
		}
	}

	/// Clicks the first element matching `selector`, which must be in reach.
	fn click(&mut self, selector: &str) {
		let ui = &mut self.app.ui;
		let node = ui.query_all(selector).expect("a selector")[0];
		let at = ui.rect_now(node).raw().center();
		assert!(
			ui.hit_test(at.x, at.y)
				.is_some_and(|hit| ui.inclusive_ancestors(hit).any(|el| el == node)),
			"{selector} is out of reach at {at:?}"
		);
		let (button, pointer) = (PointerButton::Primary, Pointer::MOUSE);
		let mods = Modifiers::default();
		ui.handle_input(InputEvent::PointerDown {
			x: at.x,
			y: at.y,
			button,
			clicks: 1,
			pointer,
			mods,
		});
		ui.handle_input(InputEvent::PointerUp { x: at.x, y: at.y, button, pointer, mods });
		self.pass(4);
	}

	/// Presses Run again: whether the command went to the pane, and what the
	/// toasts up then say.
	fn run_again(mut self) -> (bool, String) {
		self.click(".at-code-b");
		let ui = &self.app.ui;
		let toasts = ui.query_all(".toast").expect("a selector");
		let said = toasts
			.into_iter()
			.filter(|&toast| !ui.is_exiting(toast))
			.map(|toast| ui.text_content(toast))
			.collect();
		let ran = String::from_utf8_lossy(&self.far.written.lock()).contains("make check\r");
		(ran, said)
	}
}

#[track_caller]
fn assert_refused((ran, said): (bool, String), why: &str) {
	assert!(!ran, "the command was typed into the pane");
	assert!(said.contains(why), "the toast says {said:?}, not {why:?}");
}

#[test]
fn run_again_types_only_at_a_prompt() {
	assert_eq!(EntryPage::open().run_again(), (true, String::new()));

	let mut runs = EntryPage::open();
	runs.print("\x1b]133;C;cmdline=vim\x07");
	assert_refused(runs.run_again(), "busy");

	let mut rests = EntryPage::open();
	rests.print("\x1b]133;C;cmdline=tool\x07\x1b]7501;state=done\x07");
	assert_refused(rests.run_again(), "busy");

	// Neither program's shell reported a command start.
	let mut full = EntryPage::open();
	full.print("\x1b[?1049h");
	assert_refused(full.run_again(), "busy");

	let password = EntryPage::open();
	password.far.password.store(true, Ordering::Relaxed);
	assert_refused(password.run_again(), "busy");
}

#[test]
fn run_again_leaves_an_unnamed_command_alone_after_a_reattach() {
	let mut page = EntryPage::open();
	let mut screen = Screen::new(80, 24);
	screen.feed(format!("{PROMPT}\x1b]133;C\x07").as_bytes());
	let restored = Screen::restore(&screen.save(), Default::default()).expect("its screen");
	page.show(restored);
	assert!(page.pane().commands.running.is_none(), "no start was heard");
	assert_refused(page.run_again(), "busy");
}

#[test]
fn run_again_says_a_pane_out_of_reach_is_not_ready() {
	let lost = EntryPage::open();
	lost.far.lost.store(true, Ordering::Relaxed);
	assert_refused(lost.run_again(), "ready");

	// The omp that ran there is known by its session file while it sleeps.
	let mut asleep = EntryPage::open();
	let pane = asleep.pane();
	pane.hibernated = true;
	pane.hibernate_meta = Some(HibernatedMeta {
		snapshot:         1,
		mirror_gen:       1,
		title:            String::from("omp"),
		cwd:              String::new(),
		cols:             80,
		rows:             24,
		omp_session_file: Some(String::from("/tmp/session.jsonl")),
		header:           bytes::Bytes::new(),
		tail_screen:      bytes::Bytes::new(),
		loaded:           Vec::new(),
		rebuilt:          false,
	});
	assert_refused(asleep.run_again(), "ready");
}

#[test]
fn run_again_says_why_over_an_undo_toast() {
	let mut page = EntryPage::open();
	phone_sheet::undo_toast(&mut page.app, "Muted", |_| {});
	page.print("\x1b]133;C;cmdline=vim\x07");
	assert_refused(page.run_again(), "busy");
}
