//! Remote load benchmark: how long a phone-like link takes to bring a
//! session's panes to a window, and how typing feels meanwhile.
//!
//! A real `tern remote serve --user` runs with its own session daemon (its
//! config, socket, keys and `HOME` in a temporary directory: never the
//! user's daemon or state). A setup window logs in over plain loopback and
//! starts a dozen panes in one window key: omp-like panes whose screens carry
//! large TSP surfaces (omp sessions recorded in `$TERN_BENCH/omp`, see
//! [`recordings`]),
//! shells holding a few MB of scrollback, plain shells, and a `cat` pane, the
//! focused one, for echo timing. It then leaves, and the measured window logs
//! in through a shaped UDP proxy in this process (rate each way, one-way
//! delay, a drop-tail buffer) as a phone would, over direct QUIC to the
//! proxy's address.
//!
//! The window acts as the view does: it tells the client which panes it
//! shows ([`Client::prioritize`]: the focused `cat` pane, then the build log
//! split beside it, then the rest), a pane counts as usable once its mirror
//! is in sync ([`Client::in_sync`]), and once everything came it scrolls the
//! log up past the scrollback it has ([`Client::want_history`]).
//!
//! Measured: time to the welcome, until the focused pane's screen is usable,
//! until every pane's screen is, until the first page of every pane's
//! scrollback came, until the link went quiet; the next older scrollback
//! page; the bytes the proxy carried; the echo of keys typed into the
//! focused pane while the rest loads (p50/p95/max); then the same after the
//! link goes dark until the window sees it stalled and the window logs in
//! afresh ([`Client::reconnect`]), as a phone back from the background.
//!
//! The connection cannot leave the proxy: the service listens on loopback,
//! and an endpoint bound to loopback advertises no direct candidates
//! (`stencil_net::direct::Candidates::addresses`), so the host offers no
//! other path; and the client dialed an address, not an endpoint id, so it
//! never runs the relayed connection's direct-path probing
//! (`Direct::dialed` runs only on relayed dials). The report checks it too:
//! the screens' bytes all crossed the proxy.
//!
//! `cargo build -p tern --bin tern --example remote_bench &&
//! target/debug/examples/remote_bench [default|bad|all]` (`just
//! remote-bench`); `--tern PATH` names another `tern` to serve with,
//! `--down`/`--up` (Mbit/s), `--delay`/`--buffer` (ms) shape a custom link.
//! `TERN_REMOTE_CONGESTION=cubic` (read by both ends: the host inherits the
//! environment) runs it on Cubic instead of `BBRv3`.

#[cfg(unix)]
mod bench {
	use std::{
		fmt::Write as _,
		io::{self, BufRead as _, BufReader},
		net::{SocketAddr, UdpSocket},
		os::unix::fs::PermissionsExt as _,
		path::{Path, PathBuf},
		process::{Child, Command, ExitCode, Stdio},
		sync::{
			Arc,
			atomic::{AtomicBool, AtomicU64, Ordering},
		},
		thread,
		time::{Duration, Instant},
	};

	use parking_lot::Mutex;
	use serde_json::Value;
	use stencil_net::pins::KnownHosts;
	use stencil_sshkey::PrivateKey;
	use stencil_term::{Config, SurfaceEnv, Terminal};
	use tern::daemon::{
		client::{Client, LinkState, Update},
		remote::{Auth, HostSpec, Options, connect_with},
		wire::{Spawn, Until},
	};

	/// The window key the session's panes belong to.
	const WINDOW: &str = "bench";
	/// Every pane's size (a desktop window's: the session the phone opens).
	const COLS: u16 = 160;
	/// See [`COLS`].
	const ROWS: u16 = 48;
	/// IPv4 and UDP headers: what a datagram costs the link beyond its bytes.
	const OVERHEAD: usize = 28;
	/// A downstream datagram larger than this carries data (smaller ones are
	/// acknowledgements and keep-alives).
	const BULK: u32 = 300;
	/// How long the link carries no data before a load counts as over.
	const LULL: Duration = Duration::from_secs(3);
	/// How long a typed key may take to echo before it counts as lost.
	const ECHO_LOST: Duration = Duration::from_secs(20);
	/// The pause between one echo and the next key.
	const ECHO_EVERY: Duration = Duration::from_millis(150);
	/// Lines of each big shell's scrollback (about 100 bytes each).
	const LOG_LINES: [usize; 3] = [20_000, 40_000, 30_000];
	/// The omp recordings whose surfaces the omp-like panes show.
	const OMP: [&str; 4] = ["01-resume", "02-resume", "05-resume", "09-resume"];

	/// A shaped link.
	#[derive(Clone, Copy, Debug)]
	struct Profile {
		name:   &'static str,
		/// Host to client, bit/s.
		down:   f64,
		/// Client to host, bit/s.
		up:     f64,
		/// One way.
		delay:  Duration,
		/// The longest a datagram may queue at either bottleneck (drop-tail).
		buffer: Duration,
	}

	/// Cellular with bufferbloat.
	const DEFAULT: Profile = Profile {
		name:   "default",
		down:   5e6,
		up:     2e6,
		delay:  Duration::from_millis(40),
		buffer: Duration::from_secs(1),
	};

	/// A poor cell.
	const BAD: Profile = Profile {
		name:   "bad",
		down:   1.5e6,
		up:     0.5e6,
		delay:  Duration::from_millis(80),
		buffer: Duration::from_secs(2),
	};

