//! Canceling Add remote host keeps a host that was saved before, and forgets
//! one the dialog had only just set up.
#![cfg(desktop)]

use std::{path::PathBuf, process::Command};

use stencil_sshkey::PrivateKey;
use stencil_ui::{InputEvent, Key, Modifiers, Pointer, PointerButton};
use tern::{
	daemon::remote::{self, SetupDone, SetupEvent},
	session::{Session, hosts::HostState},
	settings::{CONFIG_DIR_ENV, Settings},
	view::{Tern, hosts},
};

/// Runs just this test with a private profile, set before libtest or any
/// service starts a thread. Only the child runs the fixture.
pub fn profile(remote: bool) -> Option<PathBuf> {
	const FIXTURE: &str = "TERN_TEST_ADD_HOST";
	if let Some(dir) = std::env::var_os(FIXTURE) {
		return Some(dir.into());
	}
	let dir = tempfile::tempdir().expect("a config directory");
	let thread = std::thread::current();
	let test = thread.name().expect("the test name");
	let mut child = Command::new(std::env::current_exe().expect("the test binary"));
	child
		.args(["--exact", test])
		.env(FIXTURE, dir.path())
		.env(CONFIG_DIR_ENV, dir.path());
	if remote {
		let path = std::env::var_os("PATH").expect("a PATH");
		let paths = std::iter::once(dir.path().to_owned()).chain(std::env::split_paths(&path));
		child.env("PATH", std::env::join_paths(paths).expect("a PATH"));
		child.env("STENCIL_LOG", "tern::session::hosts=debug");
	} else {
		// No real ssh when the test supplies setup's events.
		child.env("HOME", dir.path()).env("PATH", dir.path());
	}
	let output = child.output().expect("run in a private profile");
	let stdout = String::from_utf8_lossy(&output.stdout);
	let stderr = String::from_utf8_lossy(&output.stderr);
	assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
	None
}

/// A window whose hosts file holds `me@devbox`, and that file's directory.
fn with_saved_devbox() -> Option<(Tern, PathBuf)> {
	let dir = profile(false)?;
	std::fs::write(dir.join("hosts"), "me@devbox\n").expect("a hosts file");
	let session = Session::new(Settings::default(), dir.clone(), false);
	let mut app = Tern::new(session);
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	Some((app, dir))
}

/// Presses `key` and shows the next frame, which runs what it asked for.
pub fn press(app: &mut Tern, key: Key) {
	app.ui.handle_input(InputEvent::KeyDown {
		key,
		mods: Modifiers::default(),
		repeat: false,
		physical: Default::default(),
	});
	let now = app.ui.now;
	stencil_window::update(app, now);
}

/// Presses Esc, the dialog's Cancel.
pub fn press_escape(app: &mut Tern) {
	press(app, Key::Escape);
}

/// Has the dialog fail to reach `address` and presses Set up over SSH; the
/// setup shown then has no engine: [`hosts::setup_events`] plays its news.
pub fn fail_and_set_up(app: &mut Tern, address: &str) {
	hosts::open_dialog(app, address);
	let host = app.session.stage_host(address).expect("a host");
	app.session
		.set_host_state(host, HostState::Failed(String::from("No reply")));
	app.session.offer_setup(host);
	hosts::follow(app, host);
	press(app, Key::Enter);
	assert!(app.session.host(host).is_none(), "setting up drops the failed host");
	hosts::stage_setup(app, address);
}

/// A port that swallows every packet, and a key to offer there: a host at it
/// is really connected to but stays so, and cannot fail for real meanwhile,
/// which would change what the dialog's keys do.
fn silent_port(dir: &std::path::Path) -> (std::net::UdpSocket, u16) {
	let ssh = dir.join(".ssh");
	std::fs::create_dir(&ssh).expect("a key directory");
	let key = PrivateKey::ed25519("").expect("a key");
	std::fs::write(ssh.join("id_ed25519"), key.to_openssh()).expect("a key file");
	let silent = std::net::UdpSocket::bind("127.0.0.1:0").expect("a port");
	let port = silent.local_addr().expect("its address").port();
	(silent, port)
}

/// The addresses in the hosts file.
pub fn saved() -> Vec<String> {
	remote::hosts().iter().map(|h| h.spec.to_string()).collect()
}

#[test]
fn canceling_while_a_saved_host_connects_keeps_it_saved() {
	let Some((mut app, _dir)) = with_saved_devbox() else {
		return;
	};
	hosts::open_dialog(&mut app, "me@devbox");
	let host = app.session.stage_host("me@devbox").expect("a host");
	hosts::follow(&mut app, host);

	press_escape(&mut app);
	assert!(!hosts::dialog_open(&app), "Cancel closed the dialog");
	assert!(app.session.host(host).is_none(), "the attempt stopped");
	assert_eq!(saved(), ["me@devbox"], "the host stays saved");
}

