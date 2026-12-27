use stencil_term::Mods;

use super::{
	super::tests::{Frames, fed_pane, heard, join, written},
	*,
};
use crate::daemon::identity::{Hop, Method};

/// A link handing what a pane's program is written to the receiver, the
/// screen's TSP answers included (as a pane's pseudoterminal gets them).
struct Program(flume::Sender<Vec<u8>>);

impl stencil_term::Link for Program {
	fn write(&mut self, bytes: &[u8]) {
		let _ = self.0.send(bytes.to_vec());
	}

	fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

	fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

	fn exit_status(&mut self) -> Option<i32> {
		None
	}

	fn clear(&mut self) {}

	fn answers_surfaces(&self) -> bool {
		true
	}
}

/// A daemon with pane `7` routing its program's live audio (its note
/// channel's loop side kept with it); what the program is written arrives
/// on the receiver.
fn daemon() -> ((Daemon, Wakeup), flume::Receiver<Vec<u8>>) {
	let (wakeup, notes) = channel().expect("channel");
	let mut daemon = Daemon::new(Path::new("daemon.sock"), Store::new(None), notes);
	fed_pane(&mut daemon, 7, "");
	let (tx, typed) = flume::unbounded();
	let p = daemon.panes.get_mut(&7).expect("the pane");
	let inbox = p.inbox.clone().expect("its inbox");
	let mut screen = stencil_term::Screen::new(80, 24);
	screen.set_surface_env(SurfaceEnv { enabled: true, ..SurfaceEnv::default() });
	screen.set_live_audio(true);
	p.term = Terminal::remote(screen, Program(tx), &inbox);
	((daemon, wakeup), typed)
}

/// Pane `7`'s program says hello, listing `features`.
fn hello(daemon: &mut Daemon, features: &[&str]) {
	let hello = json!({"q": "hello", "v": [1], "features": features});
	ask(daemon, &hello);
}

/// Pane `7`'s program sends query `q`.
fn ask(daemon: &mut Daemon, q: &Value) {
	written(daemon, 7, format!("\x1b_tsp;q;{q}\x1b\\").as_bytes());
}

/// The TSP messages written to the program since the last call, as
/// (verb, body).
fn told(typed: &flume::Receiver<Vec<u8>>) -> Vec<(String, Value)> {
	let written: Vec<u8> = typed.try_iter().flatten().collect();
	String::from_utf8_lossy(&written)
		.split("\x1b_tsp;")
		.skip(1)
		.filter_map(|message| {
			let message = message.split("\x1b\\").next()?;
			let (verb, body) = message.split_once(';')?;
			Some((verb.to_owned(), serde_json::from_str(body).ok()?))
		})
		.collect()
}

/// The bodies of the `e` events named `ev` among `told`.
fn events(told: &[(String, Value)], ev: &str) -> Vec<Value> {
	told
		.iter()
		.filter(|(verb, body)| verb == "e" && body["ev"] == ev)
		.map(|(_, body)| body.clone())
		.collect()
}

/// The bodies of the `r` answers among `told`.
fn answers(told: &[(String, Value)]) -> Vec<Value> {
	told
		.iter()
		.filter(|(verb, _)| verb == "r")
		.map(|(_, body)| body.clone())
		.collect()
}

/// Client `id` on another machine, started in a Tern pane of `can` on
/// `macbook`, at `version`, showing `shows` and hosting live audio if
/// `hosts`.
fn viewer(daemon: &mut Daemon, id: u64, version: u32, shows: &[u64], hosts: bool) -> Frames {
	let rx = join(daemon, id);
	let identity = Identity::chain(
		vec![Hop::new("can", Method::Local, "", "macbook", "can")],
		Hop::new("SHA256:k", Method::SshKey, "100.64.0.2", "server", "me"),
	);
	daemon.note(Note::Request(id, Request::Hello {
		version,
		identity: Some(identity),
		kind: ClientKind::Window,
		window: String::new(),
		fresh: false,
		every: false,
		native: false,
	}));
	if hosts {
		daemon.note(Note::Request(id, Request::LiveAudio));
	}
	daemon.note(Note::Request(id, Request::Shown { panes: shows.to_vec() }));
	heard(&rx);
	rx
}