	pub fn main() -> ExitCode {
		match run() {
			Ok(()) => ExitCode::SUCCESS,
			Err(error) => {
				println!("remote_bench: {error}");
				ExitCode::FAILURE
			},
		}
	}

	struct Args {
		profiles: Vec<Profile>,
		tern:     PathBuf,
	}

	fn args() -> Result<Args, String> {
		let mut profiles = Vec::new();
		let mut custom = None::<Profile>;
		let mut tern = None;
		let mut it = std::env::args().skip(1);
		while let Some(arg) = it.next() {
			match arg.as_str() {
				"default" => profiles.push(DEFAULT),
				"bad" => profiles.push(BAD),
				"all" => profiles.extend([DEFAULT, BAD]),
				"--tern" => tern = it.next().map(PathBuf::from),
				"--down" => custom.get_or_insert(DEFAULT).down = number(&mut it, &arg)? * 1e6,
				"--up" => custom.get_or_insert(DEFAULT).up = number(&mut it, &arg)? * 1e6,
				"--delay" => {
					custom.get_or_insert(DEFAULT).delay =
						Duration::from_secs_f64(number(&mut it, &arg)? / 1e3);
				},
				"--buffer" => {
					custom.get_or_insert(DEFAULT).buffer =
						Duration::from_secs_f64(number(&mut it, &arg)? / 1e3);
				},
				other => {
					return Err(format!(
						"unknown argument {other:?}: [default|bad|all] [--tern PATH] [--down MBIT] \
						 [--up MBIT] [--delay MS] [--buffer MS]"
					));
				},
			}
		}
		if let Some(custom) = custom {
			profiles.push(Profile { name: "custom", ..custom });
		}
		if profiles.is_empty() {
			profiles.push(DEFAULT);
		}
		// `target/<profile>/examples/remote_bench` → `target/<profile>/tern`.
		let tern = match tern {
			Some(tern) => tern,
			None => std::env::current_exe()
				.map_err(|e| e.to_string())?
				.parent()
				.and_then(Path::parent)
				.map(|dir| dir.join("tern"))
				.ok_or("no tern beside this example: pass --tern PATH")?,
		};
		if !tern.exists() {
			return Err(format!(
				"{} is missing: cargo build -p tern --bin tern, or pass --tern PATH",
				tern.display()
			));
		}
		Ok(Args { profiles, tern })
	}

	/// The number after `flag`.
	fn number(it: &mut impl Iterator<Item = String>, flag: &str) -> Result<f64, String> {
		it.next()
			.and_then(|v| v.parse::<f64>().ok())
			.ok_or_else(|| format!("{flag} takes a number"))
	}

	fn run() -> Result<(), String> {
		let args = args()?;
		let mut reports = Vec::new();
		for profile in &args.profiles {
			println!("## {} …", profile.name);
			reports.push(bench(*profile, &args.tern)?);
		}
		println!("{}", markdown(&reports));
		Ok(())
	}

	// ── The host ─────────────────────────────────────────────────────────

	/// A `tern remote serve` process, killed when dropped.
	struct Host {
		child:       Child,
		port:        u16,
		fingerprint: String,
		log:         Arc<Mutex<Vec<String>>>,
	}

	impl Drop for Host {
		fn drop(&mut self) {
			let _ = self.child.kill();
			let _ = self.child.wait();
		}
	}

	impl Host {
		/// The end of its log, for an error.
		fn tail(&self) -> String {
			let log = self.log.lock();
			log[log.len().saturating_sub(20)..].join("\n")
		}
	}

	/// Starts the user service for `dir`'s keys on loopback, its daemon,
	/// config and home all in `dir`.
	fn serve(tern: &Path, dir: &Path) -> Result<Host, String> {
		let home = dir.join("home");
		std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
		let mut child = Command::new(tern)
			.args(["remote", "serve", "--user", "--listen", "127.0.0.1:0", "--relay", "none"])
			.arg("--authorized-keys")
			.arg(dir.join("authorized_keys"))
			.env("TERN_CONFIG_DIR", dir.join("server"))
			.env("TERN_DAEMON_SOCKET", dir.join("daemon.sock"))
			.env("STENCIL_SCREEN_SOURCE", "synthetic")
			.env("SHELL", "/bin/sh")
			.env("HOME", &home)
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.spawn()
			.map_err(|e| format!("{}: {e}", tern.display()))?;
		let log = Arc::new(Mutex::new(Vec::new()));
		let stderr = child.stderr.take().ok_or("no stderr")?;
		let kept = Arc::clone(&log);
		stencil_thread::Builder::new("bench-host-log", stencil_thread::Qos::Utility)
			.spawn(move || {
				for line in BufReader::new(stderr).lines().map_while(Result::ok) {
					kept.lock().push(line);
				}
			})
			.map_err(|e| e.to_string())?;
		let mut line = String::new();
		BufReader::new(child.stdout.take().ok_or("no stdout")?)
			.read_line(&mut line)
			.map_err(|e| e.to_string())?;
		let said: Value = serde_json::from_str(&line).map_err(|e| format!("{line:?}: {e}"))?;
		let addr: SocketAddr = said["listening"]
			.as_str()
			.and_then(|a| a.parse().ok())
			.ok_or_else(|| format!("no address in {line:?}"))?;
		Ok(Host {
			child,
			port: addr.port(),
			fingerprint: said["fingerprint"].as_str().unwrap_or_default().to_owned(),
			log,
		})
	}

