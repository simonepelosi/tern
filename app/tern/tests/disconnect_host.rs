//! Disconnecting from a remote host takes it out of the window and keeps it
//! saved, wherever it was asked for; only Forget takes it out of the saved
//! hosts.
#![cfg(desktop)]

use stencil_i18n::tr;
use stencil_platform::DialogResult;
use stencil_ui::{InputEvent, Modifiers, NodeId, Pointer, PointerButton};
use stencil_window::system::answer_dialog;
use tern::{
	daemon::remote,
	session::Session,
	settings::{CONFIG_DIR_ENV, Settings},
	view::{
		Tern,
		hosts::{self, Pick},
		prefs::{self, Page},
	},
};

/// A window whose hosts file holds `saved`.
struct Window {
	app:  Tern,
	_dir: tempfile::TempDir,
}

impl Window {
	fn with_saved_hosts(saved: &str) -> Self {
		let dir = tempfile::tempdir().expect("a config directory");
		// SAFETY: nextest runs each test in a process of its own; nothing
		// else reads the environment here.
		unsafe { std::env::set_var(CONFIG_DIR_ENV, dir.path()) };
		std::fs::write(dir.path().join("hosts"), saved).expect("a hosts file");
		let session = Session::new(Settings::default(), dir.path().to_path_buf(), false);
		let mut app = Tern::new(session);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		Self { app, _dir: dir }
	}

	/// Shows the window's next frame, which runs what a click asked for.
	fn frame(&mut self) {
		let now = self.app.ui.now;
		stencil_window::update(&mut self.app, now);
	}

	/// The elements `selector` matches, without those on their way out.
	fn shown(&self, selector: &str) -> Vec<NodeId> {
		let ui = &self.app.ui;
		let mut found = ui.query_all(selector).expect("a selector");
		found.retain(|&n| !ui.is_exiting(n));
		found
	}

	/// The texts of the elements `selector` matches.
	fn texts(&self, selector: &str) -> Vec<String> {
		let found = self.shown(selector);
		found
			.into_iter()
			.map(|n| self.app.ui.text_content(n))
			.collect()
	}

	/// Clicks the one element `selector` matches.
	fn click(&mut self, selector: &str) {
		let found = self.shown(selector);
		assert_eq!(found.len(), 1, "{selector}");
		self.app.ui.click(found[0]);
		self.frame();
	}
}

/// The addresses in the hosts file.
fn saved() -> Vec<String> {
	remote::hosts().iter().map(|h| h.spec.to_string()).collect()
}

/// Disconnect in the host popover and on the Settings › Hosts row keeps the
/// host saved, and the toast says where to connect again only for a host that
/// is. Settings lists it as saved, with the Forget that takes it out.
#[test]
fn disconnecting_keeps_a_host_saved_and_forgetting_does_not() {
	let mut window = Window::with_saved_hosts("me@devbox\nme@attic\n");
	let stage = |window: &mut Window, address| {
		let session = &mut window.app.session;
		session.stage_host(address).expect("a host")
	};
	let devbox = stage(&mut window, "me@devbox");
	let attic = stage(&mut window, "me@attic");
	let never_connected = stage(&mut window, "me@new");
	window.app.render();

	hosts::open_popover(&mut window.app, devbox, 0.0, 0.0);
	window.click(".tn-hp .tn-hp-act.danger");
	assert!(window.app.session.host(devbox).is_none(), "it left the window");
	assert_eq!(saved(), ["me@devbox", "me@attic"], "the popover kept it saved");
	let connect_again =
		tr!(@tern::i18n, "phone.hosts.its_sessions_keep_running_there_settings_hosts_can");
	assert_eq!(window.texts(".toast .toast-sub"), [connect_again]);

	hosts::disconnect(&mut window.app, never_connected);
	let gone = tr!(@tern::i18n, "stage.hosts.its_sessions_keep_running_there");
	assert_eq!(window.texts(".toast .toast-sub"), [gone], "it was never saved");

	prefs::open(&mut window.app, Some(Page::Hosts));
	let disconnect = tr!(@tern::i18n, "prefs.hosts.disconnect_name", name = "attic");
	window.click(&format!(".tn-ph-acts [aria-label=\"{disconnect}\"]"));
	assert!(window.app.session.host(attic).is_none(), "it left the window");
	assert_eq!(saved(), ["me@devbox", "me@attic"], "Settings kept it saved");
	let rows = window.texts(".tn-ph.off .dim");
	assert_eq!(rows, ["me@devbox", "me@attic"], "Settings lists both to connect again");

	let forget = tr!(@tern::i18n, "prefs.hosts.forget_name", name = "attic");
	window.click(&format!(".tn-ph.off [aria-label=\"{forget}\"]"));
	let [question] = window.app.system.dialogs().collect::<Vec<_>>()[..] else {
		panic!("Forget asks first");
	};
	answer_dialog(&mut window.app, question, DialogResult::Message { button: 0, checked: false });
	assert_eq!(saved(), ["me@devbox"], "forgetting takes it out");
}

