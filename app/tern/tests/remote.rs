//! Remoting end to end: a real `tern remote serve --user` on localhost with
//! throwaway SSH keys. Two people on two connections share one session
//! live; a window's shells there are the account's login shell, and every
//! split of the window rides its one connection. An image pasted alone
//! reaches a program that reads no pastes as a file saved on the host.
//! A window's blocks work there: its Files pane lists the host's folder
//! once the shell reports it; a git block reads the host's repository
//! through its daemon; a task-manager block lists and signals the host's
//! processes.
//!
//! Through a Stencil relay on loopback (one for the whole run, its
//! certificate pinned), a host named by its endpoint id logs in without a
//! trust prompt, pins its key for the host's direct address too, and a
//! restart of the service (`SIGTERM`) tells the client so as it
//! reconnects; a host behind an HTTP proxy links to the relay through it.
//! The direct address a relayed connection moved to is dialed first by a
//! later process, and one that went stale falls back to the relay at once.
//!
//! A client or host from before the bound login still logs in with a
//! current one.
//!
//! With the relay setting off neither side contacts the relay, and a running
//! service follows the setting by starting again in place. What a relay saw is
//! asserted on one of the test's own, which needs a process per test (nextest).
//!
//! The system service (root: a real login with PAM, `utmpx` and the user's
//! uid) has its own test, ignored by default because it needs root:
//! `sudo -E cargo test -p tern --test it remote:: -- --ignored`.
#![cfg(unix)]

use std::{
	io::{BufRead as _, BufReader, Read as _, Write as _},
	os::unix::fs::PermissionsExt as _,
	path::{Path, PathBuf},
	process::{Child, ChildStdout, Command, Stdio},
	sync::{
		Arc, LazyLock,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	thread,
	time::{Duration, Instant},
};

use stencil_color::Rgba8;
use stencil_net::{NodeId, pins::KnownHosts, testing::relay::LoopbackRelay};
use stencil_sshkey::PrivateKey;
use stencil_term::{Config, SurfaceEnv, SurfaceMode, Terminal, Theme};
use stencil_window::{ClipboardData, Doc, Image};
use tern::{
	browse::{Listing, Source},
	daemon::{
		client::{Client, LinkState, Update},
		identity::Method,
		remote::{
			Auth, ConnectError, HostSpec, Options, Unreachable, Way, connect_with, use_relay,
			use_settings, warm_relay,
		},
		wire::{PluginLaunch, Spawn},
	},
	layout::Axis,
	profile,
	session::{
		Session, Tab,
		hosts::{self, HostId, host_of},
	},
	settings::{NewBlocks, Settings},
	view::{self, Tern, file::Where},
};

use crate::{
	checkout,
	daemon::clear_socket,
	structures::{one_session, session_names},
};

/// How long a wait for something a test expects gives it before failing.
///
/// These tests run real hosts (a service, its daemon, shells, relay
/// links), and a full workspace run loads the machine
/// enough to slow them several times over: a short wait failed them on load
/// alone. A missing event still fails, after this.
const WAIT: Duration = Duration::from_secs(60);

/// The login shell the served account has (`SHELL` of the service, which
/// its daemon inherits in user mode): not the baked-in zsh, so a pane that
/// runs it ran the account's shell.
const ACCOUNT_SHELL: &str = "/bin/bash";

/// A `tern remote serve` process, killed when dropped.
struct Server {
	/// The process.
	child:       Child,
	/// Where it listens.
	port:        u16,
	/// Its host key.
	fingerprint: String,
	/// Its endpoint id (the host key).
	endpoint_id: String,
	/// Connections it logged in so far (its log says so for each).
	logins:      Arc<AtomicUsize>,
	/// Every line of its log so far.
	log:         Arc<parking_lot::Mutex<Vec<String>>>,
	/// Where it says, one JSON line per start, how it serves.
	stdout:      BufReader<ChildStdout>,
	/// The relay it said it links to when it first started.
	relay:       serde_json::Value,
}

impl Server {
	/// Connections logged in so far, once its log shows at least
	/// `at_least` (or a few seconds passed: the log is read on a thread).
	fn logged_in(&self, at_least: usize) -> usize {
		let deadline = Instant::now() + Duration::from_secs(5);
		loop {
			let n = self.logins.load(Ordering::SeqCst);
			if n >= at_least || Instant::now() >= deadline {
				return n;
			}
			thread::sleep(Duration::from_millis(20));
		}
	}

	/// The line it says on standard output when it starts again in place.
	fn started_again(&mut self) -> serde_json::Value {
		let mut line = String::new();
		self.stdout.read_line(&mut line).expect("it starts again");
		assert!(self.child.try_wait().expect("asks").is_none(), "the same process");
		serde_json::from_str(&line).unwrap_or_else(|e| panic!("{line:?}: {e}"))
	}

	/// The first line of its log that `wanted` accepts, once there is one.
	fn logged(&self, what: &str, wanted: impl Fn(&str) -> bool) -> String {
		let deadline = Instant::now() + WAIT;
		loop {
			if let Some(line) = self.log.lock().iter().find(|l| wanted(l)) {
				return line.clone();
			}
			assert!(Instant::now() < deadline, "the service never logged {what}");
			thread::sleep(Duration::from_millis(20));
		}
	}
}

impl Drop for Server {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

/// Starts the service `command` describes: waits for where it listens, and
/// counts the logins it logs (passing its log on).
fn launch(command: &mut Command) -> Server {
	let mut child = command
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.expect("the service starts");
	let logins = Arc::new(AtomicUsize::new(0));
	let log = Arc::new(parking_lot::Mutex::new(Vec::new()));
	let stderr = child.stderr.take().expect("stderr");
	let (counted, kept) = (Arc::clone(&logins), Arc::clone(&log));
	stencil_thread::Builder::new("remote-log", stencil_thread::Qos::User)
		.spawn(move || {
			for line in BufReader::new(stderr).lines().map_while(Result::ok) {
				if line.ends_with(" logged in") {
					counted.fetch_add(1, Ordering::SeqCst);
				}
				eprintln!("{line}");
				kept.lock().push(line);
			}
		})
		.expect("spawn");
	let mut line = String::new();
	let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
	stdout
		.read_line(&mut line)
		.expect("it says where it listens");
	let said: serde_json::Value =
		serde_json::from_str(&line).unwrap_or_else(|e| panic!("{line:?}: {e}"));
	let addr: std::net::SocketAddr = said["listening"]
		.as_str()
		.expect("address")
		.parse()
		.expect("socket address");
	Server {
		child,
		port: addr.port(),
		fingerprint: said["fingerprint"]
			.as_str()
			.expect("fingerprint")
			.to_owned(),
		endpoint_id: said["endpoint_id"]
			.as_str()
			.expect("endpoint id")
			.to_owned(),
		logins,
		log,
		stdout,
		relay: said["relay"].clone(),
	}
}

/// Starts the user service for `dir`'s keys and daemon on `port` (0: any),
/// without the relay.
fn serve(dir: &Path, port: u16) -> Server {
	serve_with(dir, port, &["--relay", "none"])
}

/// Starts the user service for `dir`'s keys and daemon on `port` (0: any)
/// with the `extra` arguments.
fn serve_with(dir: &Path, port: u16, extra: &[&str]) -> Server {
	serve_env(dir, port, extra, &[])
}

/// [`serve_with`], the service's environment having `env` too.
fn serve_env(dir: &Path, port: u16, extra: &[&str], env: &[(&str, &str)]) -> Server {
	serve_at(dir, &format!("127.0.0.1:{port}"), extra, env)
}

/// [`serve_env`] listening on `listen` (`ADDR:PORT`).
fn serve_at(dir: &Path, listen: &str, extra: &[&str], env: &[(&str, &str)]) -> Server {
	launch(
		Command::new(checkout::tern())
			.args(["remote", "serve", "--user", "--listen", listen])
			.args(extra)
			.envs(env.iter().copied())
			.arg("--authorized-keys")
			.arg(dir.join("authorized_keys"))
			.env("TERN_CONFIG_DIR", dir.join("server"))
			.env("TERN_DAEMON_SOCKET", dir.join(DAEMON_SOCKET))
			.env("SHELL", ACCOUNT_SHELL),
	)
}

/// A new Ed25519 key in `path` (mode 0600).
fn key(path: &Path) -> PrivateKey {
	let key = PrivateKey::ed25519("").expect("key");
	std::fs::write(path, key.to_openssh()).expect("key file");
	std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
	key
}

/// Writes `dir`'s `authorized_keys` listing `keys`.
fn authorize(dir: &Path, keys: &[&PrivateKey]) {
	let lines: String = keys
		.iter()
		.map(|k| k.public().to_openssh() + "\n")
		.collect();
	std::fs::write(dir.join("authorized_keys"), lines).expect("authorized_keys");
}

/// The session daemon's socket in a [`scratch`] directory, where every
/// service here starts its daemon.
const DAEMON_SOCKET: &str = "daemon.sock";

/// A temporary directory, and its real path (short: Unix socket paths are
/// limited to ~100 bytes).
fn scratch() -> (Scratch, PathBuf) {
	let tmp = tempfile::tempdir().expect("tmp");
	let dir = tmp.path().canonicalize().expect("real path");
	let config = dir.join("server");
	std::fs::create_dir(&config).expect("service config directory");
	crate::english_settings(&config);
	(Scratch { _tmp: tmp, socket: dir.join(DAEMON_SOCKET) }, dir)
}

/// A [`scratch`] directory, removed when dropped once the session daemon a
/// service started there has ended ([`clear_socket`]): the service's
/// daemon is no child of the test, and one stuck before it claimed its
/// socket would outlive the directory.
struct Scratch {
	/// The directory.
	_tmp:   tempfile::TempDir,
	/// Its [`DAEMON_SOCKET`].
	socket: PathBuf,
}

impl Drop for Scratch {
	fn drop(&mut self) {
		clear_socket(&self.socket);
	}
}

/// `server` on localhost, its key pinned in `dir`'s known hosts.
fn pinned(dir: &Path, server: &Server, user: Option<&str>) -> HostSpec {
	let spec = HostSpec {
		host: String::from("127.0.0.1"),
		port: server.port,
		user: user.map(str::to_owned),
	};
	KnownHosts::at(dir.join("known_hosts"))
		.trust(&spec.authority(), &server.fingerprint)
		.expect("pin");
	spec
}

/// Options using `key` and `dir`'s known hosts, with a 10 s timeout: a
/// shorter one can run out while a loaded machine logs in.
fn options(dir: &Path, key: &Path) -> Options {
	Options {
		auth:         Auth::KeyFile(key.to_path_buf()),
		known_hosts:  dir.join("known_hosts"),
		timeout:      Duration::from_secs(10),
		window:       String::new(),
		every:        false,
		pair:         None,
		bound:        true,
		legacy_until: stencil_net::LEGACY_UNTIL,
	}
}

/// Pumps `term` until its text satisfies `done`.
fn wait_for(term: &mut Terminal, what: &str, done: impl Fn(&str) -> bool) -> String {
	let deadline = Instant::now() + WAIT;
	loop {
		term.pump();
		let text = term.screen().scrollback_text();
		if done(&text) {
			return text;
		}
		assert!(Instant::now() < deadline, "waited for {what}; the screen reads:\n{text}");
		thread::sleep(Duration::from_millis(20));
	}
}

/// Polls `session` until pane `pane`'s text satisfies `done`.
fn wait_pane(session: &mut Session, pane: u64, what: &str, done: impl Fn(&str) -> bool) -> String {
	let deadline = Instant::now() + WAIT;
	loop {
		let _ = session.poll();
		let shown = session.pane(pane).expect("the pane");
		let text = shown
			.term
			.as_ref()
			.map_or_default(|t| t.screen().scrollback_text());
		if done(&text) {
			return text;
		}
		assert!(
			Instant::now() < deadline,
			"waited for {what} (error: {:?}); the screen reads:\n{text}",
			shown.error
		);
		thread::sleep(Duration::from_millis(20));
	}
}

/// Pumps `term` until its screen holds the finished lens block of a `cat` of
/// a file ending `file`, and returns the block's role.
fn wait_block(term: &mut Terminal, file: &str) -> String {
	let deadline = Instant::now() + WAIT;
	loop {
		term.pump();
		let block = term.screen().surfaces().iter().find(|b| {
			b.mode() == SurfaceMode::Block
				&& b
					.title()
					.is_some_and(|t| t.starts_with("cat ") && t.ends_with(file))
				&& b
					.doc()
					.get("b")
					.and_then(|node| node.prop("state"))
					.is_some_and(|state| state == "done")
		});
		if let Some(block) = block {
			return block.role().unwrap_or_default().to_owned();
		}
		assert!(
			Instant::now() < deadline,
			"waited for the block of `cat {file}`; the screen reads:\n{}",
			term.screen().scrollback_text()
		);
		thread::sleep(Duration::from_millis(20));
	}
}

/// Types `text` into pane `pane` of `session`.
fn type_into(session: &mut Session, pane: u64, text: &str) {
	session
		.pane_mut(pane)
		.and_then(|p| p.term.as_mut())
		.expect("a running pane")
		.write(text.as_bytes());
}

/// Collects updates until one satisfies `want`.
fn wait_update(client: &Client, what: &str, want: impl Fn(&Update) -> bool) -> Vec<Update> {
	let deadline = Instant::now() + WAIT;
	let mut seen = Vec::new();
	loop {
		seen.extend(client.updates());
		if seen.iter().any(&want) {
			return seen;
		}
		assert!(Instant::now() < deadline, "waited for {what}; got {seen:?}");
		thread::sleep(Duration::from_millis(20));
	}
}

/// Waits for `client` to receive the screen of pane `pane`, which another
/// window started, and takes it with `config` (the window takes the
/// screens of the panes it finds in the host's order).
fn take(client: &Client, pane: u64, config: &Config) -> Terminal {
	client.prioritize(&[], 0);
	let deadline = Instant::now() + WAIT;
	loop {
		if let Some(term) = client.take_terminal(pane, config.clone()) {
			return term;
		}
		assert!(Instant::now() < deadline, "the pane never reached this window");
		thread::sleep(Duration::from_millis(20));
	}
}

/// A pane running `program args…` in `cwd` (an empty program: the login
/// shell of the account the daemon runs as).
fn spawn(pane: u64, cwd: &Path, program: &str, args: &[&str]) -> Spawn {
	Spawn {
		pane,
		cwd: cwd.to_string_lossy().into_owned(),
		program: program.to_owned(),
		args: args.iter().map(|a| (*a).to_owned()).collect(),
		cols: 200,
		rows: 12,
		theme: None,
		keep_open: false,
		prompt: None,
		plugin: None,
		limits: None,
		reopens: None,
		folder_of: None,
	}
}

/// The Stencil relay's loopback stand-in every relay test here shares: the
/// client's relay ([`use_relay`]) and the one client it makes are the
/// process's, so the whole run dials through one relay.
struct SharedRelay {
	/// Its URL (`http://127.0.0.1:PORT/`: a plain link).
	url:  String,
	/// Its port.
	port: u16,
}

/// The [`SharedRelay`]: started on first use, on a thread and runtime of
/// its own for the rest of the run, and the client told to dial through
/// it.
static RELAY: LazyLock<SharedRelay> = LazyLock::new(|| {
	let (tx, rx) = flume::bounded(1);
	stencil_thread::Builder::new("loopback-relay", stencil_thread::Qos::User)
		.spawn(move || {
			let runtime = tokio::runtime::Runtime::new().expect("runtime");
			runtime.block_on(async move {
				let relay = LoopbackRelay::start().await.expect("the relay starts");
				let _ =
					tx.send(SharedRelay { url: relay.url().to_string(), port: relay.addr().port() });
				std::future::pending::<()>().await;
			});
		})
		.expect("spawn");
	let relay = rx.recv().expect("the relay starts");
	use_relay(&relay.url, None).expect("the client dials through the relay");
	// The relay setting is the default (no file), not the developer's.
	use_settings(Path::new("/nonexistent/tern-remote-tests"));
	relay
});

/// Starts the user service for `dir`'s keys and daemon on `port` (0: any)
/// linked to the [`SharedRelay`], the service's environment having `env`
/// too; returns once its link is up.
fn serve_relayed(dir: &Path, port: u16, env: &[(&str, &str)]) -> Server {
	let relay = &*RELAY;
	let server = serve_env(dir, port, &["--relay", &relay.url], env);
	server.logged("its relay link up", |l| l.contains("relay link up"));
	server
}

#[test]
fn a_host_reached_by_endpoint_id_logs_in_through_the_relay_and_hears_a_restart() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let server = serve_relayed(&dir, 0, &[]);
	let spec: HostSpec = server.endpoint_id.parse().expect("an endpoint id");
	let opts = options(&dir, &dir.join("id_me"));

	// The endpoint id is the host key: no trust prompt, and the pin is
	// recorded — for the host's direct address too.
	let (client, welcome) = connect_with(&spec, &opts).expect("logs in through the relay");
	let hop = welcome.identity.acting();
	assert_eq!(hop.method, Method::SshKey);
	assert_eq!(hop.from, "relay", "the hop says the client came through the relay: {hop:?}");
	let known = KnownHosts::at(dir.join("known_hosts"));
	assert_eq!(known.pinned(&server.endpoint_id), Some(server.fingerprint.clone()));
	let direct = HostSpec { host: String::from("127.0.0.1"), port: server.port, user: None };
	let (by_address, _) = connect_with(&direct, &opts).expect("trusted through its endpoint id");
	by_address.detach();
	assert_eq!(known.pinned(&direct.authority()), Some(server.fingerprint.clone()));

	// A pane's output arrives over the relayed connection.
	let pane = welcome.ids + 1;
	let script = "echo \"over $((6*7)) relayed\"; exec sleep 600";
	let mut term = client.spawn(spawn(pane, &dir, "/bin/sh", &["-c", script]), Config::default());
	wait_for(&mut term, "the pane's output", |t| t.contains("over 42 relayed"));

	// A restart closes the connection saying so: the client reconnects
	// knowing why rather than after its idle timeout.
	let killed = Command::new("kill")
		.args(["-TERM", &server.child.id().to_string()])
		.status()
		.expect("kill");
	assert!(killed.success());
	let updates = wait_update(&client, "the link noticing", |u| {
		matches!(u, Update::Link(LinkState::Reconnecting { .. }))
	});
	assert!(
		updates.iter().any(|u| matches!(u,
			Update::Link(LinkState::Reconnecting { error, .. }) if error.contains("restarting"))),
		"{updates:?}"
	);
	let port = server.port;
	drop(server);
	let server = serve_relayed(&dir, port, &[]);
	// Back with the pane resumed from the output its mirror had (the same
	// daemon runs it): no screen sent again.
	let mut updates =
		wait_update(&client, "the link coming back", |u| *u == Update::Link(LinkState::Connected));
	let deadline = Instant::now() + WAIT;
	while !client.in_sync(pane) {
		assert!(Instant::now() < deadline, "the pane never came back in sync");
		thread::sleep(Duration::from_millis(20));
	}
	updates.extend(client.updates());
	assert!(!updates.contains(&Update::Resync { pane }), "{updates:?}");
	assert_eq!(server.logged_in(1), 1, "one attempt was enough");
	client.detach();
}

/// Whether this machine has an address other than loopback to reach
/// itself by (a host on a network): what a direct path between two of its
/// processes needs, as loopback is advertised by neither.
fn has_network_address() -> bool {
	let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0") else {
		return false;
	};
	// Connecting a UDP socket sends nothing: it asks the system which
	// address it would send from.
	socket.connect("192.0.2.1:9").is_ok()
		&& socket
			.local_addr()
			.is_ok_and(|addr| !addr.ip().is_loopback() && !addr.ip().is_unspecified())
}

