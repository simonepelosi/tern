use super::*;
use crate::session::hosts::HostState;

#[test]
fn reattach_keeps_the_program_behind_a_conversation_title() {
	use stencil_term::{Inbox, Screen, Terminal};

	use crate::{program::Program, session::tests::Played};

	let mut screen = Screen::new(80, 24);
	screen.feed(b"\x1b]133;C;cmdline=agy\x07\x1b]2;Casual Greeting\x07");
	let mut pane = Pane::new(1, std::env::temp_dir(), None);
	for expected in [Program::Antigravity, Program::Shell] {
		let restored = Screen::restore(&screen.save(), Default::default()).unwrap();
		pane.term = Some(Terminal::remote(restored, Played, &Inbox::new()));
		seed(&mut pane);
		assert_eq!(Program::of(&pane), expected);
		screen.feed(b"\x1b]133;D;0\x07");
	}
}

#[cfg(desktop)]
mod pane_exits {
	use super::*;
	use crate::{
		daemon::{
			client,
			identity::Identity,
			wire::{Reply, VERSION},
		},
		plugins::Event,
	};

	fn snapshot(pane: u64, instance: u64, exited: Option<i32>, restart_id: u64) -> Reply {
		Reply::Snapshot {
			pane: native(pane),
			cols: 80,
			rows: 24,
			exited,
			keep_open: true,
			screen: stencil_term::Screen::new(80, 24).save().into(),
			instance,
			restart_id,
		}
	}

	fn connect(s: &Session, id: u64, exited: Option<i32>) -> (Client, Welcome) {
		let (client, _) = client::recording(VERSION, None);
		let layout = serde_json::to_string(&s.structure(LOCAL)).unwrap();
		client.hear(snapshot(id, 1, exited, 0));
		(client, Welcome {
			ids:      native(id) + 1,
			layout:   Some(layout),
			identity: Identity::local(),
			conn:     1,
			build:    None,
			version:  VERSION,
			plugins:  None,
			window:   Some(String::new()),
		})
	}

	fn window(exited: Option<i32>) -> (Session, Client, u64) {
		let mut s = Session::new(crate::settings::Settings::default(), std::env::temp_dir(), true);
		let id = s.focus_id().unwrap();
		let (client, welcome) = connect(&s, id, exited);
		s.attach(client.clone(), welcome);
		s.set_wake(stencil_thread::Wake::Noop);
		(s, client, id)
	}

	/// The pane's exit card and the exits sent to window plugins in this poll.
	fn poll(s: &mut Session, id: u64) -> (Option<i32>, Vec<(u64, i32)>) {
		s.poll();
		let exits = s
			.plugin
			.events
			.drain(..)
			.filter_map(|event| match event {
				Event::PaneExited { pane, status } => Some((pane, status)),
				_ => None,
			})
			.collect();
		(s.pane(id).unwrap().exited, exits)
	}

	#[test]
	fn attaching_reports_an_already_exited_program_once() {
		let (mut s, client, id) = window(Some(7));
		assert_eq!(poll(&mut s, id), (Some(7), vec![(id, 7)]));
		client.hear(snapshot(id, 1, Some(7), 0));
		assert_eq!(poll(&mut s, id), (Some(7), vec![]));
	}

	#[test]
	fn a_resync_does_not_repeat_a_live_exit() {
		let (mut s, client, id) = window(None);
		assert_eq!(poll(&mut s, id), (None, vec![]));
		client.hear(Reply::Exited { pane: native(id), status: 7 });
		assert_eq!(poll(&mut s, id), (Some(7), vec![(id, 7)]));
		client.hear(snapshot(id, 1, Some(7), 0));
		assert_eq!(poll(&mut s, id), (Some(7), vec![]));
	}

	#[test]
	fn reconnecting_reports_only_an_exit_the_window_missed() {
		for reported in [false, true] {
			let (mut s, client, id) = window(None);
			assert_eq!(poll(&mut s, id), (None, vec![]));
			if reported {
				client.hear(Reply::Exited { pane: native(id), status: 7 });
				assert_eq!(poll(&mut s, id), (Some(7), vec![(id, 7)]));
			}
			s.drop_terminals(LOCAL, "disconnected");
			let (back, welcome) = connect(&s, id, Some(7));
			s.join_host(LOCAL, back, welcome, true, None);
			let expected = if reported { vec![] } else { vec![(id, 7)] };
			assert_eq!(poll(&mut s, id), (Some(7), expected));
		}
	}

	#[test]
	fn a_slow_window_learns_of_an_exit_from_its_catch_up_screen() {
		let (mut s, client, id) = window(None);
		assert_eq!(poll(&mut s, id), (None, vec![]));
		// A checkpoint replaces unprocessed output without a separate Exited.
		client.hear(Reply::Output {
			pane:   native(id),
			bytes:  Bytes::from_static(b"working"),
			seq:    1,
			credit: 0,
		});
		client.hear(snapshot(id, 1, Some(7), 0));
		assert_eq!(poll(&mut s, id), (Some(7), vec![(id, 7)]));
	}

	#[test]
	fn a_resync_does_not_hide_a_live_exit_still_waiting_for_a_poll() {
		let (mut s, client, id) = window(None);
		assert_eq!(poll(&mut s, id), (None, vec![]));
		client.hear(Reply::Exited { pane: native(id), status: 7 });
		client.hear(snapshot(id, 1, Some(7), 0));
		assert_eq!(poll(&mut s, id), (Some(7), vec![(id, 7)]));
	}

	#[test]
	fn a_restart_can_report_the_same_exit_status_again() {
		let (mut s, client, id) = window(None);
		let exit = || Reply::Exited { pane: native(id), status: 7 };
		client.hear(exit());
		assert_eq!(poll(&mut s, id), (Some(7), vec![(id, 7)]));
		s.restart(id);
		let restart = s.pane(id).unwrap().restart_id.unwrap();
		client.hear(snapshot(id, 2, None, restart));
		client.hear(exit());
		assert_eq!(poll(&mut s, id), (Some(7), vec![(id, 7)]));
	}
}

#[cfg(desktop)]
#[test]
fn restart_is_one_replacement_even_if_the_mirror_missed_the_wake() {
	use crate::daemon::{
		client,
		identity::Identity,
		wire::{Request, VERSION},
	};

	let (client, sent) = client::recording(VERSION, None);
	let mut session = Session::new(crate::settings::Settings::default(), std::env::temp_dir(), true);
	session.attach(client, Welcome {
		ids:      1,
		layout:   None,
		identity: Identity::local(),
		conn:     1,
		build:    None,
		version:  VERSION,
		plugins:  None,
		window:   Some(String::new()),
	});
	session.set_wake(stencil_thread::Wake::Noop);
	let id = session.focus_id().unwrap();
	for (asleep, waking) in [(true, true), (true, false), (false, false)] {
		let pane = session.pane_mut(id).unwrap();
		pane.hibernated = asleep;
		pane.waking = waking;
		sent.lock().clear();
		session.restart(id);
		let sent = sent.lock();
		let mut commands = sent.iter().filter(|r| {
			matches!(r, Request::Kill { .. } | Request::Spawn(_) | Request::RestartPane { .. })
		});
		assert!(
			matches!(commands.next(), Some(Request::RestartPane { spawn, .. }) if spawn.pane == native(id))
		);
		assert!(commands.next().is_none(), "no race window between kill and spawn");
	}
}

#[cfg(desktop)]
#[test]
fn restart_leaves_a_pane_as_kept_after_exit_as_it_was() {
	use crate::daemon::{
		client,
		identity::Identity,
		wire::{Reply, Request, VERSION},
	};

	let (client, sent) = client::recording(VERSION, None);
	let mut session = Session::new(crate::settings::Settings::default(), std::env::temp_dir(), true);
	session.attach(client.clone(), Welcome {
		ids:      1,
		layout:   None,
		identity: Identity::local(),
		conn:     1,
		build:    None,
		version:  VERSION,
		plugins:  None,
		window:   Some(String::new()),
	});
	session.set_wake(stencil_thread::Wake::Noop);
	let id = session.focus_id().unwrap();
	// `tern keep-open` turns it on, then off: each restart asks for what the
	// pane had.
	for kept in [true, false] {
		client.hear(Reply::KeepOpen { pane: native(id), on: kept });
		sent.lock().clear();
		session.restart(id);
		let asked = sent.lock().iter().find_map(|r| match r {
			Request::RestartPane { spawn, .. } => Some(spawn.keep_open),
			_ => None,
		});
		assert_eq!(asked, Some(kept));
	}
	// Only a restart does: the same pane started as a new one is not kept.
	client.hear(Reply::KeepOpen { pane: native(id), on: true });
	sent.lock().clear();
	session.start(id);
	let asked = sent.lock().iter().find_map(|r| match r {
		Request::Spawn(spawn) => Some(spawn.keep_open),
		_ => None,
	});
	assert_eq!(asked, Some(false));
}

#[cfg(desktop)]
#[test]
fn sleeping_paste_keeps_image_only_clipboard_data() {
	use stencil_term::Link;
	let (client, sent) = crate::daemon::client::recording(crate::daemon::wire::VERSION, None);
	let mut link = Asleep { pane: 17, client, input: Default::default() };
	link.paste("", vec![("image/png".into(), vec![7, 8, 9])]);
	assert!(matches!(sent.lock().as_slice(),
		[crate::daemon::wire::Request::Paste { pane: 17, text, flavors }]
		if text.is_empty() && flavors.len() == 1 && flavors[0].0 == "image/png"
			&& flavors[0].1.as_ref() == [7, 8, 9]));
}

/// A sleeping pane's screen, rebuilt as the pane comes into sight, stays as
/// the pane's daemon answers. When that is over another connection, the
/// images it asked the last one for are asked for again.
#[cfg(desktop)]
#[test]
fn a_sleeping_screen_kept_over_a_reconnect_asks_for_its_images_again() {
	use stencil_term::{Config, Screen, SurfaceEnv};

	use crate::daemon::{
		client,
		identity::Identity,
		wire::{Reply, Request, VERSION},
	};

	let (client, sent) = client::recording(VERSION, None);
	let mut session = Session::new(crate::settings::Settings::default(), std::env::temp_dir(), true);
	session.attach(client.clone(), Welcome {
		ids:      1,
		layout:   None,
		identity: Identity::local(),
		conn:     1,
		build:    None,
		version:  VERSION,
		plugins:  None,
		window:   Some(String::new()),
	});
	session.set_wake(stencil_thread::Wake::Noop);
	let id = session.focus_id().unwrap();

	let mut screen = Screen::with_config(20, 4, Config { surfaces: true, ..Config::default() });
	screen.set_surface_env(SurfaceEnv { enabled: true, ..SurfaceEnv::default() });
	let blob = "0".repeat(64);
	let node = serde_json::json!({"id": "main", "k": "image", "p": {"blob": blob}});
	let frame = serde_json::json!({"sf": "s1", "s": 0, "ops": [["add", "main", "s1", null, node]]});
	screen.feed(format!("\x1b_tsp;o;{{\"id\":\"s1\"}}\x1b\\\x1b_tsp;f;{frame}\x1b\\").as_bytes());
	let answer = || {
		client.hear(Reply::Hibernated {
			pane:             native(id),
			snapshot:         1,
			title:            String::new(),
			cwd:              String::new(),
			cols:             20,
			rows:             4,
			omp_session_file: None,
			keep_awake:       false,
			header:           Bytes::new(),
			tail_screen:      Bytes::from(screen.save()),
			tail_chunks:      0,
			loaded_chunks:    Vec::new(),
			wake_error:       None,
			instance:         0,
			history_lines:    0,
		});
	};
	let asked = |session: &mut Session| {
		session.poll();
		let sent = std::mem::take(&mut *sent.lock());
		sent
			.iter()
			.filter(|r| matches!(r, Request::Blobs { ids, .. } if *ids == [blob.as_str()]))
			.count()
	};
	let screen = |session: &Session| session.pane(id).unwrap().term.as_ref().unwrap().screen_id();
	answer();
	asked(&mut session);
	for (dropped, again) in [(false, 0), (true, 1)] {
		session.evict_hibernated_pane(id);
		session.hydrate_hibernated_pane(id);
		assert_eq!(asked(&mut session), 1);
		let shown = screen(&session);
		if dropped {
			client.relink(false);
			client.relink(true);
		}
		answer();
		assert_eq!(asked(&mut session), again, "dropped: {dropped}");
		assert_eq!(screen(&session), shown, "dropped: {dropped}");
	}
}

/// A remote host whose connection drops says so unless its notices are
/// off (that host's, or every host's); its status says it either way.
#[test]
#[cfg(native)]
fn a_lost_host_says_so_only_with_its_notices_on() {
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let lost = |s: &mut Session, address: &str| {
		let host = s.stage_host(address).expect("a host");
		s.out.toasts.clear();
		s.lose_host(host);
		assert!(matches!(s.host(host).expect("the host").link.state, HostState::Failed(_)));
		!s.out.toasts.is_empty()
	};
	assert!(lost(&mut s, "me@one"), "notices are on");
	s.set_host_quiet("me@two", true);
	assert!(!lost(&mut s, "me@two"), "this host's notices are quiet");
	s.settings.host_notices = false;
	assert!(!lost(&mut s, "me@three"), "every host's notices are off");
}

#[test]
fn command_terminals_keep_their_role_and_older_commands_are_agents() {
	let old = r#"{"id":1,"cwd":"/tmp","command":"htop"}"#;
	let saved: SavedPane = serde_json::from_str(old).unwrap();
	assert!(saved.pane(LOCAL, 1).is_agent());

	let json = r#"{"id":1,"cwd":"/tmp","command":"htop","no_agent":true}"#;
	let saved: SavedPane = serde_json::from_str(json).unwrap();
	let pane = saved.pane(LOCAL, 1);
	let json = serde_json::to_string(&SavedPane::of(&pane, 1)).unwrap();
	let saved: SavedPane = serde_json::from_str(&json).unwrap();
	let restored = saved.pane(LOCAL, 1);
	assert_eq!(restored.agent.command.as_deref(), Some("htop"));
	assert!(!restored.is_agent());
}