	// ── The shaped link ──────────────────────────────────────────────────

	/// One direction's bottleneck: a serializer at `rate` behind a drop-tail
	/// queue holding at most `buffer` of it, then `delay`.
	struct Lane {
		/// Bytes per second.
		rate:    f64,
		delay:   Duration,
		buffer:  Duration,
		/// When the serializer finishes what it holds.
		free_at: Instant,
	}

	impl Lane {
		fn new(bits: f64, profile: Profile) -> Self {
			Self {
				rate:    bits / 8.0,
				delay:   profile.delay,
				buffer:  profile.buffer,
				free_at: Instant::now(),
			}
		}

		/// When a datagram of `len` bytes arriving `now` reaches the far
		/// end; `None`: the queue is full and it is dropped.
		fn admit(&mut self, now: Instant, len: usize) -> Option<Instant> {
			let start = self.free_at.max(now);
			if start - now > self.buffer {
				return None;
			}
			self.free_at = start + Duration::from_secs_f64((len + OVERHEAD) as f64 / self.rate);
			Some(self.free_at + self.delay)
		}
	}

	#[derive(Default)]
	struct Counters {
		bytes:   AtomicU64,
		dropped: AtomicU64,
	}

	/// The proxy: where the client sends, and what crossed it.
	struct Link {
		addr:     SocketAddr,
		down:     Arc<Counters>,
		up:       Arc<Counters>,
		/// Each downstream datagram delivered: when and how large.
		arrivals: Arc<Mutex<Vec<(Instant, u32)>>>,
		closed:   Arc<AtomicBool>,
		/// Every datagram either way is lost (a phone's link while the app
		/// sleeps in the background).
		dark:     Arc<AtomicBool>,
	}

	impl Drop for Link {
		fn drop(&mut self) {
			self.closed.store(true, Ordering::Relaxed);
		}
	}

	impl Link {
		/// When the last data datagram (not an acknowledgement) reached the
		/// client.
		fn last_bulk(&self) -> Option<Instant> {
			self
				.arrivals
				.lock()
				.iter()
				.rev()
				.find(|(_, n)| *n > BULK)
				.map(|&(at, _)| at)
		}
	}

	/// Delivers each datagram handed to the returned sender at its time,
	/// in order, with `send`.
	fn deliver(
		name: &str,
		closed: Arc<AtomicBool>,
		send: impl Fn(&[u8]) + Send + 'static,
	) -> io::Result<flume::Sender<(Instant, Vec<u8>)>> {
		let (tx, rx) = flume::unbounded::<(Instant, Vec<u8>)>();
		stencil_thread::Builder::new(name, stencil_thread::Qos::Interactive).spawn(move || {
			while let Ok((at, datagram)) = rx.recv() {
				if closed.load(Ordering::Relaxed) {
					return;
				}
				thread::sleep(at.saturating_duration_since(Instant::now()));
				send(&datagram);
			}
		})?;
		Ok(tx)
	}

	/// Starts a shaped proxy to the service on `port`. Replies go to where
	/// the client last sent from (a reconnect may use a fresh socket).
	fn shape(port: u16, profile: Profile) -> io::Result<Link> {
		let front = UdpSocket::bind("127.0.0.1:0")?;
		let back = UdpSocket::bind("127.0.0.1:0")?;
		back.connect(("127.0.0.1", port))?;
		front.set_read_timeout(Some(Duration::from_millis(200)))?;
		back.set_read_timeout(Some(Duration::from_millis(200)))?;
		let link = Link {
			addr:     front.local_addr()?,
			down:     Arc::default(),
			up:       Arc::default(),
			arrivals: Arc::default(),
			closed:   Arc::default(),
			dark:     Arc::default(),
		};
		let client = Arc::new(Mutex::new(None::<SocketAddr>));

		let to_host = back.try_clone()?;
		let up_counters = Arc::clone(&link.up);
		let up = deliver("bench-up", Arc::clone(&link.closed), move |datagram| {
			if to_host.send(datagram).is_ok() {
				up_counters
					.bytes
					.fetch_add(datagram.len() as u64, Ordering::Relaxed);
			}
		})?;
		let (from_client, seen, closed, dark) = (
			front.try_clone()?,
			Arc::clone(&client),
			Arc::clone(&link.closed),
			Arc::clone(&link.dark),
		);
		let up_counters = Arc::clone(&link.up);
		stencil_thread::Builder::new("bench-up-recv", stencil_thread::Qos::Interactive).spawn(
			move || {
				let mut lane = Lane::new(profile.up, profile);
				let mut buf = vec![0u8; 65_536];
				while !closed.load(Ordering::Relaxed) {
					let Ok((n, from)) = from_client.recv_from(&mut buf) else {
						continue;
					};
					*seen.lock() = Some(from);
					if dark.load(Ordering::Relaxed) {
						continue;
					}
					match lane.admit(Instant::now(), n) {
						Some(at) => {
							let _ = up.send((at, buf[..n].to_vec()));
						},
						None => {
							up_counters.dropped.fetch_add(1, Ordering::Relaxed);
						},
					}
				}
			},
		)?;

		let (to_client, arrivals, down_counters) =
			(front, Arc::clone(&link.arrivals), Arc::clone(&link.down));
		let down = deliver("bench-down", Arc::clone(&link.closed), move |datagram| {
			let to = *client.lock();
			if let Some(to) = to
				&& to_client.send_to(datagram, to).is_ok()
			{
				down_counters
					.bytes
					.fetch_add(datagram.len() as u64, Ordering::Relaxed);
				arrivals
					.lock()
					.push((Instant::now(), datagram.len() as u32));
			}
		})?;
		let (closed, down_counters, dark) =
			(Arc::clone(&link.closed), Arc::clone(&link.down), Arc::clone(&link.dark));
		stencil_thread::Builder::new("bench-down-recv", stencil_thread::Qos::Interactive).spawn(
			move || {
				let mut lane = Lane::new(profile.down, profile);
				let mut buf = vec![0u8; 65_536];
				while !closed.load(Ordering::Relaxed) {
					let Ok(n) = back.recv(&mut buf) else {
						continue;
					};
					if dark.load(Ordering::Relaxed) {
						continue;
					}
					match lane.admit(Instant::now(), n) {
						Some(at) => {
							let _ = down.send((at, buf[..n].to_vec()));
						},
						None => {
							down_counters.dropped.fetch_add(1, Ordering::Relaxed);
						},
					}
				}
			},
		)?;
		Ok(link)
	}

