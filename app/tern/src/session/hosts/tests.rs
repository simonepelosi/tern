use super::*;

#[test]
#[cfg(desktop)]
fn ssh_setup_terminal_quotes_for_the_local_shell() {
	for (shell, exe, destination, expected) in [
		(
			r"C:\Tools\PowerShell\pwsh.exe",
			r"C:\Program Files\O’Brien's Tern\tern.com",
			"me@node.tailnet.ts.net",
			r"& 'C:\Program Files\O’’Brien''s Tern\tern.com' remote setup 'me@node.tailnet.ts.net'",
		),
		(
			r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
			r"C:\Program Files\Tern\tern.com",
			"node.tailnet.ts.net",
			r"& 'C:\Program Files\Tern\tern.com' remote setup node.tailnet.ts.net",
		),
		(
			"/bin/bash",
			"/opt/Tern's Tools/tern",
			"me@node.tailnet.ts.net",
			r"'/opt/Tern'\''s Tools/tern' remote setup me@node.tailnet.ts.net",
		),
	] {
		let mut session =
			Session::new(crate::settings::Settings::default(), std::env::temp_dir(), true);
		session.settings.shell = shell.to_owned();
		let remote = session.stage_host("remote.example").expect("remote host");
		session.switch_host(remote);
		session.open_here(&[exe, "remote", "setup", destination].map(str::to_owned));
		let pane = session.focused().expect("the setup tab");
		assert_eq!(host_of(pane.id), LOCAL);
		let args = pane.args(shell);
		assert_eq!(&args[args.len() - 2..], ["-c", expected]);
	}
}

/// The hosts a host's machine shares are offered once each, by the
/// first host sharing them and under the name it gave, but not those
/// saved here or in the window already.
#[test]
#[cfg(native)]
fn shared_hosts_leave_out_those_saved_or_shown_here() {
	let dir = tempfile::tempdir().expect("a config directory");
	// SAFETY: nextest runs each test in a process of its own; nothing
	// else reads the environment here.
	unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, dir.path()) };
	std::fs::write(dir.path().join("hosts"), "me@alpha\n").expect("a hosts file");
	let mut s =
		Session::new(crate::settings::Settings::default(), std::path::PathBuf::from("/tmp"), true);
	s.ephemeral = false;
	let desk = s.stage_host("me@desk").expect("a host");
	let laptop = s.stage_host("me@laptop").expect("a host");
	let host = |address: &str, name: Option<&str>| SharedHost {
		address: address.to_owned(),
		name:    name.map(str::to_owned),
	};
	s.hear_shared_hosts(desk, vec![
		host("me@alpha", Some("Alpha")),
		host("me@laptop", None),
		host("root@gamma:9000", Some("Gamma")),
		host("not a host", None),
		host("me@delta:8376", None),
	]);
	s.hear_shared_hosts(laptop, vec![host("me@delta", Some("Delta")), host("me@desk", None)]);
	s.hear_shared_hosts(LOCAL, vec![host("me@local-only", None)]);
	assert_eq!(s.shared_hosts(), [
		Offered {
			from:    desk,
			address: String::from("root@gamma:9000"),
			name:    String::from("Gamma"),
		},
		Offered { from: desk, address: String::from("me@delta"), name: String::from("delta") },
	]);
	// Saved here since: no longer offered.
	remote::add_host(&"me@delta".parse().expect("a spec")).expect("saved");
	let left: Vec<String> = s.shared_hosts().into_iter().map(|o| o.address).collect();
	assert_eq!(left, ["root@gamma:9000"]);
}

/// Retry on a remote pane whose host this window has no connection to
/// is the host's to answer: the pane is not restarted (which would only
/// say again that the host is not connected) and keeps its card until
/// the host's daemon hands its program back.
#[test]
#[cfg(native)]
fn retrying_a_pane_on_an_unconnected_host_leaves_it_to_the_host() {
	let mut s =
		Session::new(crate::settings::Settings::default(), std::path::PathBuf::from("/tmp"), true);
	let host = s.stage_host("me@example.com").expect("a host");
	s.new_space_on(host, None);
	let pane = s
		.panes
		.iter()
		.find(|p| host_of(p.id) == host)
		.expect("a pane there")
		.id;
	let lost = String::from("Lost the connection to example.com");
	s.pane_mut(pane).expect("the pane").error = Some(lost.clone());
	// Still connecting: nothing to ask again, and nothing to restart.
	s.retry(pane);
	assert_eq!(s.pane(pane).expect("the pane").error, Some(lost));
	assert_eq!(s.host(host).expect("the host").link.state, HostState::Connecting);
}

/// The welcome over a hostless device's own session says which host is
/// on its way only while one connects without having attached: once it
/// failed, it is how to connect a computer again.
#[test]
#[cfg(native)]
fn a_host_is_arriving_only_while_it_first_connects() {
	let mut s =
		Session::new(crate::settings::Settings::default(), std::path::PathBuf::from("/tmp"), true);
	assert!(s.arriving().is_none(), "no host added");
	let host = s.stage_host("me@example.com").expect("a host");
	assert_eq!(s.arriving().map(|h| h.id), Some(host));
	s.set_host_state(host, HostState::Resuming);
	assert_eq!(s.arriving().map(|h| h.id), Some(host), "a cloud machine waking");
	s.set_host_state(host, HostState::Failed(String::from("timed out")));
	assert!(s.arriving().is_none(), "it gave up");
}