#[test]
fn browser_blocks_round_trip_and_older_structures_read_as_terminals() {
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let shell = s.focus_id().expect("the first tab has a pane");
	let web = s.new_browser("https://example.com/", crate::session::file::Where::Beside);
	assert!(s.set_page_zoom(web, 1.5), "a pinch zoomed the page");
	let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	let back: Structure = serde_json::from_str(&json).expect("structure parses");
	let kinds: Vec<(u64, Option<&str>, Option<f32>)> = back
		.panes
		.iter()
		.map(|p| (p.id, p.browser.as_deref(), p.zoom))
		.collect();
	assert_eq!(kinds, [
		(native(shell), None, None),
		(native(web), Some("https://example.com/"), Some(1.5))
	]);
	// A terminal pane writes no browser field, so structures without
	// browser blocks read the same everywhere.
	let old = r#"{"id":1,"cwd":"/tmp","command":null}"#;
	let pane: SavedPane = serde_json::from_str(old).expect("an older pane parses");
	assert_eq!(pane.browser, None);
	assert!(
		!json.contains(&format!(r#""id":{},"cwd":"/tmp","command":null,"browser""#, native(shell)))
	);
}

#[test]
fn browser_stores_and_session_keys_round_trip_and_older_structures_read_shared() {
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let private = s.new_browser("https://a.example/", crate::session::file::Where::Beside);
	let named = s.new_browser("https://b.example/", crate::session::file::Where::Beside);
	let shared = s.new_browser("https://c.example/", crate::session::file::Where::Beside);
	assert!(s.set_page_profile(private, WebProfile::Private));
	assert!(s.set_page_profile(named, WebProfile::Named(String::from("Work"))));
	let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	let back: Structure = serde_json::from_str(&json).expect("structure parses");
	let profile = |id: u64| {
		back
			.panes
			.iter()
			.find(|p| p.id == native(id))
			.map(SavedPane::web_profile)
	};
	assert_eq!(profile(private), Some(WebProfile::Private));
	assert_eq!(profile(named), Some(WebProfile::Named(String::from("Work"))));
	assert_eq!(profile(shared), Some(WebProfile::Default));
	// Only a private block writes `private`; a shared one writes neither.
	assert_eq!(json.matches(r#""private":true"#).count(), 1);
	assert!(!json.contains(r#""private":false"#));
	let key = &s.current_space().key;
	assert_eq!(back.spaces[0].key, *key, "the session's key travels");
	// Older structures name no store and have no session keys.
	let old: SavedPane =
		serde_json::from_str(r#"{"id":1,"cwd":"/tmp","command":null,"browser":"https://x/"}"#)
			.expect("an older pane parses");
	assert_eq!(old.web_profile(), WebProfile::Default);
	let old: SavedSpace =
		serde_json::from_str(r#"{"id":1,"name":"work"}"#).expect("an older session parses");
	assert!(old.key.is_empty());
}

/// A session attached as window `2` to a daemon of its own on a socket
/// in `dir`, its panes starting `/bin/sh`.
fn attached(dir: &std::path::Path) -> Session {
	use std::time::{Duration, Instant};

	use crate::daemon::wire::ClientKind;

	let socket = crate::daemon::private_socket(dir);
	let served = socket.clone();
	stencil_thread::Builder::new("tern-test-daemon", stencil_thread::Qos::User)
		.spawn(move || crate::daemon::serve(&served))
		.expect("daemon thread");
	let deadline = Instant::now() + Duration::from_secs(5);
	let (client, welcome) = loop {
		match Client::connect_as(&socket, ClientKind::Window, "2") {
			Ok(attached) => break attached,
			Err(error) => assert!(Instant::now() < deadline, "no daemon: {error}"),
		}
		thread::sleep(Duration::from_millis(5));
	};
	let settings = crate::settings::Settings {
		shell: String::from("/bin/sh"),
		..crate::settings::Settings::default()
	};
	let mut s = Session::new(settings, dir.to_path_buf(), true);
	s.set_window_key(String::from("2"));
	s.attach(client, welcome);
	s
}

#[test]
fn browser_tabs_round_trip_and_older_versions_read_the_shown_one() {
	use stencil_kit::browser::TabEdit;
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let web = s.new_browser("https://a.example/", crate::session::file::Where::Beside);
	assert!(s.edit_tabs(web, TabEdit::New));
	s.navigate(web, "https://b.example/");
	assert!(s.open_web_tab(web, "https://c.example/", 0));
	assert!(s.set_page_zoom(web, 1.5));
	let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	let back: Structure = serde_json::from_str(&json).expect("structure parses");
	let saved = back
		.panes
		.iter()
		.find(|p| p.id == native(web))
		.expect("the block is saved");
	assert_eq!(
		saved.browser.as_deref(),
		Some("https://c.example/"),
		"older versions see the shown tab"
	);
	let pane = saved.pane(LOCAL, web);
	let tabs = pane.tabs().expect("a browser block");
	let urls: Vec<(u64, &str, f32)> = tabs
		.iter()
		.map(|(key, page)| (key, page.url.as_str(), page.zoom))
		.collect();
	assert_eq!(urls, [
		(0, "https://a.example/", 1.0),
		(2, "https://c.example/", 1.5),
		(1, "https://b.example/", 1.0)
	]);
	assert_eq!(tabs.shown_key(), 2);
	// Closed down to its first tab, a block saves no tabs, as before them.
	assert!(s.edit_tabs(web, TabEdit::Close(1)) && s.edit_tabs(web, TabEdit::Close(2)));
	let saved = s.structure(LOCAL);
	let saved = saved
		.panes
		.iter()
		.find(|p| p.id == native(web))
		.expect("saved");
	assert_eq!(saved.tabs, None);
}

/// Another window's tabs win where it opened, closed, moved or showed
/// them, and a tab's address only where it sent the tab somewhere.
#[test]
fn a_mirrored_browser_block_follows_the_other_windows_tabs() {
	let page = |url: &str, sent: u64| Page { sent, ..Page::new(url.to_owned()) };
	let mut mine = Tabs::from_list(
		vec![
			(0, Page { title: String::from("A"), ..page("https://a/", 0) }),
			(1, page("https://b/", 3)),
		],
		0,
	)
	.expect("two tabs");
	let theirs = Tabs::from_list(
		vec![(1, Page { zoom: 2.0, ..page("https://b-elsewhere/", 3) }), (2, page("https://c/", 0))],
		2,
	)
	.expect("two tabs");
	follow_tabs(&mut mine, &theirs);
	let kept: Vec<(u64, &str, f32)> = mine
		.iter()
		.map(|(k, p)| (k, p.url.as_str(), p.zoom))
		.collect();
	assert_eq!(kept, [(1, "https://b/", 2.0), (2, "https://c/", 1.0)], "b went there on its own");
	assert_eq!(mine.shown_key(), 2);
	let sent = Tabs::from_list(vec![(1, page("https://b2/", 4)), (2, page("https://c/", 0))], 1)
		.expect("two tabs");
	follow_tabs(&mut mine, &sent);
	assert_eq!(mine.shown().url, "https://b2/", "a send wins");
}

/// Two windows showing one browser block each run its page with their
/// own cookies: one follows where the other sent the block, never where
/// the other's page went on its own (Google's consent page bounced both
/// back and forth for good).
#[test]
fn a_mirrored_browser_block_follows_sends_not_where_the_other_page_went() {
	let dir = tempfile::tempdir().expect("tmp");
	let mut s = attached(dir.path());
	let search = "https://www.google.com/search?q=tern";
	let web = s.new_browser(search, crate::session::file::Where::Beside);
	let page = |s: &Session| {
		s.pane(web)
			.and_then(Pane::page)
			.cloned()
			.expect("the block")
	};
	let relay = |s: &Session, url: &str, sent: u64, private: bool| {
		let mut relayed = s.structure(LOCAL);
		for pane in relayed.panes.iter_mut().filter(|p| p.id == native(web)) {
			pane.browser = Some(url.to_owned());
			pane.sent = sent;
			pane.private = private;
		}
		relayed
	};
	// The other window, without the consent cookie, landed on the
	// consent page and then on the endpoint its Accept posted to.
	let sent = page(&s).sent;
	for url in ["https://consent.google.com/ml?continue=x", "https://consent.google.com/save"] {
		s.adopt(LOCAL, relay(&s, url, sent, false), Adopt::Update);
		assert_eq!(page(&s).url, search, "{url} stays the other window's");
	}
	// It was sent to another address in another store: this one follows.
	s.adopt(LOCAL, relay(&s, "https://example.com/", sent + 1, true), Adopt::Update);
	let followed = page(&s);
	assert_eq!(
		(followed.url.as_str(), &followed.profile, followed.sent),
		("https://example.com/", &WebProfile::Private, sent + 1)
	);
	// A window that had not seen that send yet publishes its older page.
	s.adopt(LOCAL, relay(&s, search, sent, false), Adopt::Update);
	assert_eq!(page(&s), followed, "an older send never wins");
}

#[test]
fn adopting_keeps_session_keys_and_keys_older_sessions() {
	let dir = tempfile::tempdir().expect("tmp");
	let mut s = attached(dir.path());
	let key = s.current_space().key.clone();
	assert_eq!(key.len(), 32);
	// Another window runs a Tern that keeps no session keys.
	let mut relayed = s.structure(LOCAL);
	for space in &mut relayed.spaces {
		space.key.clear();
	}
	s.adopt(LOCAL, relayed.clone(), Adopt::Update);
	assert_eq!(s.current_space().key, key, "a session keeps the key it had");
	// A session first seen without a key gets one, published with it.
	for space in &mut s.spaces {
		space.key.clear();
	}
	s.adopt(LOCAL, relayed, Adopt::Update);
	let fresh = s.current_space().key.clone();
	assert!(fresh.len() == 32 && fresh != key);
	let published = s.structure(LOCAL);
	assert!(published.spaces.iter().all(|x| !x.key.is_empty()));
}

/// A safe start (#113): a saved structure one of whose panes panics as
/// it restores brings the others back; the bad one leaves its split, a
/// tab of it alone closes, and a toast names it.
#[test]
fn a_pane_whose_restore_panics_is_skipped_and_the_others_restore() {
	use crate::session::file::Where;

	let dir = tempfile::tempdir().expect("tmp");
	let mut s = attached(dir.path());
	let shell = s.focus_id().expect("the first tab has a pane");
	let web = s.new_browser("https://a.example/", Where::Beside);
	let bad = s.new_browser("https://bad.example/", Where::Beside);
	let lone = s.new_browser("https://lone.example/", Where::Tab);
	let saved = s.structure(LOCAL);
	let local_tabs = |s: &Session| s.tabs.iter().filter(|t| host_of(t.id) == LOCAL).count();
	assert_eq!(local_tabs(&s), 2);
	let toasted = |s: &Session, sub: &str| {
		s.out
			.toasts
			.iter()
			.any(|t| t.text == "Couldn't restore a block" && t.sub == sub)
	};

	crate::unwind::trip("adopt", bad);
	s.adopt(LOCAL, saved.clone(), Adopt::Show(Show::Saved));
	assert!(s.pane(bad).is_none(), "the pane that panicked is skipped");
	for id in [shell, web, lone] {
		assert!(s.pane(id).is_some(), "pane {id} restores");
	}
	let at = s.tab_of(shell).expect("the split's tab restores");
	let tab = &s.tabs[at];
	assert_eq!(tab.root.leaves(), [shell, web], "the bad leaf leaves the split");
	assert!(tab.holds(tab.focus), "focus moves off the skipped pane");
	assert_eq!(local_tabs(&s), 2);
	assert!(toasted(&s, "Browser block https://bad.example/"));

	// A tab whose only pane panics closes; the pane skipped before is
	// back, its restore no longer failing.
	crate::unwind::trip("adopt", lone);
	s.adopt(LOCAL, saved, Adopt::Show(Show::Saved));
	assert!(s.pane(lone).is_none());
	assert!(s.pane(bad).is_some());
	assert_eq!(s.tab_of(lone), None);
	assert_eq!(local_tabs(&s), 1, "the lone pane's tab closes");
	assert!(s.tab().is_some(), "a tab still shows");
	assert!(toasted(&s, "Browser block https://lone.example/"));
}

/// A session whose every pane panics as it restores keeps a fresh tab:
/// none is left, or published, without a tab.
#[test]
fn a_session_whose_only_pane_fails_to_restore_keeps_a_fresh_tab() {
	let dir = tempfile::tempdir().expect("tmp");
	let mut s = attached(dir.path());
	let space = s.new_space(Some(String::from("solo")));
	let only = s.focus_id().expect("its first tab has a pane");
	let saved = s.structure(LOCAL);

	crate::unwind::trip("adopt", only);
	s.adopt(LOCAL, saved, Adopt::Show(Show::Saved));
	assert!(s.pane(only).is_none(), "the pane that panicked is skipped");
	assert!(s.space_of(space).is_some(), "the session stays");
	let tabs: Vec<&Tab> = s.tabs.iter().filter(|t| t.space == space).collect();
	assert_eq!(tabs.len(), 1, "a fresh tab in place of the closed one");
	assert!(!tabs[0].root.leaves().contains(&only));
	assert!(s.pane(tabs[0].focus).is_some(), "its pane exists");
	let published = s.structure(LOCAL);
	for x in &published.spaces {
		assert!(
			published.tabs.iter().any(|t| t.space == x.id),
			"session {} is published with a tab",
			x.name
		);
	}
}

#[test]
fn a_shells_own_directory_gives_way_only_to_a_followed_tmux_one() {
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let id = s.focus_id().expect("the first tab has a pane");
	s.pane_mut(id).expect("the pane").dir.reported = true;
	assert!(!s.hear_moved(id, String::from("/srv"), false), "the shell's report stands");
	assert!(s.hear_moved(id, String::from("/home/me/repo"), true), "tmux's pane is followed");
	assert_eq!(s.pane(id).expect("the pane").dir.path, PathBuf::from("/home/me/repo"));
	assert!(!s.hear_moved(id, String::from("/home/me/repo"), true), "unchanged");
}

#[test]
fn stopping_the_daemon_spares_only_resting_panes() {
	use crate::daemon::{
		identity::Identity,
		wire::{PaneInfo, Proc, ProcessInfo},
	};

	let pane = |program: &str, args: &[&str]| PaneInfo {
		pane:             1,
		program:          String::from(program),
		args:             args.iter().map(|a| (*a).to_owned()).collect(),
		cwd:              String::from("/tmp"),
		cols:             80,
		rows:             24,
		width:            0,
		height:           0,
		exited:           None,
		identity:         Identity::local(),
		keep_open:        false,
		title:            String::new(),
		followed:         false,
		omp_session_file: None,
		quiet_ms:         0,
		working:          false,
		hibernated:       false,
		can_sleep:        false,
		keep_awake:       false,
		settled:          false,
	};
	let proc = |pid: u32, name: &str| Proc {
		pid,
		name: String::from(name),
		argv: vec![String::from(name)],
		cwd: None,
	};
	let running = |child: &str, front: Option<(u32, &str)>| ProcessInfo {
		pane:       1,
		child:      Some(proc(10, child)),
		group:      front.map(|(pid, _)| pid),
		foreground: front.map(|(pid, name)| proc(pid, name)),
	};
	let zsh = pane("/bin/zsh", &["-l"]);
	let at_prompt = running("zsh", Some((10, "zsh")));
	assert!(rests(&zsh, Some(&at_prompt)), "a shell at its prompt");
	assert!(!rests(&zsh, Some(&running("zsh", Some((11, "cargo"))))), "a command in front");
	assert!(!rests(&zsh, None), "the daemon could not say");
	assert!(!rests(&zsh, Some(&running("zsh", None))), "no foreground known");
	let ended = ProcessInfo { pane: 1, child: None, group: None, foreground: None };
	assert!(rests(&zsh, Some(&ended)), "its program ended");
	let pwsh = pane(r"C:\Program Files\PowerShell\7\pwsh.exe", &["-NoLogo"]);
	assert!(rests(&pwsh, Some(&running("pwsh.exe", Some((10, "pwsh.exe"))))));
	let powershell = pane("powershell.exe", &["-NoLogo"]);
	let prompt = running("powershell.exe", Some((10, "powershell.exe")));
	assert!(rests(&powershell, Some(&prompt)));
	// `tern -e htop`: the shell became htop, or runs a command of its own.
	let command = pane("/bin/zsh", &["-l", "-c", "htop"]);
	assert!(!rests(&command, Some(&running("htop", Some((10, "htop"))))));
	assert!(!rests(&command, Some(&at_prompt)));
	// omp between turns resumes; mid-turn, or from a daemon that can't
	// tell, it would be cut off.
	let omp_front = running("zsh", Some((11, "omp")));
	let omp =
		PaneInfo { omp_session_file: Some(String::from("/s.jsonl")), quiet_ms: 4000, ..zsh.clone() };
	assert!(rests(&omp, Some(&omp_front)));
	assert!(!rests(&PaneInfo { working: true, ..omp.clone() }, Some(&omp_front)));
	assert!(!rests(&PaneInfo { quiet_ms: 0, ..omp.clone() }, Some(&omp_front)));
	assert!(!rests(&PaneInfo { omp_session_file: None, ..omp }, Some(&omp_front)));
	let exited = PaneInfo { exited: Some(0), ..zsh };
	assert!(rests(&exited, None), "an ended pane loses nothing");
}

/// A move the feed held when the link dropped is older than the
/// inspection asked once it came back, which says where the pane went
/// meanwhile; a move the feed tells after the question is newer than the
/// answer; and the first inspection, answering late, is older than both.
#[test]
fn a_move_buffered_before_an_outage_gives_way_to_the_inspection_after_it() {
	use crate::daemon::{identity::Identity, wire::PaneInfo};

	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let id = s.focus_id().expect("the first tab has a pane");
	let (host, pane) = (hosts::host_of(id), hosts::native(id));
	let (first, listed) = flume::unbounded();
	s.attached
		.presence
		.insert(host, Presence { listed: Some(listed), ..Presence::default() });
	let moved = |cwd: &str| Event::CwdChanged { pane, cwd: String::from(cwd), followed: false };
	let inspect = |cwd: &str| Inspect {
		layout:   None,
		panes:    vec![PaneInfo {
			pane,
			program: String::from("/bin/sh"),
			args: Vec::new(),
			cwd: String::from(cwd),
			cols: 80,
			rows: 24,
			width: 0,
			height: 0,
			exited: None,
			identity: Identity::local(),
			keep_open: false,
			title: String::new(),
			followed: false,
			omp_session_file: None,
			quiet_ms: 0,
			working: false,
			hibernated: false,
			can_sleep: false,
			keep_awake: false,
			settled: false,
		}],
		clients:  Vec::new(),
		revision: 0,
	};
	let cwd = |s: &Session| s.pane(id).expect("the pane").dir.path.clone();

	// Moved to /a before the outage, unread; to /b during it.
	let (second, relisted) = flume::unbounded();
	s.ask_again(host, vec![moved("/a")], |_| Some(relisted));
	assert_eq!(cwd(&s), PathBuf::from("/a"));
	second.send(inspect("/b")).expect("send");
	assert!(s.hear_host(host));
	assert_eq!(cwd(&s), PathBuf::from("/b"), "the inspection after the outage stands");

	// Asked again, then moved to /c: the feed's move beats the answer.
	let (third, relisted) = flume::unbounded();
	s.ask_again(host, Vec::new(), |_| Some(relisted));
	assert!(s.hear_events(host, vec![moved("/c")]));
	s.hear_sleep_state(host, pane, true, true);
	third.send(inspect("/b")).expect("send");
	s.hear_host(host);
	assert_eq!(cwd(&s), PathBuf::from("/c"), "the move after the question stands");

	// The first inspection, answering only now, is the oldest of all.
	first.send(inspect("/old")).expect("send");
	s.hear_host(host);
	assert_eq!(cwd(&s), PathBuf::from("/c"), "the first answer is stale");
	let current = s.pane(id).unwrap();
	assert!(current.keep_awake && current.can_sleep, "older inspections must not undo a pin");
	let (latest, relisted) = flume::unbounded();
	s.ask_again(host, Vec::new(), |_| Some(relisted));
	latest.send(inspect("/c")).unwrap();
	s.hear_host(host);
	let current = s.pane(id).unwrap();
	assert!(!current.keep_awake && !current.can_sleep, "a new inspection can update the pin");
}

#[test]
fn plugin_blocks_round_trip_through_the_structure() {
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let shell = s.focus_id().expect("a pane");
	s.split(crate::layout::Axis::Row);
	let block = s.focus_id().expect("the split");
	let plugin = super::super::PluginPane {
		kind:       String::from("hello.counter"),
		args:       vec![String::from("3")],
		title:      String::from("Counter"),
		icon:       String::from("puzzle"),
		fullscreen: false,
	};
	s.pane_mut(block).expect("the block").plugin = Some(plugin.clone());
	let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	let back: Structure = serde_json::from_str(&json).expect("structure parses");
	let saved = |id: u64| {
		back
			.panes
			.iter()
			.find(|p| p.id == native(id))
			.expect("saved")
	};
	assert_eq!(saved(block).plugin.as_ref(), Some(&plugin));
	assert_eq!(saved(shell).plugin, None);
	// Only plugin blocks write the field, so older readers see the rest
	// unchanged and older structures read as terminals.
	assert_eq!(json.matches(r#""plugin":"#).count(), 1);
	let old = r#"{"id":1,"cwd":"/tmp","command":null}"#;
	let pane: SavedPane = serde_json::from_str(old).expect("an older pane parses");
	assert_eq!(pane.plugin, None);
}

#[test]
fn notebook_blocks_round_trip_through_the_structure() {
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let id = s
		.new_notebook(
			super::super::file::FileRef::local("/work/a.ipynb"),
			super::super::file::Where::Default,
		)
		.expect("opens");
	s.set_notebook_python(id, Some(PathBuf::from("/work/.venv/bin/python")));
	let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	let back: Structure = serde_json::from_str(&json).expect("structure parses");
	let saved = back
		.panes
		.iter()
		.find(|p| p.id == native(id))
		.expect("the block is saved");
	assert_eq!(saved.notebook.as_ref(), s.pane(id).and_then(Pane::notebook));
	assert!(
		back
			.panes
			.iter()
			.filter(|p| p.id != native(id))
			.all(|p| p.notebook.is_none())
	);
}

#[test]
fn board_blocks_round_trip_through_the_structure() {
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let id = s
		.new_board(LOCAL, PathBuf::from("/work/TODO.md"), super::super::file::Where::Default)
		.expect("a block");
	s.set_board_view(id, super::super::board::View::List);
	s.set_board_hide_done(id, true);
	let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	let back: Structure = serde_json::from_str(&json).expect("structure parses");
	let saved = back
		.panes
		.iter()
		.find(|p| p.id == native(id))
		.expect("the block is saved");
	assert_eq!(saved.board.as_ref(), s.pane(id).and_then(Pane::board));
	assert!(
		back
			.panes
			.iter()
			.filter(|p| p.id != native(id))
			.all(|p| p.board.is_none())
	);
}

#[test]
fn canvas_blocks_round_trip_through_the_structure_and_name_their_canvas() {
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let id = s
		.new_canvas(super::super::file::Where::Beside)
		.expect("this machine is attached");
	s.set_canvas_camera(id, super::super::canvas::Camera { x: -40.0, y: 12.5, zoom: 0.5 });
	let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	let back: Structure = serde_json::from_str(&json).expect("structure parses");
	let saved = back
		.panes
		.iter()
		.find(|p| p.id == native(id))
		.expect("the block is saved");
	let block = s.pane(id).and_then(Pane::canvas).expect("a canvas block");
	assert_eq!(saved.canvas.as_ref(), Some(block));
	assert!(
		back
			.panes
			.iter()
			.filter(|p| p.id != native(id))
			.all(|p| p.canvas.is_none())
	);
	// The host's orphan sweep keeps what the structure names.
	let canvas_id = crate::canvas::canvas_id(&block.canvas).expect("a canvas name");
	assert_eq!(crate::canvas::canvas_ids_in(&json), [canvas_id]);
}

#[test]
fn a_minimized_window_keeps_its_last_place_and_a_saved_one_opens_once() {
	let new = || Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let kept = |s: &Session| {
		let structure = s.structure(LOCAL);
		(structure.window, structure.window_at)
	};
	// A minimized window measures 0×0 (on Windows it also sits far off
	// screen); neither may reach the structure the daemon keeps for every
	// later launch.
	let mut s = new();
	assert!(!s.set_window_place(
		DSize::new(0.0, 0.0),
		Some(WindowAnchor::ScreenPoints((-32000, -32000))),
		Some(false)
	));
	assert!(!s.set_window_place(DSize::new(1280.0, 100.0), None, None));
	assert_eq!(kept(&s), (None, None));
	assert!(s.set_window_place(
		DSize::new(1280.0, 800.0),
		Some(WindowAnchor::ScreenPoints((1920, -121))),
		Some(false)
	));
	assert_eq!(kept(&s), (Some((1280, 800)), Some((1920, -121))));
	// Minimized as it quits: where it was before stays.
	assert!(!s.set_window_place(
		DSize::new(0.0, 0.0),
		Some(WindowAnchor::ScreenPoints((-32000, -32000))),
		Some(false)
	));
	// A size change alone keeps the corner last read.
	assert!(s.set_window_place(DSize::new(1100.0, 700.0), None, None));
	assert_eq!(kept(&s), (Some((1100, 700)), Some((1920, -121))));

	// A structure an older build saved with such a size: the window opens
	// at its default size and keeps its own from then on.
	let mut s = new();
	s.attached.geometry.open_size = Some((0, 0));
	assert_eq!(s.take_open_place(), Place::default());
	assert!(s.set_window_place(DSize::new(1100.0, 700.0), None, None));
	assert_eq!(kept(&s), (Some((1100, 700)), None));

	// Until the view applies the saved place, the window's own (where it
	// opened by default) does not replace it.
	let mut s = new();
	s.attached.geometry.open_size = Some((900, 600));
	s.attached.geometry.open_at = Some(WindowAnchor::ScreenPoints((2000, 40)));
	assert!(!s.set_window_place(
		DSize::new(1280.0, 800.0),
		Some(WindowAnchor::ScreenPoints((320, 120))),
		Some(false)
	));
	assert_eq!(kept(&s), (Some((900, 600)), Some((2000, 40))));
	let saved = Place {
		size: Some(DSize::new(900.0, 600.0)),
		at: Some(WindowAnchor::ScreenPoints((2000, 40))),
		..Place::default()
	};
	assert_eq!(s.take_open_place(), saved);
	assert_eq!(s.take_open_place(), Place::default(), "once");
	assert_eq!(kept(&s), (Some((900, 600)), Some((2000, 40))));
}

#[test]
fn a_compositor_placed_window_keeps_its_restore_size_without_a_screen_origin() {
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let size = DSize::new(1100.0, 700.0);
	assert!(s.set_window_place(size, Some(WindowAnchor::ScreenPoints((0, 0))), Some(false)));
	assert!(s.set_window_place(size, None, Some(true)));
	let saved = s.structure(LOCAL);
	assert_eq!(saved.window_at, None);
	s.attached.geometry.opens_at(
		saved.window,
		saved.window_anchor(),
		saved.window_zoomed,
		saved.window_full,
	);
	assert_eq!(s.take_open_place(), Place { size: Some(size), zoomed: true, ..Place::default() });
}

#[test]
fn a_maximized_window_reopens_maximized_where_it_restores_to() {
	let new = || Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let anchor = Some(WindowAnchor::ScreenPoints((200, 80)));
	let saved = |s: &Session| {
		let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
		let back: Structure = serde_json::from_str(&json).expect("structure parses");
		(json, back)
	};
	let mut s = new();
	assert!(s.set_window_place(DSize::new(1100.0, 700.0), anchor, Some(false)));
	// A structure that never kept the flag (an older build's) opens the
	// window as it was: not maximized.
	let (json, back) = saved(&s);
	assert!(!json.contains("window_zoomed"), "{json}");
	assert!(!back.window_zoomed);

	// Quit maximized: the place it restores to and the flag.
	assert!(s.set_window_place(DSize::new(1100.0, 700.0), anchor, Some(true)));
	assert!(!s.set_window_place(DSize::new(1100.0, 700.0), anchor, Some(true)));
	// The size each turn reads leaves the flag alone.
	assert!(!s.set_window_place(DSize::new(1100.0, 700.0), None, None));
	let (_, back) = saved(&s);
	assert_eq!(
		(back.window, back.window_at, back.window_zoomed),
		(Some((1100, 700)), Some((200, 80)), true)
	);

	// The next launch: the window opens there, maximized, once.
	let mut s = new();
	s.attached.geometry.open_size = back.window;
	s.attached.geometry.open_at = back.window_anchor();
	s.attached.geometry.open_zoomed = back.window_zoomed;
	assert!(saved(&s).1.window_zoomed, "kept until the view applies it");
	assert!(!s.set_window_place(
		DSize::new(1280.0, 800.0),
		Some(WindowAnchor::ScreenPoints((0, 0))),
		Some(false)
	));
	let place =
		Place { size: Some(DSize::new(1100.0, 700.0)), at: anchor, zoomed: true, ..Place::default() };
	assert_eq!(s.take_open_place(), place);
	assert_eq!(s.take_open_place(), Place::default(), "once");
	assert!(saved(&s).1.window_zoomed);
	// Restored before it quits: the flag goes.
	assert!(s.set_window_place(DSize::new(1100.0, 700.0), anchor, Some(false)));
	assert!(!saved(&s).1.window_zoomed);
}

#[cfg(desktop)]
#[test]
fn a_windows_frame_survives_the_daemon_welcome_without_losing_its_pixel_space() {
	use crate::daemon::{
		client::{self, Welcome},
		identity::Identity,
		wire::VERSION,
	};

	let window = || Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let mut previous = window();
	let size = DSize::new(1189.0, 760.0);
	let frame = WindowAnchor::WindowsPixels([1952, -18, 1808, 1152]);
	assert!(previous.set_window_place(size, Some(frame), Some(true)));
	let restore = |layout| {
		let mut next = window();
		next.attach(client::recording(VERSION, None).0, Welcome {
			ids:      1 << 20,
			layout:   Some(layout),
			identity: Identity::local(),
			conn:     1,
			build:    None,
			version:  VERSION,
			plugins:  None,
			window:   Some(String::new()),
		});
		next.take_open_place()
	};
	let mut json = serde_json::to_value(previous.structure(LOCAL)).expect("structure serializes");
	assert_eq!(restore(json.to_string()), Place {
		size: Some(size),
		at: Some(frame),
		zoomed: true,
		..Place::default()
	});
	let legacy = json.as_object_mut().expect("structure is an object");
	legacy.remove("window_frame_px");
	legacy.remove("window_zoomed");
	legacy.insert("window_at".to_owned(), serde_json::json!([1301, 12]));
	assert_eq!(restore(json.to_string()), Place {
		size: Some(size),
		at: Some(WindowAnchor::ScreenPoints((1301, 12))),
		..Place::default()
	});
}

#[test]
fn a_full_screen_window_reopens_in_full_screen_where_it_leaves_it_to() {
	let new = || Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let saved = |s: &Session| {
		let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
		let back: Structure = serde_json::from_str(&json).expect("structure parses");
		(json, back)
	};
	let (size, at) = (DSize::new(1100.0, 700.0), WindowAnchor::ScreenPoints((2000, 80)));
	let mut s = new();
	assert!(s.set_window_place(size, Some(at), Some(false)));
	// An older build's structure has no flag and opens as before.
	assert!(!saved(&s).0.contains("window_full"));
	assert!(s.set_window_fullscreen(true));
	assert!(!s.set_window_fullscreen(true), "unchanged");
	let (_, back) = saved(&s);

	let mut s = new();
	s.attached.geometry.opens_at(
		back.window,
		back.window_anchor(),
		back.window_zoomed,
		back.window_full,
	);
	// Until the view applies it, the new window's own state does not
	// replace it.
	assert!(!s.set_window_fullscreen(false));
	assert!(saved(&s).1.window_full, "kept until the view applies it");
	assert_eq!(s.take_open_place(), Place {
		size:   Some(size),
		at:     Some(at),
		zoomed: false,
		full:   true,
	});
	assert_eq!(s.take_open_place(), Place::default(), "once");
	assert!(saved(&s).1.window_full);
	// Out of full screen before it quits: the flag goes.
	assert!(s.set_window_fullscreen(false));
	assert!(!saved(&s).1.window_full);
}

/// A window keeps its chrome across launches; older saves use settings
/// defaults.
#[cfg(desktop)]
#[test]
fn a_window_reopens_with_its_own_chrome() {
	use crate::{
		daemon::{
			client::{self, Welcome},
			identity::Identity,
			wire::VERSION,
		},
		filetree::FilesTab,
		settings::{FilesLayout, FilesSort, Settings, WindowChrome},
	};

	let window = |settings| Session::new(settings, PathBuf::from("/tmp"), true);
	let relaunched = |saved: &Structure, settings| {
		let mut s = window(settings);
		s.attach(client::recording(VERSION, None).0, Welcome {
			ids:      1 << 20,
			layout:   Some(serde_json::to_string(saved).expect("structure serializes")),
			identity: Identity::local(),
			conn:     1,
			build:    None,
			version:  VERSION,
			plugins:  None,
			window:   Some(String::new()),
		});
		s
	};

	let mut settings = Settings::default();
	settings.file_tree.open = false;
	settings.file_tree.width = 280;
	let old = settings.window_chrome();
	let own = WindowChrome {
		files:           FilesLayout {
			open:       true,
			width:      352,
			sort:       FilesSort::Modified,
			descending: true,
		},
		files_tab:       Some(FilesTab::Refs),
		refs_folded:     vec!["tags".to_owned(), "remotes".to_owned()],
		sidebar_hidden:  true,
		tabs_width:      Some(320),
		widgets_hidden:  true,
		agent_inspector: true,
		inspector_width: 400,
		park_pile:       0.75,
		park_pile_size:  1.5,
	};
	let mut s = window(settings.clone());
	s.set_window_chrome(own.clone());
	s.new_tab();
	s.set_files_width(416);
	let mut saved = s.structure(LOCAL);

	let mut restored = relaunched(&saved, settings.clone());
	assert_eq!(restored.window_chrome(), &own);
	assert_eq!(restored.files.tab, FilesTab::Refs);
	assert_eq!(restored.files_width(), 416);
	restored.select_tab(0);
	assert_eq!(restored.files_width(), own.files.width, "unresized tab uses the saved window width");
	assert!(restored.take_files_landing(), "restores the Files pane without a slide");
	assert!(!restored.take_files_landing(), "the landing is consumed once");

	let mut matching_files = settings.clone();
	matching_files.file_tree.set_layout(own.files);
	let mut restored = relaunched(&saved, matching_files);
	assert_eq!(restored.window_chrome(), &own);
	assert!(!restored.take_files_landing(), "other chrome does not affect Files landing");

	saved.chrome = None;
	let mut fallback = relaunched(&saved, settings);
	assert_eq!(fallback.window_chrome(), &old);
	assert_eq!(fallback.files.tab, FilesTab::Files);
	assert!(!fallback.take_files_landing());

	let mut new = old.clone();
	new.files.width = 360;
	new.widgets_hidden = true;
	let mut changed = own.clone();
	assert!(changed.apply_diff(&old, &new));
	assert!(!changed.apply_diff(&old, &new), "already matches the changed defaults");
	let mut expected = own;
	expected.files.width = 360;
	assert_eq!(changed, expected, "only changed leaves follow preferences");
	restored.apply_settings_chrome(&old, &new);
	assert_eq!(restored.window_chrome(), &expected);
}

#[test]
fn session_and_block_notes_round_trip_and_are_named() {
	let new = || Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let shown = |s: &Session, id: u64| s.pane(id).and_then(Pane::file).map(|b| b.file.clone());
	let mut s = new();
	let shell = s.focus_id().expect("a shell pane");
	let block = s.pane_note().expect("attached");
	assert_eq!(s.pane_note(), None, "a note has no note of its own");
	s.focus(shell);
	let first = s.session_note().expect("attached");
	let session = shown(&s, first).expect("a note block");
	// Another tab reaches the same note; asking again in a tab showing
	// it focuses that block.
	s.new_tab();
	let other = s.session_note().expect("attached");
	assert_ne!(other, first);
	assert_eq!(shown(&s, other).as_ref(), Some(&session));
	assert_eq!(s.session_note(), Some(other));

	let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	let mut ids = crate::files::hub::note_ids_in(&json);
	ids.sort();
	ids.dedup();
	let mut want: Vec<String> = [&session, &shown(&s, block).expect("note")]
		.iter()
		.map(|f| {
			crate::files::wire::note_id(f.path.to_str().unwrap())
				.unwrap()
				.to_owned()
		})
		.collect();
	want.sort();
	assert_eq!(ids, want, "reconcile keeps both notes");

	let back: Structure = serde_json::from_str(&json).expect("structure parses");
	let space = back
		.spaces
		.iter()
		.find(|x| x.id == native(s.space))
		.and_then(|x| x.note.as_deref());
	assert_eq!(space, session.path.to_str());
	let pane = back
		.panes
		.iter()
		.find(|p| p.id == native(shell))
		.and_then(|p| p.note.clone());
	assert!(pane.is_some());
	assert_eq!(pane, s.pane(shell).and_then(|p| p.note.clone()));
	let old = r#"{"id":1,"name":"work"}"#;
	let saved: SavedSpace = serde_json::from_str(old).expect("an older session parses");
	assert_eq!(saved.note, None);
}

#[test]
fn tab_colors_round_trip_and_older_tabs_read_uncolored() {
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	s.color_tab(s.tabs[0].id, Some(TabColor::Teal));
	s.new_tab();
	let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	let back: Structure = serde_json::from_str(&json).expect("structure parses");
	let colors: Vec<Option<TabColor>> = back.tabs.iter().map(|t| t.color).collect();
	assert_eq!(colors, [Some(TabColor::Teal), None]);
	let old = r#"{"id":1,"space":1,"name":null,"root":{"Leaf":1},"focus":1,"zoomed":false}"#;
	let tab: SavedTab = serde_json::from_str(old).expect("an older tab parses");
	assert_eq!(tab.color, None);
}

/// A tab's resource ceilings outlive the window in its structure (the
/// daemon's scripts split under them); an unlimited tab writes none, and
/// older tabs read unlimited.
#[test]
fn tab_limits_round_trip_and_older_tabs_read_unlimited() {
	use std::num::NonZeroU32;

	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let limits = Limits { cpus: None, memory_mib: NonZeroU32::new(2048) };
	s.limit_tab(s.tabs[0].id, limits);
	s.new_tab();
	let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	assert_eq!(json.matches(r#""limits""#).count(), 1, "{json}");
	let back: Structure = serde_json::from_str(&json).expect("structure parses");
	let saved: Vec<Limits> = back.tabs.iter().map(|t| t.limits).collect();
	assert_eq!(saved, [limits, Limits::NONE]);
	let old = r#"{"id":1,"space":1,"name":null,"root":{"Leaf":1},"focus":1,"zoomed":false}"#;
	let tab: SavedTab = serde_json::from_str(old).expect("an older tab parses");
	assert!(tab.limits.is_none());
}

#[test]
fn lock_snapshot_survives_reopen_and_legacy_locks_cover_restored_tabs() {
	let dir = tempfile::tempdir().expect("tmp");
	let mut s = attached(dir.path());
	let first = s.tab().expect("initial tab").id;
	s.set_locked(s.space, true);
	s.new_tab();
	let extra = s.tab().expect("new tab").id;
	let mut saved = s.structure(LOCAL);
	s.adopt(LOCAL, saved.clone(), Adopt::Update);
	assert!(s.current_space().protected.contains(&first));
	assert!(!s.current_space().protected.contains(&extra));
	saved.spaces[0].protected = None;
	s.adopt(LOCAL, saved, Adopt::Update);
	assert!(s.current_space().protected.contains(&extra));
}

#[test]
fn session_locks_round_trip_and_older_sessions_read_unlocked() {
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let first = s.space;
	s.set_locked(first, true);
	s.new_space(Some(String::from("open")));
	let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	let back: Structure = serde_json::from_str(&json).expect("structure parses");
	let locks: Vec<bool> = back.spaces.iter().map(|x| x.locked).collect();
	assert_eq!(locks, [true, false]);
	let old: SavedSpace =
		serde_json::from_str(r#"{"id":1,"name":"work"}"#).expect("an older session parses");
	assert!(!old.locked);
}

#[test]
fn project_name_remains_shared_after_reopen_but_legacy_names_stay_independent() {
	let dir = tempfile::tempdir().expect("tmp");
	let mut s = attached(dir.path());
	let tab = s.tab().expect("initial tab").id;
	s.name_tab(tab, Some("Lobster"));
	let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	let saved: Structure = serde_json::from_str(&json).expect("structure parses");
	s.rename_space(s.space, "Temporary".into());
	s.adopt(LOCAL, saved, Adopt::Update);
	assert_eq!(s.current_space().name, "Lobster");
	s.name_tab(tab, Some("Expenses"));
	assert_eq!(s.current_space().name, "Expenses");
	assert_eq!(s.tab_title(s.tab_by_id(tab).unwrap()), "Expenses");

	let mut legacy = s.structure(LOCAL);
	legacy.spaces[0] = serde_json::from_value(serde_json::json!({
		"id": native(s.space), "name": "Old projects",
	}))
	.expect("an older session parses");
	s.adopt(LOCAL, legacy, Adopt::Update);
	s.name_tab(tab, Some("Books"));
	assert_eq!(s.current_space().name, "Old projects");
	assert_eq!(s.tab_title(s.tab_by_id(tab).unwrap()), "Books");
}

#[test]
fn session_folds_round_trip_and_older_sessions_read_unfolded() {
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let first = s.space;
	s.new_space(Some(String::from("open")));
	s.set_folded(first, true);
	let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	let back: Structure = serde_json::from_str(&json).expect("structure parses");
	let folds: Vec<bool> = back.spaces.iter().map(|x| x.folded).collect();
	assert_eq!(folds, [true, false]);
	let old: SavedSpace =
		serde_json::from_str(r#"{"id":1,"name":"work"}"#).expect("an older session parses");
	assert!(!old.folded);
}

/// Parked panes keep both stacks, in order, through the structure a
/// window adopts, and are no orphans to rescue; older sessions read with
/// an empty deck, and an empty deck writes nothing.
#[test]
fn parked_panes_round_trip_in_both_stacks() {
	use crate::{layout::Axis, session::Alert};

	let dir = tempfile::tempdir().expect("tmp");
	let mut s = attached(dir.path());
	let mut panes = vec![s.focus_id().expect("a pane")];
	for _ in 0..3 {
		s.split(Axis::Row);
		panes.push(s.focus_id().expect("a split"));
	}
	let empty = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	assert!(!empty.contains(r#""park""#), "an empty deck writes nothing");
	for &pane in &panes[..3] {
		assert!(s.park_pane(pane));
	}
	s.record(panes[1], Alert::Waiting, String::from("Allow edit?"));
	let park = s.park().clone();
	assert_eq!(park.quiet, [panes[0], panes[2]]);
	assert_eq!(park.calling, [panes[1]]);
	let json = serde_json::to_string(&s.structure(LOCAL)).expect("structure serializes");
	let back: Structure = serde_json::from_str(&json).expect("structure parses");
	let saved = back
		.spaces
		.iter()
		.find(|x| x.id == native(s.space))
		.map(|x| x.park.clone());
	assert_eq!(saved, Some(park.filter_map(|id| Some(native(id)))));
	// Adopted as another window's change, over a deck that lost them.
	for space in &mut s.spaces {
		space.park = Park::default();
	}
	s.adopt(LOCAL, back, Adopt::Update);
	assert_eq!(s.park(), &park);
	assert!(s.tabs.iter().all(|t| t.pips.is_empty()), "parked panes are no orphans");
	assert_eq!(s.tab().map(|t| t.root.leaves()), Some(vec![panes[3]]));
	let old: SavedSpace =
		serde_json::from_str(r#"{"id":1,"name":"work"}"#).expect("an older session parses");
	assert!(old.park.is_empty());
}

/// A window closed for good leaves this machine's daemon at once, so the
/// other windows' presence (and `tern inspect`) stop listing it.
#[test]
fn a_window_closed_for_good_leaves_its_daemon() {
	use std::time::{Duration, Instant};

	use crate::daemon::wire::ClientKind;

	let dir = tempfile::tempdir().expect("tmp");
	let socket = crate::daemon::private_socket(dir.path());
	let served = socket.clone();
	stencil_thread::Builder::new("tern-test-daemon", stencil_thread::Qos::User)
		.spawn(move || crate::daemon::serve(&served))
		.expect("daemon thread");
	let deadline = Instant::now() + Duration::from_secs(5);
	let connect = |kind, key: &str| loop {
		match Client::connect_as(&socket, kind, key) {
			Ok(attached) => break attached,
			Err(error) => assert!(Instant::now() < deadline, "no daemon: {error}"),
		}
		thread::sleep(Duration::from_millis(5));
	};
	let (client, welcome) = connect(ClientKind::Window, "2");
	let conn = client.conn_id();
	let settings = crate::settings::Settings {
		shell: String::from("/bin/sh"),
		..crate::settings::Settings::default()
	};
	let mut s = Session::new(settings, dir.path().to_path_buf(), true);
	s.set_window_key(String::from("2"));
	s.attach(client, welcome);
	let (script, _) = connect(ClientKind::Cli, "");
	let attached = || {
		let inspect = script.inspect().expect("inspect");
		inspect.clients.iter().any(|c| c.conn == conn)
	};
	assert!(attached());
	s.close_window();
	let deadline = Instant::now() + Duration::from_secs(5);
	while attached() {
		assert!(Instant::now() < deadline, "the closed window is still attached");
		thread::sleep(Duration::from_millis(10));
	}
}

/// The update report: a window quitting with the app leaves this
/// machine's daemon at once, keeping its sessions, so a launch while
/// that Tern tears down (its process not gone yet) takes the first
/// window's key and sessions instead of a key of its own.
#[test]
#[cfg(native)]
fn a_quitting_window_leaves_its_daemon_and_a_launch_takes_its_sessions() {
	use std::time::{Duration, Instant};

	use crate::daemon::wire::ClientKind;

	let dir = tempfile::tempdir().expect("tmp");
	let socket = crate::daemon::private_socket(dir.path());
	let served = socket.clone();
	stencil_thread::Builder::new("tern-test-daemon", stencil_thread::Qos::User)
		.spawn(move || crate::daemon::serve(&served))
		.expect("daemon thread");
	let deadline = Instant::now() + Duration::from_secs(5);
	let (client, welcome) = loop {
		match Client::connect_window(&socket, "", Attach::Fresh) {
			Ok(attached) => break attached,
			Err(error) => assert!(Instant::now() < deadline, "no daemon: {error}"),
		}
		thread::sleep(Duration::from_millis(5));
	};
	assert_eq!(welcome.window.as_deref(), Some(""));
	let conn = client.conn_id();
	let settings = crate::settings::Settings {
		shell: String::from("/bin/sh"),
		..crate::settings::Settings::default()
	};
	let mut s = Session::new(settings, dir.path().to_path_buf(), true);
	s.attach(client, welcome);
	let (script, _) = Client::connect_as(&socket, ClientKind::Cli, "").expect("a script");
	let attached = || {
		let inspect = script.inspect().expect("inspect");
		inspect.clients.iter().any(|c| c.conn == conn)
	};
	// While it shows the first key, a launch joins the same shared pool.
	let (beside, welcome) =
		Client::connect_window(&socket, "", Attach::Fresh).expect("a launch beside it");
	assert_eq!(welcome.window.as_deref(), Some(""));
	beside.detach();
	// It quits: gone from the daemon while its process lives on.
	s.leave_daemon();
	assert!(!s.attached());
	let deadline = Instant::now() + Duration::from_secs(5);
	while attached() {
		assert!(Instant::now() < deadline, "the quitting window is still attached");
		thread::sleep(Duration::from_millis(10));
	}
	// The next launch takes the first key, and with it what it kept.
	let (_launch, welcome) =
		Client::connect_window(&socket, "", Attach::Fresh).expect("the next launch");
	assert_eq!(welcome.window.as_deref(), Some(""));
}

/// A window closed for good while this machine's daemon is being
/// redialled (between its loss and the redial's answer) is closed there
/// once the redial reaches it, so no launch reopens its sessions; the
/// other window stays.
#[test]
fn a_window_closed_while_its_daemon_is_redialled_is_closed_there() {
	use std::time::{Duration, Instant};

	use crate::daemon::wire::ClientKind;

	let dir = tempfile::tempdir().expect("tmp");
	let socket = crate::daemon::private_socket(dir.path());
	let served = socket.clone();
	stencil_thread::Builder::new("tern-test-daemon", stencil_thread::Qos::User)
		.spawn(move || crate::daemon::serve(&served))
		.expect("daemon thread");
	let connect = |kind, key: &str| {
		let deadline = Instant::now() + Duration::from_secs(5);
		loop {
			match Client::connect_as(&socket, kind, key) {
				Ok(attached) => break attached,
				Err(error) => assert!(Instant::now() < deadline, "no daemon: {error}"),
			}
			thread::sleep(Duration::from_millis(5));
		}
	};
	let eventually = |what: &str, done: &dyn Fn() -> bool| {
		let deadline = Instant::now() + Duration::from_secs(5);
		while !done() {
			assert!(Instant::now() < deadline, "{what}");
			thread::sleep(Duration::from_millis(10));
		}
	};
	let (other, _) = connect(ClientKind::Window, "");
	let (client, welcome) = connect(ClientKind::Window, "2");
	let lost_conn = client.conn_id();
	let settings = crate::settings::Settings {
		shell: String::from("/bin/sh"),
		..crate::settings::Settings::default()
	};
	let mut s = Session::new(settings, dir.path().to_path_buf(), true);
	s.set_window_key(String::from("2"));
	s.attach(client, welcome);
	s.publish();
	let (script, _) = connect(ClientKind::Cli, "");
	let attached = |conn: u64| {
		let inspect = script.inspect().expect("inspect");
		inspect.clients.iter().any(|c| c.conn == conn)
	};
	// What the daemon keeps for window 2: a launch would reopen it.
	let kept = || {
		let (probe, welcome) = connect(ClientKind::Cli, "2");
		probe.detach();
		welcome.layout.is_some()
	};
	eventually("window 2's structure kept", &kept);
	// The daemon went away: the window redials it.
	let lost = s
		.host_mut(LOCAL)
		.and_then(|h| h.link.client.take())
		.expect("attached");
	lost.detach();
	eventually("the lost connection gone", &|| !attached(lost_conn));
	let dial = socket.clone();
	s.attached.redial = Some(redial_with(
		Wake::Noop,
		move || Client::connect_window(&dial, "2", Attach::Restore).map_err(ConnectError::from),
		|| {},
		None,
	));
	s.close_window();
	eventually("window 2 closed for good", &|| !kept());
	assert!(attached(other.conn_id()), "the other window stays");
}

#[test]
#[cfg(native)]
fn a_restart_launch_restores_window_geometry_before_starting_programs() {
	let dir = tempfile::tempdir().expect("tmp");
	let mut previous = attached(dir.path());
	let first = previous.focus_id().expect("pane to restore");
	let size = DSize::new(1100.0, 680.0);
	let at = Some(WindowAnchor::ScreenPoints((100, 60)));
	assert!(previous.set_window_place(size, at, Some(false)));
	previous.publish();
	previous
		.host(LOCAL)
		.and_then(|h| h.link.client())
		.expect("attached")
		.inspect()
		.expect("the first window's layout has arrived");
	let socket = crate::daemon::private_socket(dir.path());
	let mut s = Session::new(previous.settings.clone(), dir.path().to_owned(), true);
	s.restore_windows(vec![String::from("2"), String::from("3")]);
	let key = s.window_key().to_owned();
	let attach = s.boot_attach();
	let later = s.daemon.starting.get_or_insert_default().clone();
	let (done, ready) = flume::bounded(1);
	let launch = Wake::Later(later);
	let early = Wake::new(move || {
		launch.wake();
		let _ = done.try_send(());
	});
	s.attached.connecting = Some(
		Dial::start(early, move || {
			let (client, welcome) = Client::connect_window(&socket, &key, attach)?;
			Ok((client, welcome, ()))
		})
		.expect("start the launch worker"),
	);
	ready
		.recv_timeout(Duration::from_secs(5))
		.expect("welcome before first frame");
	assert!(s.poll_attach());
	assert_eq!(s.take_open_place(), Place { size: Some(size), at, zoomed: false, full: false });
	assert!(!s.local_settled());
	assert!(s.panes.iter().all(|p| p.term.is_none()), "no shell before the first frame");
	let (tx, rx) = flume::bounded(1);
	s.set_wake(Wake::Channel(tx));
	rx.recv_timeout(Duration::from_secs(5))
		.expect("early wake delivered");
	assert!(s.local_settled() && s.attached());
	assert_eq!(s.focus_id(), Some(first));
	previous.leave_daemon();
	s.close_window();
}

/// The remote service upgrades the daemon in place while a window launches:
/// the panes the daemon runs on wait for the redial instead of starting
/// again in the window, which would hide the live ones (#577).
#[cfg(all(desktop, unix))]
#[test]
fn a_launch_does_not_restart_panes_while_redialling_its_daemon() {
	use crate::daemon::wire::ClientKind;
	let dir = tempfile::tempdir().expect("tmp");
	let mut previous = attached(dir.path());
	let pane = previous.focus_id().expect("pane to restore");
	previous.set_wake(Wake::Noop);
	let deadline = Instant::now() + Duration::from_secs(5);
	let child = loop {
		previous.poll();
		if let Some(pid) = previous
			.pane(pane)
			.and_then(|p| previous.local_child_pid(p))
		{
			break pid;
		}
		assert!(Instant::now() < deadline, "the original shell reports its pid");
		thread::sleep(Duration::from_millis(5));
	};
	previous.leave_daemon();

	let socket = crate::daemon::private_socket(dir.path());
	// A detach is asynchronous: until the old connection is gone, the
	// structure it last published may not have reached the daemon, which
	// would then have nothing to restore.
	let connect = || {
		let (probe, _) =
			Client::connect_as(&socket, ClientKind::Cli, "").expect("daemon answers the probe");
		let deadline = Instant::now() + Duration::from_secs(5);
		while probe
			.inspect()
			.expect("inspect")
			.clients
			.iter()
			.any(|c| c.kind == ClientKind::Window && c.window.as_deref() == Some("2"))
		{
			assert!(Instant::now() < deadline, "the old connection is gone");
			thread::sleep(Duration::from_millis(5));
		}
		probe.detach();
		Client::connect_window(&socket, "2", Attach::Restore).expect("daemon answers")
	};
	let (client, welcome) = connect();
	let mut s = Session::new(previous.settings.clone(), dir.path().to_owned(), true);
	s.attach(client.clone(), welcome);
	assert_eq!(s.focus_id(), Some(pane));
	s.new_tab_in(dir.path().to_owned());
	let fresh = s.focus_id().expect("a tab that never started");
	s.publish();
	client.inspect().expect("the daemon kept the layout");

	// Stage the ordinary redial before the first frame, controlling when
	// its welcome arrives without racing a worker or using the user's socket.
	client.detach();
	s.host_mut(LOCAL).unwrap().link.lose(false);
	s.drop_terminals(LOCAL, "Disconnected");
	let (welcome, rx) = flume::bounded(1);
	s.attached.redial = Some(Redial { rx, closed: Default::default(), awaited: false });
	s.set_wake(Wake::Noop);
	for id in [pane, fresh] {
		let p = s.pane(id).expect("pane stays in the window");
		assert_eq!(
			p.term.as_ref().and_then(stencil_term::Terminal::child_pid),
			None,
			"pane {id} must not start a child of the window during redial"
		);
	}

	let (client, attached) = connect();
	welcome
		.send((client.clone(), attached))
		.expect("redial is pending");
	assert!(s.poll_redial());
	let deadline = Instant::now() + Duration::from_secs(5);
	loop {
		s.poll();
		if s.pane(pane).and_then(|p| s.local_child_pid(p)) == Some(child)
			&& client.local_child_pid(native(fresh)).is_some()
		{
			break;
		}
		assert!(
			Instant::now() < deadline,
			"the original shell reattaches and only the fresh tab starts"
		);
		thread::sleep(Duration::from_millis(5));
	}
	s.close_window();
}

/// A daemon that never comes back leaves no pane stuck: ↵ starts one that
/// waited for the redial in the window.
#[cfg(all(desktop, unix))]
#[test]
fn a_pane_waiting_for_a_redial_starts_here_when_asked() {
	let settings = crate::settings::Settings {
		shell: String::from("/bin/sh"),
		..crate::settings::Settings::default()
	};
	let mut s = Session::new(settings, std::env::temp_dir(), true);
	let pane = s.focus_id().expect("the first tab's pane");
	let (_welcome, rx) = flume::bounded(1);
	s.attached.redial = Some(Redial { rx, closed: Default::default(), awaited: false });
	s.set_wake(Wake::Noop);
	assert!(
		s.pane(pane)
			.is_some_and(|p| p.term.is_none() && p.error.is_some()),
		"it waits and says why"
	);
	s.retry(pane);
	let p = s.pane(pane).expect("the pane stays");
	assert!(p.error.is_none());
	assert!(
		p.term
			.as_ref()
			.and_then(stencil_term::Terminal::child_pid)
			.is_some(),
		"it runs in the window"
	);
}

/// Hold the hello until after Lost. The old window must still be able to
/// poll, and no competing redial or second restart may take its key.
#[test]
#[cfg(native)]
fn a_restart_owns_the_reconnect_until_the_window_wakes() {
	let dir = tempfile::tempdir().expect("tmp");
	let mut s = attached(dir.path());
	let socket = crate::daemon::private_socket(dir.path());
	let old = s
		.host(LOCAL)
		.and_then(|h| h.link.client().cloned())
		.expect("attached");
	let pane = s.focus_id().expect("the original pane");
	s.set_wake(Wake::Noop);
	s.publish();
	old.inspect().expect("published before the window leaves");
	let (release, gate) = flume::bounded(1);
	let (woke, wake) = flume::bounded(1);
	s.wakes.wake = Wake::Channel(woke);
	s.restart_with(
		move || {
			gate.recv_timeout(Duration::from_secs(5)).expect("released");
			let (client, welcome) = Client::connect_window(&socket, "2", Attach::Restore)
				.expect("a new connection for the same window");
			Ok((client, welcome, Restart::HandedOver))
		},
		|| unreachable!("the window stays open"),
	);
	assert!(s.restarting_daemon());
	assert!(!s.daemon_restartable());
	assert!(!s.poll_restart(), "poll must not wait on a pending hello");
	let (duplicate, attempted) = flume::bounded(1);
	s.restart_with(
		move || {
			duplicate.send(()).expect("receiver");
			Err(RestartError::Failed(String::from("second restart")))
		},
		|| unreachable!("the window stays open"),
	);
	assert!(attempted.is_disconnected(), "second request discarded without starting");
	old.detach();
	s.lose_host(LOCAL);
	assert!(!s.attached());
	assert!(s.attached.redial.is_none(), "one worker owns the key");
	assert!(matches!(s.host(LOCAL).expect("local host").link.state, HostState::Reconnecting { .. }));
	assert!(!s.files_in_process());
	release.send(()).expect("worker still waiting");
	wake
		.recv_timeout(Duration::from_secs(5))
		.expect("new welcome wakes the window");
	assert!(s.poll_restart());
	assert!(!s.restarting_daemon());
	assert!(s.daemon_restartable());
	assert_eq!(s.window_key(), "2");
	assert_eq!(s.focus_id(), Some(pane), "the same pane is restored");
	s.close_window();
}

/// A refusal must keep the original link and deliver the explanation
/// exactly once. A failed retry must not leave the window stuck pending.
#[test]
#[cfg(native)]
fn an_unsuccessful_restart_leaves_the_running_daemon_usable() {
	let dir = tempfile::tempdir().expect("tmp");
	let mut s = attached(dir.path());
	let original = s.host(LOCAL).expect("local host").link.incarnation;
	let (woke, wake) = flume::bounded(1);
	s.wakes.wake = Wake::Channel(woke);
	s.restart_with(
		|| Err(RestartError::Kept(String::from("handover declined"))),
		|| unreachable!("the window stays open"),
	);
	wake
		.recv_timeout(Duration::from_secs(5))
		.expect("refusal wakes the window");
	assert!(s.poll_restart());
	assert_eq!(s.take_kept().as_deref(), Some("handover declined"));
	assert!(s.take_kept().is_none());
	assert!(s.daemon_restartable());
	s.restart_with(
		|| Err(RestartError::Failed(String::from("cannot start"))),
		|| unreachable!("the window stays open"),
	);
	wake
		.recv_timeout(Duration::from_secs(5))
		.expect("failure wakes the window");
	assert!(s.poll_restart());
	assert!(s.take_kept().is_none(), "no offer to end programs on failure");
	assert!(s.daemon_restartable());
	assert!(s.attached.redial.is_none());
	let link = &s.host(LOCAL).expect("local host").link;
	assert_eq!(link.incarnation, original);
	link
		.client()
		.expect("attached")
		.inspect()
		.expect("the same daemon still answers");
	s.leave_daemon();
}

/// A tab opened while a restart's successor has not answered, the old
/// link gone already, stays: the successor's structure takes it and its
/// program starts there.
#[test]
#[cfg(native)]
fn a_tab_opened_during_a_restart_stays_with_the_successor() {
	let dir = tempfile::tempdir().expect("tmp");
	let mut s = attached(dir.path());
	let socket = crate::daemon::private_socket(dir.path());
	let old = s
		.host(LOCAL)
		.and_then(|h| h.link.client().cloned())
		.expect("attached");
	s.set_wake(Wake::Noop);
	s.publish();
	old.inspect().expect("published before the restart");
	let (release, gate) = flume::bounded(1);
	let (woke, wake) = flume::bounded(1);
	s.wakes.wake = Wake::Channel(woke);
	s.restart_with(
		move || {
			gate.recv_timeout(Duration::from_secs(5)).expect("released");
			let (client, welcome) = Client::connect_window(&socket, "2", Attach::Restore)
				.expect("a new connection for the same window");
			Ok((client, welcome, Restart::HandedOver))
		},
		|| unreachable!("the window stays open"),
	);
	old.detach();
	s.lose_host(LOCAL);
	let tabs = s.tabs.len();
	s.new_tab();
	let opened = s.focus_id().expect("the new tab's pane");
	release.send(()).expect("worker still waiting");
	wake
		.recv_timeout(Duration::from_secs(5))
		.expect("new welcome wakes the window");
	assert!(s.poll_restart());
	assert_eq!(s.tabs.len(), tabs + 1, "the tab opened meanwhile stays");
	assert_eq!(s.focus_id(), Some(opened));
	let successor = s
		.host(LOCAL)
		.and_then(|h| h.link.client().cloned())
		.expect("attached to the successor");
	// Until the successor lists the panes it runs, the tab's pane may be
	// one of them: its start waits for that list, which the window takes
	// as it polls (`Session::start_gone`).
	let deadline = Instant::now() + Duration::from_secs(5);
	while !successor
		.inspect()
		.expect("inspect")
		.panes
		.iter()
		.any(|p| p.pane == native(opened))
	{
		assert!(Instant::now() < deadline, "its program runs in the successor");
		thread::sleep(Duration::from_millis(10));
		s.poll();
	}
	s.close_window();
}

/// A window closed for good while a restart's successor has not
/// answered, the old link gone already, ends its sessions at the daemon
/// that answers after the restart failed: no launch reopens them.
#[test]
#[cfg(native)]
fn a_window_closed_during_a_failed_restart_is_closed_at_the_next_daemon() {
	use crate::daemon::wire::ClientKind;

	let dir = tempfile::tempdir().expect("tmp");
	let mut s = attached(dir.path());
	let socket = crate::daemon::private_socket(dir.path());
	let old = s
		.host(LOCAL)
		.and_then(|h| h.link.client().cloned())
		.expect("attached");
	s.set_wake(Wake::Noop);
	s.publish();
	old.inspect().expect("published before the restart");
	let eventually = |what: &str, done: &dyn Fn() -> bool| {
		let deadline = Instant::now() + Duration::from_secs(5);
		while !done() {
			assert!(Instant::now() < deadline, "{what}");
			thread::sleep(Duration::from_millis(10));
		}
	};
	// What the daemon keeps for window 2: a launch would reopen it.
	let kept = || {
		let (probe, welcome) =
			Client::connect_as(&socket, ClientKind::Cli, "2").expect("the daemon answers");
		probe.detach();
		welcome.layout.is_some()
	};
	eventually("window 2's structure kept", &kept);
	let (release, gate) = flume::bounded(1);
	let dial = socket.clone();
	s.restart_with(
		move || {
			gate.recv_timeout(Duration::from_secs(5)).expect("released");
			Err(RestartError::Failed(String::from("the successor did not answer")))
		},
		move || {
			redial_with(
				Wake::Noop,
				move || Client::connect_window(&dial, "2", Attach::Restore).map_err(ConnectError::from),
				|| {},
				None,
			)
		},
	);
	old.detach();
	s.lose_host(LOCAL);
	s.close_window();
	release.send(()).expect("worker still waiting");
	eventually("window 2 closed for good", &|| !kept());
}

/// A window waiting for a silent daemon runs nothing of its own
/// meanwhile and opens the daemon's sessions once it answers; a wait
/// that runs out runs the window's programs here.
#[test]
fn a_window_waits_for_a_silent_daemon_before_running_programs_itself() {
	use std::{
		sync::atomic::{AtomicBool, Ordering},
		time::{Duration, Instant},
	};

	let dir = tempfile::tempdir().expect("tmp");
	let socket = crate::daemon::private_socket(dir.path());
	let served = socket.clone();
	stencil_thread::Builder::new("tern-test-daemon", stencil_thread::Qos::User)
		.spawn(move || crate::daemon::serve(&served))
		.expect("daemon thread");
	let new = || {
		let settings = crate::settings::Settings {
			shell: String::from("/bin/sh"),
			..crate::settings::Settings::default()
		};
		Session::new(settings, dir.path().to_path_buf(), true)
	};
	fn waiting(
		s: &mut Session,
		dial: impl FnMut() -> Result<(Client, Welcome), ConnectError> + Send + 'static,
		until: Option<Instant>,
	) {
		s.attached.redial =
			Some(Redial { awaited: true, ..redial_with(Wake::Noop, dial, || {}, until) });
		s.set_wake(Wake::Noop);
	}
	let settle = |s: &mut Session| {
		let deadline = Instant::now() + Duration::from_secs(10);
		while !s.poll_redial() {
			assert!(Instant::now() < deadline, "the wait never ended");
			thread::sleep(Duration::from_millis(10));
		}
	};
	let started = |s: &Session| {
		s.panes
			.iter()
			.filter(|p| p.body.is_program())
			.all(|p| p.term.is_some())
	};

	let silent = Arc::new(AtomicBool::new(true));
	let mut s = new();
	let (quiet, dial) = (Arc::clone(&silent), socket);
	waiting(
		&mut s,
		move || {
			if quiet.load(Ordering::Relaxed) {
				return Err(ConnectError::Silent);
			}
			Client::connect_window(&dial, "", Attach::Fresh).map_err(ConnectError::from)
		},
		None,
	);
	assert!(!s.panes.iter().any(|p| p.term.is_some()), "nothing runs in the window");
	assert!(!s.local_settled());
	silent.store(false, Ordering::Relaxed);
	settle(&mut s);
	assert!(s.host(LOCAL).is_some_and(|h| h.link.client.is_some()), "the daemon attached");
	assert!(s.local_settled());
	assert!(started(&s), "its panes run at the daemon");

	let mut s = new();
	waiting(&mut s, || Err(ConnectError::Silent), Some(Instant::now()));
	settle(&mut s);
	assert!(s.host(LOCAL).is_none_or(|h| h.link.client.is_none()));
	assert!(started(&s), "the window runs them itself");
}

/// Opening a new window against an existing daemon creates a new session with
/// a generated name while both windows see every active session, mirror when
/// viewing the same session, propagate session termination everywhere, detach
/// cleanly without ending sessions on window close, and reopen as one window
/// with all active sessions on restart.
#[test]
#[cfg(native)]
fn shared_windows_create_generated_sessions_mirror_and_reopen_as_one_window() {
	use std::time::{Duration, Instant};

	let dir = tempfile::tempdir().expect("tmp");
	let socket = crate::daemon::private_socket(dir.path());
	let served = socket.clone();
	stencil_thread::Builder::new("tern-test-daemon", stencil_thread::Qos::User)
		.spawn(move || crate::daemon::serve(&served))
		.expect("daemon thread");
	let connect = |attach| {
		let deadline = Instant::now() + Duration::from_secs(5);
		loop {
			match Client::connect_window(&socket, "", attach) {
				Ok(attached) => break attached,
				Err(error) => assert!(Instant::now() < deadline, "no daemon: {error}"),
			}
			thread::sleep(Duration::from_millis(5));
		}
	};
	let settings = || crate::settings::Settings {
		shell: String::from("/bin/sh"),
		..crate::settings::Settings::default()
	};
	fn eventually(what: &str, mut probe: impl FnMut() -> bool) {
		let deadline = Instant::now() + Duration::from_secs(5);
		while !probe() {
			assert!(Instant::now() < deadline, "waited for {what}");
			thread::sleep(Duration::from_millis(10));
		}
	}

	// First window attaches to empty daemon: starts with a generated name (not
	// "Default").
	let (c1, w1) = connect(Attach::Fresh);
	assert_eq!(w1.window.as_deref(), Some(""));
	let mut win1 = Session::new(settings(), dir.path().to_path_buf(), false);
	assert_ne!(win1.current_space().name, DEFAULT_SPACE);
	assert_eq!(win1.current_space().name.split(' ').count(), 2);
	win1.attach(c1.clone(), w1);
	win1.set_wake(Wake::Noop);
	win1.publish();
	c1.inspect().expect("win1 layout committed");
	let space1 = win1.space;
	let name1 = win1.current_space().name.clone();
	assert_ne!(name1, DEFAULT_SPACE);
	assert_eq!(name1.split(' ').count(), 2);

	// Second window opens beside win1 (as ⌘N or a second launch): shares key "",
	// creates a new generated-name session, and sees ALL active sessions.
	let (c2, w2) = connect(Attach::Fresh);
	assert_eq!(w2.window.as_deref(), Some(""));
	let mut win2 = Session::new(settings(), dir.path().to_path_buf(), false);
	win2.start_with_new_session();
	win2.attach(c2.clone(), w2);
	win2.set_wake(Wake::Noop);
	win2.publish();
	let space2 = win2.space;
	let name2 = win2.current_space().name.clone();
	assert_ne!(space2, space1, "new window starts on a new session");
	assert_ne!(name2, DEFAULT_SPACE);
	assert_ne!(name2, name1, "new window gets a distinct generated name");
	assert_eq!(name2.split(' ').count(), 2);
	assert_eq!(win2.spaces.len(), 2, "new window sees all active sessions");

	// Old window sees the new session live while staying on its own session.
	eventually("win1 sees win2's new session", || {
		let _ = win1.poll();
		win1.spaces.len() == 2 && win1.space_of(space2).is_some()
	});
	assert_eq!(win1.space, space1, "win1 stays on its own session");

	// Switching win2 to space1 mirrors space1: adding a tab in win1 appears in
	// win2.
	win2.switch_space(space1);
	win2.publish();
	let tabs_before = win2.space_tabs(space1).len();
	win1.new_tab();
	win1.publish();
	eventually("win2 mirrors new tab in space1", || {
		let _ = win1.poll();
		let _ = win2.poll();
		win2.space_tabs(space1).len() == tabs_before + 1
	});

	// Detaching win2 (window close) leaves both active sessions alive in the
	// daemon.
	win2.leave_daemon();
	let _ = win1.poll();
	assert_eq!(win1.spaces.len(), 2, "detaching a window does not end sessions");

	// Closing space2 explicitly terminates it everywhere.
	let (c3, w3) = connect(Attach::Restore);
	let mut win3 = Session::new(settings(), dir.path().to_path_buf(), false);
	win3.attach(c3, w3);
	win3.set_wake(Wake::Noop);
	win3.switch_space(space2);
	win3.close_space(space2);
	win3.publish();
	eventually("win1 sees space2 terminated", || {
		let _ = win1.poll();
		win1.space_of(space2).is_none() && win1.spaces.len() == 1
	});

	// Quitting all windows and restarting reopens one window with all remaining
	// sessions.
	let space3 = win1.new_space(None);
	win1.publish();
	win3.leave_daemon();
	win1.leave_daemon();

	let (cr, wr) = connect(Attach::Fresh);
	let mut reopened = Session::new(settings(), dir.path().to_path_buf(), false);
	reopened.restore_windows(vec![String::new(), String::from("2")]);
	assert_eq!(reopened.window_key(), "");
	reopened.attach(cr, wr);
	assert!(reopened.space_of(space1).is_some());
	assert!(reopened.space_of(space3).is_some());
	assert!(reopened.space_of(space2).is_none());
	reopened.leave_daemon();
}

#[test]
fn a_restart_reopens_a_single_window_taking_the_first_key() {
	let new = || Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let launch = new();
	assert_eq!(launch.boot_attach(), Attach::Fresh, "a launch opens afresh");
	let mut s = new();
	s.restore_windows(vec![String::from("2"), String::new(), String::from("4")]);
	assert_eq!(s.window_key(), "", "the first window's key first");
	assert_eq!(s.boot_attach(), Attach::Restore);
}

/// Two windows mirroring the same split tab keep independent focused panes:
/// clicking a split in one window does not change the other window's input
/// target, even across a subsequent structural edit (e.g. new tab / rename).
#[test]
#[cfg(native)]
fn mirrored_windows_keep_split_pane_focus_window_local_across_structural_edits() {
	use std::time::{Duration, Instant};

	let dir = tempfile::tempdir().expect("tmp");
	let socket = crate::daemon::private_socket(dir.path());
	let served = socket.clone();
	stencil_thread::Builder::new("tern-test-daemon", stencil_thread::Qos::User)
		.spawn(move || crate::daemon::serve(&served))
		.expect("daemon thread");
	let connect = |attach| {
		let deadline = Instant::now() + Duration::from_secs(5);
		loop {
			match Client::connect_window(&socket, "", attach) {
				Ok(attached) => break attached,
				Err(error) => assert!(Instant::now() < deadline, "no daemon: {error}"),
			}
			thread::sleep(Duration::from_millis(5));
		}
	};
	let settings = || crate::settings::Settings {
		shell: String::from("/bin/sh"),
		..crate::settings::Settings::default()
	};
	fn eventually(what: &str, mut probe: impl FnMut() -> bool) {
		let deadline = Instant::now() + Duration::from_secs(5);
		while !probe() {
			assert!(Instant::now() < deadline, "waited for {what}");
			thread::sleep(Duration::from_millis(10));
		}
	}

	let (c1, w1) = connect(Attach::Fresh);
	let mut win1 = Session::new(settings(), dir.path().to_path_buf(), false);
	win1.attach(c1.clone(), w1);
	win1.set_wake(Wake::Noop);
	let left = win1.focus_id().expect("left pane");
	win1.split(crate::layout::Axis::Row);
	let right = win1.focus_id().expect("right split");
	assert_ne!(left, right);
	win1.focus(left);
	win1.publish();
	c1.inspect().expect("initial split committed");

	let (c2, w2) = connect(Attach::Restore);
	let mut win2 = Session::new(settings(), dir.path().to_path_buf(), false);
	win2.attach(c2.clone(), w2);
	win2.set_wake(Wake::Noop);
	// Window 2 focuses the right split pane while window 1 focuses the left.
	win2.focus(right);
	win2.publish();
	let _ = win1.poll();
	assert_eq!(win1.focus_id(), Some(left), "win2 focus click does not steal win1 focus");

	// Window 1 makes a structural edit (renames the session and adds a second
	// tab) while still focusing `left`.
	let space = win1.space;
	win1.rename_space(space, String::from("shared work"));
	let tab1_id = win1.tab().expect("tab1").id;
	win1.new_tab();
	win1.publish();

	eventually("win2 adopts structural edit", || {
		let _ = win1.poll();
		let _ = win2.poll();
		win2
			.space_of(space)
			.is_some_and(|s| s.name == "shared work")
			&& win2.space_tabs(space).len() == 2
	});
	// Window 2 stayed on tab1 and kept `right` focused!
	assert_eq!(win2.tab().map(|t| t.id), Some(tab1_id));
	assert_eq!(
		win2.focus_id(),
		Some(right),
		"structural edit from win1 does not overwrite win2's split focus"
	);
	win1.leave_daemon();
	win2.leave_daemon();
}

/// Closing a window (`leave_daemon`) commits both concurrent edits (rebasing
/// over a sibling window's edit that landed first) and local view state (even
/// when adopting a sibling's layout without further local edits).
#[test]
#[cfg(native)]
fn leave_daemon_commits_concurrent_edit_and_local_view_state() {
	use std::time::{Duration, Instant};

	let dir = tempfile::tempdir().expect("tmp");
	let socket = crate::daemon::private_socket(dir.path());
	let served = socket.clone();
	stencil_thread::Builder::new("tern-test-daemon", stencil_thread::Qos::User)
		.spawn(move || crate::daemon::serve(&served))
		.expect("daemon thread");
	let connect = |attach| {
		let deadline = Instant::now() + Duration::from_secs(5);
		loop {
			match Client::connect_window(&socket, "", attach) {
				Ok(attached) => break attached,
				Err(error) => assert!(Instant::now() < deadline, "no daemon: {error}"),
			}
			thread::sleep(Duration::from_millis(5));
		}
	};
	let settings = || crate::settings::Settings {
		shell: String::from("/bin/sh"),
		..crate::settings::Settings::default()
	};
	fn eventually(what: &str, mut probe: impl FnMut() -> bool) {
		let deadline = Instant::now() + Duration::from_secs(5);
		while !probe() {
			assert!(Instant::now() < deadline, "waited for {what}");
			thread::sleep(Duration::from_millis(10));
		}
	}

	let (c1, w1) = connect(Attach::Fresh);
	let mut win1 = Session::new(settings(), dir.path().to_path_buf(), false);
	win1.attach(c1.clone(), w1);
	win1.set_wake(Wake::Noop);
	let space1 = win1.space;
	win1.publish();
	c1.inspect().expect("win1 committed");

	let (c2, w2) = connect(Attach::Fresh);
	let mut win2 = Session::new(settings(), dir.path().to_path_buf(), false);
	win2.start_with_new_session();
	win2.attach(c2.clone(), w2);
	win2.set_wake(Wake::Noop);
	let space2 = win2.space;
	win2.publish();
	eventually("win1 sees space2", || {
		let _ = win1.poll();
		let _ = win2.poll();
		win1.space_of(space2).is_some()
	});

	// Race: win1 commits a rename of space1, bumping daemon revision before
	// win2 polls. Meanwhile win2 renames space2 and immediately closes
	// (`leave_daemon`) without having polled win1's edit yet.
	win1.rename_space(space1, String::from("alpha kept"));
	win1.publish();
	// Ensure win1's edit landed at the daemon before win2 closes.
	eventually("daemon holds alpha kept", || {
		let _ = win1.poll();
		c1.inspect()
			.ok()
			.and_then(|i| i.layout)
			.is_some_and(|l| l.contains("alpha kept"))
	});

	win2.rename_space(space2, String::from("beta kept"));
	win2.leave_daemon();

	// Both edits must survive in the daemon layout, and win2's chosen space
	// (`space2`) is persisted as the closing window's view.
	eventually("win1 sees beta kept after win2 closed", || {
		let _ = win1.poll();
		win1.space_of(space2).is_some_and(|s| s.name == "beta kept")
			&& win1
				.space_of(space1)
				.is_some_and(|s| s.name == "alpha kept")
	});
	// Now win1 leaves WITHOUT making any further edit after adopting win2's
	// layout: win1's own view selection (`space1`) must still be written so
	// relaunch opens on `space1` rather than win2's `space2`.
	assert_eq!(win1.space, space1);
	win1.leave_daemon();

	let (cr, wr) = connect(Attach::Fresh);
	let mut reopened = Session::new(settings(), dir.path().to_path_buf(), false);
	reopened.attach(cr, wr);
	assert_eq!(reopened.space, space1, "relaunch restores last closed window's view");
	assert_eq!(reopened.space_of(space1).map(|s| s.name.as_str()), Some("alpha kept"));
	assert_eq!(reopened.space_of(space2).map(|s| s.name.as_str()), Some("beta kept"));
	reopened.leave_daemon();
}

#[test]
fn a_redial_starts_the_daemon_again_unless_its_user_stopped_it() {
	let launched = std::cell::Cell::new(0);
	let launch = || {
		launched.set(launched.get() + 1);
		Ok(())
	};
	relaunch(true, launch);
	assert_eq!(launched.get(), 0, "held: only opening Tern starts it");
	relaunch(false, launch);
	assert_eq!(launched.get(), 1);
}

#[cfg(native)]
#[test]
fn a_window_that_showed_a_remote_session_gets_one_here_only_if_that_host_fails() {
	// A window whose daemon kept no session here: the remote hosts are
	// still to reconnect (`Session::settle_daemon`).
	let launched = || {
		let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
		s.daemon.restore.get_or_insert_default();
		s
	};
	let here = |s: &Session| s.spaces.iter().filter(|x| host_of(x.id) == LOCAL).count();
	let desk = |s: &mut Session| {
		let host = s.stage_host("me@desk").expect("a host");
		let address = s.host(host).expect("the host").address().to_owned();
		(host, address)
	};

	// It showed a session here, or one of a host no longer saved, or the
	// launch asked for a tab here: this machine's default session at once.
	let mut s = launched();
	assert!(!s.wait_for_remote(None, |_| true));
	assert!(!s.wait_for_remote(Some(String::from("me@desk")), |_| false));
	s.launch_in(PathBuf::from("/a"), None);
	assert!(!s.wait_for_remote(Some(String::from("me@desk")), |_| true));

	// It showed me@desk's: the launch's tab waits, neither started nor
	// published, while me@desk reconnects.
	let mut s = launched();
	let (host, address) = desk(&mut s);
	let launch = s.focus_id().expect("the launch's tab");
	assert!(s.wait_for_remote(Some(address.clone()), |saved| saved == address));
	s.daemon.restore = None;
	s.settle_remote_first();
	assert!(s.attached.remote_first.is_some(), "still connecting");
	// me@desk shows its session: the launch's tab goes, and no session
	// stays here.
	let remote = tagged(host, 1);
	s.spaces.push(Space {
		id:         remote,
		name:       String::from("work"),
		shared_tab: None,
		key:        String::new(),
		locked:     false,
		folded:     false,
		note:       None,
		park:       Park::default(),
		protected:  Vec::new(),
	});
	s.switch_space(remote);
	s.set_host_state(host, HostState::Connected);
	s.settle_remote_first();
	assert!(s.attached.remote_first.is_none());
	assert_eq!(here(&s), 0);
	assert!(s.pane(launch).is_none());
	assert_eq!(s.space, remote);
	assert!(s.structure(LOCAL).spaces.is_empty(), "nothing here to keep");

	// me@desk cannot be reached: this machine gets its default session after
	// all.
	let mut s = launched();
	let (host, address) = desk(&mut s);
	assert!(s.wait_for_remote(Some(address.clone()), |saved| saved == address));
	s.daemon.restore = None;
	s.set_host_state(host, HostState::Failed(String::from("timed out")));
	s.settle_remote_first();
	assert!(s.attached.remote_first.is_none());
	assert_eq!(here(&s), 1);
	assert!(s.tab().is_some_and(|t| host_of(t.id) == LOCAL), "it shows");
}

#[test]
fn a_launch_takes_the_fresh_tab_and_survives_the_daemon_replacing_it() {
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/home"), true);
	let shown = |s: &Session| -> Vec<(PathBuf, Option<String>)> {
		let panes = s.tabs.iter().filter_map(|t| s.pane(t.focus));
		panes
			.map(|p| (p.dir.path.clone(), p.agent.command.clone()))
			.collect()
	};
	s.launch_in(PathBuf::from("/a"), None);
	assert_eq!(shown(&s), [(PathBuf::from("/a"), None)], "the fresh tab moved, no second tab");
	s.launch_in(PathBuf::from("/b"), Some(String::from("htop")));
	let both = [(PathBuf::from("/a"), None), (PathBuf::from("/b"), Some(String::from("htop")))];
	assert_eq!(shown(&s), both, "a later one opens beside it");
	// A daemon that kept nothing replaces the fresh tab: the launch's
	// tabs, not one at home.
	s.fresh_host(LOCAL, Adopt::Show(Show::Saved));
	assert_eq!(shown(&s), both);
	// Launched, a folder opens a tab of its own.
	s.launch_in(PathBuf::from("/c"), None);
	assert_eq!(shown(&s).len(), 3);
}

#[cfg(desktop)]
#[test]
fn a_sent_tab_opens_with_its_splits_sizes_focus_name_and_color() {
	use crate::{
		cloud::tab::Layout,
		layout::{Axis, Split},
	};
	let split = |id, axis, ratio, a, b| {
		Node::Split(Split { id, axis, ratio, a: Box::new(a), b: Box::new(b) })
	};
	let sent = split(
		1,
		Axis::Row,
		0.3,
		split(2, Axis::Column, 0.6, Node::Leaf(11), Node::Leaf(12)),
		Node::Leaf(13),
	);
	let (layout, _) = Layout::of(&sent);
	let spec = layout.spec(Some(String::from("work")), &mut |n| super::super::Launch {
		cwd: Some(PathBuf::from(format!("/m/{n}"))),
		..super::super::Launch::default()
	});
	let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
	let before = s.tabs.len();
	s.open_sent(s.space, PathBuf::from("/tmp"), &hosts::StartTab {
		spec,
		typed: vec![None, None, None],
		focus: 1,
		color: Some(TabColor::Teal),
	});
	assert_eq!(s.tabs.len(), before + 1);
	let tab = s.tabs.last().expect("the sent tab").clone();
	let (opened, leaves) = Layout::of(&tab.root);
	assert_eq!(opened, layout, "the same splits and sizes, leaves in the same order");
	let cwds: Vec<PathBuf> = leaves
		.iter()
		.map(|&id| s.pane(id).expect("a pane").dir.path.clone())
		.collect();
	assert_eq!(cwds, [PathBuf::from("/m/0"), PathBuf::from("/m/1"), PathBuf::from("/m/2")]);
	assert_eq!(tab.focus, leaves[1]);
	assert_eq!(tab.name.as_deref(), Some("work"));
	assert_eq!(tab.color, Some(TabColor::Teal));
}

#[cfg(desktop)]
#[test]
fn attach_keeps_scrollback_that_arrives_before_a_snapshot_installs() {
	use stencil_term::{Config, Inbox, Screen, Terminal};

	use crate::{
		daemon::{
			client,
			identity::Identity,
			wire::{Reply, VERSION},
		},
		session::tests::Played,
	};

	// Build a screen whose live inline surface anchor scrolled into history
	// while the active grid is blank — the exact state where losing the first
	// history page leaves `owning_anchor()` None and the chat pane blank.
	let config = Config { surfaces: true, ..Config::default() };
	let mut live = Screen::with_config(80, 4, config.clone());
	live.feed(b"prompt\r\n");
	live.feed(
		b"\x1b_tsp;o;{\"id\":\"s:1\",\"mode\":\"inline\",\"role\":\"omp.session\"}\x1b\\\
		  \x1b_tsp;f;{\"sf\":\"s:1\",\"s\":1,\"ops\":[\
		  [\"add\",\"main\",\"s:1\",null,{\"id\":\"main\",\"k\":\"col\",\"c\":[\
		  {\"id\":\"m1\",\"k\":\"text\",\"p\":{\"text\":\"hello\"}}]}]]}\x1b\\",
	);
	// Push the anchor row into scrollback so the active grid is empty.
	live.feed(b"\r\n\r\n\r\n\r\n\r\n");
	let saved_screen = Bytes::from(live.save());
	let saved_history = Bytes::from(live.save_history());
	assert!(
		live.owning_anchor().is_some_and(|(row, _)| row < 0),
		"fixture should anchor the live inline surface in scrollback"
	);

	// 1. End-to-end attach path: `Reply::Snapshot` (instance 1) and
	// `Reply::History` both arrive before `Session::apply_daemon()` runs.
	// `apply_host` drains `Update::History` before `restore_screens()`
	// installs `taken.instance == 1`, so the queued history must carry the
	// snapshot's instance and survive `install_taken_terminal`.
	let (client, _sent) = client::recording(VERSION, None);
	let mut session = Session::new(crate::settings::Settings::default(), std::env::temp_dir(), true);
	let id = session.focus_id().expect("a pane");
	let pane_id = native(id);
	{
		let pane = session.pane_mut(id).expect("the pane");
		pane.term = None;
		pane.instance = 0;
	}
	let layout = serde_json::to_string(&session.structure(LOCAL)).expect("structure");
	session.attach(client.clone(), Welcome {
		ids:      pane_id + 1,
		layout:   Some(layout),
		identity: Identity::local(),
		conn:     1,
		build:    None,
		version:  VERSION,
		plugins:  None,
		window:   Some(String::new()),
	});
	client.hear(Reply::Snapshot {
		pane:       pane_id,
		cols:       80,
		rows:       4,
		exited:     None,
		keep_open:  false,
		screen:     saved_screen.clone(),
		instance:   1,
		restart_id: 0,
	});
	client.hear(Reply::History {
		pane:       pane_id,
		cols:       80,
		bytes:      saved_history.clone(),
		top:        0,
		more:       false,
		generation: 0,
		request:    0,
	});
	assert!(session.apply_daemon());
	let screen = session
		.pane(id)
		.expect("the pane")
		.term
		.as_ref()
		.expect("terminal installed")
		.screen();
	assert!(
		screen.owning_anchor().is_some_and(|(row, _)| row < 0),
		"scrollback arriving with initial snapshot must restore and bind the surface anchor"
	);

	// 2. Background decode race: while `restore_later` is still decoding an
	// initial snapshot (`pane.term == None`, `pane.instance == 0`), an earlier
	// poll runs `restore_history()` before `install_taken_terminal(instance 1)`.
	{
		let pane = session.pane_mut(id).expect("the pane");
		pane.term = None;
		pane.instance = 0;
	}
	session
		.attached
		.histories
		.push_back((id, 1, saved_history.clone()));
	assert!(!session.restore_history(), "cannot apply before snapshot installs");
	assert_eq!(
		session.attached.histories.len(),
		1,
		"pending instance-1 history must not be dropped while pane.instance is still 0"
	);
	let restored = Screen::restore(&saved_screen, config).expect("screen restores");
	assert!(
		restored.owning_anchor().is_none(),
		"anchor awaits scrollback until restore_history runs"
	);
	let taken = crate::daemon::client::TakenTerminal {
		term:       Terminal::remote(restored, Played, &Inbox::new()),
		instance:   1,
		restart_id: 0,
	};
	let pane = session
		.panes
		.iter_mut()
		.find(|p| p.id == id)
		.expect("the pane");
	install_taken_terminal(pane, taken, &client, Some(&mut session.attached.histories));
	assert!(
		session.restore_history(),
		"queued history must survive install_taken_terminal and restore now"
	);
	let screen = session
		.pane(id)
		.expect("the pane")
		.term
		.as_ref()
		.expect("terminal installed")
		.screen();
	assert!(
		screen.owning_anchor().is_some_and(|(row, _)| row < 0),
		"restored scrollback must re-bind the live inline surface anchor"
	);

	// 3. Instance transition (1 -> 2): a page for the incoming instance 2 must
	// not be applied to instance 1's old terminal, stale instance-1 pages
	// must be dropped on install, and instance-2's page must apply afterward.
	let mut next = Screen::with_config(80, 2, Config::default());
	next.feed(b"old-line\r\nnew-1\r\nnew-2");
	let next_screen = Bytes::from(next.save());
	let next_history = Bytes::from(next.save_history());
	session.attached.histories.push_back((id, 1, saved_history));
	session.attached.histories.push_back((id, 2, next_history));
	assert!(session.restore_history());
	assert!(!session.restore_history(), "instance-2 history must wait for instance-2 terminal");
	assert_eq!(session.attached.histories.len(), 1);
	session
		.attached
		.histories
		.push_back((id, 1, Bytes::from_static(b"stale")));
	let taken2 = crate::daemon::client::TakenTerminal {
		term:       Terminal::remote(
			Screen::restore(&next_screen, Config::default()).expect("screen2 restores"),
			Played,
			&Inbox::new(),
		),
		instance:   2,
		restart_id: 0,
	};
	let pane = session
		.panes
		.iter_mut()
		.find(|p| p.id == id)
		.expect("the pane");
	install_taken_terminal(pane, taken2, &client, Some(&mut session.attached.histories));
	assert_eq!(
		session.attached.histories.len(),
		1,
		"stale instance-1 page dropped, incoming instance-2 page kept"
	);
	assert!(session.restore_history());
	let screen2 = session
		.pane(id)
		.expect("the pane")
		.term
		.as_ref()
		.expect("terminal 2 installed")
		.screen();
	assert_eq!(screen2.history_len(), 1);
}

/// Failed programs a host's daemon keeps, told of once each
/// ([`crate::session::exits`]).
#[cfg(desktop)]
pub(in crate::session) mod failures {
	use std::{thread, time::Duration};

	use bytes::Bytes;

	use crate::{
		daemon::{
			client::{self, Client, Welcome},
			identity::Identity,
			wire::{Reply, VERSION},
		},
		plugins::cx::agents,
		session::{Alert, Session, hosts},
		settings::Settings,
	};

	/// A host's daemon as a window hears it: run `run`, with a pane out of
	/// sight, whose program fails, and one in front.
	pub(in crate::session) struct Host {
		client: Client,
		run:    u64,
		/// The daemon's id of the pane out of sight.
		pane:   u64,
		layout: String,
	}

	impl Host {
		pub(in crate::session) fn new(run: u64) -> Self {
			let mut kept = Session::new(Settings::default(), std::env::temp_dir(), true);
			let pane = hosts::native(kept.focus_id().expect("a pane"));
			kept.new_tab();
			Self {
				client: client::recording(VERSION, None).0,
				run,
				pane,
				layout: serde_json::to_string(&kept.structure(hosts::LOCAL)).expect("a structure"),
			}
		}

		/// The same daemon, as a new launch of the app reaches it.
		pub(in crate::session) fn relaunched(&self) -> Self {
			Self {
				client: client::recording(VERSION, None).0,
				run:    self.run,
				pane:   self.pane,
				layout: self.layout.clone(),
			}
		}

		/// Attaches it to `s` at `address`; the window's id of the pane.
		pub(in crate::session) fn attach(&self, s: &mut Session, address: &str) -> u64 {
			let host = s
				.attach_client(address, self.client.clone(), self.welcome())
				.expect("the host attaches");
			hosts::tagged(host, self.pane)
		}

		fn welcome(&self) -> Welcome {
			Welcome {
				ids:      1 << 20,
				layout:   Some(self.layout.clone()),
				identity: Identity::local(),
				conn:     1,
				build:    None,
				version:  VERSION,
				plugins:  None,
				window:   Some(String::new()),
			}
		}

		/// A connection's daemon sends the pane's screen: that of its
		/// `instance`th program, which `exited` or runs.
		pub(in crate::session) fn connects(
			&self,
			s: &mut Session,
			instance: u64,
			exited: Option<i32>,
		) {
			self
				.client
				.hear(Reply::Panes { epoch: self.run, panes: vec![self.pane] });
			let screen = stencil_term::Screen::with_config(80, 24, stencil_term::Config::default());
			self.client.hear(Reply::Snapshot {
				pane: self.pane,
				cols: 80,
				rows: 24,
				exited,
				keep_open: true,
				screen: Bytes::from(screen.save()),
				instance,
				restart_id: 0,
			});
			// Its screen may be read on a worker. One the window never takes
			// shows in what the test asserts next.
			for _ in 0..200 {
				s.poll();
				if !self.client.screen_waits(self.pane) {
					break;
				}
				thread::sleep(Duration::from_millis(5));
			}
			s.poll();
		}

		/// The daemon dropped the pane's block and could not start another.
		pub(in crate::session) fn fails_to_restart(&self, s: &mut Session) {
			self.client.hear(Reply::Failed {
				pane:       self.pane,
				error:      String::from("no such block"),
				terminal:   true,
				restart_id: 0,
			});
			s.poll();
		}
	}

	pub(in crate::session) fn window() -> Session {
		Session::new(Settings::default(), std::env::temp_dir(), true)
	}

	/// How often the window said something of pane `id` in a toast: once for
	/// each exit it tells of.
	pub(in crate::session) fn told(s: &Session, id: u64) -> usize {
		s.out.toasts.iter().filter(|t| t.pane == Some(id)).count()
	}

	/// Whether the inbox lists an exit of pane `id`.
	pub(in crate::session) fn listed(s: &Session, id: u64) -> bool {
		s.inbox
			.entries()
			.iter()
			.any(|e| e.pane == id && matches!(e.alert, Alert::Exited(_)))
	}

	#[test]
	fn reconnects_tell_of_a_failure_once() {
		let host = Host::new(7);
		let mut s = window();
		let id = host.attach(&mut s, "me@box");
		host.connects(&mut s, 1, Some(2));
		assert_eq!((told(&s, id), listed(&s, id)), (1, true), "failed while the window was away");
		let next = s.inbox.next();
		for _ in 0..3 {
			host.connects(&mut s, 1, Some(2));
		}
		assert_eq!((told(&s, id), s.inbox.next()), (1, next));
		assert_eq!(s.pane(id).and_then(|p| p.exited), Some(2), "the pane still says so");
	}

	#[test]
	fn a_dismissed_failure_stays_away_after_a_reconnect() {
		let host = Host::new(7);
		let mut s = window();
		let id = host.attach(&mut s, "me@box");
		host.connects(&mut s, 1, Some(2));
		let seq = s.inbox.entries().first().expect("an entry").seq;
		s.dismiss_entry(seq);
		host.connects(&mut s, 1, Some(2));
		assert!(!listed(&s, id));
		assert_eq!(told(&s, id), 1);
	}

	#[test]
	fn a_failure_after_a_restart_elsewhere_is_told() {
		let host = Host::new(7);
		let mut s = window();
		let id = host.attach(&mut s, "me@box");
		host.connects(&mut s, 1, Some(2));
		assert_eq!(agents::state(s.pane(id).expect("the pane")), "exited");
		// Another window restarted it: it runs, whatever its last program did.
		host.connects(&mut s, 2, None);
		assert_eq!(told(&s, id), 1);
		let pane = s.pane(id).expect("the pane");
		assert!(pane.term.is_some() && pane.exited.is_none(), "it runs");
		assert_ne!(agents::state(pane), "exited", "plugins see it run");
		host
			.client
			.hear(Reply::Exited { pane: host.pane, status: 2 });
		s.poll();
		assert_eq!(told(&s, id), 2);
		// And once more while the window was away.
		host.connects(&mut s, 3, Some(2));
		assert_eq!(told(&s, id), 3);
	}

	/// A daemon from before it numbered on counts from 1 after this.
	#[test]
	fn a_failure_after_a_failed_restart_is_told() {
		let host = Host::new(7);
		let mut s = window();
		let id = host.attach(&mut s, "me@box");
		host.connects(&mut s, 1, Some(2));
		host.fails_to_restart(&mut s);
		let before = told(&s, id);
		host.connects(&mut s, 1, Some(2));
		assert_eq!(told(&s, id), before + 1);
	}

	#[test]
	fn a_daemon_taking_over_a_reused_pane_counts_from_one() {
		let mut host = Host::new(7);
		let mut s = window();
		let id = host.attach(&mut s, "me@box");
		host.connects(&mut s, 1, None);
		host.fails_to_restart(&mut s);
		host.connects(&mut s, 2, None);
		let before = told(&s, id);
		// A remote reconnect keeps the client, not the daemon's counters.
		host.run = 8;
		host.connects(&mut s, 1, Some(2));
		assert_eq!(s.pane(id).and_then(|p| p.exited), Some(2));
		assert_eq!(told(&s, id), before + 1);
	}

	#[test]
	fn a_host_attached_again_tells_only_of_a_new_failure() {
		let host = Host::new(7);
		let mut s = window();
		let id = host.attach(&mut s, "me@box");
		host.connects(&mut s, 1, Some(2));
		// Its link was given up, and a retry made another.
		let again = host.relaunched();
		s.attach_host(hosts::host_of(id), again.client.clone(), again.welcome());
		again.connects(&mut s, 1, Some(2));
		assert_eq!(told(&s, id), 1);
		let again = host.relaunched();
		s.attach_host(hosts::host_of(id), again.client.clone(), again.welcome());
		again.connects(&mut s, 2, Some(2));
		assert_eq!(told(&s, id), 2, "restarted and failed while the window was away");
	}

	#[test]
	fn a_program_the_window_started_is_told_of_once() {
		let host = Host::new(7);
		let mut s = window();
		let id = host.attach(&mut s, "me@box");
		host.connects(&mut s, 1, None);
		// The daemon sends no screen, so no instance, to the window that
		// started a program.
		s.pane_mut(id).expect("the pane").instance = 0;
		host
			.client
			.hear(Reply::Exited { pane: host.pane, status: 2 });
		s.poll();
		assert_eq!(told(&s, id), 1);
		host.connects(&mut s, 1, Some(2));
		assert_eq!(told(&s, id), 1);
	}

	#[test]
	fn the_same_pane_number_on_two_hosts_is_two_failures() {
		let (a, b) = (Host::new(7), Host::new(8));
		assert_eq!(a.pane, b.pane);
		let mut s = window();
		let on_a = a.attach(&mut s, "me@box");
		let on_b = b.attach(&mut s, "me@desk");
		a.connects(&mut s, 1, Some(2));
		b.connects(&mut s, 1, Some(2));
		a.connects(&mut s, 1, Some(2));
		assert_eq!((told(&s, on_a), told(&s, on_b)), (1, 1));
		assert!(listed(&s, on_a) && listed(&s, on_b));
	}
}

#[cfg(desktop)]
#[test]
fn fresh_desktop_windows_suppress_remote_host_reconnection() {
	use std::time::{Duration, Instant};

	let cfg = tempfile::tempdir().expect("config dir");
	// SAFETY: nextest runs each test in its own process.
	unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, cfg.path()) };
	std::fs::write(cfg.path().join("hosts"), "me@127.0.0.1:42001\nme@127.0.0.2:42002\n")
		.expect("hosts file");

	let sock_dir = tempfile::tempdir().expect("socket dir");
	let socket = crate::daemon::private_socket(sock_dir.path());
	let served = socket.clone();
	stencil_thread::Builder::new("tern-test-daemon", stencil_thread::Qos::User)
		.spawn(move || crate::daemon::serve(&served))
		.expect("daemon thread");
	let connect = |key: &str, attach: Attach| {
		let deadline = Instant::now() + Duration::from_secs(5);
		loop {
			match Client::connect_window(&socket, key, attach) {
				Ok(pair) => return pair,
				Err(error) => assert!(Instant::now() < deadline, "daemon unavailable: {error}"),
			}
			thread::sleep(Duration::from_millis(5));
		}
	};
	let new_session = || {
		let mut s = Session::new(crate::settings::Settings::default(), PathBuf::from("/tmp"), true);
		// Non-ephemeral so restore_hosts reads the isolated hosts file.
		s.ephemeral = false;
		s
	};
	let remotes = |s: &Session| -> Vec<String> {
		s.hosts()
			.iter()
			.filter(|h| !h.is_local())
			.map(|h| h.address().to_owned())
			.collect()
	};
	let wake_session = |s: &mut Session| {
		s.set_wake(Wake::Noop);
	};

	// 0. Cold first-window launch ("", layout: None) still restores saved
	// hosts.
	{
		let mut s = new_session();
		s.daemon.restore.get_or_insert(hosts::Restore {
			intent: hosts::RestoreIntent::Launch,
			shown:  None,
			only:   None,
		});
		let (client, welcome) = connect("", Attach::Fresh);
		assert_eq!(welcome.window.as_deref(), Some(""));
		s.attach(client, welcome);
		wake_session(&mut s);
		assert_eq!(
			remotes(&s),
			["me@127.0.0.1:42001", "me@127.0.0.2:42002"],
			"cold primary launch restores saved hosts"
		);
		s.close_window();
	}

	// 1. Fresh secondary window (Cmd+N / Open::New) — both wake orderings
	// register zero remote hosts even with reconnect_hosts=true.
	for wake_first in [false, true] {
		let mut s = new_session();
		s.set_window_key(String::from("2"));
		if wake_first {
			wake_session(&mut s);
		}
		let (client, welcome) = connect("2", Attach::Fresh);
		s.join_daemon(client, welcome, hosts::RestoreIntent::Fresh);
		if !wake_first {
			wake_session(&mut s);
		}
		assert!(
			remotes(&s).is_empty(),
			"fresh window (wake_first={wake_first}) must not register remote hosts: {:?}",
			remotes(&s)
		);
		// Rejoining the local daemon later must not re-arm host restoration.
		let (client2, welcome2) = connect("2", Attach::Restore);
		s.join_host(LOCAL, client2, welcome2, true, None);
		assert!(remotes(&s).is_empty(), "rejoin must not restore hosts on a fresh window");
		s.close_window();
	}

	// 2. First-use Quick Terminal (no saved workspace; even if the daemon
	// synthesizes a startup-only `windows` envelope) registers zero remote
	// hosts.
	{
		let mut s = new_session();
		s.set_window_key(String::from(crate::daemon::QUICK_WINDOW));
		let (client, welcome) = connect(crate::daemon::QUICK_WINDOW, Attach::Restore);
		s.join_daemon(client, welcome, hosts::RestoreIntent::Quick);
		wake_session(&mut s);
		assert!(remotes(&s).is_empty(), "first-use quick terminal starts local-only");
		s.leave_daemon();
	}

	// 3. Quick Terminal with a local-only saved layout (shown: None) stays
	// local-only instead of reconnecting every saved host.
	{
		let mut s = new_session();
		s.set_window_key(String::from(crate::daemon::QUICK_WINDOW));
		let (client, mut welcome) = connect(crate::daemon::QUICK_WINDOW, Attach::Restore);
		welcome.layout = Some(serde_json::to_string(&s.structure(LOCAL)).expect("layout json"));
		s.join_daemon(client, welcome, hosts::RestoreIntent::Quick);
		wake_session(&mut s);
		assert!(remotes(&s).is_empty(), "local-only quick terminal stays local-only");
		s.leave_daemon();
	}

	// 4. Quick Terminal with a saved remote foreground restores ONLY that host
	// and waits for it before creating a local default session.
	{
		let mut s = new_session();
		s.set_window_key(String::from(crate::daemon::QUICK_WINDOW));
		let (client, mut welcome) = connect(crate::daemon::QUICK_WINDOW, Attach::Restore);
		let remote_only = Structure {
			shown: Some(hosts::Shown {
				host:  String::from("me@127.0.0.1:42001"),
				space: 1,
				tab:   Some(1),
			}),
			..Structure::default()
		};
		welcome.layout = Some(serde_json::to_string(&remote_only).expect("layout json"));
		s.join_daemon(client, welcome, hosts::RestoreIntent::Quick);
		assert!(
			s.attached.remote_first.is_some(),
			"quick terminal with saved remote foreground waits for that host"
		);
		wake_session(&mut s);
		assert_eq!(
			remotes(&s),
			["me@127.0.0.1:42001"],
			"quick terminal restores only its saved foreground remote host"
		);
		s.leave_daemon();
	}

	// 5. Primary launch beside an active Window 1 sharing the default pool
	// (signaled via `new_session: true`) or receiving a freshly minted
	// numbered key with startup-only layout starts local-only.
	let (holder, holder_welcome) = connect("", Attach::Fresh);
	assert_eq!(holder_welcome.window.as_deref(), Some(""), "holder claims the primary key");
	{
		let mut s = new_session();
		s.daemon.restore.get_or_insert(hosts::Restore {
			intent: hosts::RestoreIntent::Launch,
			shown:  None,
			only:   None,
		});
		let (client, welcome) = connect("", Attach::Fresh);
		assert_eq!(welcome.window.as_deref(), Some(""), "shares the default session pool");
		s.attach(client, welcome);
		wake_session(&mut s);
		assert!(
			remotes(&s).is_empty(),
			"primary launch beside an active window must not restore hosts"
		);
		s.leave_daemon();
	}
	{
		// Synthetic startup-only layout (no local spaces, no shown remote) on
		// a freshly minted numbered key is not a workspace.
		let mut s = new_session();
		s.daemon.restore.get_or_insert(hosts::Restore {
			intent: hosts::RestoreIntent::Launch,
			shown:  None,
			only:   None,
		});
		let (client, mut welcome) = connect("", Attach::Fresh);
		welcome.window = Some(String::from("2"));
		welcome.layout = Some(String::from(r#"{"windows":["3"]}"#));
		s.attach(client, welcome);
		wake_session(&mut s);
		assert!(
			remotes(&s).is_empty(),
			"startup-only layout on fresh numbered key must not trigger restore"
		);
		s.leave_daemon();
	}

	// 6. Primary launch adopting an existing numbered workspace WITH layout
	// still restores saved hosts.
	{
		let mut s = new_session();
		s.daemon.restore.get_or_insert(hosts::Restore {
			intent: hosts::RestoreIntent::Launch,
			shown:  None,
			only:   None,
		});
		let (client, mut welcome) = connect("", Attach::Fresh);
		welcome.layout = Some(serde_json::to_string(&s.structure(LOCAL)).expect("layout json"));
		s.attach(client, welcome);
		wake_session(&mut s);
		assert_eq!(
			remotes(&s),
			["me@127.0.0.1:42001", "me@127.0.0.2:42002"],
			"adopted numbered workspace still restores saved hosts"
		);
		s.leave_daemon();
	}

	// 7. Explicit Open::Restore and predecessor restore_windows preserve
	// restore intent even when the daemon has no local layout.
	{
		let mut s = new_session();
		s.set_window_key(String::from("9"));
		let (client, welcome) = connect("9", Attach::Restore);
		assert!(welcome.layout.is_none());
		s.join_daemon(client, welcome, hosts::RestoreIntent::Restore);
		wake_session(&mut s);
		assert_eq!(
			remotes(&s),
			["me@127.0.0.1:42001", "me@127.0.0.2:42002"],
			"explicit Open::Restore keeps restore intent without local layout"
		);
		s.leave_daemon();
	}
	{
		let mut s = new_session();
		s.restore_windows(vec![String::from("10")]);
		s.daemon.restore.get_or_insert(hosts::Restore {
			intent: hosts::RestoreIntent::Restore,
			shown:  None,
			only:   None,
		});
		let (client, welcome) = connect("10", Attach::Restore);
		assert!(welcome.layout.is_none());
		s.attach(client, welcome);
		wake_session(&mut s);
		assert_eq!(
			remotes(&s),
			["me@127.0.0.1:42001", "me@127.0.0.2:42002"],
			"predecessor restore_windows keeps restore intent without local layout"
		);
		s.leave_daemon();
	}
	holder.detach();
}