	// ── The workload ─────────────────────────────────────────────────────

	#[derive(Clone, Copy, PartialEq, Eq, Debug)]
	enum Kind {
		Omp,
		Log,
		Shell,
		Cat,
	}

	/// One of the session's panes.
	struct Pane {
		id:      u64,
		kind:    Kind,
		label:   String,
		/// Its screen's snapshot and its scrollback as the daemon sends them.
		screen:  usize,
		history: usize,
		/// Lines of scrollback.
		lines:   usize,
	}

	/// The panes in the order the setup window starts them (the daemon's
	/// order): the focused `cat` pane late, as a tab the user left open.
	const ORDER: [Kind; 12] = [
		Kind::Omp,
		Kind::Log,
		Kind::Shell,
		Kind::Omp,
		Kind::Log,
		Kind::Shell,
		Kind::Omp,
		Kind::Shell,
		Kind::Log,
		Kind::Omp,
		Kind::Cat,
		Kind::Shell,
	];

	/// The terminal-bound bytes of an omp recording's output: each `out`
	/// TSP message as `ESC _ tsp;<verb>[;<params>];<body> ESC \` (chunked
	/// past 64 KiB), its `osc` lines as OSCs and its `pty` lines as they are
	/// (as `surface-play` plays them).
	fn omp_bytes(recording: &str) -> Result<Vec<u8>, String> {
		const CHUNK: usize = 65_536;
		let mut out = Vec::new();
		let mut chunks = 0u32;
		for (n, line) in recording
			.lines()
			.enumerate()
			.filter(|(_, l)| !l.trim().is_empty())
		{
			let message: Value =
				serde_json::from_str(line).map_err(|e| format!("line {}: {e}", n + 1))?;
			let verb = message
				.get("verb")
				.and_then(Value::as_str)
				.unwrap_or_default();
			if message.get("dir").and_then(Value::as_str) != Some("out")
				|| !matches!(verb, "q" | "o" | "t" | "s" | "f" | "x" | "b" | "osc" | "pty")
			{
				continue;
			}
			let body = message.get("body").cloned().unwrap_or(Value::Null);
			if verb == "osc" || verb == "pty" {
				if let Some(text) = body.as_str() {
					if verb == "osc" {
						out.extend_from_slice(b"\x1b]");
						out.extend_from_slice(text.as_bytes());
						out.push(0x07);
					} else {
						out.extend_from_slice(text.as_bytes());
					}
				}
				continue;
			}
			let (params, payload) = if verb == "b" {
				let Some(data) = body.as_str().filter(|b| !b.starts_with('<')) else {
					continue;
				};
				let params: String = message
					.get("params")
					.and_then(Value::as_object)
					.map_or_default(|p| {
						p.iter()
							.filter_map(|(k, v)| Some(format!(";{k}={}", v.as_str()?)))
							.collect()
					});
				(params, data.to_owned())
			} else {
				(String::new(), body.to_string())
			};
			let encode = |out: &mut Vec<u8>, chunk: Option<(&str, bool)>, part: &[u8]| {
				out.extend_from_slice(b"\x1b_tsp;");
				out.extend_from_slice(verb.as_bytes());
				out.extend_from_slice(params.as_bytes());
				if let Some((id, more)) = chunk {
					out.extend_from_slice(format!(";c={id}").as_bytes());
					if more {
						out.extend_from_slice(b";m=1");
					}
				}
				out.push(b';');
				out.extend_from_slice(part);
				out.extend_from_slice(b"\x1b\\");
			};
			if payload.len() <= CHUNK {
				encode(&mut out, None, payload.as_bytes());
			} else {
				chunks += 1;
				let id = format!("p{chunks}");
				let parts: Vec<&[u8]> = stencil_term::tsp_chunks(payload.as_bytes(), CHUNK).collect();
				for (i, &part) in parts.iter().enumerate() {
					encode(&mut out, Some((id.as_str(), i + 1 < parts.len())), part);
				}
			}
		}
		Ok(out)
	}

