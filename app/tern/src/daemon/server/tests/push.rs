//! A phone's live surface as its push gateway sees it, with the gateway and
//! the phone that `server/push.rs`'s own tests use too.

use std::{
	io::{BufRead as _, BufReader, Read as _, Write as _},
	net::{Shutdown, SocketAddr, TcpListener, TcpStream},
	ops::Deref,
	panic::AssertUnwindSafe,
	path::Path,
	sync::Arc,
	thread::JoinHandle,
	time::{Duration, Instant},
};

use flume::Receiver;
use parking_lot::{Mutex, MutexGuard};
use stencil_encoding::base64::{Engine as _, URL_SAFE_NO_PAD};

use super::{
	super::{ClientKind, Daemon, Note, Reply, Request, Wakeup, channel},
	Frames, fed_pane, heard, join, written,
};
use crate::daemon::{
	identity::{Hop, Identity, Method},
	state,
	wire::{self, PushGrant},
};

/// How long another thread gets to do its part.
pub(in crate::daemon::server) const WAIT: Duration = Duration::from_secs(10);

/// A pane's program says it waits, asking `Allow edit?`.
pub(in crate::daemon::server) const BLOCKED: &[u8] =
	b"\x1b]7501;state=blocked:msg=QWxsb3cgZWRpdD8=\x07";

/// A pane's program says it works.
pub(in crate::daemon::server) const WORKING: &[u8] = b"\x1b]7501;state=working\x07";

/// A daemon without panes, clients or a file for its grants, and the
/// loop's end of its notes.
pub(in crate::daemon::server) fn daemon() -> (Wakeup, Daemon) {
	let (wakeup, notes) = channel().expect("channel");
	(wakeup, Daemon::new(Path::new("daemon.sock"), state::Store::new(None), notes))
}

/// A phone: connection `conn` of `daemon` through the network service,
/// which verified it as `who`, welcomed; its frames arrive on the
/// receiver.
pub(in crate::daemon::server) fn phone(daemon: &mut Daemon, conn: u64, who: &str) -> Frames {
	let rx = join(daemon, conn);
	let hop = Hop::new(who, Method::Tailscale, "phone", "desk", "alice");
	daemon.note(Note::Request(conn, Request::Hello {
		version:  wire::VERSION,
		identity: Some(Identity { hops: vec![hop] }),
		kind:     ClientKind::Window,
		window:   String::new(),
		fresh:    false,
		every:    false,
		native:   false,
	}));
	heard(&rx);
	rx
}

/// A well-formed grant at `gateway`.
pub(in crate::daemon::server) fn grant(gateway: &str) -> PushGrant {
	PushGrant {
		gateway:  gateway.to_owned(),
		grant:    URL_SAFE_NO_PAD.encode([1; 16]),
		secret:   URL_SAFE_NO_PAD.encode([2; 32]),
		key:      [3; 32],
		device:   String::from("Zoë’s iPhone"),
		needs:    true,
		turns:    true,
		activity: false,
	}
}

/// What `reader`'s client asks: the request line, the `Authorization`
/// header and the body.
pub(in crate::daemon::server) fn request_of(
	reader: &mut BufReader<TcpStream>,
) -> (String, String, String) {
	let (mut request, mut authorization, mut length) = (String::new(), String::new(), 0);
	let mut line = String::new();
	while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
		let lower = line.to_ascii_lowercase();
		if request.is_empty() {
			request = line.trim().to_owned();
		} else if let Some(value) = lower.strip_prefix("content-length:") {
			length = value.trim().parse().unwrap_or(0);
		} else if lower.starts_with("authorization:") {
			authorization = line["authorization:".len()..].trim().to_owned();
		}
		line.clear();
	}
	let mut body = vec![0; length];
	let _ = reader.read_exact(&mut body);
	(request, authorization, String::from_utf8_lossy(&body).into_owned())
}

/// Answers `reader`'s client `status` with `body` and closes; a `429` has
/// room again in four seconds.
pub(in crate::daemon::server) fn respond(
	reader: &mut BufReader<TcpStream>,
	status: u16,
	body: &str,
) {
	let retry = if status == 429 {
		"Retry-After: 4\r\n"
	} else {
		""
	};
	let answer = format!(
		"HTTP/1.1 {status} Answer\r\n{retry}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
		body.len()
	);
	let _ = reader.get_mut().write_all(answer.as_bytes());
}

