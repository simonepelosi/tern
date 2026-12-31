//! `tern web serve` end to end, against a real `tern daemon` on a temporary
//! socket: the token gates both `WebSockets`, `/api` scripts the sessions a
//! stand-in window follows live and pushes events, and a client speaking
//! the wire protocol over `/wire` is a window of the same daemon, whose
//! hosted Carly parks, resumes and moves between tabs.
#![cfg(all(unix, hosts))]

use std::{
	collections::VecDeque,
	fs::OpenOptions,
	io::{BufRead as _, BufReader, Read, Write as _},
	os::unix::fs::OpenOptionsExt as _,
	path::{Path, PathBuf},
	process::{Child, Command, Stdio},
	thread,
	time::{Duration, Instant},
};

use serde_json::{Value, json};
use stencil_term::Config;
use tern::daemon::{
	client::{Client, Update, Welcome},
	identity::{Hop, Identity, Method},
	script::{Launch, Script},
	wire::{self, ClientKind, Reply, Request, Spawn, Until},
};

use crate::{
	checkout,
	structures::{one_session, session_names},
};

/// The token the server is started with.
const TOKEN: &str = "0123456789abcdef0123456789abcdef";

/// A daemon on its own socket, killed when dropped.
struct Daemon {
	/// The process.
	child:  Child,
	/// Its socket.
	socket: PathBuf,
}

impl Drop for Daemon {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
		let _ = std::fs::remove_file(&self.socket);
		let _ = std::fs::remove_file(self.socket.with_added_extension("state"));
	}
}

/// Starts `tern daemon` on a fresh socket; blocks run `/bin/sh` as their
/// login shell there.
fn daemon(name: &str) -> Daemon {
	let socket = std::env::temp_dir().join(format!("tern-web-{name}-{}.sock", std::process::id()));
	let _ = std::fs::remove_file(&socket);
	let child = Command::new(checkout::tern())
		.args(["daemon", "--socket"])
		.arg(&socket)
		.env("SHELL", "/bin/sh")
		.spawn()
		.expect("the daemon starts");
	Daemon { child, socket }
}

/// Connects a stand-in window, waiting for the daemon to listen.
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

/// `tern web serve` for the daemon on a socket, killed when dropped.
struct Web {
	/// The process.
	child:  Child,
	/// Where it listens.
	addr:   String,
	/// Its token file and web client.
	_files: tempfile::TempDir,
}