	/// A build log of `lines` lines (about 100 bytes each, some colored),
	/// the same for the same `seed`.
	fn log_text(lines: usize, seed: u64) -> String {
		const WORDS: [&str; 24] = [
			"Compiling",
			"Checking",
			"warning:",
			"unused",
			"variable",
			"src/daemon/server.rs",
			"crates/net/src/conn.rs",
			"-->",
			"|",
			"note:",
			"fn",
			"impl",
			"Finished",
			"dev",
			"profile",
			"[optimized]",
			"target(s)",
			"in",
			"tern",
			"v0.9.9",
			"noq-proto",
			"tokio",
			"running",
			"test",
		];
		let mut state = seed | 1;
		let mut next = || {
			state ^= state << 13;
			state ^= state >> 7;
			state ^= state << 17;
			state
		};
		let mut out = String::with_capacity(lines * 104);
		for n in 0..lines {
			let start = out.len();
			match next() % 7 {
				0 => out.push_str("\x1b[1;33mwarning\x1b[0m: "),
				1 => out.push_str("\x1b[1;32m   Compiling\x1b[0m "),
				_ => {},
			}
			let _ = write!(out, "{n:>6} ");
			while out.len() - start < 90 {
				out.push_str(WORDS[(next() % WORDS.len() as u64) as usize]);
				let _ = write!(out, " {:x} ", next() % 65_536);
			}
			out.push('\n');
		}
		out
	}

	/// The benchmark's private recordings (`omp/`, `session/`): `TERN_BENCH`,
	/// else `bench/tern` of a tern-wip checkout beside this one.
	fn recordings() -> Result<PathBuf, String> {
		let dir = std::env::var_os("TERN_BENCH")
			.filter(|dir| !dir.is_empty())
			.map_or_else(
				|| stencil_checkout::crate_dir!().join("../../../tern-wip/bench/tern"),
				PathBuf::from,
			);
		if dir.is_dir() {
			Ok(dir)
		} else {
			Err(format!(
				"no recordings at {}: set TERN_BENCH to their directory (omp/, session/; bench/tern \
				 of a tern-wip checkout)",
				dir.display()
			))
		}
	}

	/// What pane `kind` (its `n`th of that kind) runs, with its data in `dir`.
	fn program(kind: Kind, n: usize, dir: &Path) -> Result<(String, Vec<String>), String> {
		let sh = |script: String| (String::from("/bin/sh"), vec![String::from("-c"), script]);
		Ok(match kind {
			Kind::Omp => {
				let name = OMP[n % OMP.len()];
				let corpus = recordings()?.join("omp").join(format!("{name}.jsonl"));
				let recording = std::fs::read_to_string(&corpus)
					.map_err(|e| format!("{}: {e}", corpus.display()))?;
				let file = dir.join(format!("omp-{n}.tsp"));
				std::fs::write(&file, omp_bytes(&recording)?).map_err(|e| e.to_string())?;
				// A stand-in omp: reads the terminal's answers and ignores them.
				sh(format!("stty raw -echo; cat '{}'; exec cat >/dev/null", file.display()))
			},
			Kind::Log => {
				let file = dir.join(format!("log-{n}.txt"));
				std::fs::write(&file, log_text(LOG_LINES[n % LOG_LINES.len()], n as u64 + 7))
					.map_err(|e| e.to_string())?;
				sh(format!("cat '{}'; exec /bin/sh -i", file.display()))
			},
			Kind::Shell => sh(String::from("ls -la /usr/bin | head -40; exec /bin/sh -i")),
			Kind::Cat => (String::from("/bin/cat"), Vec::new()),
		})
	}

	/// A new Ed25519 key in `path` (mode 0600).
	fn key(path: &Path) -> Result<PrivateKey, String> {
		let key = PrivateKey::ed25519("").map_err(|e| e.to_string())?;
		std::fs::write(path, key.to_openssh()).map_err(|e| e.to_string())?;
		std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
			.map_err(|e| e.to_string())?;
		Ok(key)
	}

	fn options(dir: &Path) -> Options {
		Options {
			auth:         Auth::KeyFile(dir.join("id_bench")),
			known_hosts:  dir.join("known_hosts"),
			timeout:      Duration::from_secs(10),
			window:       String::from(WINDOW),
			every:        false,
			pair:         None,
			bound:        true,
			legacy_until: stencil_net::LEGACY_UNTIL,
		}
	}

	fn surfaces() -> SurfaceEnv {
		SurfaceEnv { enabled: true, ..SurfaceEnv::default() }
	}

	/// Starts the session's panes from a window on plain loopback, waits for
	/// their programs to finish writing, and leaves.
	fn populate(spec: &HostSpec, dir: &Path) -> Result<Vec<Pane>, String> {
		let (client, welcome) =
			connect_with(spec, &options(dir)).map_err(|e| format!("setup login: {e:?}"))?;
		client.surfaces(surfaces());
		let mut counts = [0usize; 4];
		let mut started = Vec::new();
		for (i, &kind) in ORDER.iter().enumerate() {
			let n = counts[kind as usize];
			counts[kind as usize] += 1;
			let (program, args) = program(kind, n, dir)?;
			let id = welcome.ids + 1 + i as u64;
			let spawn = Spawn {
				pane: id,
				cwd: dir.to_string_lossy().into_owned(),
				program,
				args,
				cols: COLS,
				rows: ROWS,
				theme: None,
				keep_open: false,
				prompt: None,
				plugin: None,
				limits: None,
				reopens: None,
				folder_of: None,
			};
			let term = client.spawn(spawn, Config::default());
			let label = format!("{kind:?}-{}", n + 1).to_lowercase();
			started.push((id, kind, label, term));
		}
		let mut panes = Vec::new();
		for (id, kind, label, mut term) in started {
			client
				.wait(id, Until::Idle(1500), Some(Duration::from_secs(180)))
				.map_err(|e| format!("{label} never settled: {e}"))?;
			// The mirror has every byte the daemon parsed once it stops
			// changing.
			let mut last = usize::MAX;
			loop {
				term.pump();
				let size = term.screen().save().len();
				if size == last {
					break;
				}
				last = size;
				thread::sleep(Duration::from_millis(300));
			}
			let screen = term.screen();
			if kind == Kind::Omp && screen.surfaces().iter().len() == 0 {
				return Err(format!("{label} shows no surface"));
			}
			panes.push(Pane {
				id,
				kind,
				label,
				screen: screen.save().len(),
				history: screen.save_history().len(),
				lines: screen.history_len(),
			});
		}
		client.detach();
		thread::sleep(Duration::from_millis(500));
		Ok(panes)
	}