/// What a [`live_gateway`] was posted. Its thread and its port go with it.
pub(in crate::daemon::server) struct Posts {
	/// Brings them as they arrive.
	rx:     Receiver<(String, serde_json::Value)>,
	/// Where it listens.
	at:     SocketAddr,
	/// Taken for each answer to a post.
	turn:   Arc<Mutex<()>>,
	/// The connection it serves.
	line:   Arc<Mutex<Line>>,
	/// Its thread, until it is joined.
	thread: Option<JoinHandle<()>>,
}

/// The connection a [`live_gateway`] serves.
#[derive(Default)]
struct Line {
	/// The connection, while there is one.
	open: Option<TcpStream>,
	/// No other is served.
	over: bool,
}

impl Posts {
	/// Keeps the gateway from answering posts, which still arrive, until
	/// the guard goes.
	fn hold(&self) -> MutexGuard<'_, ()> {
		self.turn.lock()
	}
}

impl Deref for Posts {
	type Target = Receiver<(String, serde_json::Value)>;

	fn deref(&self) -> &Self::Target {
		&self.rx
	}
}

impl Drop for Posts {
	fn drop(&mut self) {
		let open = {
			let mut line = self.line.lock();
			line.over = true;
			line.open.take()
		};
		// It may wait for the rest of a request, or for a connection.
		if let Some(open) = open {
			let _ = open.shutdown(Shutdown::Both);
		}
		let _ = TcpStream::connect(self.at);
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// A gateway on this machine that also hands out answers: each post
/// arrives on the receiver as its path's last part (`activity`, `notify`)
/// and its body, and is answered with the next of `statuses` (`202` once
/// they ran out); each poll takes what `answers` holds.
pub(in crate::daemon::server) fn live_gateway(
	statuses: Vec<u16>,
	answers: &Arc<Mutex<Vec<String>>>,
) -> (String, Posts) {
	let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
	let at = listener.local_addr().expect("its address");
	let (tx, rx) = flume::unbounded();
	let answers = Arc::clone(answers);
	let (turn, line) = (Arc::<Mutex<()>>::default(), Arc::<Mutex<Line>>::default());
	let (turns, serving) = (Arc::clone(&turn), Arc::clone(&line));
	let thread = stencil_thread::Builder::new("test-push-gateway", stencil_thread::Qos::User)
		.spawn(move || {
			let mut statuses = statuses.into_iter();
			loop {
				let Ok((stream, _)) = listener.accept() else {
					return;
				};
				{
					let mut line = serving.lock();
					if line.over {
						return;
					}
					line.open = Some(stream.try_clone().expect("the connection"));
				}
				let mut reader = BufReader::new(stream);
				let (request, _, body) = request_of(&mut reader);
				let path = request.split(' ').nth(1).unwrap_or_default();
				if request.starts_with("GET ") {
					let queued = std::mem::take(&mut *answers.lock());
					if queued.is_empty() {
						// The real one holds an empty poll open.
						std::thread::sleep(Duration::from_millis(20));
					}
					let queued: Vec<_> = queued
						.iter()
						.map(|sealed| serde_json::json!({ "sealed": sealed }))
						.collect();
					let body = serde_json::json!({ "answers": queued }).to_string();
					respond(&mut reader, 200, &body);
				} else {
					let last = path.rsplit('/').next().unwrap_or_default().to_owned();
					let body = serde_json::from_str(&body).unwrap_or_default();
					let _ = tx.send((last, body));
					drop(turns.lock());
					respond(&mut reader, statuses.next().unwrap_or(202), "{}");
				}
				serving.lock().open = None;
			}
		})
		.expect("the gateway's thread");
	(format!("http://{at}"), Posts { rx, at, turn, line, thread: Some(thread) })
}

/// Applies the notes other threads send `daemon`, up to and with the
/// push sender's next.
pub(in crate::daemon::server) fn outcome(daemon: &mut Daemon, wakeup: &Wakeup) {
	loop {
		let note = wakeup.rx.recv_timeout(WAIT).expect("the sender's note");
		let pushed = matches!(note, Note::Push(_));
		daemon.note(note);
		if pushed {
			return;
		}
	}
}

/// A daemon with pane 7 whose phone (connection 2, kept by its
/// receiver, its app away) handed it a grant at `url` that asks for its
/// live surface.
pub(in crate::daemon::server) fn live(url: &str) -> (Wakeup, Daemon, PushGrant, Frames) {
	let (wakeup, mut daemon) = daemon();
	let phone = phone(&mut daemon, 2, "alice@github");
	let given = PushGrant { activity: true, ..grant(url) };
	daemon.note(Note::Request(2, Request::PushGrant { id: 1, grant: given.clone() }));
	assert_eq!(heard(&phone), [Reply::PushGrant { id: 1, error: None }]);
	daemon.note(Note::Request(2, Request::Presence { active: false }));
	fed_pane(&mut daemon, 7, "");
	(wakeup, daemon, given, phone)
}

/// The next post `posts` brings: where it went and what it said.
pub(in crate::daemon::server) fn next_post(
	posts: &Receiver<(String, serde_json::Value)>,
) -> (String, serde_json::Value) {
	posts.recv_timeout(WAIT).expect("a post")
}

/// The event, alert and priority of the live surface's post `body`.
pub(in crate::daemon::server) fn surface_post(body: &serde_json::Value) -> (&str, bool, &str) {
	(
		body["event"].as_str().expect("an event"),
		body["alert"].as_bool().expect("an alert"),
		body["priority"].as_str().expect("a priority"),
	)
}

/// The time `before` now.
pub(in crate::daemon::server) fn ago(before: Duration) -> Instant {
	Instant::now()
		.checked_sub(before)
		.expect("a time before now")
}

/// Applies the notes other threads send `daemon` until `posts` brings a
/// notification: its id, and what was posted before it.
pub(in crate::daemon::server) fn notified(
	daemon: &mut Daemon,
	wakeup: &Wakeup,
	posts: &Receiver<(String, serde_json::Value)>,
) -> (String, Vec<serde_json::Value>) {
	let until = Instant::now() + 4 * WAIT;
	let mut before = Vec::new();
	while Instant::now() < until {
		if let Ok(note) = wakeup.rx.recv_timeout(Duration::from_millis(20)) {
			daemon.note(note);
		}
		for (path, body) in posts.try_iter() {
			if path == "notify" {
				return (body["id"].as_str().expect("an id").to_owned(), before);
			}
			before.push(body);
		}
	}
	panic!("no notification after {before:?}");
}

#[test]
fn a_wait_whose_start_fails_too_is_notified_thirty_seconds_after_it_began() {
	// The update finds no surface, and the gateway fails from then on.
	let statuses = std::iter::once(409).chain([503; 20]).collect();
	let (url, posts) = live_gateway(statuses, &Arc::default());
	let (wakeup, mut daemon, given, _phone) = live(&url);
	daemon.note(Note::Gone(2));
	// Four of the thirty seconds are left.
	let began = ago(Duration::from_secs(26));
	written(&mut daemon, 7, BLOCKED);
	daemon.push_due(began);

	let (id, before) = notified(&mut daemon, &wakeup, &posts);
	let took = began.elapsed();
	assert_eq!(id, format!("{}.pane-7", given.grant));
	assert_eq!(surface_post(&before[0]), ("update", true, "high"));
	assert_eq!(surface_post(&before[1]), ("start", true, "high"));
	assert!(took < Duration::from_secs(32), "{took:?} after the wait began");
}

#[test]
fn a_start_the_gateway_puts_off_past_the_waits_time_is_a_notification() {
	// It asks for a longer wait than the three seconds left.
	let (url, posts) = live_gateway(vec![409, 429], &Arc::default());
	let (wakeup, mut daemon, _, _phone) = live(&url);
	daemon.note(Note::Gone(2));
	let began = ago(Duration::from_secs(27));
	written(&mut daemon, 7, BLOCKED);
	daemon.push_due(began);
	let (_, before) = notified(&mut daemon, &wakeup, &posts);
	let took = began.elapsed();
	assert_eq!(before.len(), 2, "the update and one try of the start: {before:?}");
	assert!(took < Duration::from_secs(32), "{took:?} after the wait began");
}

#[test]
fn a_wait_the_spent_budget_holds_back_is_a_notification_when_its_time_is_over() {
	let (url, posts) = live_gateway(Vec::new(), &Arc::default());
	let (wakeup, mut daemon, _, _phone) = live(&url);
	daemon.note(Note::Gone(2));
	for turn in 0..20 {
		written(&mut daemon, 7, if turn % 2 == 0 { BLOCKED } else { WORKING });
		daemon.push_due(Instant::now());
		outcome(&mut daemon, &wakeup);
	}
	// The budget has room again in half a minute, the wait less than a
	// second left.
	let began = ago(Duration::from_millis(29_700));
	written(&mut daemon, 7, BLOCKED);
	daemon.push_due(began);
	let (_, before) = notified(&mut daemon, &wakeup, &posts);
	let took = began.elapsed();
	assert_eq!(before.len(), 20, "its state never had its turn");
	assert!(took < Duration::from_secs(32), "{took:?} after the wait began");
}

#[test]
fn a_start_goes_to_the_gateway_in_the_last_second_of_the_waits_time() {
	let (url, posts) = live_gateway(vec![409, 202], &Arc::default());
	let (wakeup, mut daemon, _, _phone) = live(&url);
	daemon.note(Note::Gone(2));
	let began = ago(Duration::from_secs(28));
	written(&mut daemon, 7, BLOCKED);
	daemon.push_due(began);
	assert_eq!(surface_post(&next_post(&posts).1), ("update", true, "high"));
	// The loop hears of the refusal with less than a second left.
	std::thread::sleep(Duration::from_millis(29_050).saturating_sub(began.elapsed()));
	outcome(&mut daemon, &wakeup);
	outcome(&mut daemon, &wakeup);
	let (path, body) = next_post(&posts);
	assert_eq!(path, "activity", "the start never reached the gateway: {body}");
	assert_eq!(surface_post(&body), ("start", true, "high"));
	// A notification would have been on its way before the next state.
	written(&mut daemon, 7, WORKING);
	daemon.push_due(Instant::now());
	let (path, body) = next_post(&posts);
	assert_eq!(path, "activity", "a notification came: {body}");
}

/// Pane 7 of a daemon waits, with three of its thirty seconds left, and pane
/// 8 too while the gateway has yet to answer the first wait's post: it
/// answers that one `first` and the one with both waits `429`. The gateway's
/// posts, the first taken, and when the first wait began.
fn second_wait(first: u16) -> (Posts, Wakeup, Daemon, PushGrant, Instant) {
	let (url, posts) = live_gateway(vec![first, 429], &Arc::default());
	let (wakeup, mut daemon, given, _phone) = live(&url);
	fed_pane(&mut daemon, 8, "");
	daemon.note(Note::Gone(2));
	let held = posts.hold();
	let began = ago(Duration::from_secs(27));
	written(&mut daemon, 7, BLOCKED);
	daemon.push_due(began);
	assert_eq!(surface_post(&next_post(&posts).1), ("update", true, "high"));
	written(&mut daemon, 8, BLOCKED);
	daemon.push_due(Instant::now());
	drop(held);
	(posts, wakeup, daemon, given, began)
}

#[test]
fn a_wait_keeps_its_own_time_once_the_gateway_took_the_one_before() {
	let (posts, wakeup, mut daemon, given, began) = second_wait(202);
	outcome(&mut daemon, &wakeup);
	assert_eq!(surface_post(&next_post(&posts).1), ("update", true, "high"));
	// Put off for four seconds, it goes again after the first wait's time.
	while posts.is_empty() && began.elapsed() < Duration::from_secs(40) {
		if let Ok(note) = wakeup.rx.recv_timeout(Duration::from_millis(20)) {
			daemon.note(note);
		}
	}
	let (path, body) = next_post(&posts);
	assert_eq!(path, "activity", "the second wait was not tried again: {body}");
	let took = began.elapsed();
	assert!(took > Duration::from_secs(30), "{took:?} after the first wait began");
	// The spent budget leaves a third wait to a notification: one for the
	// others would have come before it.
	fed_pane(&mut daemon, 9, "");
	written(&mut daemon, 9, BLOCKED);
	daemon.push_due(ago(Duration::from_millis(29_700)));
	let (id, _) = notified(&mut daemon, &wakeup, &posts);
	assert_eq!(id, format!("{}.pane-9", given.grant));
}

#[test]
fn a_wait_ends_with_the_one_before_that_the_gateway_refused() {
	let (posts, wakeup, mut daemon, given, began) = second_wait(400);
	let (first, before) = notified(&mut daemon, &wakeup, &posts);
	let took = began.elapsed();
	assert_eq!(before.len(), 1, "one try of the state with both: {before:?}");
	let (second, _) = notified(&mut daemon, &wakeup, &posts);
	assert_eq!([first, second], [7, 8].map(|pane| format!("{}.pane-{pane}", given.grant)));
	assert!(took < Duration::from_secs(32), "{took:?} after the first wait began");
}

#[test]
fn a_gateway_goes_with_a_test_that_panics_though_a_connection_is_open() {
	let (_, posts) = live_gateway(Vec::new(), &Arc::default());
	let mut open = TcpStream::connect(posts.at).expect("a connection");
	open.write_all(b"POST ").expect("half a request");
	while posts.line.lock().open.is_none() {
		std::thread::yield_now();
	}
	let thread = posts.rx.clone();
	let test = std::panic::catch_unwind(AssertUnwindSafe(move || {
		let _posts = posts;
		std::panic::resume_unwind(Box::new(()));
	}));
	assert!(test.is_err());
	assert!(thread.is_disconnected(), "its thread is over");
}
