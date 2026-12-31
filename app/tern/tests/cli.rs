//! The scripting commands end to end: `tern ls`, `tern inspect`, `tern
//! split`, `tern move`, `tern run`, `tern wait`, `tern capture`, `tern
//! events` and `tern open` against a real `tern daemon` on a temporary
//! socket, with a stand-in window that publishes a structure and adopts the
//! ones the commands publish (edits made at once all landing), and with a
//! real window session that must show what the commands add and keep it
//! when it publishes again; `tern agents` against stand-in windows that
//! answer the control lines relayed to them; `tern park` and `tern unpark`
//! with a stand-in window answering the lines they relay, and with none,
//! editing the sessions in the daemon; `tern mcp` drafting in a window; and
//! `tern plugin` on a temporary plugins directory with no daemon.
#![cfg(unix)]

use std::{
	io::{BufRead as _, BufReader, Write as _},
	path::{Path, PathBuf},
	process::{Child, Command, Output, Stdio},
	thread,
	time::{Duration, Instant},
};

use flume::Receiver;
use serde_json::{Value, json};
use stencil_term::Config;
use tern::{
	daemon::{
		client::{Client, Update, Welcome},
		script::{Launch, Script},
		wire::{ClientKind, Spawn},
	},
	layout::Axis,
	session::{Session, Tab},
	settings::Settings,
};

#[cfg(target_os = "macos")]
use crate::daemon::descriptors_above_stdio;
use crate::{checkout, daemon::clear_socket};

/// A daemon on its own socket. Dropped, it is killed, and every other
/// daemon on its socket is ended with it ([`clear_socket`]).
struct Daemon {
	/// The process.
	child:  Child,
	/// Its socket.
	socket: PathBuf,
	/// Private settings shared by the daemon and its CLI clients.
	dir:    tempfile::TempDir,
}

impl Drop for Daemon {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
		clear_socket(&self.socket);
	}
}

/// Starts `tern daemon` on a fresh socket; blocks run `/bin/sh` as their
/// login shell there.
fn daemon(name: &str) -> Daemon {
	let dir = tempfile::tempdir().expect("daemon directory");
	start_daemon(&checkout::tern(), dir, name)
}

// On macOS even `--version` on a newly linked or copied executable can take
// longer than the socket deadline. Launch each image before timing the daemon.
#[cfg(target_os = "macos")]
fn prepare_image(executable: &Path, dir: &Path) {
	let output = Command::new(executable)
		.arg("--version")
		.env(tern::settings::CONFIG_DIR_ENV, dir)
		.env("SHELL", "/bin/sh")
		.output()
		.expect("the installed image runs");
	assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

fn start_daemon(executable: &Path, dir: tempfile::TempDir, name: &str) -> Daemon {
	crate::english_settings(dir.path());
	#[cfg(target_os = "macos")]
	prepare_image(executable, dir.path());
	let socket = dir.path().join(format!("{name}.sock"));
	let child = Command::new(executable)
		.args(["daemon", "--socket"])
		.arg(&socket)
		.env(tern::settings::CONFIG_DIR_ENV, dir.path())
		.env("SHELL", "/bin/sh")
		.spawn()
		.expect("the daemon starts");
	Daemon { child, socket, dir }
}

/// Connects a window, waiting for the daemon to listen.
fn connect(socket: &Path) -> (Client, Welcome) {
	let deadline = Instant::now() + Duration::from_secs(10);
	loop {
		match Client::connect_to(socket) {
			Ok(attached) => return attached,
			Err(error) if Instant::now() >= deadline => {
				panic!("no daemon on {}: {error}", socket.display())
			},
			Err(_) => thread::sleep(Duration::from_millis(20)),
		}
	}
}

/// `tern ARGS…` against the daemon on `socket`, not started.
fn command(socket: &Path, args: &[&str]) -> Command {
	let mut command = Command::new(checkout::tern());
	command
		.args(args)
		.env("TERN_DAEMON_SOCKET", socket)
		.env("SHELL", "/bin/sh")
		.env(tern::settings::CONFIG_DIR_ENV, socket.parent().expect("daemon directory"))
		.env_remove("TERN_PANE_SOCKET")
		.env_remove("TERN_WINDOW_SOCKET")
		.env_remove("TERN_WINDOW_KEY");
	command
}

/// `tern ARGS…` against the daemon on `socket`.
fn tern(socket: &Path, args: &[&str]) -> Output {
	command(socket, args).output().expect("tern runs")
}

/// What `tern ARGS…` printed, asserting it succeeded.
fn ok(socket: &Path, args: &[&str]) -> String {
	let output = tern(socket, args);
	assert!(
		output.status.success(),
		"tern {args:?} failed ({}): {}",
		output.status,
		String::from_utf8_lossy(&output.stderr)
	);
	String::from_utf8(output.stdout).expect("UTF-8 output")
}

/// What `tern ARGS… --json` printed, parsed.
fn json_of(socket: &Path, args: &[&str]) -> Value {
	let text = ok(socket, args);
	serde_json::from_str(&text)
		.unwrap_or_else(|e| panic!("tern {args:?} printed no JSON ({e}): {text}"))
}

/// The next structure the window gets from the daemon.
fn next_layout(window: &Client) -> Value {
	let deadline = Instant::now() + Duration::from_secs(10);
	loop {
		let layout = window.updates().into_iter().find_map(|u| match u {
			Update::Layout { json, .. } => Some(json),
			_ => None,
		});
		if let Some(json) = layout {
			return serde_json::from_str(&json).expect("the structure is JSON");
		}
		assert!(Instant::now() < deadline, "the window got no structure");
		thread::sleep(Duration::from_millis(20));
	}
}

/// Asks `probe` until it has an answer.
fn eventually<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
	let deadline = Instant::now() + Duration::from_secs(10);
	loop {
		if let Some(found) = probe() {
			return found;
		}
		assert!(Instant::now() < deadline, "waited for {what}");
		thread::sleep(Duration::from_millis(50));
	}
}

#[test]
fn an_agent_with_a_bare_environment_drafts_feedback_in_its_panes_window() {
	let d = daemon("mcp");
	let (window, _) = connect(&d.socket);
	window.take_opens();
	// Answered after the offer, on the same connection.
	window.inspect().expect("the daemon answers");
	let mut server = Command::new(checkout::tern())
		.arg("mcp")
		.env_clear()
		.env("TERN_PANE", "7")
		.env("TERN_PANE_SOCKET", &d.socket)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.spawn()
		.expect("tern mcp runs");
	let mut stdin = server.stdin.take().expect("its input");
	let mut replies = BufReader::new(server.stdout.take().expect("its output")).lines();
	// What the agent hears of a draft the window answers with `answer`.
	let mut drafting = |answer: Value| {
		let arguments = json!({"kind": "issue", "text": "Tabs vanish"});
		let call = json!({
			"jsonrpc": "2.0", "id": 1, "method": "tools/call",
			"params": {"name": "draft_feedback", "arguments": arguments},
		});
		writeln!(stdin, "{call}").expect("asked");
		let (call, request) = eventually("the draft", || {
			window.updates().into_iter().find_map(|u| match u {
				Update::OpenCall { call, request } => Some((call, request)),
				_ => None,
			})
		});
		let request: Value = serde_json::from_str(&request).expect("JSON");
		assert_eq!((&request["pane"], &request["feedback"]), (&json!(7), &arguments));
		window.answer_open(call, answer.to_string());
		let reply = replies.next().expect("a reply").expect("UTF-8");
		serde_json::from_str::<Value>(&reply).expect("JSON")["result"].clone()
	};
	assert_eq!(drafting(json!({"reply": "drafted"}))["isError"], false);
	let refused = drafting(json!({"reply": "failed", "error": "a draft is open"}));
	assert_eq!(refused["isError"], true);
	assert_eq!(refused["content"][0]["text"], "a draft is open");
	drop(drafting);
	drop(stdin);
	assert!(server.wait().expect("it ends").success(), "it ends with its input");
}