/// A link to a session on a host waits while the host is on its way,
/// waiting for its key to be verified included, and stops waiting once
/// it failed: a host that never attached has nothing to show.
#[test]
#[cfg(native)]
fn a_link_waits_for_a_host_only_while_it_is_on_its_way() {
	let mut s =
		Session::new(crate::settings::Settings::default(), std::path::PathBuf::from("/tmp"), true);
	let host = s.stage_host("me@example.com").expect("a host");
	assert!(s.host_arriving(host), "connecting");
	s.set_host_state(host, HostState::Verify(String::from("SHA256:abc")));
	assert!(s.host_arriving(host), "its key waits for the user");
	s.set_host_state(host, HostState::Failed(String::from("timed out")));
	assert!(!s.host_arriving(host), "it gave up");
	assert!(!s.host_arriving(LOCAL), "this machine is no host on its way");
}

/// Moving a host reorders the window's hosts and the hosts file alike;
/// the ends and this machine stay put, and disconnecting keeps it saved.
#[test]
#[cfg(native)]
fn moving_a_host_reorders_hosts_and_the_saved_list() {
	let dir = tempfile::tempdir().expect("a config directory");
	// SAFETY: nextest runs each test in a process of its own; nothing
	// else reads the environment here.
	unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, dir.path()) };
	std::fs::write(dir.path().join("hosts"), "me@alpha\nme@beta\n").expect("a hosts file");
	let mut s =
		Session::new(crate::settings::Settings::default(), std::path::PathBuf::from("/tmp"), true);
	s.ephemeral = false;
	let alpha = s.stage_host("me@alpha").expect("a host");
	let beta = s.stage_host("me@beta").expect("a host");
	let order = |s: &Session| s.hosts().iter().map(|h| h.id).collect::<Vec<_>>();
	let saved = || {
		remote::hosts()
			.into_iter()
			.map(|h| h.spec.to_string())
			.collect::<Vec<_>>()
	};
	assert_eq!(order(&s), [LOCAL, alpha, beta]);
	assert!(!s.can_move_host(alpha, true), "this machine stays first");
	assert!(!s.can_move_host(beta, false), "the last host stays last");
	assert!(!s.can_move_host(LOCAL, false), "this machine does not move");

	s.move_host(beta, true);
	assert_eq!(order(&s), [LOCAL, beta, alpha]);
	assert_eq!(saved(), ["me@beta", "me@alpha"]);
	s.move_host(beta, false);
	assert_eq!(order(&s), [LOCAL, alpha, beta]);
	assert_eq!(saved(), ["me@alpha", "me@beta"]);

	s.detach_host(alpha);
	assert_eq!(order(&s), [LOCAL, beta]);
	assert_eq!(saved(), ["me@alpha", "me@beta"], "a disconnected host stays saved");
}

#[test]
fn a_reconnecting_link_tries_again_after_its_backoff() {
	let now = Instant::now();
	let attempt = |attempt| LinkState::Reconnecting { attempt, error: String::new() };
	assert_eq!(retry_at(&attempt(1), now), Some(now), "the first attempt follows at once");
	let third = retry_at(&attempt(3), now).expect("a reconnecting link tries again");
	let wait = third.duration_since(now);
	assert!(wait >= Duration::from_millis(400) && wait <= Duration::from_millis(500), "{wait:?}");
	assert_eq!(retry_at(&LinkState::Connected, now), None);
	assert_eq!(retry_at(&LinkState::Failed(String::from("refused")), now), None);
}

#[test]
#[cfg(desktop)]
fn reconnect_resume_requires_cloud_idle_worker_and_cooldown() {
	let now = Instant::now();
	let link = LinkState::Reconnecting { attempt: 1, error: String::from("paused") };
	assert!(cloud_resume_due(Some(true), false, None, &link, now));
	assert!(!cloud_resume_due(Some(false), false, None, &link, now));
	assert!(cloud_resume_due(None, false, None, &link, now), "look up unknown records off-thread");
	assert!(!cloud_resume_due(Some(true), true, None, &link, now));

	let last = Some(now);
	let before = now + Duration::from_millis(29_999);
	let due = now + Duration::from_secs(30);
	assert!(!cloud_resume_due(Some(true), false, last, &link, before));
	assert!(cloud_resume_due(Some(true), false, last, &link, due));
	assert!(!cloud_resume_due(Some(true), true, last, &link, due));
	for link in
		[LinkState::Connected, LinkState::Stalled, LinkState::Failed(String::from("refused"))]
	{
		assert!(!cloud_resume_due(Some(true), false, None, &link, due));
	}
}