/// A setup saves the machine under the spec it found, before that connects:
/// until then the one saved before is all the user has.
#[test]
fn canceling_a_setup_that_cannot_connect_keeps_the_failed_saved_host() {
	let Some((mut app, _dir)) = with_saved_devbox() else {
		return;
	};
	fail_and_set_up(&mut app, "me@devbox");
	assert_eq!(saved(), ["me@devbox"], "setting up keeps it saved");
	let done =
		SetupDone { spec: "me@127.0.0.1:9".parse().expect("a spec"), name: String::from("devbox") };
	hosts::setup_events(&mut app, vec![SetupEvent::Done(done)]);
	let set_up = app
		.session
		.hosts()
		.iter()
		.find(|h| h.address() == "me@127.0.0.1:9")
		.expect("the host set up")
		.id;
	app.session
		.set_host_state(set_up, HostState::Failed(String::from("No reply")));
	app.render();

	press_escape(&mut app);
	press_escape(&mut app);
	assert!(!hosts::dialog_open(&app), "Cancel closed the dialog");
	assert_eq!(saved(), ["me@devbox"]);
}

/// Setting a host up saves it before it connects.
#[test]
fn canceling_forgets_a_new_host_the_dialog_set_up() {
	let Some((mut app, _dir)) = with_saved_devbox() else {
		return;
	};
	hosts::stage_setup(&mut app, "me@127.0.0.1");
	let spec = "me@127.0.0.1:9".parse().expect("a spec");
	let done = SetupDone { spec, name: String::from("attic") };
	hosts::setup_events(&mut app, vec![SetupEvent::Done(done)]);
	assert_eq!(saved(), ["me@devbox", "me@127.0.0.1:9"]);
	let attic = app
		.session
		.hosts()
		.iter()
		.find(|h| h.name == "attic")
		.expect("the host set up")
		.id;
	app.session
		.set_host_state(attic, HostState::Failed(String::from("No reply")));
	app.render();

	press_escape(&mut app);
	assert!(hosts::dialog_open(&app), "the failed setup goes back to the address");
	press_escape(&mut app);
	assert!(!hosts::dialog_open(&app), "Cancel closed the dialog");
	assert_eq!(saved(), ["me@devbox"], "only the new host is forgotten");
}

/// The store cannot write during setup but works again by the time Esc
/// would remove the original. A directory blocks the atomic write even as root.
#[test]
fn closing_setup_keeps_the_original_when_the_new_host_could_not_be_saved() {
	let Some((mut app, dir)) = with_saved_devbox() else {
		return;
	};
	let (_silent, port) = silent_port(&dir);
	fail_and_set_up(&mut app, "me@devbox");
	let blocked = dir.join("hosts.tmp");
	std::fs::create_dir(&blocked).expect("block the hosts write");
	let spec = format!("me@127.0.0.1:{port}").parse().expect("a spec");
	let done = SetupDone { spec, name: String::from("devbox") };
	hosts::setup_events(&mut app, vec![SetupEvent::Done(done)]);
	assert_eq!(saved(), ["me@devbox"], "the new address could not be saved");
	std::fs::remove_dir(blocked).expect("allow writes again");
	press_escape(&mut app);
	assert!(!hosts::dialog_open(&app), "Esc closed the finished setup");
	assert_eq!(saved(), ["me@devbox"], "the original is still saved");
}

/// Esc on a finished setup leaves its host connecting in the background, out
/// of the dialog's reach: the entry it replaces goes at once, since nothing
/// would remove it if Tern quit before the connection.
#[test]
fn closing_a_finished_setup_leaves_one_entry_before_it_connects() {
	let Some((mut app, _dir)) = with_saved_devbox() else {
		return;
	};
	fail_and_set_up(&mut app, "me@devbox");
	let done =
		SetupDone { spec: "me@127.0.0.1:9".parse().expect("a spec"), name: String::from("devbox") };
	hosts::setup_events(&mut app, vec![SetupEvent::Done(done)]);
	assert_eq!(saved(), ["me@devbox", "me@127.0.0.1:9"], "both while the dialog can go back");

	press_escape(&mut app);
	assert!(!hosts::dialog_open(&app), "Esc closed the dialog");
	assert_eq!(saved(), ["me@127.0.0.1:9"]);
}