/// `tern events` running, its lines parsed as they come; killed when
/// dropped.
struct Feed {
	/// The process.
	child: Child,
	/// Its events.
	lines: Receiver<Value>,
}

impl Feed {
	/// Starts `tern events ARGS…` against the daemon on `socket`.
	fn start(socket: &Path, args: &[&str]) -> Self {
		let mut child = Command::new(checkout::tern())
			.arg("events")
			.args(args)
			.env("TERN_DAEMON_SOCKET", socket)
			.env_remove("TERN_PANE_SOCKET")
			.env_remove("TERN_WINDOW_SOCKET")
			.env_remove("TERN_WINDOW_KEY")
			.stdout(Stdio::piped())
			.spawn()
			.expect("tern events runs");
		let stdout = child.stdout.take().expect("its output");
		let (tx, lines) = flume::unbounded();
		stencil_thread::Builder::new("cli-events", stencil_thread::Qos::User)
			.spawn(move || {
				for line in BufReader::new(stdout).lines().map_while(Result::ok) {
					let event = serde_json::from_str(&line).expect("each line is a JSON event");
					if tx.send(event).is_err() {
						return;
					}
				}
			})
			.expect("spawn");
		Self { child, lines }
	}

	/// Events until one satisfies `done`, which is returned.
	fn until(&self, what: &str, done: impl Fn(&Value) -> bool) -> Value {
		let deadline = Instant::now() + Duration::from_secs(10);
		loop {
			let left = deadline.saturating_duration_since(Instant::now());
			let event = self
				.lines
				.recv_timeout(left)
				.unwrap_or_else(|error| panic!("no event for {what}: {error}"));
			if done(&event) {
				return event;
			}
		}
	}
}