/// The service's standard error says when its relay link is back after a
/// loss, and, once it has been gone for a while, that clients cannot reach
/// the host.
#[test]
fn a_host_says_when_its_relay_link_comes_back_and_when_it_stays_down() {
	let (_tmp, dir) = scratch();
	authorize(&dir, &[&key(&dir.join("id_me"))]);
	let runtime = tokio::runtime::Runtime::new().expect("runtime");
	let relay = runtime
		.block_on(LoopbackRelay::start())
		.expect("the relay starts");
	let server = serve_env(&dir, 0, &["--relay", relay.url().as_str()], &[]);
	server.logged("its relay link up", |l| l.contains("relay link up"));
	server.log.lock().clear();
	let node = server.endpoint_id.parse().expect("an endpoint id");
	assert!(relay.disconnect(&node), "the host had a link");
	server.logged("its relay link up again", |l| l.contains("relay link up"));
	drop(relay);
	drop(runtime);
	server.logged("its relay link down", |l| l.contains("until the link is up"));
}

/// A server on every address, linked to `relay`, that offers only its own
/// addresses: what public STUN servers and the router say depends on the
/// network the tests run in.
fn serve_punching(dir: &Path, relay: &SharedRelay) -> Server {
	let server =
		serve_at(dir, "0.0.0.0:0", &["--relay", &relay.url, "--no-stun", "--no-portmap"], &[]);
	server.logged("its relay link up", |l| l.contains("relay link up"));
	server
}

/// A client that knows the host only by its endpoint id signals over the
/// v3 relay and punches straight onto a direct path at connect time,
/// without relaying the login.
#[test]
fn a_host_reached_by_endpoint_id_punches_directly() {
	if !has_network_address() {
		eprintln!("skipped: this machine has no address but loopback");
		return;
	}
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let relay = &*RELAY;
	let server = serve_punching(&dir, relay);
	let spec: HostSpec = server.endpoint_id.parse().expect("an endpoint id");
	let opts = options(&dir, &dir.join("id_me"));
	let (client, welcome) = connect_with(&spec, &opts).expect("punches directly");
	let hop = welcome.identity.acting();
	assert_ne!(hop.from, "relay", "punched directly without relaying the login: {hop:?}");
	assert!(
		!server
			.log
			.lock()
			.iter()
			.any(|l| l.contains("back on the relay")),
		"the direct path held"
	);
	client.detach();
}

/// Waits until `dir`'s remembered direct addresses (`direct_addresses`,
/// beside `known_hosts`) satisfy `done`.
fn wait_memo(dir: &Path, what: &str, done: impl Fn(&str) -> bool) {
	let deadline = Instant::now() + WAIT;
	while !done(&std::fs::read_to_string(dir.join("direct_addresses")).unwrap_or_default()) {
		assert!(Instant::now() < deadline, "the client never remembered {what}");
		thread::sleep(Duration::from_millis(20));
	}
}

/// The direct address a punched connection learned outlives the client
/// that learned it: a later process (a fresh state directory with the same
/// files) dials it first and logs in straight there, not through the relay.
#[test]
fn a_direct_address_one_process_learned_is_dialed_first_by_the_next() {
	if !has_network_address() {
		eprintln!("skipped: this machine has no address but loopback");
		return;
	}
	let relay = &*RELAY;
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let server = serve_punching(&dir, relay);
	let spec: HostSpec = server.endpoint_id.parse().expect("an endpoint id");
	let (client, welcome) =
		connect_with(&spec, &options(&dir, &dir.join("id_me"))).expect("punches directly");
	assert_ne!(welcome.identity.acting().from, "relay", "punched directly on first connect");
	wait_memo(&dir, "the direct address", |memo| memo.contains(&server.endpoint_id));
	client.detach();

	let (_later_tmp, later) = scratch();
	for file in ["known_hosts", "direct_addresses", "id_me"] {
		std::fs::copy(dir.join(file), later.join(file)).expect("copy");
	}
	let (client, welcome) =
		connect_with(&spec, &options(&later, &later.join("id_me"))).expect("logs in");
	let hop = welcome.identity.acting();
	assert_ne!(hop.from, "relay", "the remembered address answered first: {hop:?}");
	client.detach();
}

/// A remembered direct address nothing answers at any more costs the login
/// no timeout: the relay, right behind it, logs in, and the address is
/// forgotten.
#[test]
fn a_stale_direct_address_falls_back_to_the_relay_at_once_and_is_forgotten() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let server = serve_relayed(&dir, 0, &[]);
	let spec: HostSpec = server.endpoint_id.parse().expect("an endpoint id");
	// TEST-NET-1: datagrams to it go nowhere.
	let stale = "192.0.2.1:9";
	std::fs::write(dir.join("direct_addresses"), format!("{} {stale}\n", server.endpoint_id))
		.expect("the remembered address");
	let start = Instant::now();
	let (client, welcome) =
		connect_with(&spec, &options(&dir, &dir.join("id_me"))).expect("logs in through the relay");
	let took = start.elapsed();
	assert_eq!(welcome.identity.acting().from, "relay");
	assert!(took < Duration::from_secs(5), "the stale address held the login up for {took:?}");
	wait_memo(&dir, "to forget the stale address", |memo| !memo.contains(stale));
	client.detach();
}

/// An HTTP proxy on loopback: `CONNECT` tunnels and requests in absolute
/// form, each connection's first request line kept.
struct Proxy {
	/// Its URL.
	url:  String,
	/// The request lines so far.
	seen: Arc<parking_lot::Mutex<Vec<String>>>,
}

impl Proxy {
	/// Waits until a request line starting with `what` came through.
	fn saw(&self, what: &str) {
		let deadline = Instant::now() + WAIT;
		while !self.seen.lock().iter().any(|l| l.starts_with(what)) {
			assert!(
				Instant::now() < deadline,
				"no {what:?} through the proxy: {:?}",
				self.seen.lock()
			);
			thread::sleep(Duration::from_millis(20));
		}
	}
}

/// Starts a [`Proxy`].
fn proxy() -> Proxy {
	let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("proxy");
	let url = format!("http://{}", listener.local_addr().expect("address"));
	let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
	let kept = Arc::clone(&seen);
	stencil_thread::Builder::new("fake-proxy", stencil_thread::Qos::User)
		.spawn(move || {
			for client in listener.incoming().map_while(Result::ok) {
				let kept = Arc::clone(&kept);
				stencil_thread::Builder::new("fake-proxy-conn", stencil_thread::Qos::User)
					.spawn(move || {
						let _ = tunnel(client, &kept);
					})
					.expect("spawn");
			}
		})
		.expect("spawn");
	Proxy { url, seen }
}

/// Serves one proxy client: reads its request's head, connects where it
/// asks, then carries bytes both ways.
fn tunnel(
	client: std::net::TcpStream,
	seen: &parking_lot::Mutex<Vec<String>>,
) -> std::io::Result<()> {
	let mut reader = BufReader::new(client.try_clone()?);
	let mut head = Vec::new();
	loop {
		let mut line = String::new();
		if reader.read_line(&mut line)? == 0 {
			return Ok(());
		}
		if line == "\r\n" {
			break;
		}
		head.push(line);
	}
	let request = head.first().cloned().unwrap_or_default();
	seen.lock().push(request.trim_end().to_owned());
	let mut parts = request.split_whitespace();
	let (method, target) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
	let mut back = client;
	let mut upstream = if method == "CONNECT" {
		let upstream = std::net::TcpStream::connect(target)?;
		back.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
		upstream
	} else {
		let rest = target.strip_prefix("http://").unwrap_or(target);
		let (authority, path) = rest
			.split_once('/')
			.map_or_else(|| (rest, String::from("/")), |(a, p)| (a, format!("/{p}")));
		let mut upstream = std::net::TcpStream::connect(authority)?;
		let version = parts.next().unwrap_or("HTTP/1.1");
		write!(upstream, "{method} {path} {version}\r\n")?;
		for line in head.iter().skip(1) {
			upstream.write_all(line.as_bytes())?;
		}
		upstream.write_all(b"\r\n")?;
		upstream
	};
	let mut down = upstream.try_clone()?;
	let answers = stencil_thread::Builder::new("fake-proxy-down", stencil_thread::Qos::User)
		.spawn(move || std::io::copy(&mut down, &mut back))
		.expect("spawn");
	std::io::copy(&mut reader, &mut upstream)?;
	let _ = upstream.shutdown(std::net::Shutdown::Write);
	let _ = answers.join();
	Ok(())
}

#[test]
fn a_host_behind_a_proxy_is_reached_by_endpoint_id_through_the_relay() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let relay = &*RELAY;
	let proxy = proxy();
	// The service has the relay only through its proxy, as on a corporate
	// network (`HTTP_PROXY`: the loopback relay's URL is `http://`).
	let server = serve_relayed(&dir, 0, &[("HTTP_PROXY", &proxy.url), ("NO_PROXY", "")]);
	proxy.saw(&format!("CONNECT 127.0.0.1:{}", relay.port));

	// A client on the same relay reaches the host by its endpoint id.
	let spec: HostSpec = server.endpoint_id.parse().expect("an endpoint id");
	let mut opts = options(&dir, &dir.join("id_me"));
	let (client, welcome) = connect_with(&spec, &opts).expect("logs in through the relay");
	assert_eq!(welcome.identity.acting().method, Method::SshKey);
	client.detach();

	// An endpoint id no host is linked to the relay as: the error names the
	// relay and says so.
	let nobody = stencil_net::NodeId::from_seed(&[0x99; 32]).to_string();
	let spec: HostSpec = nobody.parse().expect("an endpoint id");
	opts.timeout = Duration::from_secs(5);
	let error = connect_with(&spec, &opts)
		.map(|_| ())
		.expect_err("nobody answers")
		.to_string();
	assert!(
		error.contains(&format!("node {nobody} has no link to the relay"))
			&& error.contains(&format!("through the relay {} to endpoint {nobody}", relay.url)),
		"{error}"
	);
}

/// A relay of one test's own, the client told to dial through it and to
/// read its setting from a `client` directory of the test's: what the relay
/// saw is this test's alone.
struct OwnRelay {
	/// Serves it.
	_runtime: tokio::runtime::Runtime,
	relay:    LoopbackRelay,
	/// Its URL.
	url:      String,
	/// The client's `settings.json`.
	settings: PathBuf,
}

/// Starts an [`OwnRelay`] for the test in `dir`.
fn own_relay(dir: &Path) -> OwnRelay {
	let runtime = tokio::runtime::Runtime::new().expect("runtime");
	let relay = runtime
		.block_on(LoopbackRelay::start())
		.expect("the relay starts");
	let url = relay.url().to_string();
	use_relay(&url, None).expect("the client dials through the relay");
	std::fs::create_dir_all(dir.join("client")).expect("config directory");
	use_settings(&dir.join("client"));
	OwnRelay { _runtime: runtime, relay, url, settings: dir.join("client/settings.json") }
}

