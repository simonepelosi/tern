//! What the window makes of the news connection attempts report, and of the
//! cloud checks beside them.

use super::*;

#[test]
fn restoring_a_host_is_silent_but_an_explicit_connection_always_reports_failure() {
	let mut s =
		Session::new(crate::settings::Settings::default(), std::path::PathBuf::from("/tmp"), true);
	let unreachable = || {
		ConnectError::Unreachable(remote::Unreachable {
			ways:      Vec::new(),
			timeout:   Some(Duration::from_secs(10)),
			why:       String::from("timed out"),
			relay_off: false,
		})
	};
	// Returns whether a failed attempt on `host` left a notice.
	let fail = |s: &mut Session, host: HostId, reason| {
		s.out.toasts.clear();
		let attempt = s.host(host).expect("the host").attempt;
		s.daemon
			.attempts
			.tx
			.send(Attempt::Finished { host, attempt, reason, result: Err(unreachable()) })
			.expect("sent");
		assert!(s.poll_attempts(), "the attempt landed");
		assert_eq!(
			s.host(host).expect("the host").link.state,
			HostState::Failed(unreachable().to_string())
		);
		!s.out.toasts.is_empty()
	};
	let host = s.stage_host("me@desk").expect("a host");
	assert!(!fail(&mut s, host, ConnectReason::Restore), "silent even with notices on");
	assert!(fail(&mut s, host, ConnectReason::SwitchWindow));

	s.set_host_quiet("me@desk", true);
	assert!(!fail(&mut s, host, ConnectReason::SwitchWindow));
	assert!(fail(&mut s, host, ConnectReason::Explicit));

	s.set_host_quiet("me@desk", false);
	s.settings.host_notices = false;
	assert!(!fail(&mut s, host, ConnectReason::SwitchWindow));
	assert!(fail(&mut s, host, ConnectReason::Explicit));
}

/// A given-up attempt's thread runs on: none of its news may reach the host
/// that took the slot since, nor the same host once it connects afresh.
#[test]
#[cfg(desktop)]
fn news_of_a_given_up_attempt_reaches_no_later_one() {
	let mut s =
		Session::new(crate::settings::Settings::default(), std::path::PathBuf::from("/"), true);
	let news = |host, attempt| {
		let name = String::from("old");
		let unknown = || Err(ConnectError::UnknownHost { fingerprint: String::from("SHA256:old") });
		let failed = || Err(ConnectError::Protocol(String::from("old")));
		[
			Attempt::Finished { host, attempt, reason: ConnectReason::Explicit, result: unknown() },
			Attempt::Finished { host, attempt, reason: ConnectReason::Explicit, result: failed() },
			Attempt::Paired { host, attempt, result: failed(), name },
			Attempt::Resuming { host, by: Waker::Attempt(attempt) },
			Attempt::Gone { host, by: Waker::Attempt(attempt) },
		]
	};
	let first = s.stage_host("me@first").expect("a host");
	let (_, given_up) = s.begin_attempt(first).expect("an attempt");
	s.detach_host(first);
	let second = s.stage_host("me@second").expect("a host");
	assert_eq!(second, first, "the slot is taken again");
	let (_, retried) = s.begin_attempt(second).expect("an attempt");
	let (_, current) = s.begin_attempt(second).expect("another attempt");
	s.out.toasts.clear();
	for old in [given_up, retried] {
		for attempt in news(second, old) {
			s.daemon.attempts.tx.send(attempt).expect("sent");
			s.poll_attempts();
			let state = s.host(second).map(|h| h.link.state.clone());
			assert_eq!(state, Some(HostState::Connecting));
		}
	}
	assert!(s.out.toasts.is_empty(), "nothing is said about it");

	let [verify, ..] = news(second, current);
	s.daemon.attempts.tx.send(verify).expect("sent");
	s.poll_attempts();
	assert_eq!(
		s.host(second).expect("the host").link.state,
		HostState::Verify(String::from("SHA256:old")),
		"its own attempt still counts"
	);
}