/// The host switcher stays open after a row's Disconnect and lists that host
/// as a saved one: still a row, with nothing left to disconnect.
#[test]
fn the_open_switcher_lists_a_disconnected_host_as_saved() {
	let mut window = Window::with_saved_hosts("me@devbox\n");
	let staged = window.app.session.stage_host("me@devbox");
	let devbox = staged.expect("a host");
	hosts::open_pick(&mut window.app, Pick::Switch);
	window.frame();

	window.click(".tn-pl-item .tn-pl-acts button");
	assert!(window.app.session.host(devbox).is_none(), "it left the window");
	window.frame();
	let mut rows = window.texts(".tn-pl-item");
	rows.retain(|row| row.contains("me@devbox"));
	assert_eq!(rows.len(), 1, "the switcher lists it as saved: {rows:?}");
	assert!(window.shown(".tn-pl-item .tn-pl-acts button").is_empty(), "it is disconnected");
}

/// The open host switcher follows hosts that leave or join the window by
/// another way than its own rows: one that left and is still saved is listed
/// as saved, one that was forgotten is not, one that joined is listed once.
#[test]
fn the_open_switcher_follows_hosts_changed_elsewhere() {
	let mut window = Window::with_saved_hosts("me@devbox\nme@attic\nme@cellar\n");
	let stage = |window: &mut Window, address| {
		let session = &mut window.app.session;
		session.stage_host(address).expect("a host")
	};
	let devbox = stage(&mut window, "me@devbox");
	let attic = stage(&mut window, "me@attic");
	hosts::open_pick(&mut window.app, Pick::Switch);
	window.frame();
	let listed = |window: &mut Window, name: &str| {
		window.app.render();
		window.frame();
		let mut rows = window.texts(".tn-pl-item");
		rows.retain(|row| row.contains(name));
		rows.len()
	};

	window.app.session.detach_host(devbox);
	assert_eq!(listed(&mut window, "devbox"), 1, "it left and is still saved");
	window.app.session.disconnect_host(attic);
	assert_eq!(listed(&mut window, "attic"), 0, "it left and was forgotten");
	stage(&mut window, "me@cellar");
	assert_eq!(listed(&mut window, "cellar"), 1, "it joined the window");
}

/// A host that disconnects while a button is down on a saved host's row does
/// not change which host the release picks: the rows wait for the release.
#[test]
fn a_held_press_forgets_the_saved_host_it_is_on() {
	let mut window = Window::with_saved_hosts("me@devbox\nme@attic\n");
	let staged = window.app.session.stage_host("me@devbox");
	let devbox = staged.expect("a host");
	hosts::open_pick(&mut window.app, Pick::Forget);
	window.frame();
	let [row] = window.shown(".tn-pl-item")[..] else {
		panic!("only the attic is saved and not connected");
	};
	assert!(window.app.ui.text_content(row).contains("me@attic"));

	let at = window.app.ui.rect(row).raw().center();
	let (x, y, button) = (at.x, at.y, PointerButton::Primary);
	let (pointer, mods) = (Pointer::MOUSE, Modifiers::default());
	let down = InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods };
	window.app.ui.handle_input(down);
	assert!(window.app.ui.input().pressed().is_some(), "the button is down");
	hosts::disconnect(&mut window.app, devbox);
	window.frame();
	let up = InputEvent::PointerUp { x, y, button, pointer, mods };
	window.app.ui.handle_input(up);
	window.frame();

	let [question] = window.app.system.dialogs().collect::<Vec<_>>()[..] else {
		panic!("Forget asks first");
	};
	answer_dialog(&mut window.app, question, DialogResult::Message { button: 0, checked: false });
	assert_eq!(saved(), ["me@devbox"], "the pressed row's host is the one forgotten");
}