/// Writes the relay setting of the `settings.json` at `file`.
fn set_relay(file: &Path, on: bool) {
	std::fs::create_dir_all(file.parent().expect("a directory")).expect("config directory");
	std::fs::write(file, format!(r#"{{"relay":{on}}}"#)).expect("settings");
}

/// Waits until `done`.
fn eventually(what: &str, done: impl Fn() -> bool) {
	let deadline = Instant::now() + WAIT;
	while !done() {
		assert!(Instant::now() < deadline, "waited for {what}");
		thread::sleep(Duration::from_millis(20));
	}
}

/// A UDP forwarder on loopback to port `to` that drops everything until
/// opened: a direct way to a host that answers only from then on.
fn gated(to: u16) -> (u16, Arc<AtomicBool>) {
	let front = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").expect("bind"));
	let port = front.local_addr().expect("address").port();
	let open = Arc::new(AtomicBool::new(false));
	let gate = Arc::clone(&open);
	stencil_thread::Builder::new("udp-gate", stencil_thread::Qos::User)
		.spawn(move || {
			let mut backs = std::collections::HashMap::new();
			let mut buf = vec![0; 1 << 16];
			while let Ok((n, from)) = front.recv_from(&mut buf) {
				if !gate.load(Ordering::SeqCst) {
					continue;
				}
				let back = backs.entry(from).or_insert_with(|| {
					let back = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").expect("bind"));
					back.connect(("127.0.0.1", to)).expect("connect");
					let (replies, front) = (Arc::clone(&back), Arc::clone(&front));
					stencil_thread::Builder::new("udp-gate-back", stencil_thread::Qos::User)
						.spawn(move || {
							let mut buf = vec![0; 1 << 16];
							while let Ok(n) = replies.recv(&mut buf) {
								let _ = front.send_to(&buf[..n], from);
							}
						})
						.expect("spawn");
					back
				});
				let _ = back.send(&buf[..n]);
			}
		})
		.expect("spawn");
	(port, open)
}

/// A pane on `client` that answers each line typed into it.
fn answering_pane(client: &Client, pane: u64, dir: &Path) -> Terminal {
	let script = "echo ready; while read x; do echo got $x; done";
	let mut term = client.spawn(spawn(pane, dir, "/bin/sh", &["-c", script]), Config::default());
	wait_for(&mut term, "the pane", |t| t.contains("ready"));
	term
}

/// Waits for `client` to lose its link and have it back, then types `word`
/// into `term`, whose program still runs.
fn comes_back_with_its_pane(client: &Client, pane: u64, term: &mut Terminal, word: &str) {
	wait_update(client, "the link coming back", |u| *u == Update::Link(LinkState::Connected));
	eventually("the pane in sync", || client.in_sync(pane));
	term.write(format!("{word}\r").as_bytes());
	let got = format!("got {word}");
	wait_for(term, "the pane answering", |t| t.contains(&got));
}

/// A service whose user turned the relay off starts with none, asking
/// nobody; it refuses a relay named on its command line, and takes `--relay
/// none`.
#[test]
fn a_service_whose_setting_is_off_has_no_relay_and_refuses_one() {
	let (_tmp, dir) = scratch();
	authorize(&dir, &[&key(&dir.join("id_me"))]);
	set_relay(&dir.join("server/settings.json"), false);
	// Anything the default relay were asked would come through here.
	let proxy = proxy();
	let server = serve_env(&dir, 0, &[], &[("HTTPS_PROXY", &proxy.url), ("NO_PROXY", "")]);
	assert_eq!(server.relay, serde_json::Value::Null);
	drop(server);
	assert!(proxy.seen.lock().is_empty(), "{:?}", proxy.seen.lock());
	assert_eq!(serve(&dir, 0).relay, serde_json::Value::Null);

	let refused = Command::new(checkout::tern())
		.args(["remote", "serve", "--user", "--listen", "127.0.0.1:0"])
		.args(["--relay", "http://127.0.0.1:9"])
		.env("TERN_CONFIG_DIR", dir.join("server"))
		.env("TERN_DAEMON_SOCKET", dir.join(DAEMON_SOCKET))
		.output()
		.expect("tern remote serve");
	assert_eq!(refused.status.code(), Some(2), "{refused:?}");
	let said = String::from_utf8_lossy(&refused.stderr);
	assert!(said.contains("the relay is off in Settings"), "{said}");
	assert!(said.contains("tern remote serve --help"), "{said}");
}

/// A proxy that only notes what was asked of it and hangs up: what would
/// have gone to Stencil's relay, without going there.
fn trap() -> (String, Arc<parking_lot::Mutex<Vec<String>>>) {
	let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
	let url = format!("http://{}", listener.local_addr().expect("address"));
	let asked = Arc::new(parking_lot::Mutex::new(Vec::new()));
	let noted = Arc::clone(&asked);
	stencil_thread::Builder::new("proxy-trap", stencil_thread::Qos::User)
		.spawn(move || {
			for stream in listener.incoming().map_while(Result::ok) {
				let mut line = String::new();
				if BufReader::new(stream).read_line(&mut line).is_ok() {
					noted.lock().push(line);
				}
			}
		})
		.expect("spawn");
	(url, asked)
}

/// A running service whose setting changes starts again in place, to use the
/// relay as the setting says now; its client comes back directly each time,
/// its pane running. A switch turned back at once restarts nothing, and a
/// burst of writes restarts it once.
#[test]
fn a_running_service_follows_its_relay_setting() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let settings = dir.join("server/settings.json");
	set_relay(&settings, false);
	// A port of its own: the service listens on it again each start.
	let port = std::net::UdpSocket::bind("127.0.0.1:0")
		.and_then(|s| s.local_addr())
		.expect("a free port")
		.port();
	// Its own arguments name no relay, so on it is Stencil's: the proxy keeps
	// what it says to it here.
	let (proxy, asked) = trap();
	let env = [
		("HTTPS_PROXY", proxy.as_str()),
		("https_proxy", proxy.as_str()),
		("NO_PROXY", ""),
		("no_proxy", ""),
	];
	let mut server = serve_env(&dir, port, &["--no-stun", "--no-portmap"], &env);
	assert_eq!(server.relay, serde_json::Value::Null);
	let direct = pinned(&dir, &server, None);
	let (client, welcome) =
		connect_with(&direct, &options(&dir, &dir.join("id_me"))).expect("logs in");
	let pane = welcome.ids + 1;
	let mut term = answering_pane(&client, pane, &dir);
	assert!(asked.lock().is_empty(), "{:?}", asked.lock());

	set_relay(&settings, true);
	let said = server.started_again();
	assert!(
		said["relay"]
			.as_str()
			.is_some_and(|url| url.contains("my.omp.sh")),
		"{said}"
	);
	eventually("the host asking for its relay", || {
		asked
			.lock()
			.iter()
			.any(|line| line.starts_with("CONNECT my.omp.sh:443"))
	});
	comes_back_with_its_pane(&client, pane, &mut term, "on");

	set_relay(&settings, false);
	assert_eq!(server.started_again()["relay"], serde_json::Value::Null);
	comes_back_with_its_pane(&client, pane, &mut term, "off");

	let restarts = |server: &Server| {
		let log = server.log.lock();
		log.iter()
			.filter(|line| line.contains("the relay setting changed"))
			.count()
	};
	assert_eq!(restarts(&server), 2);
	set_relay(&settings, true);
	set_relay(&settings, false);
	thread::sleep(Duration::from_secs(2));
	assert_eq!(restarts(&server), 2, "it ended where it began");
	set_relay(&settings, true);
	set_relay(&settings, false);
	set_relay(&settings, true);
	assert!(server.started_again()["relay"].is_string());
	thread::sleep(Duration::from_secs(2));
	assert_eq!(restarts(&server), 3, "one restart for the burst");
	client.detach();
}

/// The refusal of a `--relay` URL holds when a running service starts again:
/// it leaves the relay and stops, saying why.
#[test]
fn a_service_given_a_relay_url_stops_with_the_refusal_when_the_setting_turns_off() {
	let (_tmp, dir) = scratch();
	authorize(&dir, &[&key(&dir.join("id_me"))]);
	let relay = own_relay(&dir);
	let mut server = serve_env(&dir, 0, &["--relay", &relay.url], &[]);
	server.logged("its relay link up", |l| l.contains("relay link up"));
	set_relay(&dir.join("server/settings.json"), false);
	server.logged("the refusal", |l| l.contains("the relay is off in Settings"));
	assert_eq!(server.child.wait().expect("it stops").code(), Some(2));
	eventually("the host leaving the relay", || relay.relay.links() == 0);
}

/// A client whose own setting turns off drops its relay link and its
/// sessions go on directly; on again, it may link again with no restart.
#[test]
fn a_client_turning_the_setting_off_drops_its_relay_link_and_goes_direct() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let relay = own_relay(&dir);
	let server = serve_env(&dir, 0, &["--relay", &relay.url], &[]);
	server.logged("its relay link up", |l| l.contains("relay link up"));
	// A direct way that answers only once the setting is off, so the first
	// login goes through the relay.
	let (front, open) = gated(server.port);
	KnownHosts::at(dir.join("known_hosts"))
		.trust(&format!("127.0.0.1:{front}"), &server.fingerprint)
		.expect("pin");
	let spec: HostSpec = server.endpoint_id.parse().expect("an endpoint id");
	let opts = options(&dir, &dir.join("id_me"));
	let (client, welcome) = connect_with(&spec, &opts).expect("logs in through the relay");
	assert_eq!(welcome.identity.acting().from, "relay");
	let pane = welcome.ids + 1;
	let mut term = answering_pane(&client, pane, &dir);
	assert_eq!(relay.relay.links(), 2, "the host's link and this client's");

	open.store(true, Ordering::SeqCst);
	set_relay(&relay.settings, false);
	eventually("the client leaving the relay", || relay.relay.links() == 1);
	comes_back_with_its_pane(&client, pane, &mut term, "again");
	assert_eq!(relay.relay.links(), 1);

	set_relay(&relay.settings, true);
	warm_relay(&spec, &opts);
	eventually("the client linking again", || relay.relay.links() == 2);
	client.detach();
}

/// With the setting off, an endpoint id with no way but the relay says so,
/// and a remembered direct address, the only way back then, outlives a failed
/// dial.
#[test]
fn a_host_with_no_way_but_the_relay_says_it_is_off_and_keeps_its_address() {
	let (_tmp, dir) = scratch();
	key(&dir.join("id_me"));
	let relay = own_relay(&dir);
	let id = NodeId::from_seed(&[9; 32]).to_string();
	let spec: HostSpec = id.parse().expect("an endpoint id");
	let mut opts = options(&dir, &dir.join("id_me"));
	opts.timeout = Duration::from_secs(2);
	let why = |opts: &Options| connect_with(&spec, opts).expect_err("no way").to_string();

	set_relay(&relay.settings, false);
	let said = why(&opts);
	assert!(said.contains("the relay is off in Settings"), "{said}");
	assert!(said.contains("no direct address"), "{said}");

	// A client of its own: a process reads each address memo once. TEST-NET-1:
	// datagrams to it go nowhere.
	let (_later_tmp, later) = scratch();
	let stale = "192.0.2.1:9";
	std::fs::write(later.join("direct_addresses"), format!("{id} {stale}\n")).expect("remembered");
	let mut opts = options(&later, &dir.join("id_me"));
	opts.timeout = Duration::from_secs(2);
	let said = why(&opts);
	assert!(said.contains("over UDP to 192.0.2.1:9"), "{said}");
	// The relay is the other way there, and the message says why it is not
	// taken.
	assert!(said.contains("Use Stencil's relay is on in Settings › Hosts"), "{said}");
	thread::sleep(Duration::from_millis(200));
	let memo = std::fs::read_to_string(later.join("direct_addresses")).expect("memo");
	assert!(memo.contains(stale), "{memo}");
	assert_eq!(relay.relay.accepted(), 0);
}

/// The bound login is negotiated: a current client logs in to a host that
/// offers only the challenged login (as builds before it), and a client
/// that offers only that logs in to a current host.
#[test]
fn a_client_or_a_host_from_before_the_bound_login_still_logs_in() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let current = options(&dir, &dir.join("id_me"));
	{
		let older = serve_env(&dir, 0, &["--relay", "none"], &[("TERN_REMOTE_CHALLENGE_ONLY", "1")]);
		let spec = pinned(&dir, &older, None);
		let (client, _) = connect_with(&spec, &current).expect("logs in to an older host");
		client.detach();
		assert_eq!(older.logged_in(1), 1);
	}
	let server = serve(&dir, 0);
	let spec = pinned(&dir, &server, None);
	let older = Options { bound: false, ..current };
	let (client, _) = connect_with(&spec, &older).expect("an older client logs in");
	client.detach();
	assert_eq!(server.logged_in(1), 1);
}

/// What a shell prints for `echo "[$0] $(shopt -q login_shell && echo
/// login)"` when it is a bash login shell (`$0` is `/bin/bash` or `-bash`).
const BASH_LOGIN: &str = "bash] login";
/// The line asking a shell what it is.
const WHICH_SHELL: &str = "echo \"[$0] $(shopt -q login_shell && echo login)\"\r";

#[test]
fn two_people_on_two_connections_share_one_session_live() {
	let (_tmp, dir) = scratch();
	let (me, friend) = (key(&dir.join("id_me")), key(&dir.join("id_friend")));
	authorize(&dir, &[&me, &friend]);
	let server = serve(&dir, 0);
	let spec = pinned(&dir, &server, None);
	let (mine, welcome) = connect_with(&spec, &options(&dir, &dir.join("id_me"))).expect("I log in");
	let (theirs, joined) =
		connect_with(&spec, &options(&dir, &dir.join("id_friend"))).expect("my friend logs in");
	assert_ne!(
		welcome.identity.acting().principal,
		joined.identity.acting().principal,
		"each connection is its own key's"
	);
	assert_eq!(server.logged_in(2), 2, "two connections");

	// I start a program; my friend's window gets its screen, then its output.
	let pane = welcome.ids + 1;
	let mut here = mine.spawn(spawn(pane, &dir, "/bin/cat", &[]), Config::default());
	let mut there = take(&theirs, pane, &Config::default());
	there.write(b"typed on the other machine\r");
	wait_for(&mut here, "my friend's input", |t| t.contains("typed on the other machine"));
	wait_for(&mut there, "its echo on their side", |t| t.contains("typed on the other machine"));
	here.write(b"and mine\r");
	wait_for(&mut there, "my input on their side", |t| t.contains("and mine"));

	mine.kill(pane);
	mine.detach();
	theirs.detach();
}

#[test]
fn closing_the_last_remote_tab_removes_it_from_the_other_window() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let server = serve(&dir, 0);

	let mut closing = window(&dir);
	let host = attach(&mut closing, &dir, &server);
	let writer = closing
		.session
		.screen_client(host)
		.expect("remote connection")
		.clone();
	let space = closing.session.current_space().id;
	let first = hosts::native(closing.session.tab().expect("first remote tab").id);
	closing.session.new_tab();
	let second = closing.session.tab().expect("second remote tab").id;
	closing.session.publish();
	let layout = writer.inspect().expect("host layout").layout;
	assert_eq!(session_names(layout.as_deref()).len(), 1);

	let mut watching = window(&dir);
	let observer = attach(&mut watching, &dir, &server);
	let reader = watching
		.session
		.screen_client(observer)
		.expect("remote connection")
		.clone();
	let old = watching.session.current_space().id;
	watching.session.switch_host(hosts::LOCAL);
	let local = watching.session.current_space().id;
	watching.session.publish();
	reader.inspect().expect("viewer layout");
	writer.inspect().expect("writer sees it");
	closing.session.poll();

	let index = closing
		.session
		.tabs
		.iter()
		.position(|tab| tab.id == second)
		.expect("second tab");
	closing.session.close_tab(index);
	closing.session.publish();
	writer.inspect().expect("host has the first close");
	reader.inspect().expect("viewer has the first close");
	watching.session.poll();
	let remote_tabs = |app: &Tern| {
		app.session
			.tabs
			.iter()
			.filter(|tab| host_of(tab.id) == observer)
			.map(|tab| hosts::native(tab.id))
			.collect::<Vec<_>>()
	};
	assert_eq!(remote_tabs(&watching), [first]);

	closing.session.close_space(space);
	closing.session.publish();
	let closed = writer.inspect().expect("host has the last close");
	assert!(
		session_names(closed.layout.as_deref()).is_empty(),
		"the last session closed on the host"
	);
	reader.inspect().expect("viewer has the last close");
	watching.session.poll();
	let remaining = remote_tabs(&watching);
	let shown = watching.session.current_space().id;

	// Selecting the old session id must not republish a dead tab.
	watching.session.switch_space(old);
	watching.session.publish();
	let after = reader.inspect().expect("host layout after selection");
	assert!(
		remaining.is_empty() && session_names(after.layout.as_deref()).is_empty(),
		"viewer still lists {remaining:?}; host sessions after selection: {:?}",
		session_names(after.layout.as_deref())
	);
	assert_eq!(shown, local);
	assert_eq!(watching.session.current_space().id, local);

	watching.session.switch_host(observer);
	assert_ne!(watching.session.current_space().id, old, "a new session, not the closed one");
	view_until(&mut watching, "a live shell in the new session", |app| {
		app.session
			.pane(app.session.focus_id()?)?
			.term
			.as_ref()
			.map(|_| ())
	});
}

/// `tern park` and `tern unpark` on a host no window runs on move a block
/// in the window attached from elsewhere, its program running on;
/// `--no-focus` leaves what that window shows alone.
#[test]
fn park_and_unpark_run_on_the_host_move_the_block_in_the_attached_window() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let server = serve(&dir, 0);
	let mut app = window(&dir);
	attach(&mut app, &dir, &server);
	let main = app.session.focus_id().expect("the host's shell");
	app.session.split(Axis::Row);
	let worker = app.session.focus_id().expect("the split");
	type_into(&mut app.session, worker, "kept=pid$$\r");
	app.session.focus(main);
	app.session.publish();
	app.session
		.screen_client(host_of(worker))
		.expect("remote connection")
		.inspect()
		.expect("the host has the split");

	let id = hosts::native(worker).to_string();
	let tern = |args: &[&str]| {
		let output = Command::new(checkout::tern())
			.args(args)
			.env("TERN_DAEMON_SOCKET", dir.join(DAEMON_SOCKET))
			.env_remove("TERN_PANE_SOCKET")
			.env_remove("TERN_WINDOW_SOCKET")
			.env_remove("TERN_WINDOW_KEY")
			.output()
			.expect("tern runs");
		assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
		let printed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON");
		assert_eq!(printed["block"].to_string(), id);
	};
	let shows = |app: &Tern| (app.session.tab().map(|t| t.id), app.session.focus_id());
	let shown = shows(&app);

	tern(&["park", &id, "--json"]);
	view_until(&mut app, "the parked block", |app| app.session.parked(worker).then_some(()));
	assert_eq!(shows(&app), shown);
	// What the window sends next keeps the block parked.
	app.session.publish();

	tern(&["unpark", &id, "--no-focus", "--json"]);
	view_until(&mut app, "the block back in a tab", |app| {
		app.session
			.tab_of(worker)
			.filter(|_| !app.session.parked(worker))
	});
	assert_eq!(shows(&app), shown);

	tern(&["park", &id, "--json"]);
	tern(&["unpark", &id, "--json"]);
	view_until(&mut app, "the block shown", |app| {
		(app.session.focus_id() == Some(worker)).then_some(())
	});
	type_into(&mut app.session, worker, "echo \"$kept\" | tr p P; echo $((40+2))end\r");
	wait_pane(&mut app.session, worker, "the same shell", |t| {
		t.contains("Pid") && t.contains("42end")
	});
}

/// A phone asking for every window, through the network service, is
/// welcomed with every window's sessions together, and its edit of one
/// window's session reaches that window's structure alone.
#[test]
fn a_phone_sees_every_windows_sessions_through_the_service_and_edits_them_in_place() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let server = serve(&dir, 0);
	let spec = pinned(&dir, &server, None);
	let window = |key: &str| Options { window: key.to_owned(), ..options(&dir, &dir.join("id_me")) };
	let names = |layout: Option<String>| session_names(layout.as_deref());
	let (first, _) = connect_with(&spec, &window("")).expect("window 1 logs in");
	let (second, _) = connect_with(&spec, &window("2")).expect("window 2 logs in");
	first
		.swap_layout(0, one_session(1, "one").to_string())
		.expect("window 1's goes in");
	second
		.swap_layout(0, one_session(2, "two").to_string())
		.expect("window 2's goes in");

	let (phone, welcome) =
		connect_with(&spec, &Options { every: true, ..window("") }).expect("the phone logs in");
	assert!(phone.shows_every());
	assert_eq!(names(welcome.layout), ["one", "two"]);

	let all = phone.inspect().expect("the phone inspects");
	let mut edited: serde_json::Value =
		serde_json::from_str(all.layout.as_deref().expect("a structure")).expect("reads");
	edited["spaces"][1]["name"] = serde_json::json!("renamed");
	let swapped = phone
		.swap_layout(all.revision, edited.to_string())
		.expect("answered");
	assert!(swapped.is_some(), "the phone's edit goes in");
	assert_eq!(names(second.inspect().expect("window 2 inspects").layout), ["renamed"]);
	assert_eq!(names(first.inspect().expect("window 1 inspects").layout), ["one"]);

	phone.detach();
	first.detach();
	second.detach();
}