/// A dropped link's lifecycle check may end after the host connected afresh
/// (to show another of its windows): it does not bring back what the old
/// link showed.
#[test]
#[cfg(desktop)]
fn a_lifecycle_check_overtaken_by_a_new_attempt_leaves_its_state() {
	let mut s =
		Session::new(crate::settings::Settings::default(), std::path::PathBuf::from("/"), true);
	let id = s.stage_host("me@cloud").expect("a host");
	let host = s.host_mut(id).expect("the host");
	host.cloud_resume.in_flight = Some(host.attempt);
	host.link.state = host
		.cloud_resume
		.link_changed(LinkState::Reconnecting { attempt: 1, error: String::from("paused") });
	let hear = |s: &mut Session, news| {
		s.daemon.attempts.tx.send(news).expect("sent");
		s.poll_attempts();
		s.host(id).expect("the host").link.state.clone()
	};
	let by = Waker::Resume(host.attempt);
	assert_eq!(hear(&mut s, Attempt::Resuming { host: id, by }), HostState::Resuming);

	s.begin_attempt(id).expect("an attempt");
	assert_eq!(hear(&mut s, Attempt::Resuming { host: id, by }), HostState::Connecting);
	let ended = Attempt::Gone { host: id, by };
	assert_eq!(hear(&mut s, ended), HostState::Connecting);
	let resume = &s.host(id).expect("the host").cloud_resume;
	assert!(resume.in_flight.is_none(), "the next check may start");
}

/// The provider says a machine is gone to a check that a new attempt has
/// overtaken: its record stays for that attempt, which hears the same, forgets
/// the host and says so.
#[test]
#[cfg(desktop)]
fn a_discarded_machine_is_forgotten_only_by_the_attempt_that_still_counts() {
	use std::{
		io::{BufRead as _, BufReader, Write as _},
		net::{TcpListener, TcpStream},
	};

	use crate::{
		cloud::{
			machines::{Machine, ProviderId, SentTab, Store},
			tab::Layout,
		},
		settings::{
			CONFIG_DIR_ENV, Settings,
			cloud::{API_KEY_ACCOUNT, Provider},
			secret,
		},
	};

	fn until<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
		let deadline = Instant::now() + Duration::from_secs(20);
		loop {
			if let Some(found) = probe() {
				return found;
			}
			assert!(Instant::now() < deadline, "waited for {what}");
			std::thread::sleep(Duration::from_millis(1));
		}
	}

	let dir = tempfile::tempdir().expect("a config directory");
	// SAFETY: nextest runs each test in a process of its own; nothing
	// else reads the environment here.
	unsafe { std::env::set_var(CONFIG_DIR_ENV, dir.path()) };
	let provider = TcpListener::bind("127.0.0.1:0").expect("a port");
	provider.set_nonblocking(true).expect("nonblocking");
	let api = format!("http://{}", provider.local_addr().expect("its address"));
	let mut settings = Settings::default();
	settings.cloud.provider = Provider::SelfHosted;
	settings.cloud.self_hosted.api_url.clone_from(&api);
	let entered_for = settings.cloud.self_hosted.api().expect("its address");
	stencil_secrets::secrets()
		.set(API_KEY_ACCOUNT, secret::bind(&entered_for, "key").as_bytes())
		.expect("the provider's key");
	settings
		.save_now(crate::settings::Preferences::from(&Settings::default()))
		.expect("settings");
	std::fs::write(dir.path().join("hosts"), "me@cloud\n").expect("a hosts file");
	Store::load()
		.expect("a store")
		.upsert(Machine {
			provider:  ProviderId::SelfHosted { api },
			sandbox:   String::from("sandbox"),
			host:      String::from("me@cloud"),
			name:      String::from("project"),
			checkouts: Vec::new(),
			tab:       SentTab {
				name:   None,
				color:  None,
				layout: Layout::Pane(0),
				focus:  0,
				panes:  Vec::new(),
			},
		})
		.expect("a record");
	let recorded = || Store::load().expect("a store").host("me@cloud").is_some();

	let mut s = Session::new(Settings::default(), std::path::PathBuf::from("/"), true);
	s.ephemeral = false;
	let id = s.stage_host("me@cloud").expect("a host");
	let link = LinkState::Reconnecting { attempt: 1, error: String::from("no reply") };
	let asked = || until("the check to ask the provider", || provider.accept().ok()).0;
	let gone = |stream: TcpStream| {
		stream.set_nonblocking(false).expect("blocking");
		let mut request = BufReader::new(stream);
		let mut line = String::new();
		while line != "\r\n" {
			line.clear();
			assert!(request.read_line(&mut line).expect("a request") > 0);
		}
		request
			.get_mut()
			.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
			.expect("an answer");
	};

	s.resume_reconnecting_host(id, &link);
	let overtaken = asked();
	s.begin_attempt(id).expect("an attempt");
	s.out.toasts.clear();
	gone(overtaken);
	until("the overtaken check to end", || {
		s.poll_attempts();
		let resume = &s.host(id).expect("the host stays").cloud_resume;
		resume.in_flight.is_none().then_some(())
	});
	assert_eq!(s.host(id).expect("the host").link.state, HostState::Connecting);
	assert!(recorded(), "the attempt under way can still look the machine up");
	assert_eq!(remote::hosts().len(), 1, "the host stays saved");
	assert!(s.out.toasts.is_empty(), "nothing is said about it");

	s.host_mut(id).expect("the host").cloud_resume.last_attempt = None;
	s.resume_reconnecting_host(id, &link);
	gone(asked());
	until("the host to leave", || {
		s.poll_attempts();
		s.host(id).is_none().then_some(())
	});
	assert!(!recorded(), "the machine is forgotten");
	assert!(remote::hosts().is_empty(), "with its host");
	assert_eq!(s.out.toasts.len(), 1, "and the user is told");
}