/// The live audio calls client `rx` was asked to act on.
fn asked(rx: &Frames) -> Vec<(u64, String, LiveAsk)> {
	heard(rx)
		.into_iter()
		.filter_map(|reply| match reply {
			Reply::LiveCall { pane, call, ask } => Some((pane, call, ask)),
			_ => None,
		})
		.collect()
}

/// An `audio-endpoints` event's `(id, label)` pairs and `active`.
fn endpoints(event: &Value) -> (Vec<(String, String)>, Option<String>) {
	let list = event["endpoints"]
		.as_array()
		.expect("endpoints")
		.iter()
		.map(|e| {
			(e["id"].as_str().expect("id").to_owned(), e["label"].as_str().expect("label").to_owned())
		})
		.collect();
	(
		list,
		event
			.get("active")
			.and_then(Value::as_str)
			.map(str::to_owned),
	)
}

#[test]
fn the_hello_offers_live_audio_only_to_a_program_asking_for_it() {
	let ((mut daemon, _wakeup), typed) = daemon();
	let _viewer = viewer(&mut daemon, 2, wire::VERSION, &[7], true);
	hello(&mut daemon, &["edit"]);
	let said = told(&typed);
	let reply = &answers(&said)[0];
	assert!(
		!reply["features"]
			.as_array()
			.expect("features")
			.iter()
			.any(|f| f == "live-audio")
	);
	assert!(events(&said, "audio-endpoints").is_empty());
	// Its queries are no queries: nothing reaches a viewer, nothing answers.
	ask(&mut daemon, &json!({"q": "live-offer", "call": "c", "endpoint": "2"}));
	assert!(told(&typed).is_empty());
	hello(&mut daemon, &["live-audio"]);
	let said = told(&typed);
	assert!(
		answers(&said)[0]["features"]
			.as_array()
			.expect("features")
			.iter()
			.any(|f| f == "live-audio")
	);
	assert_eq!(events(&said, "audio-endpoints").len(), 1, "told its endpoints after the hello");
}

#[test]
fn audio_endpoints_list_remote_hosts_showing_the_pane_with_the_last_typist_active() {
	let ((mut daemon, _wakeup), typed) = daemon();
	let can = (String::from("2"), String::from("can@macbook"));
	// A local window shares the host's devices; another machine's needs
	// to host audio, at the level, and to show the pane.
	let local = join(&mut daemon, 1);
	daemon.note(Note::Request(1, Request::Hello {
		version:  wire::VERSION,
		identity: None,
		kind:     ClientKind::Window,
		window:   String::new(),
		fresh:    false,
		every:    false,
		native:   false,
	}));
	daemon.note(Note::Request(1, Request::LiveAudio));
	daemon.note(Note::Request(1, Request::Shown { panes: vec![7] }));
	heard(&local);
	let _host = viewer(&mut daemon, 2, wire::VERSION, &[7], true);
	let _silent = viewer(&mut daemon, 3, wire::VERSION, &[7], false);
	let _old = viewer(&mut daemon, 4, wire::LIVE_AUDIO_LEVEL - 1, &[7], true);
	let _away = viewer(&mut daemon, 5, wire::VERSION, &[], true);
	hello(&mut daemon, &["live-audio"]);
	let said = events(&told(&typed), "audio-endpoints");
	assert_eq!(said.iter().map(endpoints).collect::<Vec<_>>(), [(vec![can.clone()], None)]);
	// Its user types: it is active.
	daemon
		.note(Note::Request(2, Request::Input { pane: 7, bytes: Bytes::from_static(b"/live\r") }));
	let said = events(&told(&typed), "audio-endpoints");
	assert_eq!(said.iter().map(endpoints).collect::<Vec<_>>(), [(
		vec![can.clone()],
		Some(String::from("2"))
	)]);
	// The local window's user types: no endpoint is active.
	daemon.note(Note::Request(1, Request::Paste {
		pane:    7,
		text:    String::from("hi"),
		flavors: Vec::new(),
	}));
	let said = events(&told(&typed), "audio-endpoints");
	assert_eq!(said.iter().map(endpoints).collect::<Vec<_>>(), [(vec![can.clone()], None)]);
	// What a view sends on its own (a TSP event, a focus report) is
	// nobody's typing.
	for bytes in [&b"\x1b_tsp;e;{\"ev\":\"ack\",\"sf\":\"s\",\"s\":1}\x1b\\"[..], b"\x1b[I"] {
		daemon
			.note(Note::Request(2, Request::Input { pane: 7, bytes: Bytes::copy_from_slice(bytes) }));
	}
	assert!(events(&told(&typed), "audio-endpoints").is_empty());
	daemon.note(Note::Request(2, Request::Key {
		pane: 7,
		key:  String::from("a"),
		mods: Mods::default(),
	}));
	let said = events(&told(&typed), "audio-endpoints");
	assert_eq!(said.iter().map(endpoints).collect::<Vec<_>>(), [(
		vec![can.clone()],
		Some(String::from("2"))
	)]);
	// Another comes to show the pane, then the active one leaves.
	daemon.note(Note::Request(5, Request::Shown { panes: vec![7] }));
	daemon.note(Note::Gone(2));
	let said = events(&told(&typed), "audio-endpoints");
	let five = (String::from("5"), String::from("can@macbook"));
	assert_eq!(said.iter().map(endpoints).collect::<Vec<_>>(), [
		(vec![can, five.clone()], Some(String::from("2"))),
		(vec![five], None),
	]);
}