#[test]
fn a_windows_splits_run_the_accounts_login_shell_over_its_one_connection() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let server = serve(&dir, 0);
	let spec = pinned(&dir, &server, None);
	let (client, welcome) =
		connect_with(&spec, &options(&dir, &dir.join("id_me"))).expect("logs in");

	// A window attached to the host shows its (fresh) session; a split
	// there adds a second shell.
	let mut session = Session::new(Settings::default(), dir.clone(), true);
	let host = session
		.attach_client(&spec.to_string(), client, welcome)
		.expect("the host attaches");
	session.set_wake(stencil_thread::Wake::Noop);
	session.split(Axis::Row);
	let panes = session.tab().map_or_default(Tab::visible);
	assert_eq!(panes.len(), 2, "two splits");
	assert!(panes.iter().all(|&p| host_of(p) == host), "both on the host: {panes:?}");

	// Each runs the account's login shell (the service's `SHELL`), not the
	// shell this window would run here.
	for &pane in &panes {
		type_into(&mut session, pane, WHICH_SHELL);
		wait_pane(&mut session, pane, "the account's login shell", |t| t.contains(BASH_LOGIN));
	}

	// Go to directory and Insert path browse the host's files from a pane
	// there, through the same link.
	std::fs::create_dir_all(dir.join("tree/sub")).expect("mkdir");
	std::fs::write(dir.join("tree/sub/deep.txt"), "").expect("write");
	let source = session.source_of(panes[1]);
	assert!(matches!(source, Source::Remote(_)), "a remote pane browses its host");
	let finish = |mut listing: Listing| {
		let deadline = Instant::now() + WAIT;
		let mut entries = Vec::new();
		loop {
			let (more, done) = listing.drain();
			entries.extend(more.into_iter().map(|e| e.rel));
			if done {
				return (entries, listing.root(), listing.error());
			}
			assert!(Instant::now() < deadline, "the listing never finished");
			thread::sleep(Duration::from_millis(10));
		}
	};
	let (walked, _, error) =
		finish(source.walk(&dir.join("tree"), false, stencil_thread::Wake::Noop));
	assert_eq!(error, None);
	assert!(walked.contains(&String::from("sub/deep.txt")), "{walked:?}");
	let (_, home, error) = finish(source.children(&source.home(), true, false));
	assert_eq!(error, None);
	assert!(home.is_some_and(|h| h.is_absolute()), "the host resolves its user's home");

	assert_eq!(server.logged_in(1), 1, "every split rides the window's one connection");

	for &pane in &panes {
		type_into(&mut session, pane, "exit\r");
	}
	for &pane in &panes {
		let deadline = Instant::now() + WAIT;
		while session.pane(pane).is_some_and(|p| p.exited.is_none()) {
			assert!(Instant::now() < deadline, "the shell never exited");
			let _ = session.poll();
			thread::sleep(Duration::from_millis(20));
		}
	}
}

#[test]
fn a_remote_shell_starting_as_its_window_attaches_gets_the_windows_lens_and_completion_variables() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	// The host's own settings have both off: the shell's environment comes
	// from the window that starts it, whose settings have both on.
	std::fs::write(
		dir.join("server/settings.json"),
		r#"{"language": "en", "command_lenses": false, "native_completion": false}"#,
	)
	.expect("settings");
	let server = serve(&dir, 0);
	let spec = pinned(&dir, &server, None);
	let (client, welcome) =
		connect_with(&spec, &options(&dir, &dir.join("id_me"))).expect("logs in");

	// The window's first shell starts as soon as its wake is set.
	let mut session = Session::new(Settings::default(), dir, true);
	session
		.attach_client(&spec.to_string(), client, welcome)
		.expect("the host attaches");
	session.set_wake(stencil_thread::Wake::Noop);
	let pane = session.tab().map_or_default(Tab::visible)[0];
	#[allow(
		clippy::literal_string_with_formatting_args,
		reason = "shell parameter expansions, not format arguments"
	)]
	let print = "printf 'vars[%s %s]\\n' \"${TERN_LENSES:-off}\" \"${TERN_COMPLETE:-off}\"\r";
	type_into(&mut session, pane, print);
	wait_pane(&mut session, pane, "the shell's variables", |t| t.contains("vars[1 1]"));

	type_into(&mut session, pane, "exit\r");
	let deadline = Instant::now() + WAIT;
	while session.pane(pane).is_some_and(|p| p.exited.is_none()) {
		assert!(Instant::now() < deadline, "the shell never exited");
		let _ = session.poll();
		thread::sleep(Duration::from_millis(20));
	}
}

/// A program that shows each file named on a line it reads the way a shell
/// with Tern's integration shows a `cat`: `OSC 133;C` with the command
/// line, the file, `OSC 133;D`.
const CAT_LOOP: &str = r#"while read f; do printf '\033]133;C;cmdline=cat\\ %s\007' "$f"; cat "$f"; printf '\033]133;D;0\007'; done"#;

#[test]
fn commands_are_lensed_in_a_pane_a_window_took_from_the_host_as_in_one_it_started() {
	let (_tmp, dir) = scratch();
	let (me, friend) = (key(&dir.join("id_me")), key(&dir.join("id_friend")));
	authorize(&dir, &[&me, &friend]);
	let server = serve(&dir, 0);
	let spec = pinned(&dir, &server, None);
	for name in ["a.rs", "b.rs"] {
		std::fs::write(dir.join(name), "fn main() {\n\tprintln!(\"hi\");\n}\n").expect("source");
	}
	// Both windows have command lenses on and make their screens as Tern does.
	let env = SurfaceEnv { enabled: true, lenses: true, ..SurfaceEnv::default() };
	let config = profile::config(
		Theme::default(),
		profile::SCROLLBACK_LINES,
		Arc::new(tern_lens::Registry::default()),
	);
	let (mine, welcome) = connect_with(&spec, &options(&dir, &dir.join("id_me"))).expect("I log in");
	mine.surfaces(env);

	// A window lenses what its own pane shows.
	let pane = welcome.ids + 1;
	let mut here = mine.spawn(spawn(pane, &dir, "/bin/sh", &["-c", CAT_LOOP]), config.clone());
	here.write(format!("{}\n", dir.join("a.rs").display()).as_bytes());
	assert_eq!(wait_block(&mut here, "a.rs"), "lens.view.file");

	// A window lenses what a pane it took from the host shows too: the screen
	// the host sent holds the first command's block, and the next one is
	// diverted.
	let (theirs, _) =
		connect_with(&spec, &options(&dir, &dir.join("id_friend"))).expect("my friend logs in");
	theirs.surfaces(env);
	let mut there = take(&theirs, pane, &config);
	assert!(
		there
			.screen()
			.surfaces()
			.iter()
			.any(|b| b.mode() == SurfaceMode::Block),
		"the snapshot carries the first block"
	);
	there.write(format!("{}\n", dir.join("b.rs").display()).as_bytes());
	assert_eq!(wait_block(&mut there, "b.rs"), "lens.view.file");

	mine.kill(pane);
	mine.detach();
	theirs.detach();
}

/// A service whose account's home is `dir/home` (made here), for a window's
/// fresh session there to start in.
fn serve_home(dir: &Path) -> (Server, PathBuf) {
	let home = dir.join("home");
	std::fs::create_dir_all(&home).expect("home");
	let server =
		serve_env(dir, 0, &["--relay", "none"], &[("HOME", home.to_str().expect("a UTF-8 path"))]);
	(server, home)
}

/// A headless window, laid out.
fn window(dir: &Path) -> Tern {
	let mut app = Tern::new(Session::new(Settings::default(), dir.to_path_buf(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	app
}

/// Logs `app` in to `server` with `dir`'s `id_me` and attaches the host,
/// whose fresh session the window shows; returns the host.
fn attach(app: &mut Tern, dir: &Path, server: &Server) -> HostId {
	let spec = pinned(dir, server, None);
	let (client, welcome) = connect_with(&spec, &options(dir, &dir.join("id_me"))).expect("logs in");
	let host = app
		.session
		.attach_client(&spec.to_string(), client, welcome)
		.expect("the host attaches");
	app.session.set_wake(stencil_thread::Wake::Noop);
	app.render();
	assert_eq!(app.session.current_host(), host, "the window shows the host");
	// The host's shell gets its terminal once its first screen came, which
	// a busy machine delivers a poll or more after attaching.
	view_until(app, "the host's shell running", |app| {
		let pane = app.session.focus_id()?;
		app.session.pane(pane)?.term.as_ref().map(|_| ())
	});
	host
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn hibernation_switch_tracks_the_daemon_after_reconnect() {
	use tern::{
		daemon::remote::Service,
		view::prefs::{self, Page},
	};

	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let config = dir.join("server");
	std::fs::create_dir_all(&config).expect("host config directory");
	let settings = config.join("settings.json");
	std::fs::write(&settings, r#"{"hibernate":{"enabled":false}}"#)
		.expect("a host with hibernation off");
	let (mut server, home) = serve_home(&dir);
	let mut app = window(&dir);
	app.session.settings.hibernate.enabled = false;
	let host = attach(&mut app, &dir, &server);
	app.session.set_host_service(host, Service {
		target: format!("{}-test", std::env::consts::OS),
		..Service::default()
	});
	prefs::open(&mut app, Some(Page::Agents));
	let switch = |app: &Tern| {
		let label = tern::i18n::t("prefs.agents.hibernate_enabled");
		app.ui
			.query_all("[role=switch]")
			.unwrap()
			.into_iter()
			.find(|&node| {
				app.ui
					.attr(node, "aria-label")
					.and_then(|v| v.text())
					.as_deref()
					== Some(label.as_ref())
			})
			.expect("Hibernate idle panes switch")
	};
	let checked = |app: &Tern, expected: &str| {
		app.ui
			.attr(switch(app), "aria-checked")
			.and_then(|v| v.text())
			.as_deref()
			== Some(expected)
	};
	view_until(&mut app, "Hibernate idle panes to show the host override off", |app| {
		checked(app, "false").then_some(())
	});

	// Model an updated host now using its on-by-default policy; keep the
	// same settings window and let its client reconnect automatically.
	let port = server.port;
	stencil_os::process::signal(server.child.id(), stencil_os::process::Signal::Terminate)
		.expect("the service is asked to stop");
	server.child.wait().expect("the service stops");
	drop(server);
	view_until(&mut app, "the link going down", |app| (!app.session.reaches(host)).then_some(()));
	std::fs::remove_file(&settings).expect("remove the old default override");
	let _server = serve_env(&dir, port, &["--relay", "none"], &[(
		"HOME",
		home.to_str().expect("a UTF-8 path"),
	)]);
	view_until(&mut app, "the link returning", |app| app.session.reaches(host).then_some(()));
	view_until(&mut app, "Hibernate idle panes to show the host default on", |app| {
		checked(app, "true").then_some(())
	});

	let toggle = switch(&app);
	app.ui.click(toggle);
	view_until(&mut app, "the switch to turn off and save on the host", |app| {
		let saved: serde_json::Value =
			serde_json::from_slice(&std::fs::read(&settings).ok()?).ok()?;
		(checked(app, "false") && saved["hibernate"]["enabled"].as_bool() == Some(false))
			.then_some(())
	});
}

/// Runs `line` in pane `pane`'s shell on the host, then has the shell report
/// where it is (OSC 7) as Tern's shell integration does at every prompt:
/// the served account's login shell need not load the integration (macOS's
/// `/bin/bash` 3.2 in POSIX login mode never reads `ENV`).
fn run_and_report_dir(app: &mut Tern, pane: u64, line: &str) {
	type_into(
		&mut app.session,
		pane,
		&format!("{line}; printf '\\033]7;file://%s\\007' \"$PWD\"\r"),
	);
}

/// Polls and renders `app` until `probe` finds something.
fn view_until<T>(app: &mut Tern, what: &str, mut probe: impl FnMut(&mut Tern) -> Option<T>) -> T {
	let deadline = Instant::now() + WAIT;
	loop {
		app.poll();
		app.render();
		if let Some(found) = probe(app) {
			return found;
		}
		if Instant::now() >= deadline {
			let toasts: Vec<String> = app
				.ui
				.query_all(".toast")
				.unwrap_or_default()
				.into_iter()
				.map(|n| app.ui.text_content(n))
				.collect();
			panic!("waited for {what}; notebooks: {}; toasts: {toasts:?}", view::notebook::state(app));
		}
		thread::sleep(Duration::from_millis(20));
	}
}

fn desktop_key(app: &mut Tern, key: stencil_ui::Key) {
	app.ui.handle_input(stencil_ui::InputEvent::KeyDown {
		key,
		mods: Default::default(),
		repeat: false,
		physical: Default::default(),
	});
	let now = app.ui.now;
	stencil_window::update(app, now);
}

fn expect_remote_start_folder(app: &mut Tern, host: HostId, expected: &Path) {
	let previous = app.session.focus_id();
	app.session.new_tab();
	let pane = app.session.focus_id().expect("new tab");
	assert_ne!(Some(pane), previous);
	view_until(app, "the new tab's shell", |app| app.session.pane(pane)?.term.as_ref().map(|_| ()));
	assert_eq!(host_of(pane), host, "the new shell runs on the target host");
	// The login shell's HOME can differ from the test daemon's home.
	let path = tern::browse::quote(expected.to_str().expect("UTF-8 test directory"));
	type_into(
		&mut app.session,
		pane,
		&format!(
			"if [ \"$PWD\" = {path} ]; then d=ok; else d=wrong; fi; printf 'tern-start-dir:%s\\n' \
			 \"$d\"\r"
		),
	);
	let output = wait_pane(&mut app.session, pane, "the shell's cwd check", |text| {
		text.contains("tern-start-dir:ok") || text.contains("tern-start-dir:wrong")
	});
	assert!(output.contains("tern-start-dir:ok"), "expected {expected:?}: {output}");
}

#[test]
fn desktop_remote_session_start_folder() {
	use stencil_ui::{EditCommand, InputEvent, Key};
	use tern::settings::TabDir;

	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let home = dir.join("home");
	let global = home.join("global");
	let project = home.join("project folder");
	let literal = home.join(r"one\two");
	for folder in [&global, &project, &literal] {
		std::fs::create_dir_all(folder).unwrap();
	}
	std::fs::write(
		dir.join("server/settings.json"),
		r#"{"language": "en", "start_folder": "~/global"}"#,
	)
	.expect("host settings");
	let (server, _) = serve_home(&dir);
	let mut app = window(&dir);
	app.session.settings.new_tabs = TabDir::Home;
	app.session.settings.new_blocks = NewBlocks::Shell;
	let host = attach(&mut app, &dir, &server);
	expect_remote_start_folder(&mut app, host, &global);
	for (input, expected) in
		[("~/proj", &project), (r"one\two", &literal), ("~", &home), ("   ", &global)]
	{
		view::commands::Command::SetSessionStartFolder.run(&mut app);
		let editor = app.ui.top_layer().expect("folder editor");
		app.ui
			.handle_input(InputEvent::Command(EditCommand::SelectAll));
		app.ui.handle_input(InputEvent::Text(input.into()));
		let now = app.ui.now;
		stencil_window::update(&mut app, now);
		if input == "~/proj" {
			view_until(&mut app, "remote completion", |app| {
				let rows = app
					.ui
					.query_all(".tn-session-start-folder:not(.closing) .pp-item")
					.unwrap();
				rows
					.iter()
					.any(|&row| app.ui.text_content(row) == "project folder")
					.then_some(())
			});
			desktop_key(&mut app, Key::Down);
			desktop_key(&mut app, Key::Enter);
			let input = app.ui.focused().expect("completion keeps editing");
			assert_eq!(app.ui.input_value(input), "~/project folder/");
		}
		desktop_key(&mut app, Key::Enter);
		// Launch immediately; waiting for a sync first would mask a stale layout.
		expect_remote_start_folder(&mut app, host, expected);
		// Finish the exit on the virtual clock before reopening the editor.
		let deadline = app.ui.now + 1000.0;
		while app.ui.contains(editor) {
			let now = app.ui.now + 1000.0 / 60.0;
			assert!(now < deadline, "folder editor did not close");
			stencil_window::update(&mut app, now);
		}
	}
}

#[test]
fn a_pasted_image_reaches_a_program_there_that_reads_no_pastes_as_a_file_on_the_host() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let (server, _home) = serve_home(&dir);
	let mut app = window(&dir);
	attach(&mut app, &dir, &server);
	let pane = app.session.focus_id().expect("the host's shell");
	// Bracketed pastes but no paste events, as Claude Code or omp behind
	// tmux: such a program reads the clipboard itself, the host's. The
	// shell's own prompt turns bracketed paste on too (bash 5.1+, zsh) and
	// off to run the line, so the wait is for what the program prints once
	// it turned it on: a paste the host takes before that is not bracketed.
	let got = dir.join("got");
	type_into(
		&mut app.session,
		pane,
		&format!(
			"stty raw -echo; printf '\\033[?2004hready %s' $((6*7)); exec cat > '{}'\r",
			got.display()
		),
	);
	view_until(&mut app, "the program's bracketed paste", |app| {
		let screen = app.session.pane(pane)?.term.as_ref()?.screen();
		let printed = screen.scrollback_text().contains("ready 42");
		(printed && screen.bracketed_paste()).then_some(())
	});
	view::stage::focus_grid(&mut app);
	let pixels: Arc<[Rgba8]> = Arc::from(vec![Rgba8::new(255, 0, 0, 255); 4]);
	let image = Image {
		width:    2,
		height:   2,
		scale:    2.0,
		pixels:   Arc::clone(&pixels),
		template: false,
	};
	let data = ClipboardData { image: Some(image), ..ClipboardData::default() };
	assert!(Doc::paste(&mut app, &data), "the pane takes the paste");

	let typed = view_until(&mut app, "the paste", |_| {
		let text = String::from_utf8(std::fs::read(&got).ok()?).ok()?;
		let start = text.find("\x1b[200~")? + "\x1b[200~".len();
		let end = text.find("\x1b[201~")?;
		Some(text[start..end].to_owned())
	});
	let path = typed
		.strip_suffix(' ')
		.unwrap_or_else(|| panic!("a path and a space, as a drop types: {typed:?}"));
	let bytes = std::fs::read(path).expect("the saved image");
	let saved =
		stencil_image::decode(stencil_image::Format::Png, &bytes, stencil_image::Limits::NONE)
			.expect("a PNG");
	assert_eq!((saved.width, saved.height), (2, 2));
	assert_eq!(saved.pixels.as_slice(), pixels.as_ref());
	assert_eq!(
		stencil_image::info(&bytes)
			.expect("PNG metadata")
			.density
			.map(f32::round),
		Some(144.0)
	);
}

/// Writes the `hello` plugin into `dir`'s served config, its block's UI
/// showing `text`.
fn write_hello(dir: &Path, text: &str) {
	let plugin = dir.join("server/plugins/hello");
	std::fs::create_dir_all(&plugin).expect("the plugin directory");
	let manifest = r#"
schema = 1
id = "hello"
name = "Hello"
version = "1.0.0"
service = "host.luau"

[ui.main]
entry = "ui.luau"

[[blocks]]
id = "hello"
title = "Hello"
ui = "main"
"#;
	let service = r#"
tern.block.define("hello", {
	init = function(_cx) return {} end,
	model = function(_state) return {} end,
})
"#;
	let ui = format!(
		r#"
return {{
	mount = function(ui, _model)
		ui.el("text", "", "p")
		ui.text("text", "{text}")
	end,
}}
"#
	);
	for (name, content) in [("plugin.toml", manifest), ("host.luau", service), ("ui.luau", &ui)] {
		std::fs::write(plugin.join(name), content).expect("a plugin file");
	}
}

/// A plugin updated while the link was down: the host's catalog comes with
/// the reconnect, so its blocks, open and new, draw its current UI.
#[test]
fn a_plugin_updated_while_the_link_was_down_shows_its_new_ui_after_the_reconnect() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	write_hello(&dir, "version 1");
	let (mut server, home) = serve_home(&dir);
	let mut app = window(&dir);
	let host = attach(&mut app, &dir, &server);
	let open = |app: &mut Tern| {
		app.session
			.new_plugin_block(host, "hello.hello", Vec::new(), None, Where::Beside)
			.expect("the host's plugin defines the block")
	};
	let draws = |app: &mut Tern, pane: u64, text: &str| {
		view_until(app, &format!("block {pane} drawing {text:?}"), |app| {
			let (bundle, _) = app.session.plugin_ui(pane)?;
			bundle.source.contains(text).then_some(())
		});
	};
	let kept = open(&mut app);
	draws(&mut app, kept, "version 1");

	// The service goes; the daemon behind it runs on and reloads the plugin.
	let port = server.port;
	stencil_os::process::signal(server.child.id(), stencil_os::process::Signal::Terminate)
		.expect("the service is asked to stop");
	server.child.wait().expect("the service stops");
	drop(server);
	write_hello(&dir, "version 2");
	let reloaded = Command::new(checkout::tern())
		.args(["plugin", "reload"])
		.env("TERN_CONFIG_DIR", dir.join("server"))
		.env("TERN_DAEMON_SOCKET", dir.join(DAEMON_SOCKET))
		.output()
		.expect("tern plugin reload");
	assert!(reloaded.status.success(), "{reloaded:?}");
	let _server = serve_env(&dir, port, &["--relay", "none"], &[(
		"HOME",
		home.to_str().expect("a UTF-8 path"),
	)]);

	draws(&mut app, kept, "version 2");
	let new = open(&mut app);
	draws(&mut app, new, "version 2");
}

#[test]
fn a_files_pane_open_before_a_host_attaches_lists_its_folder_once_the_shell_there_reports_one() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let (server, home) = serve_home(&dir);
	std::fs::write(home.join("notes.txt"), "").expect("write");

	// The pane is open before the host attaches; the host's fresh session
	// starts at its `~`, a folder only once its shell says where it is (the
	// shell's own `HOME` is the account's, not the service's: it goes to
	// the folder by name).
	let mut app = window(&dir);
	view::files::set_open(&mut app, true);
	app.render();
	let host = attach(&mut app, &dir, &server);
	let pane = app.session.focus_id().expect("the host's shell");
	run_and_report_dir(&mut app, pane, &format!("cd '{}'", home.display()));
	let names = view_until(&mut app, "the host's folder in the Files pane", |app| {
		let root = app
			.session
			.files
			.root()
			.filter(|r| r.key.host == host && r.key.path == home && r.loaded())?;
		let tree = &root.tree;
		Some(
			tree
				.kids(tree.root())
				.iter()
				.map(|&k| tree.name_str(k).into_owned())
				.collect::<Vec<_>>(),
		)
	});
	assert!(names.iter().any(|n| n == "notes.txt"), "the host's folder: {names:?}");
	assert!(view::files::shows(&app), "the pane shows");
}

#[test]
fn a_git_block_opened_in_a_remote_window_reads_the_hosts_repository_through_its_daemon() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let (server, home) = serve_home(&dir);
	let repo = home.join("repo");
	std::fs::create_dir_all(&repo).expect("mkdir");
	for args in [&["init", "-q"][..], &[
		"-c",
		"user.name=t",
		"-c",
		"user.email=t@t",
		"commit",
		"-q",
		"--allow-empty",
		"-m",
		"first",
	]] {
		let status = Command::new("git")
			.args(args)
			.current_dir(&repo)
			.status()
			.expect("git runs");
		assert!(status.success(), "git {args:?}");
	}

	let mut app = window(&dir);
	let host = attach(&mut app, &dir, &server);
	let pane = app.session.focus_id().expect("the host's shell");
	run_and_report_dir(&mut app, pane, &format!("cd '{}'", repo.display()));
	view_until(&mut app, "the shell in the repository", |app| {
		app.session
			.pane(pane)
			.filter(|p| p.dir.path == repo)
			.map(|_| ())
	});

	// New git block, as the palette and its shortcut run it.
	view::git::open(&mut app);
	let block = app.session.focus_id().expect("the git block");
	assert!(app.session.pane(block).and_then(|p| p.git()).is_some(), "a git block has focus");
	assert_eq!(host_of(block), host, "the block is the host's");
	let commits = view_until(&mut app, "the host's history in the block", |app| {
		let root = view::git::root(app, block)?;
		let repo = view::git::repo(app, block)?;
		Some((root, repo.snap.commits.len())).filter(|(_, n)| *n > 0)
	});
	assert_eq!(commits.0.host, host);
	assert_eq!(commits.0.root, repo, "its worktree root there");
	assert_eq!(commits.1, 1, "one commit");
	assert!(app.session.repos.linked(host), "read through the host's daemon");
}

#[test]
fn a_task_manager_block_in_a_remote_window_lists_and_signals_the_hosts_processes() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let (server, _home) = serve_home(&dir);

	let mut app = window(&dir);
	let host = attach(&mut app, &dir, &server);
	view::procs::open(&mut app);
	let block = app.session.focus_id().expect("the task-manager block");
	assert_eq!(host_of(block), host, "the block is the host's");
	view_until(&mut app, "the host's processes in the block", |app| {
		let state = view::procs::state(app);
		(state["blocks"][0]["sampled"] == true && state["blocks"][0]["rows"].as_u64() > Some(0))
			.then_some(())
	});
	// The host's daemon sampled them: this machine's sampler never ran.
	assert!(app.procs.latest_snapshot(hosts::LOCAL).is_none(), "sampled here");

	// Quit goes to the host, which ends the process there.
	let mut sleeper = Command::new("sleep")
		.arg("60")
		.spawn()
		.expect("sleep starts");
	// Named as the host sampled it, birth and all: a bare id is refused.
	let pid = sleeper.id();
	let target = view_until(&mut app, "the host sampling the process", |app| {
		app.procs.latest_snapshot(host).and_then(|s| {
			s.procs
				.iter()
				.find(|p| p.pid == pid)
				.map(view::procs::Target::of)
		})
	});
	view::procs::signal(&mut app, host, vec![target], stencil_os::process::Signal::Terminate);
	view_until(&mut app, "the host ending the process", |_| {
		sleeper.try_wait().expect("waits").map(|_| ())
	});
}