#[test]
#[cfg(desktop)]
fn reconnecting_displays_resuming_until_link_returns() {
	let started = Instant::now();
	let mut resume =
		CloudResume { in_flight: Some(1), last_attempt: Some(started), ..CloudResume::default() };
	let mut state =
		resume.link_changed(LinkState::Reconnecting { attempt: 1, error: String::from("paused") });
	assert!(matches!(state, HostState::Reconnecting { attempt: 1, .. }));
	resume.resuming(1, &mut state);
	assert_eq!(state, HostState::Resuming);
	for attempt in 2..=12 {
		state = resume
			.link_changed(LinkState::Reconnecting { attempt, error: String::from("still waking") });
		assert_eq!(state, HostState::Resuming);
	}

	state = resume.link_changed(LinkState::Connected);
	assert_eq!(state, HostState::Connected);
	assert!(!resume.resuming);
	assert!(resume.in_flight.is_some(), "a live worker still owns the single-flight slot");
	// A delayed lifecycle notification must not hide the connected link.
	resume.resuming(1, &mut state);
	assert_eq!(state, HostState::Connected);
	assert!(resume.finish(1, &mut state));
	assert_eq!(state, HostState::Connected);
	assert!(resume.in_flight.is_none());

	state = resume.link_changed(LinkState::Reconnecting {
		attempt: 1,
		error:   String::from("another outage"),
	});
	assert!(matches!(state, HostState::Reconnecting { attempt: 1, .. }));
	resume.resuming(1, &mut state);
	assert!(matches!(state, HostState::Reconnecting { attempt: 1, .. }));
}