#[test]
#[cfg(desktop)]
fn resume_state_table() {
	use stencil_e2b::{Error, State};
	assert_eq!(resume_decision(Ok(State::Paused)).unwrap(), ResumeAction::Resume);
	assert_eq!(resume_decision(Ok(State::Running)).unwrap(), ResumeAction::Retry);
	assert_eq!(resume_decision(Err(Error::NotFound)).unwrap(), ResumeAction::Gone);
	assert!(matches!(resume_decision(Err(Error::Unauthorized)), Err(Error::Unauthorized)));
}

#[test]
fn a_shells_directory_is_on_the_machine_its_daemon_connection_reached() {
	use crate::daemon::identity::{Hop, Identity, Method};
	let mut devbox = Host::local(1, Registry::default());
	devbox.id = 3;
	devbox.link.identity = Some(Identity {
		hops: vec![
			Hop::new("me", Method::Local, "", "laptop", "me"),
			Hop::new("SHA256:k me@laptop", Method::SshKey, "10.0.0.2", "devbox", "me"),
		],
	});
	let hosts = [devbox];
	// A remote host's (or a browser tab's) shell on that machine: the
	// Files root follows it.
	assert!(names_machine_of(&hosts, 3, "devbox.lan"));
	// An ssh hop inside it: another machine, whose paths are not there.
	assert!(!names_machine_of(&hosts, 3, "other"));
	assert!(!names_machine_of(&hosts, 3, "laptop"), "not the chain's origin");
	assert!(!names_machine_of(&hosts, 4, "devbox"), "only that host's machine");
}

#[test]
fn tagged_ids_round_trip_and_name_their_host() {
	let id = tagged(3, 1 << 32 | 7);
	assert_eq!(host_of(id), 3);
	assert_eq!(native(id), 1 << 32 | 7);
	assert_eq!(tagged(LOCAL, 42), 42, "local ids are the daemon's own");
	assert_eq!(host_of(42), LOCAL);
}

#[test]
fn host_names_match_ignoring_case_and_domain() {
	assert!(same_host("Box.lan", "box.lan"));
	assert!(same_host("box", "box.lan"));
	assert!(same_host("box.lan", "BOX"));
	assert!(!same_host("box.lan", "box.home"));
	assert!(!same_host("boxer", "box"));
}

/// With the relay off no cloud machine is woken: refused before a provider or
/// a credential is asked anything.
#[test]
#[cfg(hosts)]
fn a_cloud_machine_is_not_woken_while_the_relay_is_off() {
	use crate::cloud::{
		machines::{Machine, ProviderId, SentTab, Store},
		tab::Layout,
	};

	let dir = tempfile::tempdir().expect("a config directory");
	// SAFETY: nextest runs each test in a process of its own; nothing
	// else reads the environment here.
	unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, dir.path()) };
	std::fs::write(dir.path().join("settings.json"), r#"{"relay":false}"#).expect("settings");
	let host = "me@cloud";
	// A provider the settings do not name: should the refusal be lost, it
	// stops at that mismatch, still asking nobody.
	Store::load()
		.expect("store")
		.upsert(Machine {
			provider:  ProviderId::SelfHosted { api: String::from("http://127.0.0.1:9") },
			sandbox:   String::from("sandbox"),
			host:      host.to_owned(),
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
		.expect("machine");
	let refused = cloud_recovery(host, stencil_secrets::secrets()).map(|found| found.is_some());
	assert_eq!(refused, Err(remote::cloud_gate().expect_err("off")));
}

/// A cloud machine's first connect, its relay way not taken, says that the
/// setting keeps cloud machines off.
#[test]
#[cfg(hosts)]
fn connecting_a_cloud_host_while_the_relay_is_off_says_cloud_needs_it() {
	use crate::cloud::{
		machines::{Machine, ProviderId, SentTab, Store},
		tab::Layout,
	};

	let dir = tempfile::tempdir().expect("a config directory");
	// SAFETY: nextest runs each test in a process of its own; nothing
	// else reads the environment here.
	unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, dir.path()) };
	std::fs::write(dir.path().join("settings.json"), r#"{"relay":false}"#).expect("settings");
	let host = stencil_net::NodeId::from_seed(&[7; 32]).to_string();
	Store::load()
		.expect("store")
		.upsert(Machine {
			provider:  ProviderId::SelfHosted { api: String::from("http://127.0.0.1:9") },
			sandbox:   String::from("sandbox"),
			host:      host.clone(),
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
		.expect("machine");
	let mut s =
		Session::new(crate::settings::Settings::default(), std::path::PathBuf::from("/tmp"), true);
	let id = s.stage_host(&host).expect("a host");
	s.connect_host(id, ConnectReason::Explicit);
	let deadline = std::time::Instant::now() + Duration::from_secs(30);
	while !s.poll_attempts() {
		assert!(std::time::Instant::now() < deadline, "the attempt never landed");
		std::thread::sleep(Duration::from_millis(10));
	}
	let why = remote::cloud_gate().expect_err("off");
	let state = &s.host(id).expect("the host").link.state;
	assert!(matches!(state, HostState::Failed(said) if said.contains(&why)), "{state:?}");
}