/// `tern remote install --prefix ROOT --state-dir STATE --allow USER`: the
/// state directory as installed under the prefix, and the host key's
/// fingerprint install printed.
fn install(root: &Path, state: &Path, allow: &str) -> (PathBuf, String) {
	let out = Command::new(checkout::tern())
		.args(["remote", "install", "--prefix"])
		.arg(root)
		.arg("--state-dir")
		.arg(state)
		.args(["--allow", allow])
		.stdin(Stdio::null())
		.output()
		.expect("install runs");
	let stdout = String::from_utf8_lossy(&out.stdout);
	assert!(out.status.success(), "{stdout}{}", String::from_utf8_lossy(&out.stderr));
	let fingerprint = stdout
		.lines()
		.find_map(|l| l.strip_prefix("host key "))
		.and_then(|l| l.split_whitespace().next())
		.unwrap_or_else(|| panic!("install names the host key: {stdout}"))
		.to_owned();
	(root.join(state.strip_prefix("/").expect("absolute")), fingerprint)
}

#[test]
fn a_host_whose_udp_never_answers_is_unreachable_naming_the_way_tried_and_the_wait() {
	let (_tmp, dir) = scratch();
	key(&dir.join("id_me"));
	// A socket that swallows every packet, like a network that drops UDP.
	let silent = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
	let addr = silent.local_addr().expect("addr");
	let spec = HostSpec { host: String::from("127.0.0.1"), port: addr.port(), user: None };
	let opts = Options { timeout: Duration::from_millis(60), ..options(&dir, &dir.join("id_me")) };
	match connect_with(&spec, &opts) {
		Err(ConnectError::Unreachable(Unreachable { ways, timeout: Some(waited), .. })) => {
			assert_eq!((ways, waited), (vec![Way::Udp(addr)], opts.timeout));
		},
		other => panic!("a silent host got {other:?}"),
	}
	drop(silent);
}

/// What a reconnect attempt sent while the app was away went nowhere: the
/// app coming back to the front starts a fresh one instead of waiting for it.
#[test]
fn the_app_back_in_front_replaces_an_attempt_in_flight() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let server = serve(&dir, 0);
	let spec = pinned(&dir, &server, None);
	let (client, _) = connect_with(&spec, &options(&dir, &dir.join("id_me"))).expect("logs in");
	let first_attempt =
		|u: &Update| matches!(u, Update::Link(LinkState::Reconnecting { attempt: 1, .. }));
	let port = server.port;
	drop(server);
	// A socket in the host's place that swallows every packet, like the
	// network of an app that left the front.
	let silent = std::net::UdpSocket::bind(("127.0.0.1", port)).expect("bind");
	client.check_link();
	wait_update(&client, "the link noticing", first_attempt);
	// Reconnecting is announced before the backoff. Wait for the handshake's
	// long header, ignoring short headers from the old connection.
	silent.set_read_timeout(Some(WAIT)).expect("read timeout");
	let mut header = [0];
	loop {
		let (len, _) = silent.recv_from(&mut header).expect("a handshake packet");
		if len != 0 && header[0] & 0x80 != 0 {
			break;
		}
	}
	let back = Instant::now();
	client.check_link();
	wait_update(&client, "a fresh attempt", first_attempt);
	// Left alone, the first attempt waits four seconds for an answer.
	assert!(back.elapsed() < Duration::from_secs(2), "it came after {:?}", back.elapsed());
	client.detach();
	drop(silent);
}

#[test]
fn a_host_saved_where_nothing_answers_logs_in_by_another_way_pinned_to_its_key() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let server = serve(&dir, 0);
	// Saved where a socket swallows every packet, like an address whose
	// network went away; the host's key is pinned there and, by the next
	// line, at its real port too.
	let silent = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
	let port = silent.local_addr().expect("addr").port();
	let spec = HostSpec { host: String::from("127.0.0.1"), port, user: None };
	KnownHosts::at(dir.join("known_hosts"))
		.trust(&spec.authority(), &server.fingerprint)
		.expect("pin");
	pinned(&dir, &server, None);
	let (client, welcome) =
		connect_with(&spec, &options(&dir, &dir.join("id_me"))).expect("logs in the other way");
	assert_eq!(welcome.identity.acting().method, Method::SshKey);
	assert_eq!(server.logged_in(1), 1, "one login, over the way that answered");
	client.detach();
	drop(silent);
}

#[test]
fn the_devices_own_key_logs_in_without_an_agent_or_key_files() {
	let (_tmp, dir) = scratch();
	// Whatever the agent and `~/.ssh` hold, the host authorizes only the
	// device key: the login below proves it is offered and signs.
	let device = key(&dir.join("id_device"));
	tern::device::import(&stencil_secrets::secrets(), &dir.join("id_device"))
		.expect("the device key");
	std::fs::remove_file(dir.join("id_device")).expect("no key file left");
	authorize(&dir, &[&device]);
	let server = serve(&dir, 0);
	let spec = pinned(&dir, &server, None);
	let opts = Options { auth: Auth::Auto, ..options(&dir, &dir.join("none")) };
	let (client, welcome) = connect_with(&spec, &opts).expect("the device key logs in");
	let hop = welcome.identity.acting();
	assert_eq!(hop.method, Method::SshKey);
	let fingerprint = device.public().fingerprint();
	assert!(hop.principal.starts_with(&fingerprint), "the device key is the identity: {hop:?}");
	client.detach();
}

/// A UDP path to a service that can lose every packet, either way.
struct Outage {
	/// Where clients dial it.
	port: u16,
	/// What it drops.
	gate: Arc<Gate>,
}

/// What an [`Outage`] drops.
#[derive(Default)]
struct Gate {
	/// Packets to the service.
	up:   AtomicBool,
	/// Packets to the client.
	down: AtomicBool,
	/// The path is gone: its threads end.
	gone: AtomicBool,
}

impl Outage {
	/// A working path to the service on localhost's `port`.
	fn to(port: u16) -> Self {
		let front = Arc::new(Self::socket());
		let gate = Arc::new(Gate::default());
		let path =
			Self { port: front.local_addr().expect("address").port(), gate: Arc::clone(&gate) };
		stencil_thread::Builder::new("outage-up", stencil_thread::Qos::User)
			.spawn(move || {
				// A client that moves to a fresh socket reaches the service
				// from another address too.
				let mut backs: Vec<(std::net::SocketAddr, Arc<std::net::UdpSocket>)> = Vec::new();
				let mut packet = [0; 1 << 16];
				while !gate.gone.load(Ordering::SeqCst) {
					let Ok((len, client)) = front.recv_from(&mut packet) else {
						continue;
					};
					if gate.up.load(Ordering::SeqCst) {
						continue;
					}
					let known = backs.iter().position(|(from, _)| *from == client);
					let at = known.unwrap_or_else(|| {
						let back = Arc::new(Self::socket());
						back.connect(("127.0.0.1", port)).expect("connect");
						Self::answer(client, Arc::clone(&back), Arc::clone(&front), Arc::clone(&gate));
						backs.push((client, back));
						backs.len() - 1
					});
					let _ = backs[at].1.send(&packet[..len]);
				}
			})
			.expect("spawn");
		path
	}

	/// Carries what the service answers on `back` to `client`.
	fn answer(
		client: std::net::SocketAddr,
		back: Arc<std::net::UdpSocket>,
		front: Arc<std::net::UdpSocket>,
		gate: Arc<Gate>,
	) {
		stencil_thread::Builder::new("outage-down", stencil_thread::Qos::User)
			.spawn(move || {
				let mut packet = [0; 1 << 16];
				while !gate.gone.load(Ordering::SeqCst) {
					if let Ok(len) = back.recv(&mut packet)
						&& !gate.down.load(Ordering::SeqCst)
					{
						let _ = front.send_to(&packet[..len], client);
					}
				}
			})
			.expect("spawn");
	}

	/// A loopback socket whose reads give up often enough to notice the
	/// path is gone.
	fn socket() -> std::net::UdpSocket {
		let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
		socket
			.set_read_timeout(Some(Duration::from_millis(50)))
			.expect("a timeout");
		socket
	}

	/// Drops every packet to the service (`up`) and to the client (`down`)
	/// from now on.
	fn lose(&self, up: bool, down: bool) {
		self.gate.up.store(up, Ordering::SeqCst);
		self.gate.down.store(down, Ordering::SeqCst);
	}
}

impl Drop for Outage {
	fn drop(&mut self) {
		self.gate.gone.store(true, Ordering::SeqCst);
	}
}