	// ── Measuring ────────────────────────────────────────────────────────

	/// One load of the session's panes over the link.
	#[derive(Default)]
	struct Load {
		/// The link was back (a reconnect's `Connected`; the welcome for a
		/// login).
		link:          Option<Duration>,
		focused:       Option<Duration>,
		screens:       Option<Duration>,
		histories:     Option<Duration>,
		/// The last data datagram before the link went quiet.
		quiet:         Option<Duration>,
		/// Downstream bytes until every screen was usable.
		screens_bytes: u64,
		/// The next older scrollback page the view asked for.
		older:         Option<Duration>,
		down:          u64,
		up:            u64,
		dropped:       u64,
		echo:          Vec<Duration>,
		echo_lost:     usize,
		stalls:        usize,
		timed_out:     bool,
	}

	struct Report {
		profile: Profile,
		panes:   Vec<Pane>,
		first:   Load,
		again:   Load,
	}

	/// Typed probes into the focused pane: one key line at a time, timed
	/// until its echo shows on the window's screen.
	#[derive(Default)]
	struct Echo {
		/// The focused pane's terminal (kept across a reconnect that replays
		/// what it missed instead of re-sending its screen).
		term:    Option<Terminal>,
		/// The pane is in sync: keys go.
		live:    bool,
		sent:    Option<(String, Instant)>,
		next_at: Option<Instant>,
		n:       u32,
		times:   Vec<Duration>,
		lost:    usize,
	}

	impl Echo {
		fn tick(&mut self, client: &Client, pane: u64, now: Instant) {
			let Some(term) = self.term.as_mut() else {
				return;
			};
			if !self.live {
				return;
			}
			term.pump();
			if let Some((marker, at)) = &self.sent {
				if term.screen().scrollback_text().contains(marker.as_str()) {
					self.times.push(now - *at);
					self.sent = None;
					self.next_at = Some(now + ECHO_EVERY);
				} else if now - *at > ECHO_LOST {
					self.lost += 1;
					self.sent = None;
					self.next_at = Some(now);
				}
				return;
			}
			if self.next_at.is_none_or(|at| now >= at) {
				self.n += 1;
				let marker = format!("k{:05}", self.n);
				client.input(pane, format!("{marker}\r").as_bytes());
				self.sent = Some((marker, now));
			}
		}
	}

	/// What the window shows: the panes in the order it wants their
	/// screens, the first `shown` on screen (the focused one first).
	struct View {
		order:   Vec<u64>,
		shown:   usize,
		focused: u64,
	}