/// Setup cannot always read the host's key: the first connection then asks.
/// Esc there refuses the key, as the step's Cancel does; it does not accept
/// the host in place of the one saved before.
#[test]
fn refusing_the_key_of_a_host_just_set_up_keeps_the_one_saved_before() {
	let Some((mut app, dir)) = with_saved_devbox() else {
		return;
	};
	let (_silent, port) = silent_port(&dir);
	fail_and_set_up(&mut app, "me@devbox");
	let address = format!("me@127.0.0.1:{port}");
	let done = SetupDone { spec: address.parse().expect("a spec"), name: String::from("devbox") };
	hosts::setup_events(&mut app, vec![SetupEvent::Done(done)]);
	let set_up = app
		.session
		.hosts()
		.iter()
		.find(|h| h.address() == address)
		.expect("the host set up")
		.id;
	app.session
		.set_host_state(set_up, HostState::Verify(String::from("SHA256:Vn8Rt2Lw")));
	app.render();

	press_escape(&mut app);
	assert!(!hosts::dialog_open(&app), "Esc closed the dialog");
	assert!(app.session.host(set_up).is_none(), "the refused host left the window");
	assert_eq!(saved(), ["me@devbox"]);
}

/// Connecting to another address gives up on the host the dialog set up.
#[test]
fn connecting_to_another_address_forgets_a_new_host_that_never_connected() {
	let Some((mut app, dir)) = with_saved_devbox() else {
		return;
	};
	let (_silent, port) = silent_port(&dir);
	hosts::stage_setup(&mut app, "me@127.0.0.1");
	let spec = format!("me@127.0.0.1:{port}").parse().expect("a spec");
	let done = SetupDone { spec, name: String::from("attic") };
	hosts::setup_events(&mut app, vec![SetupEvent::Done(done)]);
	let attic = app
		.session
		.hosts()
		.iter()
		.find(|h| h.name == "attic")
		.expect("the host set up")
		.id;
	app.session
		.set_host_state(attic, HostState::Failed(String::from("No reply")));
	app.render();

	press_escape(&mut app);
	assert!(hosts::dialog_open(&app), "the failed setup goes back to the address");
	// Back in the host field: one more digit makes it another address.
	app.ui.handle_input(InputEvent::Text("1".into()));
	press(&mut app, Key::Enter);
	assert_eq!(shown(&app), ["me@127.0.0.11"], "only the other address is being connected to");
	assert!(app.session.host(attic).is_none(), "the first host left the window");
	press_escape(&mut app);
	assert!(!hosts::dialog_open(&app), "Cancel closed the dialog");
	assert_eq!(saved(), ["me@devbox"]);
}

/// A host the window had before the dialog opened is not the dialog's to give
/// up: its tabs stay while it reconnects.
#[test]
fn connecting_to_another_address_keeps_a_host_the_window_already_had() {
	let Some((mut app, _dir)) = with_saved_devbox() else {
		return;
	};
	let had = app.session.stage_host("me@127.0.0.1").expect("a host");
	app.session.set_host_state(had, HostState::Reconnecting {
		attempt: 1,
		error:   String::from("No reply"),
	});
	app.session.switch_host(had);
	let tabs = |app: &Tern| -> Vec<u64> {
		let spaces = app.session.host_spaces(had);
		spaces.iter().map(|s| s.id).collect()
	};
	let before = tabs(&app);
	assert_eq!(before.len(), 1, "a session on the host");

	hosts::open_dialog(&mut app, "me@127.0.0.1");
	press(&mut app, Key::Enter);
	assert!(hosts::dialog_open(&app), "the dialog waits on the host");
	// One more digit makes it another address.
	app.ui.handle_input(InputEvent::Text("1".into()));
	press(&mut app, Key::Enter);
	let other = app
		.session
		.hosts()
		.iter()
		.find(|h| h.address() == "me@127.0.0.11")
		.expect("the other address is being connected to")
		.id;
	assert!(app.session.host(had).is_some(), "the first host stays in the window");
	assert_eq!(tabs(&app), before, "with its session");

	press_escape(&mut app);
	assert!(!hosts::dialog_open(&app), "Cancel closed the dialog");
	assert!(app.session.host(other).is_none(), "Cancel gives up on the other address");
	assert_eq!(tabs(&app), before);
}

/// The addresses of the remote hosts in the window.
fn shown(app: &Tern) -> Vec<&str> {
	let hosts = app.session.hosts().iter();
	hosts
		.filter(|h| !h.is_local())
		.map(|h| h.address())
		.collect()
}