/// Types `a` into a plugin's block on a host, `b` as an outage begins (one
/// that spares the packets to the host when `heard`), `c` once the link
/// stalled, `d` while it reconnects and `e` once it is back; returns all
/// the plugin's service heard.
fn typed_through_an_outage(heard: bool) -> String {
	use tern_plugins::replica::{Frame, UiEvent, UiInput};

	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let plugin = dir.join("server/plugins/field");
	std::fs::create_dir_all(&plugin).expect("the plugin's directory");
	for (file, text) in [
		(
			"plugin.toml",
			"schema = 1\nid = 'field'\nname = 'Field'\nversion = '1'\nservice = \
			 'host.luau'\n[ui.main]\nentry = 'ui.luau'\n[[blocks]]\nid = 'field'\ntitle = 'Field'\n",
		),
		(
			"host.luau",
			"tern.block.define('field', { init = function() return { log = '' } end, model = \
			 function(s) return s.log end, event = function(s, ev) s.log ..= ev.value end })",
		),
		("ui.luau", "return { mount = function(ui) ui.el('field', '', 'textarea') end }"),
	] {
		std::fs::write(plugin.join(file), text).expect("a plugin file");
	}
	let server = serve(&dir, 0);
	let path = Outage::to(server.port);
	let spec = HostSpec { host: String::from("127.0.0.1"), port: path.port, user: None };
	KnownHosts::at(dir.join("known_hosts"))
		.trust(&spec.authority(), &server.fingerprint)
		.expect("pin");
	let (client, welcome) =
		connect_with(&spec, &options(&dir, &dir.join("id_me"))).expect("logs in");
	let pane = welcome.ids + 1;
	let launch = PluginLaunch { kind: String::from("field.field"), args: Vec::new(), state: None };
	let _term =
		client.spawn(Spawn { plugin: Some(launch), ..spawn(pane, &dir, "", &[]) }, Config::default());

	// The block's first frame whose text ends in `last`, and that text.
	let shown = |last: &str| {
		let deadline = Instant::now() + WAIT;
		loop {
			let frame = client.updates().into_iter().find_map(|update| {
				let Update::UiFrame { packet, .. } = update else {
					return None;
				};
				let frame = Frame::decode(&packet).expect("a frame");
				let text = frame.data.as_str()?.to_owned();
				text.ends_with(last).then_some((frame.epoch, text))
			});
			if let Some(frame) = frame {
				return frame;
			}
			assert!(Instant::now() < deadline, "the block never showed {last:?}");
			thread::sleep(Duration::from_millis(20));
		}
	};
	let (epoch, _) = shown("");
	let type_in = |text: &str| {
		client
			.plugin_ui_input(pane, UiInput::new(epoch, false, UiEvent::named("field", "input", text)));
	};
	type_in("a");
	shown("a");
	path.lose(!heard, true);
	type_in("b");
	wait_update(&client, "the link stalling", |u| *u == Update::Link(LinkState::Stalled));
	type_in("c");
	wait_update(&client, "the link reconnecting", |u| {
		matches!(u, Update::Link(LinkState::Reconnecting { .. }))
	});
	type_in("d");
	path.lose(false, false);
	wait_update(&client, "the link coming back", |u| *u == Update::Link(LinkState::Connected));
	type_in("e");
	let (_, text) = shown("e");
	client.detach();
	text
}

#[test]
fn what_is_typed_into_a_plugin_block_during_an_outage_reaches_the_host_after_the_reconnect() {
	assert_eq!(typed_through_an_outage(false), "abcde");
}

#[test]
fn what_the_host_heard_of_a_plugin_block_before_an_outage_is_not_heard_twice() {
	assert_eq!(typed_through_an_outage(true), "abcde");
}

/// Setup saves a machine under the spec it found, often not the one typed:
/// once that connects, the saved host that failed is not a second entry for
/// the machine, whether the dialog still shows or Esc closed it.
#[test]
fn a_host_set_up_over_ssh_replaces_the_saved_one_that_failed_once_it_connects() {
	use tern::{
		daemon::remote::{SetupDone, SetupEvent},
		session::hosts::HostState,
		view::hosts as dialog,
	};

	use crate::cancel_add_host::{fail_and_set_up, press_escape, saved};

	let Some(config) = crate::cancel_add_host::profile(true) else {
		return;
	};
	let (_tmp, dir) = scratch();
	let device = key(&dir.join("id_device"));
	tern::device::import(&stencil_secrets::secrets(), &dir.join("id_device"))
		.expect("the device key");
	authorize(&dir, &[&device]);
	let server = serve(&dir, 0);
	let spec = pinned(&config, &server, None);
	// The setup the button starts gets nowhere: the test plays its news.
	let ssh = config.join("ssh");
	std::fs::write(&ssh, "#!/bin/sh\nexit 255\n").expect("an ssh");
	std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).expect("chmod");

	for escape in [false, true] {
		std::fs::write(config.join("hosts"), "devbox\n").expect("a hosts file");
		let mut app = Tern::new(Session::new(Settings::default(), dir.clone(), false));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.session.set_wake(stencil_thread::Wake::Noop);
		fail_and_set_up(&mut app, "devbox");
		let done = SetupDone { spec: spec.clone(), name: String::from("devbox") };
		dialog::setup_events(&mut app, vec![SetupEvent::Done(done)]);
		assert_eq!(saved(), [String::from("devbox"), spec.to_string()], "not connected yet");
		if escape {
			press_escape(&mut app);
			assert!(!dialog::dialog_open(&app), "Esc closed the dialog");
		}
		view_until(&mut app, "the host set up to connect", |app| {
			app.session
				.hosts()
				.iter()
				.any(|h| h.address() == spec.to_string() && h.link.state == HostState::Connected)
				.then_some(())
		});
		assert_eq!(saved(), [spec.to_string()], "one entry for the machine (Esc: {escape})");
	}
}

/// The threads connecting to a host right now. One ends after it left its
/// result for the window.
#[cfg(target_os = "linux")]
fn attempts() -> Vec<std::ffi::OsString> {
	std::fs::read_dir("/proc/self/task")
		.expect("the threads")
		.flatten()
		.filter(|task| {
			std::fs::read_to_string(task.path().join("comm")).is_ok_and(|n| n.trim() == "tern-connect")
		})
		.map(|task| task.file_name())
		.collect()
}

/// Asks `probe` until it finds something.
#[cfg(target_os = "linux")]
fn until<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
	let deadline = Instant::now() + WAIT;
	loop {
		if let Some(found) = probe() {
			return found;
		}
		assert!(Instant::now() < deadline, "waited for {what}");
		thread::sleep(Duration::from_millis(5));
	}
}

/// Holds back what a client sends `server` until released, so that a
/// connection attempt ends when the test wants it to.
#[cfg(target_os = "linux")]
struct Holdback {
	/// Where the client connects to.
	port:      u16,
	/// Lets everything through from now on.
	release:   flume::Sender<()>,
	/// The server's first reply reached the client's socket.
	forwarded: flume::Receiver<()>,
}

#[cfg(target_os = "linux")]
impl Holdback {
	fn before(server: &Server) -> Self {
		let front = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").expect("a port"));
		let back = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").expect("a port"));
		back
			.connect(("127.0.0.1", server.port))
			.expect("the server");
		let port = front.local_addr().expect("its address").port();
		let (release, released) = flume::bounded(1);
		let (reply, forwarded) = flume::bounded(1);
		stencil_thread::Builder::new("gate", stencil_thread::Qos::User)
			.spawn(move || {
				// The system keeps what arrives meanwhile.
				if released.recv().is_err() {
					return;
				}
				let mut packet = vec![0; 65536];
				let (len, client) = front.recv_from(&mut packet).expect("a packet");
				let _ = back.send(&packet[..len]);
				let (answers, to) = (Arc::clone(&back), Arc::clone(&front));
				stencil_thread::Builder::new("gate-back", stencil_thread::Qos::User)
					.spawn(move || {
						let mut packet = vec![0; 65536];
						let mut first = Some(reply);
						while let Ok(len) = answers.recv(&mut packet) {
							if to.send_to(&packet[..len], client).is_ok()
								&& let Some(reply) = first.take()
							{
								let _ = reply.send(());
							}
						}
					})
					.expect("spawn");
				while let Ok((len, _)) = front.recv_from(&mut packet) {
					let _ = back.send(&packet[..len]);
				}
			})
			.expect("spawn");
		Self { port, release, forwarded }
	}
}

/// Gives up on a first address, by Cancel or (`replace`) by connecting to
/// others in the same dialog, and connects to one that never answers, which
/// takes the first one's place in the window. Only then does the first
/// machine answer: its key is not known yet, or (`pinned`) it logs in.
/// Nothing of that may show at the address connected to now.
#[cfg(target_os = "linux")]
fn answer_after_giving_up(replace: bool, pinned: bool) {
	use stencil_ui::Key;
	use tern::{session::hosts::HostState, view::hosts as dialog};

	use crate::cancel_add_host::{press, press_escape, saved};

	let Some(config) = crate::cancel_add_host::profile(true) else {
		return;
	};
	if !pinned {
		stencil_trace::init(stencil_trace::Config::new("tern", "test").without_file());
	}
	let (_tmp, dir) = scratch();
	let device = key(&dir.join("id_device"));
	tern::device::import(&stencil_secrets::secrets(), &dir.join("id_device"))
		.expect("the device key");
	authorize(&dir, &[&device]);
	let server = serve(&dir, 0);
	let gate = Holdback::before(&server);
	if pinned {
		KnownHosts::at(config.join("known_hosts"))
			.trust(&format!("127.0.0.1:{}", gate.port), &server.fingerprint)
			.expect("pin");
	}
	let mut app = Tern::new(Session::new(Settings::default(), dir, false));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let silent: Vec<_> = (0..2)
		.map(|_| std::net::UdpSocket::bind("127.0.0.1:0").expect("a port"))
		.collect();
	let quiet = |i: usize| silent[i].local_addr().expect("its address").to_string();
	let connect = |app: &mut Tern, address: &str| {
		if dialog::dialog_open(app) {
			let field = app.ui.query_all(".tn-hd input").expect("a selector")[0];
			app.ui.set_input_value(field, address);
		} else {
			dialog::open_dialog(app, address);
		}
		press(app, Key::Enter);
		app.session
			.hosts()
			.iter()
			.find(|h| h.address() == address)
			.expect("the address is being connected to")
			.id
	};
	let first = connect(&mut app, &format!("127.0.0.1:{}", gate.port));
	let attempt = until("the first attempt to start", || attempts().pop());
	if replace {
		connect(&mut app, &quiet(1));
	} else {
		press_escape(&mut app);
	}
	assert!(app.session.host(first).is_none(), "the first address is given up");
	let now = connect(&mut app, &quiet(0));
	assert_eq!(now, first, "the last address takes the first one's place");

	gate.release.send(()).expect("the gate");
	gate
		.forwarded
		.recv_timeout(WAIT)
		.expect("a reply went through the gate");
	until("the first attempt to end", || (!attempts().contains(&attempt)).then_some(()));
	app.poll();
	app.render();
	if pinned {
		assert_eq!(server.logged_in(1), 1, "the late attempt logged in");
	} else {
		assert!(
			stencil_trace::ring::recent(0).iter().any(|event| {
				event
					.fields
					.iter()
					.any(|(key, value)| *key == "fingerprint" && value == &server.fingerprint)
			}),
			"the late attempt returned the server's untrusted key"
		);
	}
	assert_eq!(
		app.session.host(now).expect("the host").link.state,
		HostState::Connecting,
		"only {} may answer for itself",
		quiet(0)
	);
	assert!(dialog::dialog_open(&app), "the dialog still waits");
	assert!(saved().is_empty(), "nothing connected, so nothing is saved");
}

#[test]
#[cfg(target_os = "linux")]
fn a_canceled_host_that_logs_in_late_is_not_taken_for_the_next_address() {
	answer_after_giving_up(false, true);
}

#[test]
#[cfg(target_os = "linux")]
fn a_canceled_hosts_key_is_not_asked_about_for_the_next_address() {
	answer_after_giving_up(false, false);
}

#[test]
#[cfg(target_os = "linux")]
fn a_replaced_address_that_logs_in_late_is_not_taken_for_a_later_one() {
	answer_after_giving_up(true, true);
}

/// The system service as root, for real (ignored by default: it needs
/// root), where Tern keeps `utmpx` records.
#[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
mod system {
	use std::os::unix::fs::{OpenOptionsExt as _, chown};

	use stencil_os::user::Account;

	use super::*;

	/// Undoes what the test changed outside its temporary directory, last
	/// change first.
	#[derive(Default)]
	struct Undo {
		/// The steps, in the order the changes were made.
		steps: Vec<Box<dyn FnOnce()>>,
	}

	impl Undo {
		/// Runs `undo` when dropped.
		fn push(&mut self, undo: impl FnOnce() + 'static) {
			self.steps.push(Box::new(undo));
		}
	}

	impl Drop for Undo {
		fn drop(&mut self) {
			while let Some(undo) = self.steps.pop() {
				undo();
			}
		}
	}

	/// A NUL-padded `utmpx` field as text.
	fn field(chars: &[libc::c_char]) -> String {
		let bytes: Vec<u8> = chars
			.iter()
			.map(|c| c.to_ne_bytes()[0])
			.take_while(|&b| b != 0)
			.collect();
		String::from_utf8_lossy(&bytes).into_owned()
	}

	/// A `utmpx` record of a Tern login.
	#[derive(Clone, Debug, PartialEq, Eq)]
	struct Record {
		/// `tern/<pid>`.
		line: String,
		/// `USER_PROCESS` while logged in, `DEAD_PROCESS` after.
		kind: libc::c_short,
		/// Who (empty once dead).
		user: String,
		/// The login helper.
		pid:  libc::pid_t,
	}

	/// Every `utmpx` record on a `tern/…` line.
	fn tern_records() -> Vec<Record> {
		let mut out = Vec::new();
		// SAFETY: the utmpx calls are paired; each record is copied out
		// before the next call.
		unsafe {
			libc::setutxent();
			loop {
				let entry = libc::getutxent();
				if entry.is_null() {
					break;
				}
				let entry = &*entry;
				let line = field(&entry.ut_line);
				if line.starts_with("tern/") {
					out.push(Record {
						line,
						kind: entry.ut_type,
						user: field(&entry.ut_user),
						pid: entry.ut_pid,
					});
				}
			}
			libc::endutxent();
		}
		out
	}

	/// Adds `line` to `account`'s own `~/.ssh/authorized_keys` (which is
	/// what the system service reads), creating what is missing as theirs;
	/// `undo` puts everything back.
	fn authorize_for_real(account: &Account, line: &str, undo: &mut Undo) {
		let ssh = account.home.join(".ssh");
		if !ssh.exists() {
			std::fs::create_dir(&ssh).expect("mkdir ~/.ssh");
			std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).expect("chmod");
			chown(&ssh, Some(account.uid), Some(account.gid)).expect("chown ~/.ssh");
			let dir = ssh.clone();
			undo.push(move || {
				let _ = std::fs::remove_dir(&dir);
			});
		}
		let path = ssh.join("authorized_keys");
		if let Ok(before) = std::fs::read(&path) {
			let mut text = before.clone();
			if !text.is_empty() && !text.ends_with(b"\n") {
				text.push(b'\n');
			}
			text.extend_from_slice(line.as_bytes());
			std::fs::write(&path, text).expect("add the key");
			undo.push(move || {
				let _ = std::fs::write(&path, before);
			});
		} else {
			std::fs::OpenOptions::new()
				.write(true)
				.create_new(true)
				.mode(0o600)
				.open(&path)
				.and_then(|mut f| f.write_all(line.as_bytes()))
				.expect("authorized_keys");
			chown(&path, Some(account.uid), Some(account.gid)).expect("chown authorized_keys");
			undo.push(move || {
				let _ = std::fs::remove_file(&path);
			});
		}
	}

	/// Puts `from` at `to` unless something is there; `undo` removes it.
	fn place(from: &Path, to: &Path, undo: &mut Undo) {
		if to.exists() {
			return;
		}
		std::fs::copy(from, to).unwrap_or_else(|e| panic!("{}: {e}", to.display()));
		let to = to.to_path_buf();
		undo.push(move || {
			let _ = std::fs::remove_file(&to);
		});
	}

	/// Waits until `records` (read afresh each time) satisfy `done`.
	fn wait_records(what: &str, done: impl Fn(&[Record]) -> bool) -> Vec<Record> {
		let deadline = Instant::now() + WAIT;
		loop {
			let records = tern_records();
			if done(&records) {
				return records;
			}
			assert!(Instant::now() < deadline, "waited for {what}; utmpx has {records:?}");
			thread::sleep(Duration::from_millis(50));
		}
	}

	/// `tern remote install --allow USER` into a temporary prefix and state
	/// directory, `tern remote serve` in system mode on loopback with that
	/// state directory (its policy and host key), and a login with a
	/// throwaway key as the user who ran sudo: the
	/// login shows in `utmpx` while it lasts and is marked dead after, the
	/// user's daemon runs as the user, and a pane with no program runs the
	/// account's login shell.
	///
	/// It changes the machine for its duration, and puts everything back:
	/// the key goes into the user's own `~/.ssh/authorized_keys` (the
	/// system service reads only that) and the installed PAM profile into
	/// `/etc/pam.d/tern` when it is missing. It attaches to the user's
	/// session daemon, starting it if it
	/// is not running (a running one keeps its sessions; the test's panes
	/// are killed at the end).
	#[test]
	#[ignore = "needs root: sudo -E cargo test -p tern --test it remote:: -- --ignored"]
	fn the_system_service_logs_the_sudo_user_in_for_real() {
		if !stencil_os::user::is_root() {
			eprintln!(
				"skipped: the system service needs root; run `sudo -E cargo test -p tern --test \
				 remote -- --ignored`"
			);
			return;
		}
		let Some(user) = std::env::var("SUDO_USER")
			.ok()
			.filter(|u| !u.is_empty() && u != "root")
		else {
			eprintln!(
				"skipped: run through sudo as a regular user (SUDO_USER names whom the test logs in)"
			);
			return;
		};
		let account = Account::lookup(&user).expect("the user has a password database entry");
		let tern = checkout::tern();
		// Under /tmp (root's, sticky), not the invoking user's TMPDIR: the
		// system service takes its policy and host key only from where root
		// alone can change them.
		let tmp = tempfile::tempdir_in("/tmp").expect("tmp");
		let dir = tmp.path().canonicalize().expect("real path");
		let mut undo = Undo::default();

		// Install into a prefix: the PAM profile, the state directory with
		// the policy letting the user's own keys in, and the host key.
		let (state, _) = install(&dir.join("root"), &dir.join("state"), &user);
		let profile = dir.join("root/etc/pam.d/tern");
		assert!(state.join("access.toml").is_file() && profile.is_file(), "policy and PAM profile");
		place(&profile, Path::new("/etc/pam.d/tern"), &mut undo);

		// A throwaway key in the user's authorized_keys.
		let me = key(&dir.join("id_me"));
		let line = format!("{} tern-system-test\n", me.public().to_openssh());
		authorize_for_real(&account, &line, &mut undo);

		let server = launch(
			Command::new(tern)
				.args(["remote", "serve", "--listen", "127.0.0.1:0", "--relay", "none", "--state-dir"])
				.arg(&state),
		);
		let spec = pinned(&dir, &server, Some(user.as_str()));
		let before = tern_records();
		let (client, welcome) =
			connect_with(&spec, &options(&dir, &dir.join("id_me"))).expect("logs in as the user");
		let hop = welcome.identity.acting();
		assert_eq!((hop.method, hop.user.as_str()), (Method::SshKey, user.as_str()));

		// `who` lists the login: a USER_PROCESS record on `tern/<helper pid>`.
		let records = wait_records("the login's record", |records| {
			records
				.iter()
				.any(|r| r.kind == libc::USER_PROCESS && r.user == user && !before.contains(r))
		});
		let login = records
			.into_iter()
			.find(|r| r.kind == libc::USER_PROCESS && r.user == user && !before.contains(r))
			.expect("the login's record");
		assert_eq!(login.line, format!("tern/{}", login.pid), "the line names the login helper");

		// The daemon (so every pane) runs as the user, and a pane with no
		// program is the account's login shell.
		let home = Path::new("~");
		let (probe, shell) = (welcome.ids + 1, welcome.ids + 2);
		let whose = spawn(probe, home, "/bin/sh", &["-c", "echo \"uid=$(id -u)\""]);
		let mut ids = client.spawn(whose, Config::default());
		wait_for(&mut ids, "the pane's uid", |t| t.contains(&format!("uid={}", account.uid)));
		let mut sh = client.spawn(spawn(shell, home, "", &[]), Config::default());
		sh.write(b"echo \"[$0]\"\r");
		let name = account
			.shell
			.as_deref()
			.and_then(Path::file_name)
			.expect("a shell")
			.to_string_lossy()
			.into_owned();
		wait_for(&mut sh, "the account's login shell", |t| t.contains(&format!("{name}]")));

		// Leaving ends the login: its record is marked dead.
		client.kill(probe);
		client.kill(shell);
		client.detach();
		wait_records("the login's record marked dead", |records| {
			records
				.iter()
				.filter(|r| r.line == login.line)
				.all(|r| r.kind == libc::DEAD_PROCESS)
				&& records.iter().any(|r| r.line == login.line)
		});
		drop(server);
	}
}