	/// Watches the panes come in until every screen and scrollback did and
	/// the link went quiet, or `cap` passed, telling the client what the
	/// window shows on every round as the view does on every frame.
	#[expect(clippy::too_many_arguments, reason = "one call site per phase")]
	fn watch(
		client: &Client,
		panes: &[Pane],
		view: &View,
		echo: &mut Echo,
		link: &Link,
		start: Instant,
		cap: Duration,
		reconnect: bool,
	) -> Load {
		let focused = view.focused;
		let mut load = Load { link: (!reconnect).then_some(Duration::ZERO), ..Load::default() };
		let (down0, up0, dropped0) = (
			link.down.bytes.load(Ordering::Relaxed),
			link.up.bytes.load(Ordering::Relaxed),
			link.down.dropped.load(Ordering::Relaxed) + link.up.dropped.load(Ordering::Relaxed),
		);
		let mut screens: Vec<Option<Duration>> = vec![None; panes.len()];
		let mut histories: Vec<Option<Duration>> = vec![None; panes.len()];
		// Panes whose screen came afresh this phase, whose scrollback comes
		// again by the page; one a reconnect resumed keeps what it had.
		let mut fresh = vec![!reconnect; panes.len()];
		*echo = Echo { term: echo.term.take(), n: echo.n, ..Echo::default() };
		let index = |pane: u64| panes.iter().position(|p| p.id == pane);
		loop {
			let now = Instant::now();
			let at = now - start;
			client.prioritize(&view.order, view.shown);
			for update in client.updates() {
				match update {
					Update::History { pane, .. } => {
						if let Some(i) = index(pane) {
							histories[i].get_or_insert(at);
						}
					},
					Update::Link(LinkState::Connected) => {
						load.link.get_or_insert(at);
					},
					Update::Link(LinkState::Stalled) => load.stalls += 1,
					_ => {},
				}
			}
			for (i, pane) in panes.iter().enumerate() {
				// A screen the daemon sent (rather than replayed output to
				// the one the window holds) replaces the terminal.
				if let Some(term) = client.take_terminal(pane.id, Config::default()) {
					fresh[i] = true;
					if pane.id == focused {
						echo.term = Some(term);
					}
				}
				// A reconnect's panes count once the link is back: before
				// it, the client has not yet noticed it dropped.
				if screens[i].is_some() || load.link.is_none() || !client.in_sync(pane.id) {
					continue;
				}
				screens[i] = Some(at);
				if pane.id == focused {
					load.focused = Some(at);
					echo.live = true;
					echo.next_at = Some(now);
				}
			}
			echo.tick(client, focused, now);
			if load.screens.is_none() && screens.iter().all(Option::is_some) {
				load.screens = Some(at);
				load.screens_bytes = link.down.bytes.load(Ordering::Relaxed) - down0;
			}
			if load.histories.is_none()
				&& (0..panes.len()).all(|i| {
					panes[i].lines == 0 || histories[i].is_some() || (!fresh[i] && screens[i].is_some())
				}) {
				load.histories = Some(histories.iter().flatten().max().copied().unwrap_or(at));
			}
			let quiet = link
				.last_bulk()
				.is_none_or(|last| last < start || now - last >= LULL);
			if load.screens.is_some() && load.histories.is_some() && echo.sent.is_none() && quiet {
				break;
			}
			if at > cap {
				load.timed_out = true;
				break;
			}
			thread::sleep(Duration::from_millis(1));
		}
		load.quiet = link.last_bulk().filter(|&l| l >= start).map(|l| l - start);
		load.down = link.down.bytes.load(Ordering::Relaxed) - down0;
		load.up = link.up.bytes.load(Ordering::Relaxed) - up0;
		load.dropped = link.down.dropped.load(Ordering::Relaxed)
			+ link.up.dropped.load(Ordering::Relaxed)
			- dropped0;
		load.echo = std::mem::take(&mut echo.times);
		load.echo_lost = echo.lost;
		load
	}

	/// How long the next older page of `pane`'s scrollback takes once the
	/// view scrolls to the top of what it has ([`Client::want_history`]).
	fn older_page(client: &Client, pane: u64, cap: Duration) -> Option<Duration> {
		let _ = client.updates();
		let start = Instant::now();
		client.want_history(pane);
		while start.elapsed() < cap {
			if client
				.updates()
				.iter()
				.any(|u| matches!(u, Update::History { pane: p, .. } if *p == pane))
			{
				return Some(start.elapsed());
			}
			thread::sleep(Duration::from_millis(1));
		}
		None
	}

	/// Waits for `client` to say its link stalled.
	fn stalled(client: &Client) -> Result<(), String> {
		let deadline = Instant::now() + Duration::from_secs(20);
		while Instant::now() < deadline {
			if client.updates().contains(&Update::Link(LinkState::Stalled)) {
				return Ok(());
			}
			thread::sleep(Duration::from_millis(20));
		}
		Err(String::from("the dark link never stalled"))
	}

	/// Runs the session over a link shaped as `profile`, served by `tern`:
	/// the first load, then a reconnect after the link went dark.
	fn bench(profile: Profile, tern: &Path) -> Result<Report, String> {
		let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
		// Short: Unix socket paths are limited to ~100 bytes.
		let dir = tmp.path().canonicalize().map_err(|e| e.to_string())?;
		let me = key(&dir.join("id_bench"))?;
		std::fs::write(dir.join("authorized_keys"), me.public().to_openssh() + "\n")
			.map_err(|e| e.to_string())?;
		let host = serve(tern, &dir)?;
		let direct = HostSpec { host: String::from("127.0.0.1"), port: host.port, user: None };
		let link = shape(host.port, profile).map_err(|e| e.to_string())?;
		let shaped = HostSpec { host: String::from("127.0.0.1"), port: link.addr.port(), user: None };
		let known = KnownHosts::at(dir.join("known_hosts"));
		for spec in [&direct, &shaped] {
			known
				.trust(&spec.authority(), &host.fingerprint)
				.map_err(|e| e.to_string())?;
		}

		println!("  starting the session's panes …");
		let panes = populate(&direct, &dir).map_err(|e| format!("{e}\n{}", host.tail()))?;
		let focused = panes
			.iter()
			.find(|p| p.kind == Kind::Cat)
			.map(|p| p.id)
			.ok_or("no cat pane")?;
		// The focused tab: the cat pane split beside the last build log.
		let beside = panes
			.iter()
			.rfind(|p| p.kind == Kind::Log)
			.map(|p| p.id)
			.ok_or("no log pane")?;
		let order = [focused, beside]
			.into_iter()
			.chain(
				panes
					.iter()
					.map(|p| p.id)
					.filter(|&id| id != focused && id != beside),
			)
			.collect();
		let view = View { order, shown: 2, focused };
		let cap = Duration::from_secs_f64(240.0 * 5e6 / profile.down).max(Duration::from_secs(120));

		println!("  logging in through the shaped link …");
		let start = Instant::now();
		let (client, _) = connect_with(&shaped, &options(&dir))
			.map_err(|e| format!("login: {e:?}\n{}", host.tail()))?;
		let welcome = start.elapsed();
		// What the view does on attaching: the window's settings, then
		// which panes it shows.
		client.surfaces(surfaces());
		client.prioritize(&view.order, view.shown);
		let mut echo = Echo::default();
		let mut first = watch(&client, &panes, &view, &mut echo, &link, start, cap, false);
		first.link = Some(welcome);
		println!("  scrolling up the log beside the focused pane …");
		first.older = older_page(&client, beside, cap);

		thread::sleep(Duration::from_secs(1));
		let _ = client.updates();
		println!("  reconnecting …");
		// A phone's connection dies while the app sleeps in the background:
		// the link goes dark until the window sees it stalled, and the window
		// then connects afresh, as the app does back in front.
		link.dark.store(true, Ordering::Relaxed);
		stalled(&client)?;
		let start = Instant::now();
		client.reconnect();
		link.dark.store(false, Ordering::Relaxed);
		let again = watch(&client, &panes, &view, &mut echo, &link, start, cap, true);
		for pane in &panes {
			client.kill(pane.id);
		}
		thread::sleep(Duration::from_millis(300));
		client.detach();
		drop(link);
		drop(host);
		Ok(Report { profile, panes, first, again })
	}