#[test]
fn a_call_goes_to_the_viewer_its_offer_named_and_ends_when_it_leaves() {
	let ((mut daemon, _wakeup), typed) = daemon();
	let owner = viewer(&mut daemon, 2, wire::VERSION, &[7], true);
	let other = viewer(&mut daemon, 3, wire::VERSION, &[7], true);
	hello(&mut daemon, &["live-audio"]);
	told(&typed);
	ask(&mut daemon, &json!({"q": "live-offer", "call": "c1", "endpoint": "2"}));
	assert_eq!(asked(&owner), [(7, String::from("c1"), LiveAsk::Offer)]);
	assert!(asked(&other).is_empty());
	// Another viewer's answer and levels are dropped.
	let reply = |op, sdp: Option<&str>, error: Option<&str>| Request::LiveReply {
		pane: 7,
		call: String::from("c1"),
		op,
		sdp: sdp.map(str::to_owned),
		error: error.map(str::to_owned),
	};
	let levels = Request::LiveEvent {
		pane:  7,
		call:  String::from("c1"),
		event: LiveEvent::Levels { input: 0.5, output: 0.25 },
	};
	daemon.note(Note::Request(3, reply(LiveOp::Offer, Some("forged"), None)));
	daemon.note(Note::Request(3, levels.clone()));
	assert!(told(&typed).is_empty());
	// The owner's offer and levels reach the program.
	daemon.note(Note::Request(2, reply(LiveOp::Offer, Some("v=0"), None)));
	daemon.note(Note::Request(2, levels));
	let said = told(&typed);
	assert_eq!(answers(&said), [json!({"r": "live-offer", "call": "c1", "sdp": "v=0"})]);
	assert_eq!(events(&said, "live-levels"), [
		json!({"ev": "live-levels", "call": "c1", "input": 0.5, "output": 0.25})
	]);
	// Later queries go to the same owner, though another typed last.
	daemon.note(Note::Request(3, Request::Input { pane: 7, bytes: Bytes::from_static(b"x") }));
	ask(&mut daemon, &json!({"q": "live-answer", "call": "c1", "sdp": "answer"}));
	ask(&mut daemon, &json!({"q": "live-mute", "call": "c1", "muted": true}));
	assert_eq!(asked(&owner), [
		(7, String::from("c1"), LiveAsk::Answer { sdp: String::from("answer") }),
		(7, String::from("c1"), LiveAsk::Mute { muted: true }),
	]);
	assert!(asked(&other).is_empty());
	daemon.note(Note::Request(2, reply(LiveOp::Answer, None, None)));
	assert_eq!(answers(&told(&typed)), [json!({"r": "live-answer", "call": "c1"})]);
	// The owner leaves with the mute unanswered: it fails, the call ends.
	daemon.note(Note::Gone(2));
	let said = told(&typed);
	assert_eq!(answers(&said), [json!({"r": "live-mute", "call": "c1", "error": OWNER_LEFT})]);
	assert_eq!(events(&said, "live-ended"), [
		json!({"ev": "live-ended", "call": "c1", "error": OWNER_LEFT})
	]);
	// Its queries are never routed again; a close still answers.
	ask(&mut daemon, &json!({"q": "live-mute", "call": "c1", "muted": false}));
	ask(&mut daemon, &json!({"q": "live-close", "call": "c1"}));
	ask(&mut daemon, &json!({"q": "live-offer", "call": "c2", "endpoint": "2"}));
	assert_eq!(answers(&told(&typed)), [
		json!({"r": "live-mute", "call": "c1", "error": NO_CALL}),
		json!({"r": "live-close", "call": "c1"}),
		json!({"r": "live-offer", "call": "c2", "error": NO_ENDPOINT}),
	]);
	assert!(asked(&other).is_empty());
}