/// The host half of the served account's `kata` plugin: a widget counting
/// held runs, kept on the host alone, that the `kata-hold` command line
/// makes the host's worker hold one more of a moment later, from a timer
/// (no `cx` reaches a window there).
const KATA: &str = r#"local tern = require("tern")
local held = 0
tern.chrome.widget("held", {
	name = "Held runs",
	description = "Runs waiting for you",
	render = function()
		return { text = held .. " held", tone = if held > 0 then "accent" else "muted" }
	end,
})
tern.on("command_started", function(ev)
	if ev.line == "kata-hold" then
		tern.timer(50, function()
			held += 1
			tern.chrome.refresh()
		end)
	end
end)
"#;

#[test]
fn a_host_halfs_widget_shows_in_a_remote_windows_bar_and_follows_the_host() {
	let (_tmp, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let plugin = dir.join("server/plugins/kata");
	std::fs::create_dir_all(&plugin).expect("the plugin's directory");
	let manifest = "schema = 1\nid = \"kata\"\nname = \"Kata\"\nversion = \"1\"\nhost = \
	                \"host.luau\"\nwidget_styles = [\"widget.css\"]\n";
	std::fs::write(plugin.join("plugin.toml"), manifest).expect("a manifest");
	std::fs::write(plugin.join("host.luau"), KATA).expect("a host entry");
	std::fs::write(plugin.join("widget.css"), ".wg-v { background-color: red }").unwrap();
	let (server, _home) = serve_home(&dir);

	let settings =
		Settings { widgets: vec![tern::widgets::Placed::new("kata/held")], ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, dir.clone(), true));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let host = attach(&mut app, &dir, &server);
	assert_ne!(host, hosts::LOCAL, "a remote window");
	let bar = |app: &Tern| {
		let widget = app
			.ui
			.query_all("#widgetbar .wg[data-widget='kata/held']")
			.expect("a selector");
		widget.first().map(|&w| app.ui.text_content(w))
	};
	view_until(&mut app, "the host's widget in the bar", |app| {
		bar(app).filter(|text| text.contains("0 held"))
	});
	let decl = tern::plugins::widgets(&app)
		.into_iter()
		.find(|d| d.plugin == "kata" && d.id == "held")
		.expect("offered to the bar's editor");
	assert_eq!((decl.plugin_name.as_str(), decl.name.as_str()), ("Kata", "Held runs"));

	let pane = app.session.focus_id().expect("the host's shell");
	type_into(&mut app.session, pane, "printf '\\033]133;C;cmdline=kata-hold\\007'\r");
	view_until(&mut app, "the widget after the host held a run", |app| {
		bar(app).filter(|text| text.contains("1 held"))
	});
	let render = tern::plugins::widget(&app, "kata", "held", None).expect("a view");
	assert_eq!(render.view.tone.as_deref(), Some("accent"));
	app.ui.update(0.0);
	let label = app
		.ui
		.query_all("#widgetbar [data-widget='kata/held'] .wg-v")
		.unwrap()[0];
	assert_eq!(
		app.ui
			.node(label)
			.style()
			.computed
			.color(stencil_ui::css::Property::BackgroundColor),
		stencil_ui::color::Rgba::from_u32(0xff0000),
		"the live renderer gets its stylesheet from the daemon",
	);
}

#[test]
fn switch_host_uses_the_keyboard_for_saved_and_attached_hosts() {
	use stencil_ui::{InputEvent, Key, Modifiers};
	use tern::view::commands::Command as Action;

	const FIXTURE: &str = "TERN_TEST_SWITCH_HOST_FIXTURE";
	let Some(root) = std::env::var_os(FIXTURE).map(PathBuf::from) else {
		// Keep the real hosts file private to the child process.
		let root = tempfile::tempdir().expect("a private config directory");
		std::fs::write(
			root.path().join("hosts"),
			"me@devbox\n127.0.0.1:1\tBuild runner\n127.0.0.1:2\tStaging runner\n",
		)
		.expect("a hosts file");
		let output = Command::new(std::env::current_exe().expect("the test binary"))
			.args(["--exact", "remote::switch_host_uses_the_keyboard_for_saved_and_attached_hosts"])
			.env(FIXTURE, root.path())
			.env(tern::settings::CONFIG_DIR_ENV, root.path())
			.output()
			.expect("run in a private profile");
		assert!(
			output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
			"{}\n{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr)
		);
		return;
	};

	let settings = Settings { reconnect_hosts: false, ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, root, false));
	app.ui.set_viewport(1280.0, 800.0, 1.0);
	let local = app.session.space;
	let devbox = app
		.session
		.stage_host("me@devbox")
		.expect("an attached host");
	let work = app.session.new_space_on(devbox, Some(String::from("Work")));
	app.session.switch_space(local);

	let choose = |app: &mut Tern, name: &str| {
		let now = app.ui.now;
		Action::SwitchHost.run(app);
		app.ui.handle_input(InputEvent::Text(name.into()));
		stencil_window::update(app, now);
		app.ui.handle_input(InputEvent::KeyDown {
			key:      Key::Enter,
			mods:     Modifiers::default(),
			repeat:   false,
			physical: Default::default(),
		});
		stencil_window::update(app, now);
	};
	choose(&mut app, "devbox");
	assert_eq!(app.session.space, work, "attached hosts still switch sessions");

	app.session.switch_space(local);
	choose(&mut app, "build runner");
	let added = |address| app.session.hosts().iter().any(|h| h.address() == address);
	assert!(added("127.0.0.1:1"), "Enter connects the matching saved host");
	assert!(!added("127.0.0.1:2"), "unselected hosts stay disconnected");
	assert!(!app.session.settings.reconnect_hosts);
}

#[test]
fn phone_renames_connected_and_saved_hosts_sharing_an_ip_without_reconnecting() {
	use stencil_ui::{InputEvent, Key, Modifiers, NodeId, Pointer, PointerButton, PointerType};
	use stencil_window::App as _;
	use tern::{daemon::remote, session::hosts::HostState, settings};

	// The hosts store uses process-wide configuration. Give just this test a
	// private directory, even when libtest runs its siblings concurrently.
	const CHILD_DIR: &str = "TERN_TEST_PHONE_RENAME_DIR";
	let Some(dir) = std::env::var_os(CHILD_DIR) else {
		let (_tmp, dir) = scratch();
		let status = Command::new(std::env::current_exe().expect("the test binary"))
			.args([
				"--exact",
				"remote::phone_renames_connected_and_saved_hosts_sharing_an_ip_without_reconnecting",
				"--nocapture",
			])
			.env(CHILD_DIR, &dir)
			.env(settings::CONFIG_DIR_ENV, dir.join("client"))
			.status()
			.expect("run phone rename in isolation");
		assert!(status.success(), "phone rename child exited with {status}");
		assert!(dir.join("client/hosts").is_file(), "child saved the hosts");
		return;
	};
	let dir = PathBuf::from(dir);
	stencil_platform::set_app_identity(Tern::identity());
	let config_dir = dir.join("client");
	std::fs::create_dir_all(&config_dir).expect("client config directory");

	// Two remote host entries sharing the same IP (10.0.0.5) on distinct ports:
	// before renaming, both default to the identical name "10.0.0.5".
	let connected_spec: HostSpec = "deploy@10.0.0.5:8376".parse().expect("connected spec");
	let saved_spec: HostSpec = "deploy@10.0.0.5:8377".parse().expect("saved spec");
	assert_eq!(connected_spec.name(), "10.0.0.5");
	assert_eq!(saved_spec.name(), "10.0.0.5");

	// Pin both host keys in client known_hosts and save both entries in `hosts`.
	let connected_fp = "SHA256:staging-pinned-host-key";
	let saved_fp = "SHA256:production-pinned-host-key";
	let known = KnownHosts::at(config_dir.join("known_hosts"));
	known
		.trust(&connected_spec.authority(), connected_fp)
		.expect("pin connected host");
	known
		.trust(&saved_spec.authority(), saved_fp)
		.expect("pin saved host");
	remote::add_host(&connected_spec).expect("save connected host");
	remote::add_host(&saved_spec).expect("save disconnected host");

	// Attach an in-process session daemon as the live connected remote host so
	// the test exercises a real attached client without depending on host OS
	// user-directory lookup.
	let socket = dir.join(DAEMON_SOCKET);
	let serve_socket = socket.clone();
	stencil_thread::Builder::new("tern-remote-rename-test", stencil_thread::Qos::User)
		.spawn(move || {
			let _ = tern::daemon::serve(&serve_socket);
		})
		.expect("spawn loopback daemon");
	let deadline = Instant::now() + WAIT;
	let (client, welcome) = loop {
		match Client::connect_to(&socket) {
			Ok(attached) => break attached,
			Err(error) if Instant::now() >= deadline => {
				panic!("loopback daemon did not answer: {error}");
			},
			Err(_) => thread::sleep(Duration::from_millis(10)),
		}
	};

	let settings =
		|| Settings { language: stencil_i18n::LanguagePref::parse("en"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings(), dir.clone(), false));
	app.ui.set_viewport(390.0, 844.0, 3.0);
	view::phone::Script::Phone(None)
		.run(&mut app)
		.expect("phone client");
	let host_id = app
		.session
		.attach_client(&connected_spec.to_string(), client, welcome)
		.expect("attaches remote host");
	app.session.set_wake(stencil_thread::Wake::Noop);
	let initial_conn = app
		.session
		.host(host_id)
		.and_then(|h| h.link.client())
		.map(|c| (c.conn_id(), c.nonce()))
		.expect("connected host has an attached daemon client");

	let pump = |app: &mut Tern, now: &mut f64| {
		for _ in 0..2 {
			*now += 100.0;
			Doc::tick(app, *now);
			stencil_window::update(app, *now);
		}
	};
	let click = |app: &mut Tern, node: NodeId, button: PointerButton, now: &mut f64| {
		let at = app.ui.rect(node).raw().center();
		let mods = Modifiers::default();
		let pointer = if button == PointerButton::Primary {
			Pointer { kind: PointerType::Touch, id: 1, pressure: 0.5, primary: true, ..Pointer::MOUSE }
		} else {
			Pointer::MOUSE
		};
		app.ui.handle_input(InputEvent::PointerDown {
			x: at.x,
			y: at.y,
			button,
			clicks: 1,
			pointer,
			mods,
		});
		if button == PointerButton::Primary {
			app.ui
				.handle_input(InputEvent::PointerUp { x: at.x, y: at.y, button, pointer, mods });
		}
		pump(app, now);
	};
	let commit_rename = |app: &mut Tern, expected_current: &str, next_name: &str, now: &mut f64| {
		assert!(view::menus::editing(app), "rename popover opened");
		// Start and settle the phSheetUp entrance (500ms) so rect_now reflects
		// the resting box even when opened directly (without a preceding click).
		pump(app, now);
		*now += 600.0;
		pump(app, now);
		let pops = app.ui.query_all(".pop.tn-rename").expect("selector");
		assert_eq!(pops.len(), 1, "one rename popover");
		let pop = pops[0];
		let check_in_bounds = |app: &Tern, label: &str| {
			let r = app.ui.rect_now(pop).raw();
			let vp = app.ui.viewport;
			assert!(
				r.w > 0.0
					&& r.h > 0.0
					&& r.x >= 0.0
					&& r.y >= 62.0
					&& r.x + r.w <= vp.w + 0.5
					&& r.y + r.h <= vp.h + 0.5
					&& (vp.h - (r.y + r.h)) <= 46.0
					&& (r.w - (vp.w - 16.0)).abs() <= 1.0,
				"{label}: rename popover {r:?} not docked at bottom of viewport {vp:?}"
			);
		};
		check_in_bounds(app, "full phone viewport");
		// Short keyboard viewport (390x470@3) keeps the popover visible on
		// screen.
		app.ui.set_viewport(390.0, 470.0, 3.0);
		pump(app, now);
		check_in_bounds(app, "keyboard phone viewport");
		app.ui.set_viewport(390.0, 844.0, 3.0);
		pump(app, now);

		let input = app
			.ui
			.query_all(".pop.tn-rename .tn-rename-in")
			.expect("selector")[0];
		assert_eq!(app.ui.focused(), Some(input), "rename input is focused");
		assert_eq!(app.ui.input_value(input), expected_current, "prefilled with current name");
		let in_settings = view::prefs::is_open(app);
		app.ui.set_input_value(input, next_name);
		app.ui.handle_input(InputEvent::KeyDown {
			key:      Key::Enter,
			mods:     Modifiers::default(),
			repeat:   false,
			physical: Default::default(),
		});
		pump(app, now);
		assert!(!view::menus::editing(app), "rename popover closed after Enter");
		if in_settings {
			assert!(
				view::prefs::has_focus(app),
				"focus returned to Settings after saving {next_name}"
			);
		}
	};
	let host_row_by_addr = |app: &Tern, selector: &str, addr: &str| -> NodeId {
		app.ui
			.query_all(selector)
			.expect("selector")
			.into_iter()
			.find(|&n| app.ui.text_content(n).contains(addr))
			.unwrap_or_else(|| panic!("no row matching {selector:?} with {addr:?}"))
	};

	let mut now = 1000.0;
	// 1. Phone Hosts list (#tn-ph-hosts): rename connected and saved
	//    disconnected hosts.
	view::phone_hosts::open(&mut app);
	pump(&mut app, &mut now);

	let conn_addr = connected_spec.to_string();
	let saved_addr = saved_spec.to_string();
	let conn_row = host_row_by_addr(&app, "#tn-ph-hosts .hp-host", &conn_addr);
	let saved_row = host_row_by_addr(&app, "#tn-ph-hosts .hp-host", &saved_addr);
	assert!(app.ui.text_content(conn_row).contains("10.0.0.5"));
	assert!(app.ui.text_content(saved_row).contains("10.0.0.5"));

	// Long-press connected host -> Rename… -> "Staging".
	click(&mut app, conn_row, PointerButton::Secondary, &mut now);
	let rename_row = app
		.ui
		.query_all(".ps-sheet.hp-menu [data-key='rename']")
		.expect("selector")[0];
	click(&mut app, rename_row, PointerButton::Primary, &mut now);
	commit_rename(&mut app, "10.0.0.5", "Staging", &mut now);

	let conn_row = host_row_by_addr(&app, "#tn-ph-hosts .hp-host", &conn_addr);
	assert!(
		app.ui.text_content(conn_row).contains("Staging"),
		"connected row updated immediately in #tn-ph-hosts: {}",
		app.ui.text_content(conn_row)
	);
	let host = app.session.host(host_id).expect("host still attached");
	assert_eq!(host.name, "Staging");
	assert_eq!(host.address(), conn_addr);
	assert_eq!(host.link.state, HostState::Connected);
	assert_eq!(
		host.link.client().map(|c| (c.conn_id(), c.nonce())),
		Some(initial_conn),
		"renaming kept the exact live connection without reconnecting"
	);

	// Long-press saved disconnected host -> verify Connect, Rename…, Forget…
	// order -> "Production".
	click(&mut app, saved_row, PointerButton::Secondary, &mut now);
	let sheet_keys: Vec<String> = app
		.ui
		.query_all(".ps-sheet.hp-menu [data-key]")
		.expect("selector")
		.into_iter()
		.filter_map(|n| match app.ui.attr(n, "data-key") {
			Some(stencil_ui::AttrValue::Str(s)) => Some(s.clone().into_owned()),
			_ => None,
		})
		.collect();
	assert_eq!(sheet_keys, ["connect", "rename", "forget"], "saved menu row order");
	let rename_row = app
		.ui
		.query_all(".ps-sheet.hp-menu [data-key='rename']")
		.expect("selector")[0];
	click(&mut app, rename_row, PointerButton::Primary, &mut now);
	commit_rename(&mut app, "10.0.0.5", "Production", &mut now);

	// Saved disconnected host must refresh immediately in #tn-ph-hosts without
	// reopening it.
	let saved_row = host_row_by_addr(&app, "#tn-ph-hosts .hp-host", &saved_addr);
	assert!(
		app.ui.text_content(saved_row).contains("Production"),
		"saved row updated immediately in #tn-ph-hosts: {}",
		app.ui.text_content(saved_row)
	);

	click(&mut app, saved_row, PointerButton::Secondary, &mut now);
	let title = app.ui.query_all(".hp-menu .ps-title").expect("selector")[0];
	assert_eq!(app.ui.text_content(title), "Production");
	view::phone_sheet::close(&mut app);
	pump(&mut app, &mut now);

	// 2. Settings › Computers and hosts: rename saved host inline & via
	//    long-press, and rename connected host from its subpage & via
	//    long-press.
	view::phone_hosts::close(&mut app);
	view::prefs::open(&mut app, Some(view::prefs::Page::Hosts));
	pump(&mut app, &mut now);

	let saved_prefs_row = host_row_by_addr(&app, ".tn-hr.off", &saved_addr);
	assert!(app.ui.text_content(saved_prefs_row).contains("Production"));
	let inline_rename = app
		.ui
		.query_all(".tn-hr.off button[data-key='rename']")
		.expect("selector")[0];
	let connect_btn = app
		.ui
		.query_all(".tn-hr.off button.tn-hr-act")
		.expect("selector")[0];
	let (rr, cr, row_r) = (
		app.ui.rect_now(inline_rename).raw(),
		app.ui.rect_now(connect_btn).raw(),
		app.ui.rect_now(saved_prefs_row).raw(),
	);
	assert!(
		rr.w >= 44.0
			&& rr.h >= 44.0
			&& rr.x + rr.w <= cr.x + 0.5
			&& cr.x + cr.w <= row_r.x + row_r.w + 0.5,
		"saved row inline rename {rr:?} and connect {cr:?} fit cleanly in {row_r:?}"
	);
	click(&mut app, inline_rename, PointerButton::Primary, &mut now);
	commit_rename(&mut app, "Production", "Production EU", &mut now);
	let saved_prefs_row = host_row_by_addr(&app, ".tn-hr.off", &saved_addr);
	assert!(
		app.ui
			.text_content(saved_prefs_row)
			.contains("Production EU"),
		"saved row updated immediately in Settings without reopening: {}",
		app.ui.text_content(saved_prefs_row)
	);

	// Long-press saved row in Settings -> Rename… back to "Production".
	click(&mut app, saved_prefs_row, PointerButton::Secondary, &mut now);
	let menu_rename = app
		.ui
		.query_all(".pop .mi")
		.expect("selector")
		.into_iter()
		.find(|&n| app.ui.text_content(n).contains("Rename"))
		.expect("Rename item in saved host Settings menu");
	click(&mut app, menu_rename, PointerButton::Primary, &mut now);
	commit_rename(&mut app, "Production EU", "Production", &mut now);
	let saved_prefs_row = host_row_by_addr(&app, ".tn-hr.off", &saved_addr);
	assert!(app.ui.text_content(saved_prefs_row).contains("Production"));

	// Long-press connected host row in Settings -> Rename… -> "Staging East".
	let conn_prefs_row = host_row_by_addr(&app, ".tn-hr:not(.off)", "Staging");
	click(&mut app, conn_prefs_row, PointerButton::Secondary, &mut now);
	let menu_rename = app
		.ui
		.query_all(".pop .mi")
		.expect("selector")
		.into_iter()
		.find(|&n| app.ui.text_content(n).contains("Rename"))
		.expect("Rename item in connected host Settings menu");
	click(&mut app, menu_rename, PointerButton::Primary, &mut now);
	commit_rename(&mut app, "Staging", "Staging East", &mut now);
	let conn_prefs_row = host_row_by_addr(&app, ".tn-hr:not(.off)", "Staging East");

	// Tap connected host row in Settings -> subpage -> Rename… -> "Staging".
	click(&mut app, conn_prefs_row, PointerButton::Primary, &mut now);
	let subpage_rename = app
		.ui
		.query_all(".pf-doc [data-key='rename']")
		.expect("selector")[0];
	let move_up = app
		.ui
		.query_all(".pf-doc [data-key='move-up']")
		.expect("selector")[0];
	let (ren_r, up_r) = (app.ui.rect_now(subpage_rename).raw(), app.ui.rect_now(move_up).raw());
	assert!(
		ren_r.w >= 340.0 && ren_r.h >= 44.0 && up_r.y >= ren_r.y + ren_r.h - 0.5,
		"host subpage Rename row {ren_r:?} stacks full-width above Move up {up_r:?}"
	);
	click(&mut app, subpage_rename, PointerButton::Primary, &mut now);
	commit_rename(&mut app, "Staging East", "Staging", &mut now);
	assert!(
		app.ui
			.text_content(view::prefs::root(&app))
			.contains("Staging"),
		"connected host subpage updated immediately"
	);

	// 3. Persistence on disk, intact pinned keys, and zero reconnects.
	let persisted = remote::hosts();
	assert_eq!(persisted.len(), 2, "two distinct saved entries: {persisted:?}");
	assert_eq!(persisted[0].spec, connected_spec);
	assert_eq!(persisted[0].name.as_deref(), Some("Staging"));
	assert_eq!(persisted[1].spec, saved_spec);
	assert_eq!(persisted[1].name.as_deref(), Some("Production"));

	let known = KnownHosts::at(config_dir.join("known_hosts"));
	assert_eq!(
		known.pinned(&connected_spec.authority()),
		Some(connected_fp.to_owned()),
		"connected host pinned key untouched"
	);
	assert_eq!(
		known.pinned(&saved_spec.authority()),
		Some(saved_fp.to_owned()),
		"saved host pinned key untouched"
	);
	let host = app.session.host(host_id).expect("host still connected");
	assert_eq!(
		host.link.client().map(|c| (c.conn_id(), c.nonce())),
		Some(initial_conn),
		"still the exact live connection — zero reconnects"
	);
	assert_eq!(host.link.state, HostState::Connected);

	// 4. Reload in a fresh phone window: distinct names persist for both entries
	//    sharing 10.0.0.5.
	drop(app);
	let mut reloaded = Tern::new(Session::new(settings(), dir, false));
	reloaded.ui.set_viewport(390.0, 844.0, 3.0);
	view::phone::Script::Phone(None)
		.run(&mut reloaded)
		.expect("phone client");
	view::phone_hosts::open(&mut reloaded);
	pump(&mut reloaded, &mut now);

	let reloaded_conn = host_row_by_addr(&reloaded, "#tn-ph-hosts .hp-host", &conn_addr);
	let reloaded_saved = host_row_by_addr(&reloaded, "#tn-ph-hosts .hp-host", &saved_addr);
	assert!(
		app_row_name(&reloaded, reloaded_conn).contains("Staging"),
		"reloaded Staging name persisted"
	);
	assert!(
		app_row_name(&reloaded, reloaded_saved).contains("Production"),
		"reloaded Production name persisted"
	);

	// 5. Tab rename on phone with hidden desktop tabbar and 62pt Dynamic Island
	//    status-bar inset (#656) docks at the bottom, never at y=56.
	view::phone_hosts::close(&mut reloaded);
	view::window::set_status_bar(&mut reloaded, 62.0);
	pump(&mut reloaded, &mut now);
	let initial_tab = reloaded
		.session
		.tab()
		.map(|t| reloaded.session.tab_title(t))
		.expect("phone window has an active tab");
	view::menus::rename(&mut reloaded);
	commit_rename(&mut reloaded, &initial_tab, "Ops", &mut now);
	let renamed_tab = reloaded
		.session
		.tab()
		.map(|t| reloaded.session.tab_title(t))
		.expect("active tab");
	assert_eq!(renamed_tab, "Ops");
}