#[test]
#[cfg(desktop)]
fn finished_resume_restores_latest_attempt_and_ignores_stale_workers() {
	let started = Instant::now();
	let mut resume =
		CloudResume { in_flight: Some(1), last_attempt: Some(started), ..CloudResume::default() };
	let mut state =
		resume.link_changed(LinkState::Reconnecting { attempt: 1, error: String::from("paused") });
	let stale = 0;
	resume.resuming(stale, &mut state);
	assert!(matches!(state, HostState::Reconnecting { .. }));
	assert!(!resume.finish(stale, &mut state));
	assert_eq!(resume.in_flight, Some(1));

	resume.resuming(1, &mut state);
	state =
		resume.link_changed(LinkState::Reconnecting { attempt: 3, error: String::from("latest") });
	assert_eq!(state, HostState::Resuming);
	assert!(resume.finish(1, &mut state));
	assert_eq!(state, HostState::Reconnecting { attempt: 3, error: String::from("latest") });
	assert!(!cloud_resume_due(
		Some(true),
		resume.in_flight.is_some(),
		resume.last_attempt,
		&LinkState::Reconnecting { attempt: 4, error: String::new() },
		started + Duration::from_secs(29),
	));
}

#[test]
#[cfg(desktop)]
fn running_cloud_needs_no_lifecycle_change() {
	assert_eq!(
		recover_cloud(
			Ok(stencil_e2b::State::Running),
			|| panic!("running machines do not show Resuming"),
			|| panic!("running machines do not need waking"),
		)
		.unwrap(),
		ResumeAction::Retry,
	);
}

#[test]
#[cfg(desktop)]
fn a_paused_machine_wakes_once_and_is_gone_only_when_the_provider_says_so() {
	use stencil_e2b::{Error, State};
	let wake = |answer: Result<(), Error>| {
		let (mut shown, mut wakes) = (0, 0);
		let action = recover_cloud(
			Ok(State::Paused),
			|| shown += 1,
			|| {
				wakes += 1;
				answer
			},
		);
		assert_eq!((shown, wakes), (1, 1));
		action
	};
	assert_eq!(wake(Ok(())), Ok(ResumeAction::Resume));
	assert_eq!(wake(Err(Error::NotFound)), Ok(ResumeAction::Gone));
	assert!(wake(Err(Error::Unauthorized)).is_err());
	assert_eq!(
		recover_cloud(
			Err(Error::NotFound),
			|| panic!("gone machines do not resume"),
			|| panic!("gone machines do not connect"),
		),
		Ok(ResumeAction::Gone)
	);
}

/// A pairing refused before any key was challenged blames the code;
/// one refused after it (the code was taken, the login failed) or a
/// computer that never answered says what happened instead.
#[test]
fn a_pairing_failure_blames_the_code_only_when_the_host_took_no_key() {
	let mut s =
		Session::new(crate::settings::Settings::default(), std::path::PathBuf::from("/tmp"), true);
	let denied = |stage| {
		ConnectError::Denied(Box::new(remote::Denial {
			user: Some(String::from("you")),
			keys: Vec::new(),
			tailscale: false,
			stage,
			reason: String::from("permission denied"),
		}))
	};
	let cases = [
		("you@one.example", denied(remote::DenialStage::Hello), "Your computer refused this code"),
		(
			"you@two.example",
			denied(remote::DenialStage::Session { user: Some(String::from("you")), why: None }),
			"Could not connect to ",
		),
		(
			"you@three.example",
			ConnectError::Unreachable(remote::Unreachable {
				ways:      Vec::new(),
				timeout:   Some(Duration::from_secs(10)),
				why:       String::from("timed out"),
				relay_off: false,
			}),
			"Could not connect to ",
		),
	];
	for (address, error, says) in cases {
		let host = s.stage_host(address).expect("a host");
		let name = String::from("studio");
		let attempt = s.host(host).expect("the host").attempt;
		s.daemon
			.attempts
			.tx
			.send(Attempt::Paired { host, attempt, result: Err(error), name })
			.expect("sent");
		s.out.toasts.clear();
		assert!(s.poll_attempts(), "{address}: the attempt landed");
		let toast = s.out.toasts.last().expect("a toast");
		assert!(toast.text.starts_with(says), "{address}: {:?}", toast.text);
		assert!(
			matches!(s.host(host).expect("the host").link.state, HostState::Failed(_)),
			"{address}"
		);
	}
}