impl Drop for Web {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

/// Starts `tern web serve` on a free loopback port for the daemon on
/// `socket`, with [`TOKEN`] and a one-page web client.
fn web(socket: &Path) -> Web {
	let files = tempfile::tempdir().expect("a directory");
	let token = files.path().join("token");
	OpenOptions::new()
		.write(true)
		.create_new(true)
		.mode(0o600)
		.open(&token)
		.and_then(|mut f| f.write_all(TOKEN.as_bytes()))
		.expect("the token is written");
	let assets = files.path().join("assets");
	std::fs::create_dir_all(assets.join("pkg")).expect("the client's directory");
	std::fs::write(assets.join("index.html"), "<p>tern</p>").expect("the page");
	std::fs::write(assets.join("pkg/client.wasm"), b"\0asm").expect("the module");
	let mut child = Command::new(checkout::tern())
		.args(["web", "serve", "--listen", "127.0.0.1:0", "--token"])
		.arg(&token)
		.arg("--assets")
		.arg(&assets)
		.env("TERN_CONFIG_DIR", files.path().join("config"))
		.env("TERN_DAEMON_SOCKET", socket)
		.env_remove("TERN_PANE_SOCKET")
		.env_remove("TERN_WINDOW_KEY")
		.stdout(Stdio::piped())
		.spawn()
		.expect("tern web serve runs");
	let mut line = String::new();
	BufReader::new(child.stdout.take().expect("its output"))
		.read_line(&mut line)
		.expect("it says where it listens");
	let said: Value = serde_json::from_str(&line).expect("a JSON line");
	let addr = said["listening"].as_str().expect("an address").to_owned();
	assert!(
		said["url"]
			.as_str()
			.is_some_and(|u| u.ends_with(&format!("?token={TOKEN}"))),
		"{said}"
	);
	Web { child, addr, _files: files }
}

#[test]
fn serve_refuses_to_start_while_sharing_is_off() {
	let config = tempfile::tempdir().expect("a directory");
	std::fs::write(config.path().join("settings.json"), r#"{"share_sessions": false}"#)
		.expect("the settings");
	let mut child = Command::new(checkout::tern())
		.args(["web", "serve", "--listen", "127.0.0.1:0"])
		.env("TERN_CONFIG_DIR", config.path())
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.spawn()
		.expect("tern web serve runs");
	let deadline = Instant::now() + Duration::from_secs(10);
	let status = loop {
		if let Some(status) = child.try_wait().expect("its status") {
			break status;
		}
		if Instant::now() >= deadline {
			let _ = child.kill();
			let _ = child.wait();
			panic!("tern web serve kept serving with sharing off");
		}
		thread::sleep(Duration::from_millis(20));
	};
	assert!(!status.success(), "it fails");
	let mut said = String::new();
	child
		.stdout
		.take()
		.expect("its output")
		.read_to_string(&mut said)
		.expect("its output reads");
	assert!(said.is_empty(), "it never listened: {said}");
}

/// A plain request to `addr`: the whole response.
fn http(addr: &str, request: &str) -> String {
	let mut stream = std::net::TcpStream::connect(addr).expect("connects");
	stream.write_all(request.as_bytes()).expect("sends");
	let mut response = String::new();
	stream.read_to_string(&mut response).expect("a response");
	response
}

/// A WebSocket client: masked frames out, whole messages in.
struct Socket {
	/// The connection.
	stream: BufReader<std::net::TcpStream>,
}

/// A message from the server.
#[derive(Debug)]
enum Message {
	/// Text.
	Text(String),
	/// Binary.
	Binary(Vec<u8>),
	/// A close, with its code.
	Close(u16),
}

impl Socket {
	/// Opens `path` on `addr` sending `headers` too: the socket, or the
	/// refusal's status line.
	fn open(addr: &str, path: &str, headers: &str) -> Result<Self, String> {
		let mut stream = std::net::TcpStream::connect(addr).expect("connects");
		stream
			.set_read_timeout(Some(Duration::from_secs(20)))
			.expect("a timeout");
		write!(
			stream,
			"GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: \
			 Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: \
			 13\r\n{headers}\r\n"
		)
		.expect("sends the handshake");
		let mut stream = BufReader::new(stream);
		let mut status = String::new();
		stream.read_line(&mut status).expect("a status line");
		let mut accept = None;
		loop {
			let mut line = String::new();
			stream.read_line(&mut line).expect("a header");
			if line.trim().is_empty() {
				break;
			}
			if let Some((name, value)) = line.split_once(':')
				&& name.eq_ignore_ascii_case("sec-websocket-accept")
			{
				accept = Some(value.trim().to_owned());
			}
		}
		if !status.starts_with("HTTP/1.1 101") {
			return Err(status.trim().to_owned());
		}
		assert_eq!(accept.as_deref(), Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="), "the RFC's accept key");
		Ok(Self { stream })
	}

	/// Sends one masked frame of `opcode`.
	fn send(&mut self, opcode: u8, payload: &[u8]) {
		let mask = [0x9a, 0x0b, 0x7c, 0x3d];
		let mut frame = vec![0x80 | opcode];
		match payload.len() {
			n if n < 126 => frame.push(0b1000_0000 | n as u8),
			n if n <= 0xffff => {
				frame.push(0b1000_0000 | 0x7e);
				frame.extend_from_slice(&(n as u16).to_be_bytes());
			},
			n => {
				frame.push(0x80 | 127);
				frame.extend_from_slice(&(n as u64).to_be_bytes());
			},
		}
		frame.extend_from_slice(&mask);
		frame.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
		self
			.stream
			.get_mut()
			.write_all(&frame)
			.expect("sends a frame");
	}

	/// Sends `request` as one wire frame.
	fn send_wire(&mut self, request: &Request) {
		let payload = request.encode();
		let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
		frame.extend_from_slice(&payload);
		self.send(0x2, &frame);
	}

	/// The next message.
	fn receive(&mut self) -> Message {
		let mut head = [0; 2];
		self.stream.read_exact(&mut head).expect("a frame");
		assert_eq!(head[0] & 0x80, 0x80, "the server sends whole messages");
		assert_eq!(head[1] & 0x80, 0, "the server does not mask");
		let len = match head[1] & 0x7f {
			126 => {
				let mut len = [0; 2];
				self.stream.read_exact(&mut len).expect("a length");
				u16::from_be_bytes(len) as usize
			},
			127 => {
				let mut len = [0; 8];
				self.stream.read_exact(&mut len).expect("a length");
				u64::from_be_bytes(len) as usize
			},
			len => len as usize,
		};
		let mut payload = vec![0; len];
		self.stream.read_exact(&mut payload).expect("a payload");
		match head[0] & 0x0f {
			0x1 => Message::Text(String::from_utf8(payload).expect("UTF-8")),
			0x2 => Message::Binary(payload),
			0x8 => Message::Close(u16::from_be_bytes([payload[0], payload[1]])),
			other => panic!("an unexpected opcode {other}"),
		}
	}

	/// The next daemon reply.
	fn next_reply(&mut self) -> Reply {
		let Message::Binary(frame) = self.receive() else {
			panic!("the wire carries binary messages");
		};
		let len = u32::from_le_bytes(frame[..4].try_into().expect("a prefix")) as usize;
		assert_eq!(len, frame.len() - 4, "one message is one whole frame");
		Reply::decode(bytes::Bytes::from(frame).slice(4..)).expect("a reply")
	}
}

/// `/api`: requests answered by id, pushed events kept until asked for.
struct Api {
	/// The socket.
	socket: Socket,
	/// The next request's id.
	next:   u64,
	/// Messages that were not the answer waited for.
	heard:  VecDeque<Value>,
}

impl Api {
	/// Connects with the token.
	fn open(addr: &str) -> Self {
		let socket = Socket::open(addr, &format!("/api?token={TOKEN}"), "").expect("upgrades");
		Self { socket, next: 1, heard: VecDeque::new() }
	}

	/// The next JSON message.
	fn message(&mut self) -> Value {
		match self.socket.receive() {
			Message::Text(text) => serde_json::from_str(&text).expect("JSON"),
			other => panic!("the API speaks JSON text, not {other:?}"),
		}
	}

	/// Calls `method` with `params`: its answer.
	fn answer(&mut self, method: &str, params: Value) -> Value {
		let id = self.next;
		self.next += 1;
		let request = json!({ "id": id, "method": method, "params": params }).to_string();
		self.socket.send(0x1, request.as_bytes());
		loop {
			let message = self.message();
			if message["id"] == id {
				return message;
			}
			self.heard.push_back(message);
		}
	}

	/// Calls `method` with `params`: its result, asserting it succeeded.
	fn call(&mut self, method: &str, params: Value) -> Value {
		let answer = self.answer(method, params);
		assert!(answer.get("error").is_none(), "{method} failed: {answer}");
		answer["result"].clone()
	}

	/// The first pushed event that satisfies `done`.
	fn event(&mut self, done: impl Fn(&Value) -> bool) -> Value {
		if let Some(at) = self
			.heard
			.iter()
			.position(|m| m.get("event").is_some() && done(m))
		{
			return self.heard.remove(at).expect("found");
		}
		loop {
			let message = self.message();
			if message.get("event").is_some() && done(&message) {
				return message;
			}
		}
	}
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

#[test]
fn the_token_gates_both_sockets_but_not_the_web_client() {
	let d = daemon("gate");
	let _window = connect(&d.socket);
	let w = web(&d.socket);
	for path in ["/api", "/wire", "/api?token=0123456789abcdef0123456789abcdee"] {
		let refused = Socket::open(&w.addr, path, "").err();
		assert!(refused.as_deref().is_some_and(|s| s.contains(" 401 ")), "{path}: {refused:?}");
	}
	let foreign =
		Socket::open(&w.addr, &format!("/api?token={TOKEN}"), "Origin: http://evil.example\r\n")
			.err();
	assert!(foreign.as_deref().is_some_and(|s| s.contains(" 403 ")), "{foreign:?}");
	let own = format!("Origin: http://{}\r\n", w.addr);
	assert!(Socket::open(&w.addr, &format!("/api?token={TOKEN}"), &own).is_ok());

	let page = http(&w.addr, "GET / HTTP/1.1\r\n\r\n");
	assert!(page.starts_with("HTTP/1.1 200") && page.ends_with("<p>tern</p>"), "{page}");
	let module = http(&w.addr, "GET /pkg/client.wasm HTTP/1.1\r\n\r\n");
	assert!(module.contains("Content-Type: application/wasm\r\n"), "{module}");
	let outside = http(&w.addr, "GET /../token HTTP/1.1\r\n\r\n");
	assert!(outside.starts_with("HTTP/1.1 404"), "{outside}");
}

#[test]
fn the_api_scripts_what_windows_show_and_pushes_events() {
	let d = daemon("api");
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
	window.inspect().expect("the structure is in");
	let w = web(&d.socket);
	let mut api = Api::open(&w.addr);

	let ls = api.call("ls", json!({}));
	assert_eq!(ls["sessions"][0]["name"], "work", "{ls:#}");
	assert_eq!(ls["sessions"][0]["tabs"][0]["blocks"][0]["id"], shell, "{ls:#}");
	let unknown = api.answer("lss", Value::Null);
	assert_eq!(unknown["error"]["kind"], "unknown_method", "{unknown}");
	let missing = api.answer("split", json!({ "dir": "right" }));
	assert_eq!(missing["error"]["kind"], "invalid_params", "{missing}");

	assert_eq!(api.call("events", json!({ "filter": ["pane_spawned"] })), Value::Null);
	let created = api.call(
		"split",
		json!({
			"block": shell,
			"dir": "right",
			"command": "echo web-$((6*7))",
			"keep_open": true,
		}),
	);
	assert_eq!((&created["session"], &created["tab"]), (&json!(session), &json!(tab)));
	let new = created["block"].as_u64().expect("the new block");
	let layout = next_layout(&window);
	let split = &layout["tabs"][0]["root"]["Split"];
	assert_eq!((&split["a"], &split["b"]), (&json!({ "Leaf": shell }), &json!({ "Leaf": new })));
	assert!(window.take_terminal(new, Config::default()).is_some(), "the window has its screen");
	api.event(|e| e["event"] == "pane_spawned" && e["pane"] == new);

	let waited = api.call("wait", json!({ "block": new.to_string(), "timeout": 20 }));
	assert_eq!(waited, json!({ "block": new, "status": 0 }));
	let captured = api.call("capture", json!({ "block": new }));
	assert!(
		captured["text"]
			.as_str()
			.is_some_and(|t| t.contains("web-42")),
		"{captured}"
	);
}

#[test]
fn panes_a_script_starts_for_a_tailnet_peer_name_the_peer() {
	let d = daemon("peer-script");
	let _window = connect(&d.socket);
	let peer = Identity {
		hops: vec![Hop::new("mallory@github", Method::Tailscale, "100.64.0.9", "box", "me")],
	};
	let mut script = Script::connect_to(&d.socket).expect("the script connects");
	script.act_for(peer.clone());
	let launch = Launch {
		command: Some(String::from("echo \"$TERN_IDENTITY\"")),
		keep_open: true,
		..Launch::default()
	};
	let block = script
		.new_session("peer", &launch)
		.expect("a session")
		.block;
	script
		.wait(block, Until::Exit, Some(Duration::from_secs(20)))
		.expect("its program ends");
	let what = stencil_term::Capture { scrollback: false, surfaces: false };
	let text = script
		.capture(block, stencil_term::CaptureFormat::Text, what)
		.expect("its screen");
	assert!(text.contains("mallory@github"), "{text}");

	let mut elsewhere = script.in_window("other").expect("another window's script");
	// Answered on the same connection, so after it said whom it acts for.
	elsewhere.reload().expect("the daemon answers");
	assert!(
		elsewhere
			.inspect()
			.clients
			.iter()
			.any(|c| c.kind == ClientKind::Cli
				&& c.window.as_deref() == Some("other")
				&& c.identity == peer),
		"a script it opens for another window acts for the peer too"
	);
}

#[test]
fn a_wire_client_over_the_websocket_is_a_window() {
	let d = daemon("wire");
	let _window = connect(&d.socket);
	let w = web(&d.socket);

	// Nothing before the hello.
	let mut rude = Socket::open(&w.addr, &format!("/wire?token={TOKEN}"), "").expect("upgrades");
	rude.send_wire(&Request::Focus);
	assert!(matches!(rude.receive(), Message::Close(1008)));

	let mut browser = Socket::open(&w.addr, &format!("/wire?token={TOKEN}"), "").expect("upgrades");
	// A hop the browser claims is not believed: the token acts as the
	// daemon's own user.
	let claimed = Identity {
		hops: vec![Hop::new("mallory@github", Method::Tailscale, "100.64.0.9", "box", "root")],
	};
	browser.send_wire(&Request::Hello {
		version:  wire::VERSION,
		identity: Some(claimed),
		kind:     ClientKind::Window,
		window:   String::new(),
		fresh:    false,
		every:    false,
		native:   false,
	});
	let Reply::Welcome { ids, panes, identity, .. } = browser.next_reply() else {
		panic!("the daemon welcomes the browser first");
	};
	assert_eq!(identity.acting().method, Method::Local, "{identity:?}");
	for _ in 0..panes * 2 {
		browser.next_reply();
	}
	browser.send_wire(&Request::Spawn(Spawn {
		pane:      ids,
		cwd:       std::env::temp_dir().to_string_lossy().into_owned(),
		program:   String::from("/bin/sh"),
		args:      vec![String::from("-c"), String::from("echo wire-$((6*7)); sleep 5")],
		cols:      80,
		rows:      24,
		theme:     None,
		keep_open: false,
		prompt:    None,
		plugin:    None,
		limits:    None,
		reopens:   None,
		folder_of: None,
	}));
	let mut output = Vec::new();
	let deadline = Instant::now() + Duration::from_secs(20);
	while !String::from_utf8_lossy(&output).contains("wire-42") {
		assert!(Instant::now() < deadline, "no output: {}", String::from_utf8_lossy(&output));
		if let Reply::Output { pane, bytes, .. } = browser.next_reply()
			&& pane == ids
		{
			output.extend(bytes);
		}
	}

	// A Files tree runs on the daemon's machine for the browser too.
	let tmp = tempfile::tempdir().expect("a directory");
	std::fs::write(tmp.path().join("seen.txt"), "").expect("write");
	let root = tmp.path().canonicalize().expect("real path");
	let opts = stencil_files::proto::Opts::default();
	let open = stencil_files::proto::Request::Open { root, opts };
	browser.send_wire(&Request::Fs { id: 3, request: open });
	let list = stencil_files::proto::Request::List { dir: Vec::new(), prio: Default::default() };
	browser.send_wire(&Request::Fs { id: 3, request: list });
	let deadline = Instant::now() + Duration::from_secs(20);
	loop {
		assert!(Instant::now() < deadline, "the tree never listed its root");
		match browser.next_reply() {
			Reply::Fs { id: 3, event: stencil_files::proto::Event::Opened { error, .. } } => {
				assert_eq!(error, None);
			},
			Reply::Fs { id: 3, event: stencil_files::proto::Event::Listed { listing, .. } } => {
				assert!(listing.iter().any(|e| e.name == b"seen.txt"), "{listing:?}");
				break;
			},
			_ => {},
		}
	}
}

/// A tab in a phone's or tablet's browser asks for every window: through
/// the WebSocket it is welcomed with every window's sessions together.
#[test]
fn a_wire_client_asking_for_every_window_is_welcomed_with_every_windows_sessions() {
	let d = daemon("every");
	let (first, _) = connect(&d.socket);
	let (second, _) = Client::connect_as(&d.socket, ClientKind::Window, "2").expect("window 2");
	first
		.swap_layout(0, one_session(1, "one").to_string())
		.expect("window 1's goes in");
	second
		.swap_layout(0, one_session(2, "two").to_string())
		.expect("window 2's goes in");
	let w = web(&d.socket);
	let mut browser = Socket::open(&w.addr, &format!("/wire?token={TOKEN}"), "").expect("upgrades");
	browser.send_wire(&Request::Hello {
		version:  wire::VERSION,
		identity: None,
		kind:     ClientKind::Window,
		window:   String::new(),
		fresh:    false,
		every:    true,
		native:   false,
	});
	let Reply::Welcome { layout, .. } = browser.next_reply() else {
		panic!("the daemon welcomes the browser first");
	};
	assert_eq!(session_names(layout.as_deref()), ["one", "two"]);
}

#[test]
fn a_browser_tab_cannot_inject_or_inherit_graphical_session_env_over_the_websocket() {
	use std::collections::BTreeMap;

	let dir = tempfile::tempdir().expect("tmp");
	let socket = dir.path().join("web-session-env.sock");
	let mut cmd = Command::new(checkout::tern());
	cmd.args(["daemon", "--socket"])
		.arg(&socket)
		.env("SHELL", "/bin/sh")
		.env_remove("DISPLAY")
		.env_remove("WAYLAND_DISPLAY")
		.env_remove("XAUTHORITY")
		.env_remove("HYPRLAND_INSTANCE_SIGNATURE");
	let d = Daemon { child: cmd.spawn().expect("daemon starts"), socket: socket.clone() };
	let (probe, _) = connect(&d.socket);
	probe.detach();

	let wait_env = |path: &Path| -> String {
		let deadline = Instant::now() + Duration::from_secs(10);
		loop {
			if let Ok(text) = std::fs::read_to_string(path)
				&& text.contains("DONE\n")
			{
				return text;
			}
			assert!(Instant::now() < deadline, "{} never wrote env output", path.display());
			thread::sleep(Duration::from_millis(20));
		}
	};
	let env_script = |path: &Path| {
		format!(
			"printf 'DISPLAY=%s\\nWAYLAND_DISPLAY=%s\\nDONE\\n' \"${{DISPLAY:-}}\" \
			 \"${{WAYLAND_DISPLAY:-}}\" > '{}'",
			path.display()
		)
	};

	// 1. Start a pane from a verified native local window carrying desktop env.
	let mut native = std::os::unix::net::UnixStream::connect(&socket).expect("native connects");
	let native_hello = Request::Hello {
		version:  wire::VERSION,
		identity: None,
		kind:     ClientKind::Window,
		window:   String::new(),
		fresh:    false,
		every:    false,
		native:   true,
	};
	wire::write_frame(&mut native, &native_hello.frame().expect("hello")).expect("send hello");
	let welcome_frame = wire::read_frame(&mut native).expect("native welcome");
	let Reply::Welcome { ids: native_ids, .. } =
		Reply::decode(bytes::Bytes::from(welcome_frame)).expect("welcome")
	else {
		panic!("expected Welcome");
	};
	let native_session = Request::SessionEnv(BTreeMap::from([
		(String::from("DISPLAY"), String::from(":71")),
		(String::from("WAYLAND_DISPLAY"), String::from("wayland-71")),
	]));
	wire::write_frame(&mut native, &native_session.frame().expect("session_env"))
		.expect("send session_env");
	let native_pane = native_ids + 1;
	let native_out = dir.path().join("native-pane.env");
	wire::write_frame(
		&mut native,
		&Request::Spawn(Spawn {
			pane:      native_pane,
			cwd:       dir.path().to_string_lossy().into_owned(),
			folder_of: None,
			program:   String::from("/bin/sh"),
			args:      vec![String::from("-c"), env_script(&native_out)],
			cols:      80,
			rows:      24,
			theme:     None,
			keep_open: true,
			prompt:    None,
			plugin:    None,
			limits:    None,
			reopens:   None,
		})
		.frame()
		.expect("spawn"),
	)
	.expect("send spawn");
	let native_env = wait_env(&native_out);
	assert!(native_env.contains("DISPLAY=:71\n"), "{native_env}");
	assert!(native_env.contains("WAYLAND_DISPLAY=wayland-71\n"), "{native_env}");

	// 2. Connect a token-authenticated browser over `/wire`, attempting to claim
	//    `native: true` and send `Request::SessionEnv`.
	let w = web(&d.socket);
	let mut browser = Socket::open(&w.addr, &format!("/wire?token={TOKEN}"), "").expect("upgrades");
	browser.send_wire(&Request::Hello {
		version:  wire::VERSION,
		identity: None,
		kind:     ClientKind::Window,
		window:   String::new(),
		fresh:    false,
		every:    false,
		native:   true,
	});
	let Reply::Welcome { ids, .. } = browser.next_reply() else {
		panic!("the daemon welcomes the browser first");
	};
	browser.send_wire(&Request::SessionEnv(BTreeMap::from([
		(String::from("DISPLAY"), String::from(":77")),
		(String::from("WAYLAND_DISPLAY"), String::from("wayland-77")),
	])));

	// Fresh spawn from the browser gets neither forged nor native desktop env.
	let spawn_out = dir.path().join("web-pane.env");
	browser.send_wire(&Request::Spawn(Spawn {
		pane:      ids + 1,
		cwd:       dir.path().to_string_lossy().into_owned(),
		folder_of: None,
		program:   String::from("/bin/sh"),
		args:      vec![String::from("-c"), env_script(&spawn_out)],
		cols:      80,
		rows:      24,
		theme:     None,
		keep_open: false,
		prompt:    None,
		plugin:    None,
		limits:    None,
		reopens:   None,
	}));
	let spawn_env = wait_env(&spawn_out);
	assert!(spawn_env.contains("DISPLAY=\n"), "browser injected DISPLAY: {spawn_env}");
	assert!(
		spawn_env.contains("WAYLAND_DISPLAY=\n"),
		"browser injected WAYLAND_DISPLAY: {spawn_env}"
	);

	// Restarting the native window's pane from the browser must NOT inherit
	// the native pane's saved desktop variables either.
	let restart_out = dir.path().join("web-restart-pane.env");
	browser.send_wire(&Request::RestartPane {
		id:    1,
		spawn: Spawn {
			pane:      native_pane,
			cwd:       dir.path().to_string_lossy().into_owned(),
			folder_of: None,
			program:   String::from("/bin/sh"),
			args:      vec![String::from("-c"), env_script(&restart_out)],
			cols:      80,
			rows:      24,
			theme:     None,
			keep_open: false,
			prompt:    None,
			plugin:    None,
			limits:    None,
			reopens:   None,
		},
	});
	let restart_env = wait_env(&restart_out);
	assert!(
		restart_env.contains("DISPLAY=\n"),
		"browser RestartPane inherited DISPLAY: {restart_env}"
	);
	assert!(
		restart_env.contains("WAYLAND_DISPLAY=\n"),
		"browser RestartPane inherited WAYLAND_DISPLAY: {restart_env}"
	);
	drop(native);
}

#[test]
fn the_web_api_does_not_leak_the_relays_desktop_environment() {
	let dir = tempfile::tempdir().expect("tmp");
	let socket = dir.path().join("web-api-env.sock");
	let mut daemon_cmd = Command::new(checkout::tern());
	daemon_cmd
		.args(["daemon", "--socket"])
		.arg(&socket)
		.env("SHELL", "/bin/sh");
	for var in [
		"DISPLAY",
		"WAYLAND_DISPLAY",
		"XAUTHORITY",
		"HYPRLAND_INSTANCE_SIGNATURE",
		"SWAYSOCK",
		"I3SOCK",
		"NIRI_SOCKET",
	] {
		daemon_cmd.env_remove(var);
	}
	let d = Daemon { child: daemon_cmd.spawn().expect("daemon starts"), socket };
	let (window, welcome) = connect(&d.socket);
	let (session, tab, shell) = (welcome.ids, welcome.ids + 1, welcome.ids + 2);
	let tmp = dir.path().to_string_lossy().into_owned();
	window.start(Spawn {
		pane:      shell,
		cwd:       tmp.clone(),
		folder_of: None,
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
	window.inspect().expect("the structure is in");

	// Launch `tern web serve` WITH a Linux desktop environment on the relay
	// process itself; browser `/api` calls must never forward it.
	let files = tempfile::tempdir().expect("web files");
	let token = files.path().join("token");
	OpenOptions::new()
		.write(true)
		.create_new(true)
		.mode(0o600)
		.open(&token)
		.and_then(|mut f| f.write_all(TOKEN.as_bytes()))
		.expect("token");
	let assets = files.path().join("assets");
	std::fs::create_dir_all(assets.join("pkg")).expect("assets");
	std::fs::write(assets.join("index.html"), "<p>tern</p>").expect("index");
	let mut child = Command::new(checkout::tern())
		.args(["web", "serve", "--listen", "127.0.0.1:0", "--token"])
		.arg(&token)
		.arg("--assets")
		.arg(&assets)
		.env("TERN_CONFIG_DIR", files.path().join("config"))
		.env("TERN_DAEMON_SOCKET", &d.socket)
		.env("DISPLAY", ":88")
		.env("WAYLAND_DISPLAY", "wayland-88")
		.env("XAUTHORITY", "/tmp/relay-xauth-88")
		.env("HYPRLAND_INSTANCE_SIGNATURE", "relay-hypr-88")
		.env_remove("TERN_PANE_SOCKET")
		.env_remove("TERN_WINDOW_KEY")
		.env_remove("TERN_IDENTITY")
		.stdout(Stdio::piped())
		.spawn()
		.expect("tern web serve runs");
	let mut line = String::new();
	BufReader::new(child.stdout.take().expect("stdout"))
		.read_line(&mut line)
		.expect("listening line");
	let said: Value = serde_json::from_str(&line).expect("json");
	let addr = said["listening"].as_str().expect("addr").to_owned();
	let _web = Web { child, addr: addr.clone(), _files: files };

	let dump_cmd = |path: &Path| {
		format!(
			"printf 'DISPLAY=%s\\nWAYLAND_DISPLAY=%s\\nXAUTHORITY=%s\\nHYPR=%s\\nDONE\\n' \
			 \"${{DISPLAY:-}}\" \"${{WAYLAND_DISPLAY:-}}\" \"${{XAUTHORITY:-}}\" \
			 \"${{HYPRLAND_INSTANCE_SIGNATURE:-}}\" > '{}'",
			path.display()
		)
	};
	let wait_clean = |label: &str, path: &Path| {
		let deadline = Instant::now() + Duration::from_secs(10);
		let text = loop {
			if let Ok(text) = std::fs::read_to_string(path)
				&& text.contains("DONE\n")
			{
				break text;
			}
			assert!(Instant::now() < deadline, "{label} never wrote env output");
			thread::sleep(Duration::from_millis(20));
		};
		assert!(text.contains("DISPLAY=\n"), "{label} leaked DISPLAY: {text}");
		assert!(text.contains("WAYLAND_DISPLAY=\n"), "{label} leaked WAYLAND_DISPLAY: {text}");
		assert!(text.contains("XAUTHORITY=\n"), "{label} leaked XAUTHORITY: {text}");
		assert!(text.contains("HYPR=\n"), "{label} leaked HYPRLAND_INSTANCE_SIGNATURE: {text}");
	};

	let mut api = Api::open(&addr);

	let split_out = dir.path().join("api-split.env");
	api.call(
		"split",
		json!({
			"block": shell,
			"dir": "right",
			"command": dump_cmd(&split_out),
			"keep_open": true,
		}),
	);
	wait_clean("/api split", &split_out);

	let tab_out = dir.path().join("api-tab.env");
	api.call(
		"new_tab",
		json!({
			"session": session,
			"command": dump_cmd(&tab_out),
			"keep_open": true,
		}),
	);
	wait_clean("/api new_tab", &tab_out);

	let sess_out = dir.path().join("api-session.env");
	api.call(
		"new_session",
		json!({
			"name": "browser-session",
			"command": dump_cmd(&sess_out),
			"keep_open": true,
		}),
	);
	wait_clean("/api new_session", &sess_out);
}

#[test]
fn a_profile_session_over_the_websocket_reaches_the_daemon() {
	use tern::daemon::profile::{Key, ProfileReply, ProfileRequest};

	let d = daemon("profile");
	let _window = connect(&d.socket);
	let w = web(&d.socket);
	let mut browser = Socket::open(&w.addr, &format!("/wire?token={TOKEN}"), "").expect("upgrades");
	browser.send_wire(&Request::Hello {
		version:  wire::VERSION,
		identity: None,
		kind:     ClientKind::Window,
		window:   String::new(),
		fresh:    false,
		every:    false,
		native:   false,
	});
	let record = ProfileRequest::Record {
		key:     Key { block: 11, since: 1_700_000_000_000 },
		// Past every system's largest pid: the recording fails, after it
		// started.
		pid:     0x3fff_fff0,
		process: String::from("nothing"),
		secs:    1,
		forget:  None,
	};
	let json = serde_json::to_string(&record).expect("JSON");
	browser.send_wire(&Request::Profile { id: 4, json });
	let deadline = Instant::now() + Duration::from_secs(20);
	loop {
		assert!(Instant::now() < deadline, "the profile session never answered");
		if let Reply::Profile { id, json } = browser.next_reply() {
			assert_eq!(id, 4);
			let reply: ProfileReply = serde_json::from_str(&json).expect("a reply");
			assert!(
				matches!(&reply, ProfileReply::Started { path } if path.contains("profiles")),
				"{reply:?}"
			);
			break;
		}
	}
}

#[test]
fn a_web_window_runs_git_sessions_on_its_daemon() {
	use stencil_git::{GitConfig, worker::Event};
	use tern::daemon::git::{GitReply, GitRequest};

	let repo = tempfile::tempdir().expect("a directory");
	let made = Command::new("git")
		.args(["init", "-q"])
		.current_dir(repo.path())
		.status()
		.expect("git runs");
	assert!(made.success());
	let root = repo.path().canonicalize().expect("real path");
	let d = daemon("git");
	let _window = connect(&d.socket);
	let w = web(&d.socket);
	let mut browser = tab(&w.addr);
	let ask = |browser: &mut Socket, id: u64, request: &GitRequest| {
		let json = serde_json::to_string(request).expect("JSON");
		browser.send_wire(&Request::Git { id, json });
	};
	let dir = root.to_string_lossy().into_owned();
	ask(&mut browser, 1, &GitRequest::Find { dir, config: GitConfig::default() });
	let deadline = Instant::now() + Duration::from_secs(20);
	let found = loop {
		assert!(Instant::now() < deadline, "the find was never answered");
		if let Reply::Git { id: 1, json } = browser.next_reply() {
			match serde_json::from_str(&json).expect("a git reply") {
				GitReply::Found(found) => break found.expect("a worktree"),
				other => panic!("{other:?}"),
			}
		}
	};
	assert_eq!(Path::new(&found).canonicalize().expect("real path"), root);
	let open = GitRequest::Open {
		root:       found,
		config:     GitConfig::default(),
		ticket:     1,
		limit:      stencil_git::worker::DEFAULT_LIMIT,
		visibility: Default::default(),
	};
	ask(&mut browser, 2, &open);
	let deadline = Instant::now() + Duration::from_secs(20);
	loop {
		assert!(Instant::now() < deadline, "the session never sent a snapshot");
		if let Reply::Git { id: 2, json } = browser.next_reply()
			&& let GitReply::Event { ticket: 1, event: Event::Snapshot(_) } =
				serde_json::from_str(&json).expect("a git reply")
		{
			break;
		}
	}
}

#[test]
fn a_notebook_session_over_the_websocket_runs_a_cell() {
	use stencil_notebook::kernel::{Event, Execute, FigureFormat, Request as KernelRequest};
	use tern::daemon::notebook::{NotebookReply, NotebookRequest};

	let has_python = Command::new("python3")
		.args(["-c", "pass"])
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.status()
		.is_ok_and(|s| s.success());
	if !has_python {
		eprintln!("skipped: no python3 on PATH");
		return;
	}
	let d = daemon("notebook");
	let _window = connect(&d.socket);
	let w = web(&d.socket);
	let mut browser = tab(&w.addr);
	let ask = |browser: &mut Socket, request: &NotebookRequest| {
		let json = serde_json::to_string(request).expect("JSON");
		browser.send_wire(&Request::Notebook { id: 5, json });
	};
	ask(&mut browser, &NotebookRequest::Start {
		block:         21,
		nonce:         7,
		python:        None,
		dir:           std::env::temp_dir().to_string_lossy().into_owned(),
		figure_format: FigureFormat::Png,
	});
	ask(
		&mut browser,
		&NotebookRequest::Kernel(KernelRequest::Execute {
			id:      1,
			code:    String::from("print(6 * 7)"),
			options: Execute::default(),
		}),
	);
	let deadline = Instant::now() + Duration::from_secs(30);
	let (mut ready, mut printed) = (false, false);
	while !(ready && printed) {
		assert!(Instant::now() < deadline, "the notebook session never ran the cell");
		let Reply::Notebook { id: 5, json } = browser.next_reply() else {
			continue;
		};
		match serde_json::from_str::<NotebookReply>(&json).expect("a notebook reply") {
			NotebookReply::Started(started) => {
				started.expect("the kernel starts");
			},
			NotebookReply::Event { event: Event::Ready(_), .. } => ready = true,
			NotebookReply::Event { event: Event::Output { output, .. }, .. } => {
				printed |= format!("{output:?}").contains("42");
			},
			NotebookReply::Failed(why) => panic!("refused: {why}"),
			_ => {},
		}
	}
	ask(&mut browser, &NotebookRequest::Close);
}

#[test]
fn a_web_window_runs_sqlite_sessions_on_its_daemon() {
	use stencil_db::sqlite::{
		conn::{OpenOptions, Target},
		ident::Quotes,
		ops::{Event, Op, PageCaps, Reply as OpReply},
	};
	use tern::daemon::sqlite::{REMOTE_CELL_BYTES, REMOTE_PAGE_BYTES, SqliteReply, SqliteRequest};

	let d = daemon("sqlite");
	let _window = connect(&d.socket);
	let w = web(&d.socket);
	let mut browser = tab(&w.addr);
	let ask = |browser: &mut Socket, request: &SqliteRequest| {
		let json = serde_json::to_string(request).expect("JSON");
		browser.send_wire(&Request::Sqlite { id: 3, json });
	};
	ask(&mut browser, &SqliteRequest::Open {
		ticket: 1,
		op:     Box::new(Op::Open {
			target:  Target::Memory,
			options: OpenOptions::default(),
			quotes:  Quotes::Double,
			project: None,
		}),
		caps:   PageCaps { bytes: Some(REMOTE_PAGE_BYTES), cell_bytes: Some(REMOTE_CELL_BYTES) },
		nonce:  1,
		block:  11,
	});
	ask(&mut browser, &SqliteRequest::Op {
		ticket: 2,
		op:     Box::new(Op::Value { sql: String::from("SELECT 1") }),
	});
	let deadline = Instant::now() + Duration::from_secs(20);
	let mut opened = false;
	loop {
		assert!(Instant::now() < deadline, "the SQLite session never answered");
		let Reply::Sqlite { id: 3, json } = browser.next_reply() else {
			continue;
		};
		match serde_json::from_str(&json).expect("a SQLite reply") {
			SqliteReply::Event { ticket: 1, event: Event::Done(reply), .. } => {
				assert!(matches!(*reply, OpReply::Opened(Ok(_))), "{reply:?}");
				opened = true;
			},
			SqliteReply::Event { ticket: 2, event: Event::Done(reply), .. } => {
				assert!(opened, "the open answers first");
				assert!(
					matches!(*reply, OpReply::Value(Ok(stencil_db::sqlite::Value::Integer(1)))),
					"{reply:?}"
				);
				break;
			},
			SqliteReply::Failed(why) | SqliteReply::Lost(why) => panic!("{why}"),
			_ => {},
		}
	}
}

/// A stand-in for Carly's `omp --mode rpc`: every prompt calls the host tool
/// `read_block`, then settles once it is answered.
const FAKE_CARLY_OMP: &str = r#"#!/bin/sh
echo '{"type":"ready"}'
while IFS= read -r line; do
	id=$(printf '%s' "$line" | sed -n 's/^{"id":"\([^"]*\)".*/\1/p')
	case $line in
	*'"type":"prompt"'*)
		echo "{\"id\":\"$id\",\"type\":\"response\",\"command\":\"prompt\",\"success\":true}"
		echo '{"type":"agent_start"}'
		echo '{"type":"host_tool_call","id":"h-read","toolCallId":"t-read","toolName":"read_block","arguments":{"block":"3"}}'
		while IFS= read -r answer; do
			case $answer in *'"type":"host_tool_result"'*) break ;; esac
		done
		echo "{\"type\":\"message_end\",\"messageId\":\"m-$id\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Read\"}],\"stopReason\":\"stop\"}}"
		echo '{"type":"agent_end"}'
		echo "{\"type\":\"prompt_result\",\"id\":\"$id\",\"status\":\"completed\",\"agentInvoked\":true,\"sessionSettled\":true}" ;;
	esac
done
"#;

/// Starts `tern daemon` hosting Carly on [`FAKE_CARLY_OMP`], with its
/// configuration and caches in `home`.
fn carly_daemon(name: &str, home: &Path) -> Daemon {
	use std::os::unix::fs::PermissionsExt as _;

	let script = home.join("omp");
	std::fs::write(&script, FAKE_CARLY_OMP).expect("the fake omp");
	std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("executable");
	let socket = std::env::temp_dir().join(format!("tern-web-{name}-{}.sock", std::process::id()));
	let _ = std::fs::remove_file(&socket);
	let child = Command::new(checkout::tern())
		.args(["daemon", "--socket"])
		.arg(&socket)
		.env("SHELL", "/bin/sh")
		.env("HOME", home)
		.env("XDG_CACHE_HOME", home.join("cache"))
		.env("TERN_CONFIG_DIR", home.join("config"))
		.env("TERN_CARLY_OMP", &script)
		.spawn()
		.expect("the daemon starts");
	Daemon { child, socket }
}

/// A browser tab of the first window on `/wire`, welcomed.
fn tab(addr: &str) -> Socket {
	let mut browser = Socket::open(addr, &format!("/wire?token={TOKEN}"), "").expect("upgrades");
	browser.send_wire(&Request::Hello {
		version:  wire::VERSION,
		identity: None,
		kind:     ClientKind::Window,
		window:   String::new(),
		fresh:    false,
		every:    false,
		native:   false,
	});
	browser
}

/// Sends hosted Carly `request` on omp session 1.
fn to_carly(browser: &mut Socket, request: tern_carly::remote::Request) {
	let request = tern::daemon::omp::OmpRequest::Agent(request);
	let json = serde_json::to_string(&request).expect("JSON");
	browser.send_wire(&Request::Omp { id: 1, json });
}

/// The next hosted Carly reply on `browser`.
fn from_carly(browser: &mut Socket) -> tern_carly::remote::Reply {
	use tern::daemon::omp::OmpReply;
	loop {
		if let Reply::Omp { id: 1, json } = browser.next_reply()
			&& let OmpReply::Agent(reply) = serde_json::from_str(&json).expect("a reply")
		{
			return reply;
		}
	}
}

/// Opens hosted Carly without taking her on a new tab, again while the last
/// tab's connection is still going away (she is held until it is gone):
/// her answer and the tab.
fn open_carly(addr: &str, seen: Option<u64>) -> (tern_carly::remote::Reply, Socket) {
	let deadline = Instant::now() + Duration::from_secs(20);
	loop {
		let (reply, browser) = open_carly_once(addr, false, seen);
		if !matches!(reply, tern_carly::remote::Reply::Elsewhere) || Instant::now() >= deadline {
			return (reply, browser);
		}
		drop(browser);
		thread::sleep(Duration::from_millis(100));
	}
}

/// The hosted Carly events on `browser` up to the batch `done` holds for,
/// each with its batch number.
fn carly_events(
	browser: &mut Socket,
	done: impl Fn(&tern_carly::Event) -> bool,
) -> Vec<(u64, tern_carly::Event)> {
	use tern_carly::remote::Reply as CarlyReply;

	let mut all = Vec::new();
	loop {
		if let CarlyReply::Events { seq, events, .. } = from_carly(browser) {
			let finished = events.iter().any(&done);
			all.extend(events.into_iter().map(|event| (seq, event)));
			if finished {
				return all;
			}
		}
	}
}

#[test]
fn a_hosted_carly_over_the_websocket_parks_resumes_and_moves_between_tabs() {
	use tern_carly::{
		Answer, Event,
		remote::{Reply as CarlyReply, Request as CarlyRequest},
	};

	let home = tempfile::tempdir().expect("a directory");
	let d = carly_daemon("carly", home.path());
	let _window = connect(&d.socket);
	let w = web(&d.socket);

	// A tab opens her and asks; her host tool call reaches the tab.
	let (opened, mut first) = open_carly(&w.addr, None);
	assert!(matches!(opened, CarlyReply::Opened { fresh: true, .. }), "{opened:?}");
	to_carly(&mut first, CarlyRequest::Ask {
		text:     String::from("read block 3"),
		attached: Vec::new(),
		context:  String::new(),
	});
	let heard = carly_events(&mut first, |e| matches!(e, Event::Call(_)));
	let (at, call) = heard
		.iter()
		.find_map(|(seq, e)| match e {
			Event::Call(call) => Some((*seq, call.clone())),
			_ => None,
		})
		.expect("the call");
	assert_eq!(call.name, "read_block");

	// The tab's connection drops mid-call: reconnecting with what it saw
	// adopts her parked and replays what came after.
	drop(first);
	let (opened, mut second) = open_carly(&w.addr, Some(at - 1));
	assert!(matches!(opened, CarlyReply::Opened { fresh: false, .. }), "{opened:?}");
	let replayed = carly_events(&mut second, |e| matches!(e, Event::Call(_)));
	assert!(replayed.iter().all(|(seq, _)| *seq >= at), "{replayed:?}");

	// A reloaded tab (a new process) hears only the call still waiting.
	drop(second);
	let (opened, mut third) = open_carly(&w.addr, None);
	assert!(matches!(opened, CarlyReply::Opened { fresh: false, .. }), "{opened:?}");
	let waiting = carly_events(&mut third, |e| matches!(e, Event::Call(_)));
	let events: Vec<&Event> = waiting.iter().map(|(_, e)| e).collect();
	assert_eq!(events, [&Event::Call(call.clone())]);

	// Another tab of the same key finds her held, then takes her.
	let (elsewhere, _) = open_carly_once(&w.addr, false, None);
	assert!(matches!(elsewhere, CarlyReply::Elsewhere), "{elsewhere:?}");
	let (opened, mut fourth) = open_carly_once(&w.addr, true, None);
	assert!(matches!(opened, CarlyReply::Opened { fresh: false, .. }), "{opened:?}");
	loop {
		if matches!(from_carly(&mut third), CarlyReply::Taken) {
			break;
		}
	}

	// The tab holding her answers the call and the turn settles.
	to_carly(&mut fourth, CarlyRequest::Answer { id: call.id, answer: Answer::ok("block 3") });
	let settled = carly_events(&mut fourth, |e| matches!(e, Event::Done(..)));
	assert!(
		settled
			.iter()
			.any(|(_, e)| matches!(e, Event::Done(_, _, None))),
		"{settled:?}"
	);
}

/// Opens hosted Carly on a new tab once: her answer and the tab.
fn open_carly_once(
	addr: &str,
	take: bool,
	seen: Option<u64>,
) -> (tern_carly::remote::Reply, Socket) {
	use std::borrow::Cow;

	use tern_carly::{
		Tool,
		remote::{Open, Request as CarlyRequest},
	};

	let mut browser = tab(addr);
	to_carly(
		&mut browser,
		CarlyRequest::Open(Open {
			take,
			seen,
			model: String::from("@smol"),
			host: tern_carly::prompt::Host::default(),
			tools: vec![Tool {
				name:        Cow::Borrowed("read_block"),
				label:       Cow::Borrowed("Read block"),
				description: String::from("Reads a block."),
				parameters:  json!({ "type": "object", "properties": {} }),
			}],
			heartbeat: None,
		}),
	);
	let reply = from_carly(&mut browser);
	(reply, browser)
}