fn app_row_name(app: &Tern, node: stencil_ui::NodeId) -> String {
	app.ui.text_content(node)
}

/// The answer to a `GET` of `url` (an `http:` address on this machine) with
/// cookie `cookie`, its head and body.
fn fetch(url: &str, cookie: &str) -> String {
	let (at, path) = url
		.strip_prefix("http://")
		.and_then(|rest| rest.split_once('/'))
		.expect("an address with a path");
	let mut stream = std::net::TcpStream::connect(at).expect("it listens");
	stream.set_read_timeout(Some(WAIT)).expect("a timeout");
	write!(stream, "GET /{path} HTTP/1.1\r\nHost: {at}\r\nCookie: {cookie}\r\n\r\n")
		.expect("a request");
	let mut answer = String::new();
	stream.read_to_string(&mut answer).expect("an answer");
	answer
}

/// The default browser loads a page of the host's `localhost` through a port
/// of this machine's loopback, its path and query kept and the forward's
/// cookie kept from the page's server; the port closes with the host.
#[test]
fn a_page_of_the_hosts_localhost_reaches_the_default_browser() {
	let (_scratch, dir) = scratch();
	let me = key(&dir.join("id_me"));
	authorize(&dir, &[&me]);
	let (server, _home) = serve_home(&dir);
	let mut app = window(&dir);
	let host = attach(&mut app, &dir, &server);

	// The dev server on the host, which is this machine: its port is taken
	// here.
	let dev = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
	let port = dev.local_addr().expect("addr").port();
	let (seen, requests) = flume::unbounded();
	stencil_thread::Builder::new("dev-server", stencil_thread::Qos::User)
		.spawn(move || {
			while let Ok((mut stream, _)) = dev.accept() {
				let mut head = Vec::new();
				while !head.ends_with(b"\r\n\r\n") {
					let mut byte = [0];
					if stream.read_exact(&mut byte).is_err() {
						break;
					}
					head.push(byte[0]);
				}
				let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello");
				if seen
					.send(String::from_utf8_lossy(&head).into_owned())
					.is_err()
				{
					return;
				}
			}
		})
		.expect("spawn");

	let url = format!("http://127.0.0.1:{port}/app/?tab=2&q=a%20b");
	let page = app.session.forward_page(host, &url).expect("forwarded");
	assert_eq!((page.port, page.fresh), (port, true));
	assert_ne!(page.local, port, "the dev server holds it");

	let opened = fetch(&page.url, "theme=dark");
	let header = |name: &str| {
		opened
			.lines()
			.find_map(|line| line.strip_prefix(name))
			.unwrap_or_else(|| panic!("no {name}{opened}"))
	};
	let location = header("Location: ");
	assert_eq!(location, format!("http://127.0.0.1:{}/app/?tab=2&q=a%20b", page.local));
	let cookie = header("Set-Cookie: ").split(';').next().expect("a cookie");
	let answer = fetch(location, &format!("theme=dark; {cookie}"));
	assert!(answer.starts_with("HTTP/1.1 200 ") && answer.ends_with("hello"), "{answer}");
	let request = requests.recv_timeout(WAIT).expect("the dev server heard");
	assert!(request.starts_with("GET /app/?tab=2&q=a%20b HTTP/1.1\r\n"), "{request}");
	assert!(request.contains("Cookie: theme=dark\r\n"), "{request}");
	assert!(fetch(location, "theme=dark").starts_with("HTTP/1.1 403 "));
	assert!(requests.is_empty(), "a refused request goes nowhere");

	let again = app.session.forward_page(host, &url).expect("forwarded");
	assert_eq!((again.local, again.fresh), (page.local, false));

	// Settings › Hosts lists the forward and its ✕ stops it, with a
	// connection still open through it; the port can be forwarded again.
	let closes = |port: u16| {
		let deadline = Instant::now() + WAIT;
		while std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
			assert!(Instant::now() < deadline, "port {port} still listens");
			thread::sleep(Duration::from_millis(20));
		}
	};
	let mut open = std::net::TcpStream::connect(("127.0.0.1", page.local)).expect("it listens");
	open.set_read_timeout(Some(WAIT)).expect("a timeout");
	view::prefs::open(&mut app, Some(view::prefs::Page::Hosts));
	let row = format!("127.0.0.1:{port} → localhost:{}", page.local);
	let listed = |app: &Tern| {
		app.ui
			.query_all(".tn-pk-fp")
			.expect("a selector")
			.into_iter()
			.any(|n| app.ui.text_content(n) == row)
	};
	view_until(&mut app, "the forward listed", |app| listed(app).then_some(()));
	let stop = app
		.ui
		.query_all(&format!("[aria-label=\"Stop forwarding 127.0.0.1:{port}\"]"))
		.expect("a selector")[0];
	app.ui.click(stop);
	view_until(&mut app, "the forward gone", |app| (!listed(app)).then_some(()));
	closes(page.local);
	assert_eq!(open.read(&mut [0]).ok(), Some(0), "its open connection ends");

	let page = app.session.forward_page(host, &url).expect("forwarded");
	assert!(page.fresh);
	app.session.detach_host(host);
	closes(page.local);
}

#[test]
fn remote_pair_addr_flag_advertises_explicit_addresses_and_pairs_directly() {
	use tern::daemon::remote::pair;

	let (_tmp, dir) = scratch();
	let config_dir = dir.join("server");
	std::fs::create_dir_all(&config_dir).expect("config dir");

	// `--help` documents the repeatable `--addr IP:PORT` option.
	let help = Command::new(checkout::tern())
		.args(["remote", "pair", "--help"])
		.env("TERN_CONFIG_DIR", &config_dir)
		.output()
		.expect("run help");
	assert!(help.status.success(), "{}", String::from_utf8_lossy(&help.stderr));
	let help_out = String::from_utf8_lossy(&help.stdout);
	assert!(help_out.contains("tern remote pair [--addr IP:PORT]..."), "{help_out}");

	// Invalid `--addr` invocations exit with code 2 before touching the service
	// or minting any offer.
	for bad in [
		&["--addr"][..],
		&["--addr="][..],
		&["--addr", "192.0.2.10"][..],
		&["--addr", "[2001:db8::10]"][..],
		&["--addr", "192.0.2.10:0"][..],
		&["--addr", "0.0.0.0:8376"][..],
		&["--addr", "[::ffff:0.0.0.0]:8376"][..],
		&["--addr", "[fe80::1%3]:8376"][..],
		&[
			"--addr",
			"192.0.2.1:8376",
			"--addr",
			"192.0.2.2:8376",
			"--addr",
			"192.0.2.3:8376",
			"--addr",
			"192.0.2.4:8376",
			"--addr",
			"192.0.2.5:8376",
		][..],
		&["--bogus"][..],
	] {
		let out = Command::new(checkout::tern())
			.args(["remote", "pair"])
			.args(bad)
			.env("TERN_CONFIG_DIR", &config_dir)
			.output()
			.expect("run invalid pair");
		assert_eq!(out.status.code(), Some(2), "{bad:?}: {:?}", out.status);
		let stderr = String::from_utf8_lossy(&out.stderr);
		assert!(
			stderr.contains("tern remote pair [--addr IP:PORT]..."),
			"{bad:?} missing usage: {stderr}"
		);
		assert!(!config_dir.join(pair::OFFERS).exists(), "{bad:?} minted an offer");
	}

	// End-to-end against an isolated `tern remote serve --user`: mint through
	// `pair::code` with explicit addresses (avoiding host service discovery),
	// verify the emitted link keeps the supplied order and endpoint id, and
	// pair directly via `link.addrs[0]` with the one-time secret.
	let phone_key = dir.join("id_phone");
	let _phone = key(&phone_key);
	authorize(&dir, &[]);
	let server = serve(&dir, 0);
	let primary = std::net::SocketAddr::from(([127, 0, 0, 1], server.port));
	let secondary: std::net::SocketAddr = "[2001:db8::10]:9000".parse().unwrap();

	let (minted, _) =
		pair::code(&config_dir, jiff::Timestamp::now().as_second(), vec![primary, secondary])
			.expect("mint pairing code with explicit addrs");
	let url = minted.to_url();
	assert!(
		url.contains(&format!(
			"&addr=127.0.0.1%3A{}&alt=%5B2001%3Adb8%3A%3A10%5D%3A9000",
			server.port
		)),
		"{url}"
	);
	let link = pair::Link::parse(&url).expect("valid pairing link");
	assert_eq!(link.addrs, vec![primary, secondary]);
	assert_eq!(link.id.to_string(), server.endpoint_id);
	assert_eq!(link.fingerprint, server.fingerprint);

	// Pin the fingerprint from the link and pair directly via `link.addrs[0]`
	// using the one-time secret (the phone key was not pre-authorized).
	let direct = link.addr_specs().next().expect("primary direct spec");
	KnownHosts::at(dir.join("known_hosts"))
		.trust(&direct.authority(), &link.fingerprint)
		.expect("pin host key");
	let mut opts = options(&dir, &phone_key);
	opts.pair = Some(link.secret);
	let (client, _welcome) =
		connect_with(&direct, &opts).expect("pair directly over advertised --addr");
	client.detach();
}