impl Drop for Feed {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

#[test]
fn commands_edit_the_structure_every_window_follows_and_drive_blocks() {
	let d = daemon("drive");
	let (window, welcome) = connect(&d.socket);
	let (session, tab, shell) = (welcome.ids, welcome.ids + 1, welcome.ids + 2);
	let tmp = std::env::temp_dir().to_string_lossy().into_owned();
	window.start(Spawn {
		pane:      shell,
		cwd:       tmp.clone(),
		program:   String::from("/bin/sh"),
		args:      vec![String::from("-i")],
		cols:      80,
		rows:      24,
		theme:     None,
		keep_open: false,
		prompt:    None,
		plugin:    None,
		limits:    None,
		reopens:   None,
		folder_of: None,
	});
	window.publish(
		json!({
			"spaces": [{ "id": session, "name": "work" }],
			"space": session,
			"tabs": [{
				"id": tab, "space": session, "name": null, "root": { "Leaf": shell },
				"focus": shell, "zoomed": false,
			}],
			"active": tab,
			"panes": [{ "id": shell, "cwd": tmp, "command": null }],
			"recent": [],
		})
		.to_string(),
	);
	// An answer on the same connection: the structure is in.
	window.inspect().expect("the daemon answers");

	let ls = json_of(&d.socket, &["ls", "--json"]);
	let work = &ls["sessions"][0];
	assert_eq!((&work["name"], &work["shown"]), (&json!("work"), &json!(true)), "{ls:#}");
	let block = &work["tabs"][0]["blocks"][0];
	assert_eq!(block["id"], shell);
	assert_eq!(block["program"], "/bin/sh");
	assert_eq!(block["focused"], true);
	assert!(ok(&d.socket, &["ls"]).contains("work (shown)"));

	let inspect = json_of(&d.socket, &["inspect", "--json"]);
	let clients = inspect["clients"].as_array().expect("clients");
	assert!(clients.iter().any(|c| c["kind"] == "window"), "{inspect:#}");
	// Each client says its window key beside its conn: the first window's
	// is empty, and `--window` takes it as inspect spells it.
	assert!(
		clients
			.iter()
			.any(|c| c["kind"] == "window" && c["window"] == ""),
		"{inspect:#}"
	);
	assert!(ok(&d.socket, &["inspect"]).contains("window \"\""));
	assert!(ok(&d.socket, &["ls", "--window", ""]).contains("work (shown)"));
	let missing = tern(&d.socket, &["ls", "--window", "7"]);
	assert!(!missing.status.success());
	let why = String::from_utf8_lossy(&missing.stderr);
	assert!(why.contains("no window has key 7; window keys: \"\" (the first)"), "{why}");
	assert!(
		inspect["panes"]
			.as_array()
			.expect("panes")
			.iter()
			.any(|p| p["pane"] == shell)
	);

	// Events flow once the feed is subscribed: another client connecting
	// shows it.
	let feed = Feed::start(&d.socket, &["--filter", "client_connected,pane_spawned,layout_changed"]);
	eventually("the feed to hear a client", || {
		ok(&d.socket, &["ls"]);
		feed.lines.recv_timeout(Duration::from_millis(200)).ok()
	});

	// A split starts its block and every window gets it live.
	let created = json_of(&d.socket, &[
		"split",
		&shell.to_string(),
		"right",
		"--keep-open",
		"--json",
		"--",
		"sh",
		"-c",
		"echo hello-$((6*7)); exit 3",
	]);
	assert_eq!((&created["session"], &created["tab"]), (&json!(session), &json!(tab)));
	let new = created["block"].as_u64().expect("the new block");
	let layout = next_layout(&window);
	let split = &layout["tabs"][0]["root"]["Split"];
	assert_eq!(
		(&split["axis"], &split["a"], &split["b"]),
		(&json!("Row"), &json!({ "Leaf": shell }), &json!({ "Leaf": new }))
	);
	assert_eq!(layout["tabs"][0]["focus"], shell, "the focus stays");
	let saved = layout["panes"]
		.as_array()
		.expect("panes")
		.iter()
		.find(|p| p["id"] == new);
	assert_eq!(saved.map(|p| &p["command"]), Some(&json!("sh -c 'echo hello-$((6*7)); exit 3'")));
	assert!(
		window.take_terminal(new, Config::default()).is_some(),
		"the window has the block's screen before the structure naming it"
	);
	feed.until("the spawn", |e| e["event"] == "pane_spawned" && e["pane"] == new);
	feed.until("the structure change", |e| e["event"] == "layout_changed");

	// The block's program exits with 3; kept open, its screen stays.
	let waited = tern(&d.socket, &["wait", &new.to_string(), "--timeout", "20"]);
	assert_eq!(waited.status.code(), Some(3), "{}", String::from_utf8_lossy(&waited.stderr));
	assert!(ok(&d.socket, &["capture", &new.to_string()]).contains("hello-42"));

	// `shell` is the block whose shell is at its prompt.
	ok(&d.socket, &["move", "shell", "right-of", &new.to_string()]);
	let layout = next_layout(&window);
	let split = &layout["tabs"][0]["root"]["Split"];
	assert_eq!((&split["a"], &split["b"]), (&json!({ "Leaf": new }), &json!({ "Leaf": shell })));
	let ls = json_of(&d.socket, &["ls", "--json"]);
	let ids: Vec<&Value> = ls["sessions"][0]["tabs"][0]["blocks"]
		.as_array()
		.expect("blocks")
		.iter()
		.map(|b| &b["id"])
		.collect();
	assert_eq!(ids, [&json!(new), &json!(shell)]);

	// A command typed into the shell runs there.
	ok(&d.socket, &["run", &shell.to_string(), "echo ran-$((6*7))"]);
	eventually("the command's output", || {
		ok(&d.socket, &["capture", &shell.to_string()])
			.contains("ran-42")
			.then_some(())
	});

	// A block moves to window 2, which shows it in a new tab of a session
	// made for it; the first window's sessions hold it no more.
	let (_second, _) =
		Client::connect_as(&d.socket, ClientKind::Window, "2").expect("a second window connects");
	let moved = json_of(&d.socket, &["move", &new.to_string(), "window", "2", "--json"]);
	assert_eq!(moved["block"], new, "{moved:#}");
	let blocks_of = |ls: &Value| -> Vec<Value> {
		ls["sessions"]
			.as_array()
			.expect("sessions")
			.iter()
			.flat_map(|s| s["tabs"].as_array().expect("tabs").clone())
			.flat_map(|t| t["blocks"].as_array().expect("blocks").clone())
			.map(|b| b["id"].clone())
			.collect()
	};
	let there = json_of(&d.socket, &["ls", "--window", "2", "--json"]);
	assert_eq!(blocks_of(&there), [json!(new)], "{there:#}");
	let here = json_of(&d.socket, &["ls", "--json"]);
	assert_eq!(blocks_of(&here), [json!(shell)], "{here:#}");
}

/// A script connected to the daemon on `socket` for the first window,
/// having loaded what runs there.
fn script(socket: &Path) -> Script {
	Script::connect_in(socket, "").expect("the script connects")
}

/// The blocks `tern ls` lists in tabs, in id order, and those it lists in
/// none (`detached`).
fn placed(socket: &Path) -> (Vec<u64>, Vec<u64>) {
	let ls = json_of(socket, &["ls", "--json"]);
	let ids = |blocks: &Value| -> Vec<u64> {
		blocks
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(|b| b["id"].as_u64())
			.collect()
	};
	let mut tabbed: Vec<u64> = ls["sessions"]
		.as_array()
		.into_iter()
		.flatten()
		.flat_map(|s| s["tabs"].as_array().into_iter().flatten())
		.flat_map(|t| ids(&t["blocks"]))
		.collect();
	tabbed.sort_unstable();
	(tabbed, ids(&ls["detached"]))
}

#[test]
fn structure_edits_made_at_once_all_land() {
	let d = daemon("swap");
	let (window, welcome) = connect(&d.socket);
	let (session, tab, shell) = (welcome.ids, welcome.ids + 1, welcome.ids + 2);
	let tmp = std::env::temp_dir().to_string_lossy().into_owned();
	window.start(Spawn {
		pane:      shell,
		cwd:       tmp.clone(),
		program:   String::from("/bin/sh"),
		args:      vec![String::from("-i")],
		cols:      80,
		rows:      24,
		theme:     None,
		keep_open: false,
		prompt:    None,
		plugin:    None,
		limits:    None,
		reopens:   None,
		folder_of: None,
	});
	window.publish(
		json!({
			"spaces": [{ "id": session, "name": "work" }],
			"space": session,
			"tabs": [{
				"id": tab, "space": session, "name": null, "root": { "Leaf": shell },
				"focus": shell, "zoomed": false,
			}],
			"active": tab,
			"panes": [{ "id": shell, "cwd": tmp, "command": null }],
			"recent": [],
		})
		.to_string(),
	);
	window.inspect().expect("the daemon answers");
	let launch = Launch { command: Some(String::from("sleep 60")), ..Launch::default() };

	// Two scripts load the same structure, then each opens a tab: the
	// second edited a structure the first replaced, so its tab goes in over
	// the first's instead of in place of it.
	let (mut a, mut b) = (script(&d.socket), script(&d.socket));
	let one = a.new_tab(session, &launch).expect("a tab");
	let two = b.new_tab(session, &launch).expect("another tab");
	// So do splits of blocks in different tabs.
	let (mut a, mut b) = (script(&d.socket), script(&d.socket));
	let right = a.split(one.block, Axis::Row, &launch).expect("a split");
	let down = b
		.split(two.block, Axis::Column, &launch)
		.expect("another split");
	let mut want = vec![shell, one.block, two.block, right.block, down.block];
	want.sort_unstable();
	assert_eq!(placed(&d.socket), (want.clone(), Vec::new()));

	// A split of a block another script closed meanwhile fails, and the
	// block started for it does not run on in no tab.
	let (mut a, mut b) = (script(&d.socket), script(&d.socket));
	b.close(down.block).expect("the close");
	let error = a
		.split(down.block, Axis::Row, &launch)
		.expect_err("the block is gone");
	assert!(
		error
			.to_string()
			.contains(&format!("block {} is in no tab", down.block)),
		"{error}"
	);
	want.retain(|&id| id != down.block);
	assert_eq!(placed(&d.socket), (want.clone(), Vec::new()));
	let inspect = json_of(&d.socket, &["inspect", "--json"]);
	let mut running: Vec<u64> = inspect["panes"]
		.as_array()
		.expect("panes")
		.iter()
		.filter_map(|p| p["pane"].as_u64())
		.collect();
	running.sort_unstable();
	assert_eq!(running, want, "{inspect:#}");

	// Commands run at once, as separate processes: every tab and split
	// they report lands, round after round.
	let (one, two) = (one.block.to_string(), two.block.to_string());
	let new_tab = ["new", "tab", "--json", "--", "sleep", "60"];
	let split_right = ["split", one.as_str(), "right", "--json", "--", "sleep", "60"];
	let split_down = ["split", two.as_str(), "down", "--json", "--", "sleep", "60"];
	let named = ["new", "tab", "Profiles", "--create", "--json", "--", "sleep", "60"];
	let commands: [&[&str]; 8] =
		[&new_tab, &new_tab, &new_tab, &new_tab, &split_right, &split_down, &named, &named];
	for round in 0..3 {
		let children: Vec<Child> = commands
			.iter()
			.map(|args| {
				command(&d.socket, args)
					.stdout(Stdio::piped())
					.stderr(Stdio::piped())
					.spawn()
					.expect("tern runs")
			})
			.collect();
		for (child, args) in children.into_iter().zip(&commands) {
			let output = child.wait_with_output().expect("tern ends");
			assert!(
				output.status.success(),
				"round {round}: tern {args:?} failed ({}): {}",
				output.status,
				String::from_utf8_lossy(&output.stderr)
			);
			let created: Value = serde_json::from_slice(&output.stdout).expect("JSON");
			want.push(created["block"].as_u64().expect("the block made"));
		}
		want.sort_unstable();
		assert_eq!(placed(&d.socket), (want.clone(), Vec::new()), "round {round}");
	}
	// Those naming a session that was missing made one between them.
	let ls = json_of(&d.socket, &["ls", "--json"]);
	let sessions: Vec<(&str, usize)> = ls["sessions"]
		.as_array()
		.expect("sessions")
		.iter()
		.map(|s| (s["name"].as_str().expect("a name"), s["tabs"].as_array().expect("tabs").len()))
		.collect();
	assert_eq!(sessions, [("work", 15), ("Profiles", 6)], "{ls:#}");
}

#[test]
fn new_tab_makes_a_missing_session_only_when_asked() {
	let d = daemon("create");
	let (_window, _) = connect(&d.socket);
	let missing = tern(&d.socket, &["new", "tab", "Profiles", "--", "sleep", "60"]);
	assert!(!missing.status.success(), "a mistyped session is not made");
	let unnamed = tern(&d.socket, &["new", "tab", "--create", "--", "sleep", "60"]);
	assert_eq!(unnamed.status.code(), Some(2), "--create needs a session to make");
	assert_eq!(placed(&d.socket), (Vec::new(), Vec::new()));

	let create = |name: &str| {
		json_of(&d.socket, &["new", "tab", name, "--create", "--json", "--", "sleep", "60"])
	};
	let first = create("Profiles");
	// Renaming its only tab leaves the session its name.
	ok(&d.socket, &["rename", &first["block"].to_string(), "api"]);
	let second = create("profiles");
	assert_eq!(first["session"], second["session"]);
	let ls = json_of(&d.socket, &["ls", "--json"]);
	let made: Vec<&Value> = ls["sessions"]
		.as_array()
		.expect("sessions")
		.iter()
		.filter(|s| s["name"] == "Profiles")
		.collect();
	assert_eq!(made.len(), 1, "{ls:#}");
	let blocks: Vec<&Value> = made[0]["tabs"]
		.as_array()
		.expect("tabs")
		.iter()
		.map(|t| &t["blocks"][0]["id"])
		.collect();
	assert_eq!(blocks, [&first["block"], &second["block"]], "no shell beside them: {ls:#}");
}

/// Waits until `window` hears that Tern restarts.
fn hears_relaunch(window: &Client) {
	eventually("the window hears the restart", || {
		window
			.updates()
			.into_iter()
			.any(|u| matches!(u, Update::Relaunch))
			.then_some(())
	});
}

/// `tern restart --json` against the daemon on `socket` while `window`
/// (this process: one that stays would be ended) leaves when it hears the
/// restart, as a window starting Tern again does; what it printed.
fn restart_leaving(socket: &Path, window: Client) -> Value {
	window.offer_relaunch();
	// Complete the offer on this connection before the CLI asks on another.
	window
		.inspect()
		.expect("the daemon knows the window relaunches");
	let restart = command(socket, &["restart", "--json"])
		.stdout(Stdio::piped())
		.spawn()
		.expect("tern runs");
	hears_relaunch(&window);
	window.detach();
	let output = restart.wait_with_output().expect("tern restart ends");
	assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
	serde_json::from_slice(&output.stdout).expect("JSON")
}

#[test]
fn restart_tells_the_windows_and_hands_the_daemon_a_build_installed_over_its_own() {
	let dir = tempfile::tempdir().expect("temp dir");
	let installed = dir.path().join("tern");
	std::fs::copy(checkout::tern(), &installed).expect("installs");
	let mut d = start_daemon(&installed, dir, "daemon");
	let (window, _) = connect(&d.socket);
	let echo = r#"while IFS= read -r line; do echo "reply: $line"; done"#;
	let block = ok(&d.socket, &["new", "session", "work", "--", "/bin/sh", "-c", echo]);
	let block = block.trim();
	let program = || json_of(&d.socket, &["process", block, "--json"])["child"]["pid"].as_u64();
	let exchange = |word: &str| {
		ok(&d.socket, &["run", block, word]);
		let reply = format!("reply: {word}");
		eventually("the program to answer on its PTY", || {
			let screen = ok(&d.socket, &["capture", block]);
			screen.contains(&reply).then_some(screen)
		})
	};
	exchange("before");
	let running = program().expect("the running program's pid");

	// Nothing installed since: the window restarts, the daemon keeps its build.
	let kept = restart_leaving(&d.socket, window);
	assert_eq!(kept["windows"], 1, "{kept}");
	assert_eq!(kept["relaunched"], 1, "{kept}");
	assert_eq!(kept["failed"], 0, "{kept}");
	assert!(kept["kept"].is_string(), "{kept}");

	// Another build renamed into place, as an update or a reinstall does: the
	// daemon waits for the window to leave, then hands its state to that build.
	let (window, welcome) = connect(&d.socket);
	let layout = welcome.layout.expect("the window sees the work session");
	let staged = d.dir.path().join("tern.new");
	std::fs::copy(checkout::tern(), &staged).expect("stages");
	std::fs::rename(&staged, &installed).expect("installs over it");
	#[cfg(target_os = "macos")]
	prepare_image(&installed, d.dir.path());
	let restarted = restart_leaving(&d.socket, window);
	assert_eq!(restarted["relaunched"], 1, "{restarted}");
	assert_eq!(restarted["failed"], 0, "{restarted}");
	assert_eq!(restarted["kept"], Value::Null, "{restarted}");
	// `tern restart` has reconnected to the installed image. macOS starts
	// a successor for its code identity, the original daemon holding
	// nothing but reaping the program it started; other Unix daemons exec
	// in place.
	#[cfg(target_os = "macos")]
	{
		let old = d.child.id();
		eventually("the original daemon to let go of everything", || {
			descriptors_above_stdio(old).is_empty().then_some(())
		});
		assert!(d.child.try_wait().expect("waits").is_none(), "it reaps its program");
	}
	#[cfg(not(target_os = "macos"))]
	assert!(d.child.try_wait().expect("waits").is_none(), "the same process runs on");

	let (window, welcome) = connect(&d.socket);
	assert_eq!(welcome.layout.as_ref(), Some(&layout), "the window gets its session back");
	window.detach();
	assert_eq!(program(), Some(running), "the program kept running");
	assert!(exchange("after").contains("reply: before"), "the PTY kept its previous output");

	// The new image runs what is installed: nothing to become again.
	let again = json_of(&d.socket, &["restart", "--json"]);
	assert_eq!(again["windows"], 0, "{again}");
	assert_eq!(again["kept"], kept["kept"], "the installed executable is unchanged: {again}");
}

/// One frame of a window: apply what its daemon sent, then publish its
/// structure (`Tern::poll`, then `Tern::render`); the blocks its tab shows.
fn frame(session: &mut Session) -> Vec<u64> {
	let _ = session.poll();
	session.publish();
	session.tab().map_or_default(Tab::visible)
}

/// Frames `session` until its tab shows `blocks`.
fn frames_until(session: &mut Session, blocks: &[u64]) {
	let deadline = Instant::now() + Duration::from_secs(10);
	loop {
		let shown = frame(session);
		if shown == blocks {
			return;
		}
		assert!(Instant::now() < deadline, "the window shows {shown:?}, not {blocks:?}");
		thread::sleep(Duration::from_millis(20));
	}
}

/// The ids of the blocks `tern ls` lists in the first tab.
fn listed(socket: &Path) -> Vec<u64> {
	json_of(socket, &["ls", "--json"])["sessions"][0]["tabs"][0]["blocks"]
		.as_array()
		.map_or_default(|blocks| blocks.iter().filter_map(|b| b["id"].as_u64()).collect())
}

#[test]
fn command_terminals_stay_out_of_agents_when_a_window_reattaches() {
	let d = daemon("no-agent");
	let (session, shell) = window(&d.socket);
	let tab = json_of(&d.socket, &["new", "tab", "--json", "--no-agent", "--", "sleep", "60"]);
	let split = json_of(&d.socket, &[
		"split",
		&shell.to_string(),
		"right",
		"--json",
		"--no-agent",
		"--",
		"sleep",
		"60",
	]);
	drop(session);

	let (client, welcome) = connect(&d.socket);
	let mut attached = Session::new(Settings::default(), std::env::temp_dir(), true);
	attached.attach(client, welcome);
	for created in [tab, split] {
		let id = created["block"].as_u64().unwrap();
		let pane = attached.pane(id).expect("the reattached command");
		assert_eq!(pane.agent.command.as_deref(), Some("sleep 60"));
		assert!(!pane.is_agent());
	}
}

#[test]
fn a_window_edit_and_a_command_made_at_once_both_land() {
	let d = daemon("window-race");
	let (mut session, shell) = window(&d.socket);
	let mut script = script(&d.socket);
	let work = script.shown_session().expect("the window's session");
	// The window splits its block, and before it publishes that, a command
	// opens a tab.
	session.split(Axis::Row);
	let split = session
		.tab()
		.map_or_default(Tab::visible)
		.into_iter()
		.find(|&id| id != shell)
		.expect("the split's block");
	let launch = Launch { command: Some(String::from("sleep 60")), ..Launch::default() };
	let tab = script.new_tab(work, &launch).expect("the command's tab");
	// The window's structure, made before it heard of that tab, does not go
	// in over it: the window takes the tab, makes its split again over it
	// and publishes both.
	session.publish();
	let mut want = vec![shell, split, tab.block];
	want.sort_unstable();
	let deadline = Instant::now() + Duration::from_secs(10);
	loop {
		frame(&mut session);
		let (tabbed, detached) = placed(&d.socket);
		if tabbed == want && detached.is_empty() {
			break;
		}
		assert!(Instant::now() < deadline, "the daemon holds {tabbed:?}, and {detached:?} in no tab");
		thread::sleep(Duration::from_millis(20));
	}
	// The window shows both as well.
	assert_eq!(session.tabs.len(), 2);
	assert!(session.pane(split).is_some() && session.pane(tab.block).is_some());
	let shown: Vec<u64> = session.tabs.iter().flat_map(|t| t.root.leaves()).collect();
	assert!(shown.contains(&split) && shown.contains(&tab.block), "{shown:?}");
}

/// A window session attached to the daemon on `socket`, showing its first
/// block (returned).
fn window(socket: &Path) -> (Session, u64) {
	let (client, welcome) = connect(socket);
	let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
	let mut session = Session::new(settings, std::env::temp_dir(), true);
	session.attach(client, welcome);
	session.set_wake(stencil_thread::Wake::Noop);
	let shell = session.focus_id().expect("the window's first block");
	frames_until(&mut session, &[shell]);
	eventually("the window's structure in the daemon", || (listed(socket) == [shell]).then_some(()));
	(session, shell)
}

/// `tern ARGS…` against the daemon on `socket` while stand-in window
/// `window` answers the control line it relays with `answer`: the line,
/// and what the command did.
fn relayed(socket: &Path, window: &Client, args: &[&str], answer: &str) -> (String, Output) {
	let child = command(socket, args)
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.expect("tern runs");
	let (call, line) = eventually("the relayed control line", || {
		window.updates().into_iter().find_map(|u| match u {
			Update::ControlCall { call, line, .. } => Some((call, line)),
			_ => None,
		})
	});
	window.answer_control(call, answer.to_owned());
	(line, child.wait_with_output().expect("tern ends"))
}

#[test]
fn park_and_unpark_ask_the_window_showing_the_sessions() {
	let d = daemon("park");
	let (window, welcome) = connect(&d.socket);
	let ids = welcome.ids;
	let (work, other, tab, shell, parked) = (ids, ids + 1, ids + 2, ids + 3, ids + 4);
	let tmp = std::env::temp_dir().to_string_lossy().into_owned();
	// The parked block runs a program: the daemon lists it as a pane too.
	window.start(Spawn {
		pane:      parked,
		cwd:       tmp.clone(),
		program:   String::from("/bin/sh"),
		args:      vec![String::from("-c"), String::from("sleep 600")],
		cols:      80,
		rows:      24,
		theme:     None,
		keep_open: false,
		prompt:    None,
		plugin:    None,
		limits:    None,
		reopens:   None,
		folder_of: None,
	});
	window.publish(
		json!({
			"spaces": [
				{ "id": work, "name": "work", "park": { "quiet": [parked] } },
				{ "id": other, "name": "other" },
			],
			"space": work,
			"tabs": [{
				"id": tab, "space": work, "name": null, "root": { "Leaf": shell },
				"focus": shell, "zoomed": false,
			}],
			"active": tab,
			"panes": [
				{ "id": shell, "cwd": tmp, "command": null },
				{ "id": parked, "cwd": tmp, "command": null },
			],
			"recent": [],
		})
		.to_string(),
	);
	window.take_controls();
	// An answer on the same connection: the structure and the offer are in.
	window.inspect().expect("the daemon answers");
	let (shell_id, parked_id) = (shell.to_string(), parked.to_string());

	let (line, done) =
		relayed(&d.socket, &window, &["park", &format!("work/{shell}"), "--json"], r#"{"ok":true}"#);
	assert_eq!(line, format!("park block {shell}"));
	assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
	let printed: Value = serde_json::from_slice(&done.stdout).expect("JSON");
	assert_eq!(printed, json!({ "block": shell }));

	// A parked block is found by id and as session/block, the session it
	// is parked in; it comes back there unless another is named.
	let (line, done) = relayed(&d.socket, &window, &["unpark", &parked_id], r#"{"ok":true}"#);
	assert_eq!(line, format!("park unpark {parked}"));
	assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
	let (line, done) = relayed(
		&d.socket,
		&window,
		&["unpark", &format!("work/{parked}"), "other", "--no-focus"],
		r#"{"ok":true}"#,
	);
	assert_eq!(line, format!("park unpark {parked} in {other} quiet"));
	assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
	// Named by its program, once, though it is both parked and running.
	let (line, done) = relayed(&d.socket, &window, &["unpark", "sh"], r#"{"ok":true}"#);
	assert_eq!(line, format!("park unpark {parked}"));
	assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
	// Neither is relayed: no window answers, so each ends only by failing.
	let missing = tern(&d.socket, &["unpark", &format!("other/{parked}")]);
	assert_eq!(missing.status.code(), Some(1), "parked in work, not other");
	let missing = tern(&d.socket, &["unpark", &parked_id, "elsewhere"]);
	assert_eq!(missing.status.code(), Some(1), "no session elsewhere");

	// What the window refuses fails with its reason.
	let refusal = r#"{"ok":false,"error":"block 9 is not parked"}"#;
	let (_, refused) = relayed(&d.socket, &window, &["unpark", &shell_id], refusal);
	assert_eq!(refused.status.code(), Some(1));
	let why = String::from_utf8_lossy(&refused.stderr);
	assert!(why.contains("block 9 is not parked"), "{why}");
	let usage = tern(&d.socket, &["unpark", &shell_id, "other", "more"]);
	assert_eq!(usage.status.code(), Some(2));
}

#[test]
fn park_and_unpark_edit_the_sessions_with_no_window_on_the_machine() {
	let d = daemon("park-alone");
	let leave = |window: Client| {
		window.detach();
		eventually("the window to leave", || {
			json_of(&d.socket, &["inspect", "--json"])["clients"]
				.as_array()?
				.iter()
				.all(|c| c["kind"] != "window")
				.then_some(())
		});
	};
	// What the daemon keeps for the next window.
	let kept = || {
		let (window, welcome) = connect(&d.socket);
		leave(window);
		let json = welcome.layout.expect("a structure");
		serde_json::from_str::<Value>(&json).expect("the structure is JSON")
	};
	// A window opens a tab split between two programs and leaves.
	let (window, welcome) = connect(&d.socket);
	let ids = welcome.ids;
	let (work, tab, main, worker) = (ids, ids + 1, ids + 2, ids + 3);
	let tmp = std::env::temp_dir().to_string_lossy().into_owned();
	for pane in [main, worker] {
		window.start(Spawn {
			pane,
			cwd: tmp.clone(),
			program: String::from("/bin/sh"),
			args: vec![String::from("-c"), String::from("sleep 600")],
			cols: 80,
			rows: 24,
			theme: None,
			keep_open: false,
			prompt: None,
			plugin: None,
			limits: None,
			reopens: None,
			folder_of: None,
		});
	}
	let split = json!({
		"Split": { "id": ids + 4, "axis": "Row", "ratio": 0.5, "a": { "Leaf": main }, "b": { "Leaf": worker } }
	});
	window.publish(
		json!({
			"spaces": [{ "id": work, "name": "work" }],
			"space": work,
			"tabs": [{
				"id": tab, "space": work, "name": null, "root": split,
				"focus": main, "zoomed": false,
			}],
			"active": tab,
			"panes": [
				{ "id": main, "cwd": tmp, "command": null },
				{ "id": worker, "cwd": tmp, "command": null },
			],
			"recent": [],
		})
		.to_string(),
	);
	window.inspect().expect("the daemon answers");
	leave(window);
	let id = worker.to_string();
	let program = || json_of(&d.socket, &["process", &id, "--json"])["child"]["pid"].as_u64();
	let running = program();
	assert!(running.is_some());

	assert_eq!(json_of(&d.socket, &["park", &id, "--json"]), json!({ "block": worker }));
	let work = &json_of(&d.socket, &["ls", "--json"])["sessions"][0];
	assert_eq!(work["parked"][0]["id"], worker);
	assert_eq!(work["tabs"].as_array().map(Vec::len), Some(1));
	let again = tern(&d.socket, &["park", &id]);
	assert_eq!(again.status.code(), Some(1), "parked already");
	assert!(!again.stderr.is_empty());
	// Its program runs on, and a window attaching later finds the deck.
	assert_eq!(program(), running);
	let parked = kept();
	assert_eq!(parked["spaces"][0]["park"]["quiet"], json!([worker]));

	// --no-focus leaves the tab shown.
	let quiet = ["unpark", &id, "--no-focus", "--json"];
	assert_eq!(json_of(&d.socket, &quiet), json!({ "block": worker }));
	let back = kept();
	assert_eq!(back["active"], parked["active"]);
	assert_eq!(back["tabs"][1]["root"], json!({ "Leaf": worker }));
}

/// `tern review` routes its checkout, base, name and focus to a window that
/// takes opens; an old window and no window are told apart.
#[test]
fn review_asks_a_window_that_takes_opens() {
	let d = daemon("review");
	let tmp = tempfile::tempdir().expect("tmp");
	let path = tmp.path().canonicalize().expect("canonical");
	let path_text = path.to_string_lossy().into_owned();
	let (window, _) = connect(&d.socket);
	window.take_opens();
	window.inspect().expect("the daemon answers");

	let child = command(&d.socket, &[
		"review",
		"--base",
		"develop",
		"--name",
		"Feature",
		path_text.as_str(),
		"--json",
	])
	.stdout(Stdio::piped())
	.stderr(Stdio::piped())
	.spawn()
	.expect("tern review runs");
	let (call, asked) = eventually("the review open call", || {
		window.updates().into_iter().find_map(|u| match u {
			Update::OpenCall { call, request } => Some((call, request)),
			_ => None,
		})
	});
	let request: Value = serde_json::from_str(&asked).expect("the request is JSON");
	assert_eq!(request["files"], json!([]));
	assert_eq!(
		request["review"],
		json!({"path": path_text.as_str(), "base": "develop", "name": "Feature", "focus": false})
	);
	window.answer_open(call, json!({"reply": "opened", "blocks": [42]}).to_string());
	let done = child.wait_with_output().expect("tern review ends");
	assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
	let printed: Value = serde_json::from_slice(&done.stdout).expect("JSON");
	assert_eq!(printed, json!({"blocks": [42], "discarded": false}));

	// A window from before reviews opens no blocks; the command says why.
	let old = command(&d.socket, &["review", path_text.as_str()])
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.expect("tern review runs");
	let call = eventually("the old window's review open call", || {
		window.updates().into_iter().find_map(|u| match u {
			Update::OpenCall { call, .. } => Some(call),
			_ => None,
		})
	});
	window.answer_open(call, json!({"reply": "opened", "blocks": []}).to_string());
	let done = old.wait_with_output().expect("tern review ends");
	assert_eq!(done.status.code(), Some(1));
	let why = String::from_utf8_lossy(&done.stderr);
	assert!(why.contains("too old for reviews"), "{why}");

	// `--window` names the window, whichever one's pane asks and whatever
	// socket that window gave it.
	let (other, _) =
		Client::connect_as(&d.socket, ClientKind::Window, "2").expect("a second window");
	other.take_opens();
	other.inspect().expect("the daemon answers");
	let named = command(&d.socket, &["review", "--window", "2", path_text.as_str()])
		.env("TERN_WINDOW_SOCKET", tmp.path().join("nobody.sock"))
		.env("TERN_WINDOW_PANE", "7")
		.env("TERN_PANE_SOCKET", &d.socket)
		.env("TERN_PANE", "7")
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.expect("tern review runs");
	let (call, asked) = eventually("the named window's review open call", || {
		other.updates().into_iter().find_map(|u| match u {
			Update::OpenCall { call, request } => Some((call, request)),
			_ => None,
		})
	});
	let request: Value = serde_json::from_str(&asked).expect("the request is JSON");
	assert_eq!(request["pane"], Value::Null, "a pane would send it to the window showing that");
	other.answer_open(call, json!({"reply": "opened", "blocks": [43]}).to_string());
	let done = named.wait_with_output().expect("tern review ends");
	assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
	other.detach();

	// With no window taking opens, it fails at once.
	window.detach();
	let alone = tern(&d.socket, &["review", path_text.as_str()]);
	assert_eq!(alone.status.code(), Some(1));
	let why = String::from_utf8_lossy(&alone.stderr);
	assert!(why.contains("no Tern window takes review requests"), "{why}");
}

/// `tern plugin ARGS…` with Tern's config (and so its plugins directory)
/// in `config`, run there, and no daemon.
fn plugin(config: &Path, args: &[&str]) -> Output {
	let socket = config.join("no-daemon.sock");
	command(&socket, &[&["plugin"], args].concat())
		.current_dir(config)
		.output()
		.expect("tern plugin runs")
}

/// What `tern plugin ARGS…` printed, asserting it succeeded.
fn plugin_ok(config: &Path, args: &[&str]) -> String {
	let output = plugin(config, args);
	assert!(
		output.status.success(),
		"tern plugin {args:?} failed ({}): {}",
		output.status,
		String::from_utf8_lossy(&output.stderr)
	);
	String::from_utf8(output.stdout).expect("UTF-8 output")
}

/// What failed `tern plugin ARGS…` said.
fn plugin_err(config: &Path, args: &[&str]) -> String {
	let output = plugin(config, args);
	assert_eq!(output.status.code(), Some(1), "tern plugin {args:?} fails");
	String::from_utf8(output.stderr).expect("UTF-8 output")
}

#[test]
fn plugin_commands_install_list_link_and_remove_packages() {
	let config = tempfile::tempdir().expect("tmp");
	let config = std::fs::canonicalize(config.path()).expect("canonical");
	crate::english_settings(&config);
	let plugins = config.join("plugins");
	let fixture = checkout::crate_dir().join("../tern-plugins/fixtures/hello");
	let fixture = std::fs::canonicalize(fixture).expect("the fixture");
	let source = fixture.to_str().expect("UTF-8");
	let line = "hello 0.1.0 Hello — 4 blocks, 1 lenses, window  ready";

	assert_eq!(plugin_ok(&config, &["dir"]).trim(), plugins.to_str().expect("UTF-8"));
	assert_eq!(plugin_ok(&config, &["list"]).trim(), "no plugins");
	assert!(plugin_err(&config, &["reload"]).contains("no daemon running"));

	// Installed: a copy, listed from the directory with no daemon to ask.
	let installed = plugin_ok(&config, &["install", source]);
	let copy = plugins.join("hello");
	assert_eq!(
		installed,
		format!(
			"installed hello 0.1.0 → {}\nno daemon running; changes apply at next start\n",
			copy.display()
		)
	);
	assert!(copy.join("plugin.toml").is_file());
	assert_eq!(plugin_ok(&config, &["list"]).trim(), line);
	let listed = json_of_plugin(&config);
	assert_eq!(listed["plugins"][0]["id"], "hello");
	assert_eq!(listed["plugins"][0]["status"], "ready");

	// Again only with --force, which replaces the copy.
	let _ = plugin_err(&config, &["install", source]);
	std::fs::write(copy.join("stale"), "").expect("write");
	plugin_ok(&config, &["install", "--force", source]);
	assert!(copy.join("plugin.toml").is_file());
	assert!(!copy.join("stale").exists(), "--force replaces the copy");

	let removed = plugin_ok(&config, &["remove", "hello"]);
	assert!(removed.starts_with("removed hello"), "{removed}");
	assert!(!copy.exists());
	assert_eq!(plugin_ok(&config, &["list"]).trim(), "no plugins");
	assert!(plugin_err(&config, &["remove", "hello"]).contains("no plugin hello"));

	// Linked: a .path file naming the package where it is.
	let linked = plugin_ok(&config, &["link", source]);
	assert!(linked.starts_with(&format!("linked hello 0.1.0 → {source}\n")), "{linked}");
	let link = plugins.join("hello.path");
	assert_eq!(std::fs::read_to_string(&link).expect("the link").trim(), source);
	assert_eq!(plugin_ok(&config, &["list"]).trim(), line);
	assert!(plugin_err(&config, &["remove", "hello"]).contains("linked; use unlink"));
	let _ = plugin_err(&config, &["install", source]);
	let unlinked = plugin_ok(&config, &["unlink", "hello"]);
	assert!(unlinked.starts_with("unlinked hello"), "{unlinked}");
	assert!(!link.exists());
	assert!(fixture.join("plugin.toml").is_file(), "unlink leaves the package");
	assert!(plugin_err(&config, &["unlink", "hello"]).contains("no plugin hello"));

	// Not a plugin.
	let empty = config.join("empty");
	std::fs::create_dir(&empty).expect("mkdir");
	assert!(plugin_err(&config, &["install", "empty"]).contains("is not a plugin"));

	let types = plugin_ok(&config, &["types", "types"]);
	let file = config.join("types/tern.d.luau");
	assert_eq!(types.trim(), format!("wrote {}", file.display()));
	assert_eq!(std::fs::read_to_string(file).expect("the types"), tern_plugins::TYPES);
}

/// `tern plugin list --json` in `config`, parsed.
fn json_of_plugin(config: &Path) -> Value {
	let text = plugin_ok(config, &["list", "--json"]);
	serde_json::from_str(&text).unwrap_or_else(|e| panic!("no JSON ({e}): {text}"))
}

/// Runs `tern ARGS…` while each of `windows` answers the control lines the
/// daemon relays to it with what `answer` says for its index and the line
/// (`None`: stays connected without answering). Returns the command's
/// output and the lines the windows were asked.
fn tern_answered(
	socket: &Path,
	windows: &[&Client],
	args: &[&str],
	mut answer: impl FnMut(usize, &str) -> Option<Value>,
) -> (Output, Vec<String>) {
	let mut child = command(socket, args)
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.expect("tern starts");
	let deadline = Instant::now() + Duration::from_secs(5);
	let mut asked = Vec::new();
	while child.try_wait().expect("tern's status").is_none() {
		for (index, window) in windows.iter().enumerate() {
			for update in window.updates() {
				if let Update::ControlCall { call, line, .. } = update {
					if let Some(reply) = answer(index, &line) {
						window.answer_control(call, reply.to_string());
					}
					asked.push(line);
				}
			}
		}
		if Instant::now() >= deadline {
			let _ = child.kill();
			let _ = child.wait();
			panic!("tern {args:?} did not end; the windows were asked {asked:?}");
		}
		thread::sleep(Duration::from_millis(5));
	}
	(child.wait_with_output().expect("tern's output"), asked)
}

/// What `output` printed, asserting the command succeeded.
fn printed(output: &Output) -> &str {
	assert!(
		output.status.success(),
		"tern failed ({}): {}",
		output.status,
		String::from_utf8_lossy(&output.stderr)
	);
	std::str::from_utf8(&output.stdout).expect("UTF-8 output")
}

/// An agent's row as a window answers it.
fn agent_row(pane: u64, state: &str, last_message: Option<&str>) -> Value {
	json!({
		"pane": pane, "kind": "agent", "title": "fix the build", "command": "omp",
		"model": "opus", "state": state, "delivery_error": null,
		"last_message": last_message,
	})
}

/// A window's answer to `agents get`, with its queued-turn facts.
fn agent_answer(row: Value, pending: bool, reply: Option<&str>) -> Value {
	json!({
		"ok": true, "agent": row,
		"wait": { "pending": pending, "expects_reply": true, "reply": reply },
	})
}

#[test]
fn agents_asks_the_windows_for_their_agents_and_waits_until_one_is_idle() {
	let d = daemon("agents");
	let (first, _) = connect(&d.socket);
	let (second, _) =
		Client::connect_as(&d.socket, ClientKind::Window, "2").expect("a second window");
	let (_web, _) =
		Client::connect_as(&d.socket, ClientKind::Window, "web").expect("a window without controls");
	for window in [&first, &second] {
		window.take_controls();
		window.inspect().expect("the daemon answers");
	}
	let windows = [&first, &second];
	let list = |index: usize, _: &str| {
		Some(json!({
			"ok": true, "agents": [agent_row(7 + index as u64, "working", None)],
		}))
	};

	// The window of the command's key answers; each row names it.
	let (output, asked) = tern_answered(&d.socket, &windows, &["agents"], list);
	assert_eq!(printed(&output), "7\tworking\topus\tfix the build\n");
	assert_eq!(asked, ["agents list"]);
	let (output, _) =
		tern_answered(&d.socket, &windows, &["agents", "--json", "--window", "2"], list);
	let mut row = agent_row(8, "working", None);
	row["window"] = json!("2");
	let rows: Value = serde_json::from_str(printed(&output)).expect("JSON rows");
	assert_eq!(rows, json!([row]));

	// Both native windows answer, but the connected web window is skipped.
	let (output, asked) = tern_answered(&d.socket, &windows, &["agents", "--all-windows"], list);
	assert_eq!(
		printed(&output),
		"\"\"\t7\tworking\topus\tfix the build\n2\t8\tworking\topus\tfix the build\n"
	);
	assert_eq!(asked, ["agents list", "agents list"]);

	// A transcript asks for the agent as one word, with the count.
	let (output, asked) = tern_answered(
		&d.socket,
		&windows,
		&["agents", "transcript", "fix\t\"the\" build", "--last", "2"],
		|_, line| {
			let words = stencil_window::grammar::tokenize(line).expect("a control line");
			assert_eq!(words[2].text, "fix\t\"the\" build");
			let last: usize = words
				.get(3)
				.map_or(50, |word| word.text.parse().expect("a transcript count"));
			let conversation = [
				("user", "check formatting"),
				("assistant", "formatted"),
				("user", "read the tests"),
				("assistant", "read"),
				("user", "go"),
				("assistant", "done"),
			];
			let messages: Vec<_> = conversation[conversation.len().saturating_sub(last)..]
				.iter()
				.map(|(role, text)| json!({ "role": role, "text": text, "tools": [] }))
				.collect();
			Some(json!({ "ok": true, "messages": messages }))
		},
	);
	assert_eq!(printed(&output), "user: go\n\nassistant: done\n");
	assert_eq!(asked, ["agents transcript \"fix\\t\\\"the\\\" build\" 2"]);

	// Waiting finds the agent once, asks for its block until it is idle,
	// and prints what it said last.
	let mut polls = 0;
	let (output, asked) = tern_answered(
		&d.socket,
		&windows,
		&["agents", "wait", "fix the build", "--timeout", "30"],
		|_, _| {
			polls += 1;
			let row = if polls < 3 {
				agent_row(7, "working", None)
			} else {
				agent_row(7, "idle", Some("all green"))
			};
			Some(agent_answer(row, false, (polls >= 3).then_some("reply")))
		},
	);
	assert_eq!(printed(&output), "all green\n");
	assert_eq!(asked, ["agents get \"fix the build\"", "agents get \"7\"", "agents get \"7\""]);

	// An agent still working when the time is up exits 124, as `tern wait`.
	let (output, _) =
		tern_answered(&d.socket, &windows, &["agents", "wait", "7", "--timeout", "0.3"], |_, _| {
			Some(agent_answer(agent_row(7, "working", None), false, None))
		});
	assert_eq!(output.status.code(), Some(124), "{}", String::from_utf8_lossy(&output.stderr));

	// An agent that exits can no longer become idle.
	let (output, _) = tern_answered(&d.socket, &windows, &["agents", "wait", "7"], |_, _| {
		Some(agent_answer(agent_row(7, "exited", None), false, None))
	});
	assert_eq!(output.status.code(), Some(1), "{}", String::from_utf8_lossy(&output.stderr));

	// What the window refuses, the command fails with.
	let (output, _) =
		tern_answered(&d.socket, &windows, &["agents", "transcript", "nobody"], |_, _| {
			Some(json!({ "ok": false, "error": "no agent is named nobody" }))
		});
	assert_eq!(output.status.code(), Some(1));
	let stderr = String::from_utf8_lossy(&output.stderr);
	assert!(stderr.contains("no agent is named nobody"), "{stderr}");
}

#[test]
fn agents_wait_reads_a_reply_ready_during_the_last_poll_interval() {
	let d = daemon("agents-last-poll");
	let (window, _) = connect(&d.socket);
	window.take_controls();
	window.inspect().expect("the daemon answers");

	// The agent finishes after the first snapshot, or in the last case
	// after the early read but in time for the regular poll.
	for (timeout, working) in [("0.25", 1), ("0.26", 1), ("0.31", 2)] {
		let mut polls = 0;
		let (output, _) = tern_answered(
			&d.socket,
			&[&window],
			&["agents", "wait", "7", "--timeout", timeout],
			|_, _| {
				polls += 1;
				if polls <= working {
					Some(agent_answer(agent_row(7, "working", None), false, None))
				} else {
					Some(agent_answer(agent_row(7, "idle", Some("done")), false, Some("reply")))
				}
			},
		);
		assert_eq!(printed(&output), "done\n", "timeout {timeout}");
	}
}

#[test]
fn agents_wait_times_out_when_a_connected_window_does_not_answer_in_time() {
	let d = daemon("agents-timeout");
	let (window, _) = connect(&d.socket);
	window.take_controls();
	window.inspect().expect("the daemon answers");

	for answers_first in [false, true] {
		let mut first = true;
		let (output, asked) = tern_answered(
			&d.socket,
			&[&window],
			&["agents", "wait", "7", "--timeout", "1"],
			|_, _| {
				if !answers_first {
					return None;
				}
				if std::mem::take(&mut first) {
					return Some(agent_answer(agent_row(7, "working", None), false, None));
				}
				// Polling starts after 250 ms: this answer misses the whole
				// wait's deadline but not a new one-second deadline.
				thread::sleep(Duration::from_millis(850));
				Some(agent_answer(agent_row(7, "idle", Some("too late")), false, Some("reply")))
			},
		);
		assert_eq!(output.status.code(), Some(124), "{}", String::from_utf8_lossy(&output.stderr));
		assert!(output.stdout.is_empty());
		assert_eq!(asked.len(), if answers_first { 2 } else { 1 });
	}
}

#[test]
fn agents_wait_returns_when_the_agent_needs_input_only_if_asked() {
	let d = daemon("agents-until");
	let (window, _) = connect(&d.socket);
	window.take_controls();
	window.inspect().expect("the daemon answers");

	let wait = |until: &[&str], states: &[&str]| {
		let mut polls = 0;
		let args = [&["agents", "wait", "7", "--timeout", "4"], until].concat();
		tern_answered(&d.socket, &[&window], &args, |_, line| {
			if line.starts_with("agents settled ") {
				return Some(json!({ "ok": true, "settled": false }));
			}
			let state = states.get(polls).or(states.last())?;
			polls += 1;
			let row = agent_row(7, state, Some("which one?"));
			Some(agent_answer(row, false, Some("reply")))
		})
	};
	// It ends at the last of the states the agent goes through.
	for (until, states) in [
		(&[][..], ["waiting_input", "idle"]),
		(&["--until", "waiting_input"], ["idle", "waiting_input"]),
		(&["--until", "idle,waiting_input"], ["working", "waiting_input"]),
		(&["--until", "idle,waiting_input"], ["working", "idle"]),
	] {
		let (output, _) = wait(&[until, &["--json"]].concat(), &states);
		let row: Value = serde_json::from_str(printed(&output)).expect("a row");
		assert_eq!(row["state"], states[1], "{until:?}");
	}

	// Without JSON, the state comes before the message.
	for state in ["idle", "waiting_input"] {
		let (output, _) = wait(&["--until", "idle,waiting_input"], &[state]);
		assert_eq!(printed(&output), format!("{state}\nwhich one?\n"));
	}

	let (output, asked) = wait(&["--until", "idle,done"], &[]);
	assert_eq!(output.status.code(), Some(2));
	assert!(asked.is_empty(), "{asked:?}");
}

#[test]
fn agents_wait_returns_an_open_question_but_not_one_just_answered() {
	let d = daemon("agents-answered");
	let (window, welcome) = connect(&d.socket);
	window.take_controls();
	let (session, tab, agent) = (welcome.ids, welcome.ids + 1, welcome.ids + 2);
	let tmp = std::env::temp_dir().to_string_lossy().into_owned();
	// It asks "One?", reads its answer without saying so, and asks "Two?"
	// after one more line.
	let program = "printf '\\033]7501;state=blocked:msg=T25lPw==\\007'; read a; read b; printf \
	               '\\033]7501;state=blocked:msg=VHdvPw==\\007'; read c";
	window.start(Spawn {
		pane:      agent,
		cwd:       tmp.clone(),
		program:   String::from("/bin/sh"),
		args:      vec![String::from("-c"), String::from(program)],
		cols:      80,
		rows:      24,
		theme:     None,
		keep_open: false,
		prompt:    None,
		plugin:    None,
		limits:    None,
		reopens:   None,
		folder_of: None,
	});
	window.publish(
		json!({
			"spaces": [{ "id": session, "name": "work" }],
			"space": session,
			"tabs": [{
				"id": tab, "space": session, "name": null, "root": { "Leaf": agent },
				"focus": agent, "zoomed": false,
			}],
			"active": tab,
			"panes": [{ "id": agent, "cwd": tmp, "command": null }],
			"recent": [],
		})
		.to_string(),
	);
	// An answer on the same connection: the structure is in.
	window.inspect().expect("the daemon answers");
	let block = agent.to_string();
	Feed::start(&d.socket, &["--filter", "status_changed"])
		.until("the first question", |event| event["state"] == "waiting_input");

	// The window shows the agent waiting all along.
	let wait = |timeout: &str| {
		let args = ["agents", "wait", &block, "--until", "idle,waiting_input", "--timeout", timeout];
		tern_answered(&d.socket, &[&window], &args, |_, line| {
			if line.starts_with("agents settled ") {
				let inspect = window.inspect().expect("the daemon answers");
				let info = inspect.panes.iter().find(|info| info.pane == agent)?;
				return Some(json!({ "ok": true, "settled": info.settled }));
			}
			Some(agent_answer(agent_row(agent, "waiting_input", None), false, None))
		})
		.0
	};
	assert_eq!(printed(&wait("4")), "waiting_input\n", "nobody answered");

	ok(&d.socket, &["send", &block, "keys", "Enter"]);
	let output = wait("1");
	assert_eq!(output.status.code(), Some(124), "{}", String::from_utf8_lossy(&output.stderr));

	ok(&d.socket, &["send", &block, "keys", "Enter"]);
	assert_eq!(printed(&wait("4")), "waiting_input\n", "it asks something else");
}

#[test]
fn agents_wait_does_not_switch_to_a_pane_named_after_the_closed_pane() {
	let d = daemon("agents-closed");
	let (window, _) = connect(&d.socket);
	window.take_controls();
	window.inspect().expect("the daemon answers");

	let (output, _) = tern_answered(
		&d.socket,
		&[&window],
		&["agents", "wait", "fix the build", "--timeout", "3"],
		|_, line| {
			let row = if line == "agents get \"fix the build\"" {
				agent_row(7, "working", None)
			} else {
				let mut replacement = agent_row(8, "idle", Some("different agent"));
				replacement["title"] = json!("7");
				replacement
			};
			Some(agent_answer(row, false, None))
		},
	);
	assert_eq!(output.status.code(), Some(1), "{}", String::from_utf8_lossy(&output.stderr));
	assert!(output.stdout.is_empty(), "the replacement agent must not answer");
}

#[test]
fn agents_wait_does_not_print_the_previous_reply_while_a_prompt_is_queued() {
	let d = daemon("agents-queued");
	let (window, _) = connect(&d.socket);
	window.take_controls();
	window.inspect().expect("the daemon answers");

	let mut replies = [
		agent_answer(agent_row(7, "working", Some("old reply")), true, Some("old")),
		agent_answer(agent_row(7, "idle", Some("old reply")), false, Some("old")),
		agent_answer(agent_row(7, "idle", Some("new reply")), false, Some("new")),
	]
	.into_iter();
	let (output, _) =
		tern_answered(&d.socket, &[&window], &["agents", "wait", "7", "--timeout", "3"], |_, _| {
			replies.next()
		});
	assert_eq!(printed(&output), "new reply\n");
}