	// ── The report ───────────────────────────────────────────────────────

	fn secs(d: Option<Duration>) -> String {
		d.map_or_else(|| String::from("—"), |d| format!("{:.2} s", d.as_secs_f64()))
	}

	fn bytes(n: u64) -> String {
		if n >= 1 << 20 {
			format!("{:.2} MB", n as f64 / f64::from(1u32 << 20))
		} else {
			format!("{:.0} KB", n as f64 / 1024.0)
		}
	}

	fn percentile(times: &[Duration], p: f64) -> Option<Duration> {
		if times.is_empty() {
			return None;
		}
		let mut sorted = times.to_vec();
		sorted.sort_unstable();
		let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
		Some(sorted[i])
	}

	fn ms(d: Option<Duration>) -> String {
		d.map_or_else(|| String::from("—"), |d| format!("{} ms", d.as_millis()))
	}

	fn rows(load: &Load) -> Vec<(&'static str, String)> {
		vec![
			("link up (welcome / reconnected)", secs(load.link)),
			("focused pane usable", secs(load.focused)),
			("every screen usable", secs(load.screens)),
			("every scrollback in (old: whole; new: first page)", secs(load.histories)),
			("link quiet (last data)", secs(load.quiet)),
			("older scrollback page (want_history)", secs(load.older)),
			("bytes down until every screen", bytes(load.screens_bytes)),
			("bytes down", bytes(load.down)),
			("bytes up", bytes(load.up)),
			("datagrams dropped", load.dropped.to_string()),
			("echo p50", ms(percentile(&load.echo, 0.5))),
			("echo p95", ms(percentile(&load.echo, 0.95))),
			("echo max", ms(load.echo.iter().max().copied())),
			("echoes (lost)", format!("{} ({})", load.echo.len(), load.echo_lost)),
			("stalls reported", load.stalls.to_string()),
			("ran out of time", load.timed_out.to_string()),
		]
	}

	const fn first(r: &Report) -> &Load {
		&r.first
	}

	const fn again(r: &Report) -> &Load {
		&r.again
	}

	fn markdown(reports: &[Report]) -> String {
		let mut out = String::new();
		let _ = writeln!(
			out,
			"\n### Links\n\n| profile | down | up | one-way delay | buffer |\n|---|---|---|---|---|"
		);
		for r in reports {
			let p = r.profile;
			let _ = writeln!(
				out,
				"| {} | {:.1} Mbit/s | {:.1} Mbit/s | {} ms | {} ms |",
				p.name,
				p.down / 1e6,
				p.up / 1e6,
				p.delay.as_millis(),
				p.buffer.as_millis()
			);
		}
		if let Some(r) = reports.first() {
			let _ = writeln!(
				out,
				"\n### Workload ({} panes, focused: the cat pane)\n\n| pane | screen | scrollback | \
				 lines |\n|---|---|---|---|",
				r.panes.len()
			);
			for p in &r.panes {
				let _ = writeln!(
					out,
					"| {} | {} | {} | {} |",
					p.label,
					bytes(p.screen as u64),
					bytes(p.history as u64),
					p.lines
				);
			}
			let (screen, history) = r
				.panes
				.iter()
				.fold((0, 0), |(s, h), p| (s + p.screen, h + p.history));
			let _ =
				writeln!(out, "| **total** | {} | {} | |", bytes(screen as u64), bytes(history as u64));
		}
		for (title, pick) in [("First load", first as fn(&Report) -> &Load), ("Reconnect", again)] {
			let _ = write!(out, "\n### {title}\n\n| metric |");
			for r in reports {
				let _ = write!(out, " {} |", r.profile.name);
			}
			let _ = write!(out, "\n|---|");
			for _ in reports {
				let _ = write!(out, "---|");
			}
			out.push('\n');
			let table: Vec<Vec<(&str, String)>> = reports.iter().map(|r| rows(pick(r))).collect();
			for (i, (name, _)) in table[0].iter().enumerate() {
				let _ = write!(out, "| {name} |");
				for column in &table {
					let _ = write!(out, " {} |", column[i].1);
				}
				out.push('\n');
			}
		}
		out
	}
}

fn main() -> std::process::ExitCode {
	#[cfg(unix)]
	{
		bench::main()
	}
	#[cfg(not(unix))]
	{
		println!("remote_bench runs on Unix only");
		std::process::ExitCode::FAILURE
	}
}