/// Nor does setting up another machine over SSH take it out of the window.
#[test]
fn setting_up_another_machine_keeps_a_host_the_window_already_had() {
	let Some((mut app, dir)) = with_saved_devbox() else {
		return;
	};
	let ssh = dir.join(".ssh");
	std::fs::create_dir(&ssh).expect("an ssh directory");
	std::fs::write(ssh.join("config"), "Host spark\n").expect("an ssh config");
	let had = app.session.stage_host("me@devbox").expect("a host");
	app.session.set_host_state(had, HostState::Reconnecting {
		attempt: 1,
		error:   String::from("No reply"),
	});
	app.session.switch_host(had);
	let tabs = |app: &Tern| -> Vec<u64> {
		let spaces = app.session.host_spaces(had);
		spaces.iter().map(|s| s.id).collect()
	};
	let before = tabs(&app);
	assert_eq!(before.len(), 1, "a session on the host");

	hosts::open_dialog(&mut app, "me@devbox");
	press(&mut app, Key::Enter);
	assert!(hosts::dialog_open(&app), "the dialog waits on the host");
	hosts::set_ssh_hosts(&mut app, vec![String::from("spark")]);
	let now = app.ui.now;
	stencil_window::update(&mut app, now);
	let spark = app
		.ui
		.query_all(".tn-hd-peers.ssh .tn-hd-peer")
		.expect("a selector")[0];
	let at = app.ui.rect_now(spark).raw().center();
	let (button, mods) = (PointerButton::Primary, Modifiers::default());
	app.ui.handle_input(InputEvent::PointerDown {
		x: at.x,
		y: at.y,
		button,
		clicks: 1,
		mods,
		pointer: Pointer::MOUSE,
	});
	app.ui.handle_input(InputEvent::PointerUp {
		x: at.x,
		y: at.y,
		button,
		mods,
		pointer: Pointer::MOUSE,
	});
	stencil_window::update(&mut app, now);
	assert_eq!(hosts::state(&app)["dialog"]["primary"], "Set up");
	press(&mut app, Key::Enter);
	assert!(!hosts::state(&app)["dialog"]["setup"].is_null(), "spark is being set up");
	assert!(app.session.host(had).is_some(), "the first host stays in the window");
	assert_eq!(tabs(&app), before, "with its session");

	press_escape(&mut app);
	press_escape(&mut app);
	assert!(!hosts::dialog_open(&app), "Cancel closed the dialog");
	assert_eq!(tabs(&app), before);
	assert_eq!(saved(), ["me@devbox"]);
}

/// A dialog waiting on a host the window already had, which then leaves the
/// window as one does whose cloud machine was discarded; and its slot.
fn waiting_on_a_host_that_left(app: &mut Tern) -> tern::session::hosts::HostId {
	let had = app.session.stage_host("me@devbox").expect("a host");
	app.session.set_host_state(had, HostState::Reconnecting {
		attempt: 1,
		error:   String::from("No reply"),
	});
	hosts::open_dialog(app, "me@devbox");
	press(app, Key::Enter);
	app.session.disconnect_host(had);
	assert!(hosts::dialog_open(app), "the dialog stays open");
	had
}

/// The next address takes the slot of the host that left, but is new: the
/// dialog put it in the window and gives it up.
#[test]
fn an_address_taking_the_place_of_a_host_that_left_is_given_up_for_another() {
	let Some((mut app, dir)) = with_saved_devbox() else {
		return;
	};
	let (_silent, port) = silent_port(&dir);
	let left = waiting_on_a_host_that_left(&mut app);
	let mut connect = |address: &str| {
		let field = app.ui.query_all(".tn-hd input").expect("a selector")[0];
		app.ui.set_input_value(field, address);
		press(&mut app, Key::Enter);
		assert!(shown(&app).contains(&address), "{address} is being connected to");
	};
	let next = format!("me@127.0.0.1:{port}");
	connect(&next);
	connect("me@127.0.0.11");
	assert_eq!(shown(&app), ["me@127.0.0.11"], "{next}, in slot {left}, is given up");

	press_escape(&mut app);
	assert!(!hosts::dialog_open(&app), "Cancel closed the dialog");
	assert!(shown(&app).is_empty(), "nothing stays behind");
}

/// Nor is a host that something else (a `tern://attach` link) put in that slot
/// the dialog's to cancel.
#[test]
fn canceling_keeps_a_host_that_took_the_place_of_the_one_waited_on() {
	let Some((mut app, _dir)) = with_saved_devbox() else {
		return;
	};
	let left = waiting_on_a_host_that_left(&mut app);
	let other = app.session.stage_host("me@attic").expect("a host");
	assert_eq!(other, left, "the slot is taken again");
	app.render();

	press_escape(&mut app);
	assert!(!hosts::dialog_open(&app), "Cancel closed the dialog");
	assert_eq!(shown(&app), ["me@attic"]);
}