#[test]
fn a_call_outlives_its_viewer_leaving_the_pane_until_the_program_closes_it() {
	let ((mut daemon, _wakeup), typed) = daemon();
	let owner = viewer(&mut daemon, 2, wire::VERSION, &[7], true);
	hello(&mut daemon, &["live-audio"]);
	ask(&mut daemon, &json!({"q": "live-offer", "call": "c1", "endpoint": "2"}));
	daemon.note(Note::Request(2, Request::LiveReply {
		pane:  7,
		call:  String::from("c1"),
		op:    LiveOp::Offer,
		sdp:   Some(String::from("v=0")),
		error: None,
	}));
	told(&typed);
	asked(&owner);
	// Its user switches to another tab: the viewer is no endpoint for a
	// new call, but the call goes on there.
	daemon.note(Note::Request(2, Request::Shown { panes: vec![8] }));
	assert!(asked(&owner).is_empty(), "its media keeps running");
	let said = told(&typed);
	assert!(events(&said, "live-ended").is_empty());
	assert_eq!(
		events(&said, "audio-endpoints")
			.iter()
			.map(endpoints)
			.collect::<Vec<_>>(),
		[(Vec::new(), None)]
	);
	ask(&mut daemon, &json!({"q": "live-mute", "call": "c1", "muted": true}));
	ask(&mut daemon, &json!({"q": "live-offer", "call": "c3", "endpoint": "2"}));
	assert_eq!(asked(&owner), [(7, String::from("c1"), LiveAsk::Mute { muted: true })]);
	assert_eq!(answers(&told(&typed)), [
		json!({"r": "live-offer", "call": "c3", "error": NO_ENDPOINT})
	]);
	// The program closes it.
	ask(&mut daemon, &json!({"q": "live-close", "call": "c1"}));
	assert_eq!(asked(&owner), [(7, String::from("c1"), LiveAsk::Close)]);
	daemon.note(Note::Request(2, Request::LiveReply {
		pane:  7,
		call:  String::from("c1"),
		op:    LiveOp::Close,
		sdp:   None,
		error: None,
	}));
	let said = told(&typed);
	assert_eq!(answers(&said), [
		json!({"r": "live-close", "call": "c1"}),
		json!({"r": "live-mute", "call": "c1", "error": ENDED}),
	]);
	assert!(events(&said, "live-ended").is_empty(), "the program closed it");
	// Back, it hosts a new call, which its program closes.
	daemon.note(Note::Request(2, Request::Shown { panes: vec![7] }));
	ask(&mut daemon, &json!({"q": "live-offer", "call": "c2", "endpoint": "2"}));
	ask(&mut daemon, &json!({"q": "live-close", "call": "c2"}));
	assert_eq!(asked(&owner), [
		(7, String::from("c2"), LiveAsk::Offer),
		(7, String::from("c2"), LiveAsk::Close),
	]);
	told(&typed);
	daemon.note(Note::Request(2, Request::LiveReply {
		pane:  7,
		call:  String::from("c2"),
		op:    LiveOp::Close,
		sdp:   None,
		error: None,
	}));
	let said = told(&typed);
	assert_eq!(answers(&said), [
		json!({"r": "live-close", "call": "c2"}),
		json!({"r": "live-offer", "call": "c2", "error": ENDED}),
	]);
	assert!(events(&said, "live-ended").is_empty(), "the program closed it");
}
