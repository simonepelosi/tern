//! The node runtime in the field: the matrix of networks a mesh node meets
//! (LAN, Tailscale only, the relay, UDP blocked but for an HTTPS proxy, a
//! TLS-inspecting proxy, roaming) and the 24 h soak. The field runbook in
//! tern-wip's `net/` runs every row from a Mac over ssh (`field/run.sh`);
//! its `TESTING.md` has the matrix, how each row is induced and its results.
//!
//! Subcommands:
//! - `id`: the node id of a key directory (made on first use), so a runbook
//!   knows a server's id before it starts it.
//! - `serve`: a node serving the bench protocol (`netbench/1`, the echo and
//!   sink of `tests/support`) on a direct way, and through a relay with
//!   `--relay`; prints its id, whether its relay link is up, and its ways; runs
//!   until killed.
//! - `connect`: cold connects from fresh client nodes, echoes and one stream's
//!   throughput against a server over any way (`udp:` or `relay`; the relay
//!   link honours `HTTPS_PROXY`/`ALL_PROXY`), the path and network it took, and
//!   `CHECK`s of what a row expects of them.
//! - `relay`: a pausable UDP relay between clients and a server, to cut a path
//!   without root (both directions dropped for a while).
//! - `outage`: the LAN outage measured on the client, with that relay in
//!   process: Stalled, Lost and the link back against their bounds.
//! - `proxy`: an HTTP CONNECT proxy, passing through, or inspecting TLS with
//!   certificates of an issuer nobody trusts (Zscaler without its root
//!   installed), in place of mitmproxy.
//! - `probe-relay`: whether the relay answers (through the proxy the
//!   environment names), and whether its certificate is trusted.
//! - `roam`: a maintained link echoing every 50 ms while a command switches the
//!   network under it: the largest echo gap, stalls and losses.
//! - `soak`: a node of the soak mesh: links to every peer on every soak
//!   protocol, synthetic replication load on each, a metrics line a minute.
//!
//! Output lines a runbook collects: `MEASURE <row>.<name>=<value>`,
//! `INFO <row>.<name>=<value>`, `CHECK <row>.<what> ok|FAIL (<detail>)`,
//! and for `outage`/`roam` the `EVENT` and `STATE` timeline. A `CHECK`
//! that fails makes the exit status 1; an error prints its whole chain of
//! causes and exits 1; a wrong command line exits 2.
//!
//! Built with
//! `cargo build --release -p stencil-net --features testing --example
//! netfield`.

#[path = "../tests/support/mod.rs"]
mod support;

use std::{
	collections::{BTreeMap, HashMap, hash_map::Entry},
	fs::{File, OpenOptions},
	io::{self, Write as _},
	net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
	path::{Path, PathBuf},
	process::{ExitCode, ExitStatus},
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
	time::{Duration, SystemTime, UNIX_EPOCH},
};

use parking_lot::Mutex;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject as _};
use serde_json::{Map, Value, json};
use stencil_i18n::tr;
use stencil_net::{
	BiStream, ConnectionError, KeyFiles, Link, LinkState, ListenError, Listener, Net, NetConfig,
	NetError, Network, NodeId, NodeKey, PeerBook, PeerConn, PeerEvent, PeerEventKind, ProtocolOpts,
	Way, WayError,
	direct::Candidates,
	frame,
	infra::Infra,
	punch::{self, MethodOutcome, PunchConfig, PunchError},
	relay::{RelayError, RelayIdentity, RelayTarget, Relaying, Stages, diag},
	testing::{AllowAll, AllowSet, StaticBook},
	tls::{self, KEEP_ALIVE, TlsOpts},
};
use tokio::{
	io::{AsyncReadExt as _, AsyncWriteExt as _},
	net::{TcpListener, TcpStream, UdpSocket},
	sync::broadcast::{self, error::RecvError},
	task::{JoinHandle, JoinSet},
	time::{Instant, MissedTickBehavior},
};
use url::Url;

use crate::support::{BENCH, ECHO, mbit, measure, ms, percentile};

#[path = "support/i18n.rs"]
mod i18n;

/// The command synopsis, quoted literally.
const USAGE: &str = "  netfield id --key-dir DIR
  netfield serve --key-dir DIR --listen ADDR [--relay URL [--relay-ca FILE]] [--idle SECS]
      [--direct none] [--name MARK]
  netfield connect --to WAY --id HEX [--relay URL [--relay-ca FILE]] [--samples N] [--bytes N]
      [--expect-path direct|relayed] [--expect-network tailscale|mesh|none]
      [--expect-upgrade-within SECS] [--expect-direct-ip IP] [--name ROW]
  netfield relay --listen ADDR --to ADDR [--pause-at SECS] [--pause-for SECS] [--duration SECS]
      [--name MARK]
  netfield outage --to udp:HOST:PORT --id HEX [--pause SECS] [--idle SECS] [--name ROW]
  netfield proxy --listen ADDR [--inspect] [--duration SECS] [--name MARK]
  netfield probe-relay [--relay URL [--relay-ca FILE]] [--timeout SECS] [--name MARK]
  netfield probe-punch --id HEX [--relay URL [--relay-ca FILE]] [--per-method SECS]
  netfield roam --to WAY[,WAY...] --id HEX [--relay URL [--relay-ca FILE]] --switch-after SECS
      --switch-cmd CMD --duration SECS [--name ROW]
  netfield soak --key-dir DIR --listen ADDR --peers FILE --duration SECS --metrics FILE
      [--alpns N] [--rate BYTES_PER_S] [--blob-every SECS] [--blob-bytes N] [--name HOST]";

/// The TLS server name used for node certificates.
const SERVER_NAME: &str = KeyFiles::NODE.cert_name;

/// The paths `--expect-path` takes ([`stencil_net::PathKind`]'s text).
const PATHS: [&str; 2] = ["direct", "relayed"];
/// The networks `--expect-network` takes.
const NETWORKS: [&str; 3] = ["tailscale", "mesh", "none"];
/// Flags that take no value.
const SWITCHES: [&str; 1] = ["--inspect"];
/// How long `connect` streams to the sink at most, so a slow path ends a
/// row in bounded time.
const THROUGHPUT_LIMIT: Duration = Duration::from_secs(20);
/// How long a link may take to come up.
const UP_WAIT: Duration = Duration::from_secs(30);
/// How long a serving node waits for its relay link before it prints its
/// ways.
const RELAY_WAIT: Duration = Duration::from_secs(10);
/// How long the outage waits after its link came up, so keep-alives flow
/// and the round trip is known.
const SETTLE: Duration = Duration::from_millis(1500);
/// How often the outage looks at what its connection heard.
const POLL: Duration = Duration::from_millis(10);
/// The stall window after the last datagram heard (`live::stall_after`).
const STALL_BOUNDS: (Duration, Duration) =
	(Duration::from_millis(3000), Duration::from_millis(3500));
/// The slack around the idle timeout that `Lost` may land in.
const LOST_SLACK: Duration = Duration::from_millis(600);
/// How soon after the network returns a link is back.
const BACK_BOUND: Duration = Duration::from_millis(2500);
/// The longest stall a roam may have.
const ROAM_STALL_BOUND: Duration = Duration::from_millis(3500);
/// How often a roam echoes.
const ECHO_EVERY: Duration = Duration::from_millis(50);
/// How long one roam echo may take before it counts as failed.
const ECHO_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a roam's switch command may run.
const SWITCH_LIMIT: Duration = Duration::from_secs(30);
/// The largest soak frame a peer reads.
const MAX_FRAME: usize = 2 << 20;
/// How often a soak link sends a frame.
const LOAD_EVERY: Duration = Duration::from_millis(100);
/// How long a soak frame's ack (or a stream's opening) may take.
const ACK_TIMEOUT: Duration = Duration::from_secs(30);
/// The soak protocols, `--alpns` of which a soak node claims and links on.
const SOAK_ALPNS: [&[u8]; 16] = [
	b"soak/1", b"soak/2", b"soak/3", b"soak/4", b"soak/5", b"soak/6", b"soak/7", b"soak/8",
	b"soak/9", b"soak/10", b"soak/11", b"soak/12", b"soak/13", b"soak/14", b"soak/15", b"soak/16",
];
/// How often the soak writes a metrics line.
const METRICS_EVERY: Duration = Duration::from_secs(60);
/// The largest request head the proxy reads.
const MAX_HEAD: usize = 8 << 10;
/// How long the proxy waits for a request head, a TLS record, or a
/// connection upstream.
const PROXY_WAIT: Duration = Duration::from_secs(10);
/// The proxy's answer to a CONNECT it tunnels.
const ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";

/// What to run.
enum Command {
	/// Print a key directory's node id.
	Id {
		/// The key directory.
		key_dir: PathBuf,
	},
	/// Serve the bench protocol.
	Serve(Serve),
	/// Measure against a server.
	Connect(Connect),
	/// Relay UDP, pausing on schedule.
	Relay(RelayArgs),
	/// Cut a link through an in-process relay and time what follows.
	Outage(Outage),
	/// Run an HTTP CONNECT proxy.
	Proxy(ProxyArgs),
	/// Probe the relay.
	ProbeRelay(ProbeRelay),
	/// Probe the available paths to a node.
	ProbePunch(ProbePunch),
	/// Echo on a link while the network switches.
	Roam(Roam),
	/// Run a soak node.
	Soak(Soak),
}

/// `serve`'s flags.
struct Serve {
	/// Where the node key lives.
	key_dir:   PathBuf,
	/// The UDP address to bind.
	listen:    SocketAddr,
	/// The relay to serve through too (`None`: direct ways only).
	relay:     Option<RelayFlags>,
	/// The node's idle timeout, when not the default.
	idle:      Option<Duration>,
	/// Whether it advertises no direct candidates (`--direct none`): its
	/// relayed connections stay relayed, so a row measures the relay.
	no_direct: bool,
}

/// `--relay URL [--relay-ca FILE]`: the relay a node uses.
struct RelayFlags {
	/// The relay's URL.
	url: Url,
	/// A certificate (DER or PEM) to pin for it (`None`: the OS trust store).
	ca:  Option<PathBuf>,
}

/// `connect`'s flags.
struct Connect {
	/// The server's way.
	to:             Way,
	/// The server's node id.
	id:             NodeId,
	/// The client nodes' relay (`None`: Stencil's when `to` is `relay`).
	relay:          Option<RelayFlags>,
	/// Cold connects and echoes to time.
	samples:        usize,
	/// Bytes to send for the throughput.
	bytes:          u64,
	/// The path the connection must take.
	expect_path:    Option<String>,
	/// The network the connection must run over.
	expect_network: Option<String>,
	/// How soon the measured connection must move to a direct path
	/// (`--expect-upgrade-within SECS`), before its echoes and throughput.
	expect_upgrade: Option<Duration>,
	/// The address the measured connection's direct path must end on
	/// (`--expect-direct-ip IP`: the LAN's, not a tailnet's).
	expect_direct:  Option<IpAddr>,
	/// The row its output lines name.
	row:            String,
}

/// `relay`'s flags.
struct RelayArgs {
	/// Where clients send.
	listen:    SocketAddr,
	/// The server.
	to:        SocketAddr,
	/// When to pause, from the start.
	pause_at:  Option<Duration>,
	/// How long to pause.
	pause_for: Duration,
	/// When to exit, from the start.
	duration:  Duration,
}

/// `outage`'s flags.
struct Outage {
	/// The server's direct way.
	to:    Way,
	/// The server's node id.
	id:    NodeId,
	/// How long the path is cut.
	pause: Duration,
	/// The client node's idle timeout.
	idle:  Duration,
	/// The row its output lines name.
	row:   String,
}

/// `proxy`'s flags.
struct ProxyArgs {
	/// The TCP address to listen on.
	listen:   SocketAddr,
	/// Whether to inspect TLS instead of tunnelling.
	inspect:  bool,
	/// When to exit (`None`: when killed).
	duration: Option<Duration>,
}

/// `probe-relay`'s flags.
struct ProbeRelay {
	/// A relay in place of Stencil's.
	relay:   Option<RelayFlags>,
	/// How long the relay has to answer.
	timeout: Duration,
}

/// `probe-punch`'s flags.
struct ProbePunch {
	/// The node to probe.
	id:         NodeId,
	/// A relay in place of Stencil's.
	relay:      Option<RelayFlags>,
	/// How long to give each method.
	per_method: Duration,
}

/// `roam`'s flags.
struct Roam {
	/// The server's ways, most preferred first.
	to:           Vec<Way>,
	/// The server's node id.
	id:           NodeId,
	/// The client node's relay (`None`: Stencil's when a way is `relay`).
	relay:        Option<RelayFlags>,
	/// When to switch the network, from the start.
	switch_after: Duration,
	/// What switches it (`sh -c`).
	switch_cmd:   String,
	/// How long to echo.
	duration:     Duration,
	/// The row its output lines name.
	row:          String,
}

/// `soak`'s flags.
struct Soak {
	/// Where the node key lives.
	key_dir:    PathBuf,
	/// The UDP address to bind.
	listen:     SocketAddr,
	/// The peers and their ways.
	peers:      PathBuf,
	/// How long to soak.
	duration:   Duration,
	/// Where the metrics lines go (appended).
	metrics:    PathBuf,
	/// How many soak protocols (`soak/1` to `soak/N`).
	alpns:      usize,
	/// The steady load per link, in bytes a second.
	rate:       u64,
	/// How often each link sends a blob.
	blob_every: Duration,
	/// A blob's size.
	blob_bytes: usize,
	/// The node's name in the metrics.
	name:       String,
}

/// Why a run failed.
#[derive(Debug, thiserror::Error)]
enum Error {
	/// The command line is wrong.
	#[error("{0}")]
	Usage(String),
	/// The node key cannot be made or loaded.
	#[error("{}", tr!("cli.key"))]
	Key(#[source] io::Error),
	/// The node cannot bind.
	#[error("{}", tr!("cli.bind"))]
	Bind(#[source] io::Error),
	/// A protocol cannot be claimed.
	#[error("{}", tr!("cli.field.listen"))]
	Listen(#[source] ListenError),
	/// The server cannot be reached.
	#[error("{}", tr!("cli.connect"))]
	Connect(#[source] NetError),
	/// The path probe could not run.
	#[error("{}", tr!("cli.connect"))]
	ProbePunch(#[source] PunchError),
	/// A stream cannot be opened.
	#[error("{}", tr!("cli.stream"))]
	Stream(#[source] ConnectionError),
	/// A measurement task panicked (an echo or the sink failed).
	#[error("{}", tr!("cli.field.task"))]
	Task(#[source] tokio::task::JoinError),
	/// A host name did not resolve.
	#[error("{}", tr!("way.resolve", host = .0))]
	Resolve(String, #[source] io::Error),
	/// The UDP relay cannot bind.
	#[error("{}", tr!("cli.field.relay"))]
	Relay(#[source] io::Error),
	/// A certificate file cannot be read or written.
	#[error("{}", tr!("cli.field.cert_file", path = .path.display().to_string()))]
	CertFile {
		/// The file (or its directory).
		path:  PathBuf,
		/// Why.
		#[source]
		error: io::Error,
	},
	/// A PEM certificate file holds no certificate.
	#[error("{}", tr!("cli.field.cert_pem", path = .path.display().to_string()))]
	CertPem {
		/// The file.
		path:  PathBuf,
		/// Why.
		#[source]
		error: rustls::pki_types::pem::Error,
	},
	/// The proxy cannot bind.
	#[error("{}", tr!("cli.field.proxy_bind"))]
	ProxyBind(#[source] io::Error),
	/// A maintained link did not come up.
	#[error("{}", tr!("cli.field.link_down", duration = format!("{:?}", .0)))]
	LinkDown(Duration),
	/// A live link heard nothing.
	#[error("{}", tr!("cli.field.silent", duration = format!("{:?}", .0)))]
	Silent(Duration),
	/// The peers file cannot be read.
	#[error("{}", tr!("cli.field.peers_file", path = .path.display().to_string()))]
	PeersFile {
		/// The file.
		path:  PathBuf,
		/// Why.
		#[source]
		error: io::Error,
	},
	/// A line of the peers file is wrong.
	#[error("{}:{}: {}", .path.display(), .line, .reason)]
	Peers {
		/// The file.
		path:   PathBuf,
		/// The line, from 1.
		line:   usize,
		/// What is wrong.
		reason: String,
	},
	/// The metrics file cannot be written.
	#[error("{}", tr!("cli.field.metrics"))]
	Metrics(#[source] io::Error),
	/// Standard output cannot be written.
	#[error("{}", tr!("cli.field.stdout"))]
	Stdout(#[source] io::Error),
}

/// Why one proxied connection ended early.
#[derive(Debug, thiserror::Error)]
enum ProxyError {
	/// The client's or the upstream's socket failed.
	#[error("the connection failed")]
	Io(#[source] io::Error),
	/// The client hung up before its request was complete.
	#[error("the client hung up before its request")]
	Closed,
	/// The request is no CONNECT the proxy can serve.
	#[error("bad request: {0}")]
	Request(String),
	/// The client went quiet.
	#[error("the client went quiet")]
	Quiet,
	/// The target cannot be reached.
	#[error("cannot reach {target}")]
	Upstream {
		/// The CONNECT target.
		target: String,
		/// Why.
		#[source]
		error:  io::Error,
	},
	/// The target did not answer in time.
	#[error("{0} did not answer in time")]
	UpstreamTimeout(String),
	/// No certificate could be minted for the target.
	#[error("cannot mint a certificate")]
	Mint(#[source] rcgen::Error),
	/// rustls refused the minted certificate or its settings.
	#[error("cannot make the TLS configuration")]
	Tls(#[source] rustls::Error),
}

/// The `--flag value` pairs (and the value-less [`SWITCHES`]) after the
/// command.
struct Flags<'a>(HashMap<&'a str, &'a str>);

impl<'a> Flags<'a> {
	/// The flags in `args`.
	fn new(args: &'a [String]) -> Result<Self, Error> {
		let mut flags = HashMap::new();
		let mut args = args.iter();
		while let Some(flag) = args.next() {
			if !flag.starts_with("--") {
				return Err(Error::Usage(tr!("cli.unexpected", flag = flag)));
			}
			if SWITCHES.contains(&flag.as_str()) {
				flags.insert(flag.as_str(), "true");
				continue;
			}
			let value = args
				.next()
				.ok_or_else(|| Error::Usage(tr!("cli.needs_value", flag = flag)))?;
			flags.insert(flag.as_str(), value.as_str());
		}
		Ok(Self(flags))
	}

	/// `flag`'s value, parsed, if given.
	fn take<T: std::str::FromStr>(&mut self, flag: &str) -> Result<Option<T>, Error>
	where
		T::Err: std::fmt::Display,
	{
		self
			.0
			.remove(flag)
			.map(|value| {
				value.parse::<T>().map_err(|error| {
					Error::Usage(tr!(
						"cli.invalid_value",
						flag = flag,
						value = value,
						error = error.to_string(),
					))
				})
			})
			.transpose()
	}

	/// `flag`'s value, parsed; `command` needs it.
	fn need<T: std::str::FromStr>(&mut self, flag: &str, command: &str) -> Result<T, Error>
	where
		T::Err: std::fmt::Display,
	{
		self
			.take(flag)?
			.ok_or_else(|| Error::Usage(tr!("cli.required", command = command, flag = flag)))
	}

	/// `flag`'s value in seconds (fractions allowed), if given.
	fn secs(&mut self, flag: &str) -> Result<Option<Duration>, Error> {
		self
			.take::<f64>(flag)?
			.map(|secs| {
				Duration::try_from_secs_f64(secs).map_err(|error| {
					Error::Usage(tr!(
						"cli.invalid_value",
						flag = flag,
						value = secs,
						error = error.to_string()
					))
				})
			})
			.transpose()
	}

	/// `flag`'s value in seconds; `command` needs it.
	fn need_secs(&mut self, flag: &str, command: &str) -> Result<Duration, Error> {
		self
			.secs(flag)?
			.ok_or_else(|| Error::Usage(tr!("cli.required", command = command, flag = flag)))
	}

	/// `--relay` and `--relay-ca`, if given.
	fn relay(&mut self) -> Result<Option<RelayFlags>, Error> {
		let url = self.take::<Url>("--relay")?;
		let ca = self.take::<PathBuf>("--relay-ca")?;
		match (url, ca) {
			(Some(url), ca) => Ok(Some(RelayFlags { url, ca })),
			(None, Some(_)) => {
				Err(Error::Usage(tr!("cli.required", command = "--relay-ca", flag = "--relay")))
			},
			(None, None) => Ok(None),
		}
	}

	/// Whether the switch `flag` is given.
	fn switch(&mut self, flag: &str) -> bool {
		self.0.remove(flag).is_some()
	}

	/// `--name`: the row, or `default`.
	fn row(&mut self, default: &str) -> Result<String, Error> {
		Ok(self
			.take::<String>("--name")?
			.unwrap_or_else(|| default.to_owned()))
	}

	/// Fails on a flag nothing took.
	fn finish(self) -> Result<(), Error> {
		match self.0.keys().next() {
			Some(flag) => Err(Error::Usage(tr!("cli.unknown_flag", flag = *flag))),
			None => Ok(()),
		}
	}
}

/// The command `args` (without the program name) name.
fn parse(args: &[String]) -> Result<Command, Error> {
	let (command, rest) = args
		.split_first()
		.ok_or_else(|| Error::Usage(tr!("cli.no_command").into_owned()))?;
	let mut flags = Flags::new(rest)?;
	let command = match command.as_str() {
		"id" => Command::Id { key_dir: flags.need("--key-dir", "id")? },
		"serve" => {
			let serve = Serve {
				key_dir:   flags.need("--key-dir", "serve")?,
				listen:    flags.need("--listen", "serve")?,
				relay:     flags.relay()?,
				idle:      flags.secs("--idle")?,
				no_direct: match flags.take::<String>("--direct")?.as_deref() {
					None => false,
					Some("none") => true,
					Some(other) => {
						return Err(Error::Usage(tr!(
							"cli.field.only_none",
							flag = "--direct",
							value = other,
							none = "`none`"
						)));
					},
				},
			};
			flags.row("serve")?;
			Command::Serve(serve)
		},
		"connect" => {
			let connect = Connect {
				to:             flags.need("--to", "connect")?,
				id:             flags.need("--id", "connect")?,
				relay:          flags.relay()?,
				samples:        flags.take("--samples")?.unwrap_or(50),
				bytes:          flags.take("--bytes")?.unwrap_or(256 << 20),
				expect_path:    flags.take("--expect-path")?,
				expect_network: flags.take("--expect-network")?,
				expect_upgrade: flags.secs("--expect-upgrade-within")?,
				expect_direct:  flags.take("--expect-direct-ip")?,
				row:            flags.row("connect")?,
			};
			if connect.samples == 0 {
				return Err(Error::Usage(tr!("cli.minimum_one", flag = "--samples")));
			}
			if let Some(path) = &connect.expect_path
				&& !PATHS.contains(&path.as_str())
			{
				return Err(Error::Usage(tr!(
					"cli.one_of",
					flag = "--expect-path",
					choices = PATHS.join(", ")
				)));
			}
			if let Some(network) = &connect.expect_network
				&& !NETWORKS.contains(&network.as_str())
			{
				return Err(Error::Usage(tr!(
					"cli.one_of",
					flag = "--expect-network",
					choices = NETWORKS.join(", ")
				)));
			}
			Command::Connect(connect)
		},
		"relay" => {
			let relay = RelayArgs {
				listen:    flags.need("--listen", "relay")?,
				to:        flags.need("--to", "relay")?,
				pause_at:  flags.secs("--pause-at")?,
				pause_for: flags.secs("--pause-for")?.unwrap_or(Duration::from_secs(5)),
				duration:  flags.secs("--duration")?.unwrap_or(Duration::from_secs(60)),
			};
			flags.row("relay")?;
			if let Some(pause_at) = relay.pause_at
				&& pause_at + relay.pause_for > relay.duration
			{
				return Err(Error::Usage(tr!("cli.field.pause", flag = "--duration")));
			}
			Command::Relay(relay)
		},
		"outage" => Command::Outage(Outage {
			to:    flags.need("--to", "outage")?,
			id:    flags.need("--id", "outage")?,
			pause: flags.secs("--pause")?.unwrap_or(Duration::from_secs(5)),
			idle:  flags.secs("--idle")?.unwrap_or(Duration::from_secs(4)),
			row:   flags.row("outage")?,
		}),
		"proxy" => {
			let proxy = ProxyArgs {
				listen:   flags.need("--listen", "proxy")?,
				inspect:  flags.switch("--inspect"),
				duration: flags.secs("--duration")?,
			};
			flags.row("proxy")?;
			Command::Proxy(proxy)
		},
		"probe-relay" => {
			let probe = ProbeRelay {
				relay:   flags.relay()?,
				timeout: flags.secs("--timeout")?.unwrap_or(Duration::from_secs(10)),
			};
			flags.row("relay")?;
			Command::ProbeRelay(probe)
		},
		"probe-punch" => Command::ProbePunch(ProbePunch {
			id:         flags.need("--id", "probe-punch")?,
			relay:      flags.relay()?,
			per_method: flags
				.secs("--per-method")?
				.unwrap_or(Duration::from_secs(4)),
		}),
		"roam" => {
			let to = flags
				.need::<String>("--to", "roam")?
				.split(',')
				.map(|way| {
					way.parse::<Way>().map_err(|error| {
						Error::Usage(tr!(
							"cli.invalid_value",
							flag = "--to",
							value = way,
							error = error.to_string()
						))
					})
				})
				.collect::<Result<Vec<_>, _>>()?;
			Command::Roam(Roam {
				to,
				id: flags.need("--id", "roam")?,
				relay: flags.relay()?,
				switch_after: flags.need_secs("--switch-after", "roam")?,
				switch_cmd: flags.need("--switch-cmd", "roam")?,
				duration: flags.need_secs("--duration", "roam")?,
				row: flags.row("roam")?,
			})
		},
		"soak" => {
			let soak = Soak {
				key_dir:    flags.need("--key-dir", "soak")?,
				listen:     flags.need("--listen", "soak")?,
				peers:      flags.need("--peers", "soak")?,
				duration:   flags.need_secs("--duration", "soak")?,
				metrics:    flags.need("--metrics", "soak")?,
				alpns:      flags.take("--alpns")?.unwrap_or(3),
				rate:       flags.take("--rate")?.unwrap_or(16 << 10),
				blob_every: flags
					.secs("--blob-every")?
					.unwrap_or(Duration::from_secs(300)),
				blob_bytes: flags.take("--blob-bytes")?.unwrap_or(1 << 20),
				name:       flags.row("node")?,
			};
			if !(1..=SOAK_ALPNS.len()).contains(&soak.alpns) {
				return Err(Error::Usage(tr!(
					"cli.field.alpns",
					flag = "--alpns",
					maximum = SOAK_ALPNS.len()
				)));
			}
			if soak.blob_bytes > MAX_FRAME || soak.rate / 10 > MAX_FRAME as u64 {
				return Err(Error::Usage(tr!("cli.field.frame_limit", size = MAX_FRAME)));
			}
			if soak.blob_every.is_zero() {
				return Err(Error::Usage(tr!("cli.field.blob_interval", flag = "--blob-every")));
			}
			Command::Soak(soak)
		},
		other => return Err(Error::Usage(tr!("cli.unknown_command", command = other))),
	};
	flags.finish()?;
	Ok(command)
}

fn main() -> ExitCode {
	i18n::use_system_locale();
	let args: Vec<String> = std::env::args().skip(1).collect();
	let command = match parse(&args) {
		Ok(command) => command,
		Err(error) => {
			eprintln!("netfield: {error}\n{}\n{USAGE}", tr!("cli.usage"));
			eprintln!(
				"{}",
				tr!(
					"cli.field_help",
					udp = "`udp:HOST:PORT`",
					relay = "`relay`",
					iroh = "`iroh:...`",
					relay_flag = "`--relay`",
					ca_flag = "`--relay-ca`",
					http = "`http://`",
					name_flag = "`--name`",
				),
			);
			return ExitCode::from(2);
		},
	};
	let runtime = match tokio::runtime::Builder::new_multi_thread()
		.enable_all()
		.build()
	{
		Ok(runtime) => runtime,
		Err(error) => {
			eprintln!("netfield: {}", tr!("cli.runtime", error = error.to_string()));
			return ExitCode::FAILURE;
		},
	};
	let result = runtime.block_on(async move {
		match command {
			Command::Id { key_dir } => id(&key_dir),
			Command::Serve(serve) => serve_bench(serve).await,
			Command::Connect(connect) => measure_connect(connect).await,
			Command::Relay(relay) => run_relay(relay).await,
			Command::Outage(outage) => measure_outage(outage).await,
			Command::Proxy(proxy) => run_proxy(proxy).await,
			Command::ProbeRelay(probe) => probe_relay(probe).await,
			Command::ProbePunch(probe) => probe_punch(probe).await,
			Command::Roam(roam) => measure_roam(roam).await,
			Command::Soak(soak) => run_soak(soak).await,
		}
	});
	// Tasks still resolving a name or shutting a node down do not hold the
	// exit up.
	runtime.shutdown_timeout(Duration::from_secs(2));
	match result {
		Ok(code) => code,
		Err(error) => {
			report(&error);
			ExitCode::FAILURE
		},
	}
}

/// Prints `error` with its causes, and each way an unreachable server was
/// tried with why it failed.
fn report(error: &Error) {
	eprintln!("netfield: {error}");
	if let Error::Connect(NetError::Unreachable { tried }) = error {
		for (way, why) in tried {
			eprintln!("{}", tr!("cli.field.tried", way = way.to_string(), error = chain(why)));
		}
	}
	let mut cause = std::error::Error::source(error);
	while let Some(error) = cause {
		eprintln!("{}", tr!("cli.cause", error = error.to_string()));
		cause = error.source();
	}
}

/// `error` and its causes on one line.
fn chain(error: &dyn std::error::Error) -> String {
	let mut text = error.to_string();
	let mut cause = error.source();
	while let Some(error) = cause {
		text.push_str(": ");
		text.push_str(&error.to_string());
		cause = error.source();
	}
	text
}

/// Milliseconds since the Unix epoch, to line up hosts' logs.
fn unix_ms() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |since| since.as_millis() as u64)
}

/// `ways` in their text form, space-separated.
fn joined(ways: &[Way]) -> String {
	ways
		.iter()
		.map(ToString::to_string)
		.collect::<Vec<_>>()
		.join(" ")
}

/// Prints a `CHECK` line; `ok` back.
fn check(row: &str, what: &str, ok: bool, detail: &str) -> bool {
	println!("CHECK {row}.{what} {} ({detail})", if ok { "ok" } else { "FAIL" });
	ok
}

/// A `MEASURE` line in milliseconds for `took`, or an `INFO … =none` line
/// when it never happened.
fn measure_ms(row: &str, name: &str, took: Option<Duration>) {
	match took {
		Some(took) => measure(&format!("{row}.{name}"), ms(took)),
		None => println!("INFO {row}.{name}=none"),
	}
}

/// `took` in seconds for a `CHECK` detail.
fn shown(took: Option<Duration>) -> String {
	took.map_or_else(|| "none".into(), |took| format!("{:.3} s", took.as_secs_f64()))
}

/// The network's name as `--expect-network` takes it.
const fn network_name(network: Option<Network>) -> &'static str {
	match network {
		Some(Network::Tailscale) => "tailscale",
		Some(Network::Mesh) => "mesh",
		None => "none",
	}
}

/// The link state's name.
const fn state_name(state: LinkState) -> &'static str {
	match state {
		LinkState::Connecting => "connecting",
		LinkState::Connected => "connected",
		LinkState::Stalled => "stalled",
		LinkState::Lost { .. } => "lost",
	}
}

/// What happened, for an `EVENT` line.
fn describe(kind: &PeerEventKind) -> String {
	match kind {
		PeerEventKind::Connected { way, path } => format!("connected {way} {path}"),
		PeerEventKind::Stalled => "stalled".into(),
		PeerEventKind::Resumed => "resumed".into(),
		PeerEventKind::PathChanged { path, addr } => match addr {
			Some(addr) => format!("path {path} {addr}"),
			None => format!("path {path}"),
		},
		PeerEventKind::Lost { error } => format!("lost ({error})"),
	}
}

/// Where a client node binds to dial `ways`: every IPv6 address
/// (dual-stack) when one is an IPv6 address, else every IPv4 one.
fn local_for(ways: &[Way]) -> SocketAddr {
	let v6 = ways
		.iter()
		.any(|way| matches!(way, Way::Direct { host, .. } if host.parse::<Ipv6Addr>().is_ok()));
	if v6 {
		SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
	} else {
		SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
	}
}

/// The certificate in the file at `path`: DER, or the first of a PEM file.
fn read_cert(path: &Path) -> Result<CertificateDer<'static>, Error> {
	let bytes =
		std::fs::read(path).map_err(|error| Error::CertFile { path: path.to_owned(), error })?;
	if bytes.starts_with(b"-----BEGIN") {
		return CertificateDer::from_pem_slice(&bytes)
			.map_err(|error| Error::CertPem { path: path.to_owned(), error });
	}
	Ok(CertificateDer::from(bytes))
}

/// The relay the field tests dial when `--relay` names none: Tern's.
const DEFAULT_RELAY: &str = "https://my.omp.sh";

/// The relay a node uses, through the environment's proxy: `relay` (its
/// certificate pinned when `--relay-ca` names one); else [`DEFAULT_RELAY`]
/// when `fallback`, else none.
fn infra(relay: Option<&RelayFlags>, fallback: bool) -> Result<Infra, Error> {
	let Some(relay) = relay else {
		return Ok(if fallback {
			Infra::relay(Url::parse(DEFAULT_RELAY).expect("a valid relay URL"))
		} else {
			Infra::none()
		});
	};
	let ca = relay.ca.as_deref().map(read_cert).transpose()?;
	Ok(Infra { relay: Some(RelayTarget { url: relay.url.clone(), ca }), ..Infra::none() })
}

/// A fresh client node bound at `local` that knows the server from `book`,
/// reaching its relay (if any) as `infra` says, and `idle` as its idle
/// timeout when given.
fn client(
	book: &Arc<dyn PeerBook>,
	local: SocketAddr,
	infra: &Infra,
	idle: Option<Duration>,
) -> Result<Net, Error> {
	let key = NodeKey::generate_ephemeral().map_err(Error::Key)?;
	let mut config = support::config(key, vec![BENCH], Arc::clone(book), Arc::new(AllowAll), local);
	config.infra = infra.clone();
	if let Some(idle) = idle {
		config.idle = idle;
	}
	Net::bind(config).map_err(Error::Bind)
}

/// Waits until `link` is connected.
async fn link_up(link: &Link) -> Result<(), Error> {
	let mut state = link.watch();
	tokio::time::timeout(UP_WAIT, state.wait_for(|now| *now == LinkState::Connected))
		.await
		.map_err(|_| Error::LinkDown(UP_WAIT))?
		.map(|_| ())
		.map_err(|_| Error::LinkDown(UP_WAIT))
}

/// Prints the node id of the key in `key_dir`, made there on first use.
fn id(key_dir: &Path) -> Result<ExitCode, Error> {
	let key = NodeKey::load_or_create(key_dir, KeyFiles::NODE).map_err(Error::Key)?;
	println!("node {}", key.id());
	Ok(ExitCode::SUCCESS)
}

/// Serves the bench protocol until killed (or Ctrl-C).
async fn serve_bench(args: Serve) -> Result<ExitCode, Error> {
	let key = NodeKey::load_or_create(&args.key_dir, KeyFiles::NODE).map_err(Error::Key)?;
	let book: Arc<dyn PeerBook> = Arc::new(StaticBook::default());
	let mut config = support::config(key, vec![BENCH], book, Arc::new(AllowAll), args.listen);
	config.infra = infra(args.relay.as_ref(), false)?;
	if let Some(idle) = args.idle {
		config.idle = idle;
	}
	if args.no_direct {
		config.candidates = Candidates::None;
		config.punch.stun_servers = Some(Vec::new());
		config.punch.portmap = false;
	}
	let net = Net::bind(config).map_err(Error::Bind)?;
	let listener = net
		.listen(BENCH, ProtocolOpts::default())
		.map_err(Error::Listen)?;
	let serving = support::serve(listener);
	println!("node {}", net.id());
	io::stdout().flush().map_err(Error::Stdout)?;
	wait_relay(&net).await;
	println!("ways {}", joined(&net.local_ways()));
	io::stdout().flush().map_err(Error::Stdout)?;
	let _ = tokio::signal::ctrl_c().await;
	serving.abort();
	net.shutdown().await;
	Ok(ExitCode::SUCCESS)
}

/// Waits (at most [`RELAY_WAIT`]) until `net`'s relay link is up and the
/// relay welcomed it (the link counts as up before the welcome), then
/// prints whether it is, with the address the relay saw or why not.
/// Nothing for a node without a relay.
async fn wait_relay(net: &Net) {
	let Some(link) = net.relay() else {
		return;
	};
	let deadline = Instant::now() + RELAY_WAIT;
	while !(link.is_up() && link.observed().is_some()) && Instant::now() < deadline {
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
	if link.is_up() {
		let observed = link
			.observed()
			.map_or_else(|| "none".into(), |addr| addr.to_string());
		println!("INFO relay.up=true observed={observed}");
	} else {
		let error = link
			.last_error()
			.map_or_else(|| "none".into(), |error| chain(&error));
		println!("WARN relay.up=false error={error}");
	}
}

/// Times cold connects (each from a fresh node) and echoes, then the
/// throughput of one stream, against the server; prints the path and
/// network and checks them against the expectations.
async fn measure_connect(args: Connect) -> Result<ExitCode, Error> {
	let row = args.row.as_str();
	let infra = infra(args.relay.as_ref(), args.to == Way::Relay)?;
	let local = local_for(std::slice::from_ref(&args.to));
	let book: Arc<dyn PeerBook> = Arc::new(StaticBook::new([(args.id, vec![args.to.clone()])]));

	println!(
		"{}",
		tr!(
			"cli.cold_connects",
			samples = args.samples,
			node = args.id.to_string(),
			way = args.to.to_string()
		)
	);
	let mut cold = Vec::with_capacity(args.samples);
	let mut stages: [Vec<Duration>; 3] = Default::default();
	for _ in 0..args.samples {
		let bound = Instant::now();
		let net = client(&book, local, &infra, None)?;
		let start = Instant::now();
		let conn = net.connect(args.id, BENCH).await.map_err(Error::Connect)?;
		let end = Instant::now();
		cold.push(end - start);
		if args.to == Way::Relay
			&& let Some(link) = net.relay()
		{
			let took = relay_stages(link.stages(args.id), bound, end);
			for (samples, took) in stages.iter_mut().zip(took) {
				samples.extend(took);
			}
		}
		conn.close(0, b"done");
		tokio::spawn(async move { net.shutdown().await });
	}

	let net = client(&book, local, &infra, None)?;
	let conn = net.connect(args.id, BENCH).await.map_err(Error::Connect)?;
	let upgraded = match args.expect_upgrade {
		Some(within) => Some(upgrade(&conn, within).await),
		None => None,
	};
	println!("{}", tr!("cli.echoes", samples = args.samples));
	let mut echoes = Vec::with_capacity(args.samples);
	for _ in 0..args.samples {
		let conn = conn.clone();
		// On a task of its own: a failed echo panics there, not here.
		let took = tokio::spawn(async move { support::echo(&conn).await })
			.await
			.map_err(Error::Task)?;
		echoes.push(took);
	}
	let rtt = conn.rtt().unwrap_or_default();
	println!(
		"{}",
		tr!("cli.field.send_bytes", bytes = args.bytes, limit = format!("{THROUGHPUT_LIMIT:?}"))
	);
	let stream = conn.open_stream().await.map_err(Error::Stream)?;
	let sink = support::sink(stream.send, stream.recv, args.bytes, Some(THROUGHPUT_LIMIT));
	let (sent, took) = tokio::spawn(sink).await.map_err(Error::Task)?;
	let path = conn.path();
	let ended_on = conn.remote_addr();
	let peer = conn.peer().clone();
	conn.close(0, b"done");
	let no_peer = if args.to == Way::Relay {
		Some(time_no_peer(&net).await?)
	} else {
		None
	};
	net.shutdown().await;

	let network = network_name(peer.network);
	println!("INFO {row}.way={}", peer.way);
	println!("INFO {row}.path={path}");
	println!("INFO {row}.path_at_connect={}", peer.path);
	println!("INFO {row}.network={network}");
	measure(&format!("{row}.cold_connect_p50_ms"), ms(percentile(&mut cold, 0.5)));
	measure(&format!("{row}.cold_connect_p99_ms"), ms(percentile(&mut cold, 0.99)));
	if args.to == Way::Relay {
		for (name, samples) in ["link_ms", "reach_ms", "handshake_ms"]
			.into_iter()
			.zip(&mut stages)
		{
			let p50 = (!samples.is_empty()).then(|| percentile(samples, 0.5));
			measure_ms(row, name, p50);
		}
	}
	measure(&format!("{row}.echo_p50_ms"), ms(percentile(&mut echoes, 0.5)));
	measure(&format!("{row}.rtt_ms"), ms(rtt));
	measure(&format!("{row}.throughput_mbit"), mbit(sent, took));
	let mut ok = true;
	if let Some(expected) = &args.expect_path {
		let detail = format!("{path}, expected {expected}");
		ok &= check(row, "path", <&str>::from(path) == expected.as_str(), &detail);
	}
	if let Some(expected) = &args.expect_network {
		let detail = format!("{network}, expected {expected}");
		ok &= check(row, "network", network == expected.as_str(), &detail);
	}
	if let Some(upgraded) = upgraded {
		let within = args.expect_upgrade.unwrap_or_default();
		match upgraded {
			Some(took) => {
				measure(&format!("{row}.upgrade_ms"), ms(took));
				ok &= check(row, "upgraded", true, &format!("direct after {took:?}"));
			},
			None => {
				ok &= check(row, "upgraded", false, &format!("still {path} after {within:?}"));
			},
		}
	}
	if let Some(expected) = args.expect_direct {
		let detail = format!("{:?}, expected {expected}", ended_on.map(|addr| addr.ip()));
		let on_it = ended_on.is_some_and(|addr| addr.ip().to_canonical() == expected);
		ok &= check(row, "direct_ip", on_it, &detail);
	}
	if let Some((took, answer)) = no_peer {
		measure(&format!("{row}.no_peer_ms"), ms(took));
		let detail = format!("{answer} after {took:?}");
		ok &= check(row, "no_peer", answer.starts_with("NoPeer"), &detail);
	}
	Ok(if ok {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	})
}

/// Where a relayed cold connect's time went, from the client's bind
/// (`bound`) to the connection (`end`): the link (bind to the link up),
/// the reach (the route's request to the relay's answer) and the
/// handshake (the first datagram to the server, QUIC and READY, to the
/// end). On a v2 relay the handshake starts with the request, so the reach
/// overlaps it; on v1 it follows it. `None`: a stage the link did not see.
fn relay_stages(stages: Stages, bound: Instant, end: Instant) -> [Option<Duration>; 3] {
	let at = |stage: Option<std::time::Instant>| stage.map(Instant::from_std);
	let link = at(stages.up).map(|up| up.saturating_duration_since(bound));
	let reach = at(stages.asked)
		.zip(at(stages.routed))
		.map(|(asked, routed)| routed.saturating_duration_since(asked));
	let handshake = at(stages.sent).map(|sent| end.saturating_duration_since(sent));
	[link, reach, handshake]
}

/// How long `conn` took to move to a direct path (`None`: not within
/// `within`), printing each move.
async fn upgrade(conn: &PeerConn, within: Duration) -> Option<Duration> {
	let start = Instant::now();
	let mut changes = conn.path_changes();
	let moved = tokio::time::timeout(within, async {
		while conn.path() != stencil_net::PathKind::Direct {
			if changes.changed().await.is_err() {
				return false;
			}
			let active = *changes.borrow();
			println!("INFO path.now={} addr={:?}", active.kind, active.addr);
		}
		true
	})
	.await;
	matches!(moved, Ok(true)).then(|| start.elapsed())
}

/// How long `net`'s relay takes to answer a dial to a node it has no link
/// for (a fresh id), and the answer: `NoPeer` when the relay said so, else
/// what happened instead.
async fn time_no_peer(net: &Net) -> Result<(Duration, String), Error> {
	let absent = NodeKey::generate_ephemeral().map_err(Error::Key)?.id();
	let start = Instant::now();
	let dialed = tokio::time::timeout(UP_WAIT, net.connect(absent, BENCH)).await;
	let took = start.elapsed();
	let answer = match dialed {
		Err(_) => format!("no answer within {UP_WAIT:?}"),
		Ok(Ok(_)) => String::from("connected to a node that cannot exist"),
		Ok(Err(NetError::Unreachable { tried }))
			if matches!(
				tried.as_slice(),
				[(Way::Relay, WayError::Relay(RelayError::NoPeer(peer)))] if *peer == absent
			) =>
		{
			String::from("NoPeer")
		},
		Ok(Err(error)) => chain(&error),
	};
	Ok((took, answer))
}

/// A userspace UDP relay in front of a server that drops everything, both
/// ways, while paused: a path cut on command without root.
///
/// Like the loopback-only `testing::shim`, each client address gets an
/// upstream socket of its own, so the server tells clients apart; unlike
/// it, it listens on any address and reaches the server over any network.
/// Stops when dropped.
struct Relay {
	/// Where clients send.
	addr:   SocketAddr,
	/// Whether it drops everything now.
	paused: Arc<AtomicBool>,
	/// The forwarder.
	task:   JoinHandle<()>,
}

impl Relay {
	/// A relay listening on `listen` in front of `to`, passing everything,
	/// on the current tokio runtime.
	async fn start(listen: SocketAddr, to: SocketAddr) -> io::Result<Self> {
		let front = Arc::new(UdpSocket::bind(listen).await?);
		let addr = front.local_addr()?;
		let paused = Arc::new(AtomicBool::new(false));
		let task = tokio::spawn(forward(front, to, Arc::clone(&paused)));
		Ok(Self { addr, paused, task })
	}

	/// Where clients send.
	const fn addr(&self) -> SocketAddr {
		self.addr
	}

	/// Drops everything from now on; the Unix time in milliseconds.
	fn pause(&self) -> u64 {
		self.paused.store(true, Ordering::SeqCst);
		unix_ms()
	}

	/// Passes everything from now on; the Unix time in milliseconds.
	fn resume(&self) -> u64 {
		self.paused.store(false, Ordering::SeqCst);
		unix_ms()
	}
}

impl Drop for Relay {
	fn drop(&mut self) {
		self.task.abort();
	}
}

/// Port 0 on every address of `to`'s family: where an upstream socket
/// binds.
const fn unspecified(to: SocketAddr) -> SocketAddr {
	let ip = match to {
		SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
		SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
	};
	SocketAddr::new(ip, 0)
}

/// Whether a receive failed for an ICMP error an earlier send drew (some
/// systems report one on the next receive), which ends nothing.
fn transient(error: &io::Error) -> bool {
	matches!(error.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused)
}

/// Forwards what clients send to `front` on to `to`, each from an upstream
/// socket of its own, and the answers back, unless `paused`.
async fn forward(front: Arc<UdpSocket>, to: SocketAddr, paused: Arc<AtomicBool>) {
	let mut toward: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
	// The answers' carriers, stopped with this task.
	let mut back = JoinSet::new();
	let mut buf = vec![0u8; usize::from(u16::MAX)];
	loop {
		let (len, from) = match front.recv_from(&mut buf).await {
			Ok(received) => received,
			Err(error) if transient(&error) => continue,
			Err(error) => {
				println!("WARN relay.stopped error={error}");
				return;
			},
		};
		if paused.load(Ordering::SeqCst) {
			continue;
		}
		let upstream = match toward.entry(from) {
			Entry::Occupied(entry) => Arc::clone(entry.get()),
			Entry::Vacant(entry) => {
				let socket = match UdpSocket::bind(unspecified(to)).await {
					Ok(socket) => socket,
					Err(error) => {
						println!("WARN relay.upstream_bind error={error}");
						continue;
					},
				};
				let socket = Arc::clone(entry.insert(Arc::new(socket)));
				back.spawn(answer(
					Arc::clone(&socket),
					Arc::clone(&front),
					from,
					to,
					Arc::clone(&paused),
				));
				socket
			},
		};
		let _ = upstream.send_to(&buf[..len], to).await;
	}
}

/// Carries what `to` sends to `upstream` back through `front` to
/// `client`, unless `paused`.
async fn answer(
	upstream: Arc<UdpSocket>,
	front: Arc<UdpSocket>,
	client: SocketAddr,
	to: SocketAddr,
	paused: Arc<AtomicBool>,
) {
	let mut buf = vec![0u8; usize::from(u16::MAX)];
	loop {
		let len = match upstream.recv_from(&mut buf).await {
			Ok((len, from)) if from == to => len,
			Ok(_) => continue,
			Err(error) if transient(&error) => continue,
			Err(_) => return,
		};
		if !paused.load(Ordering::SeqCst) {
			let _ = front.send_to(&buf[..len], client).await;
		}
	}
}

/// Relays from `listen` to `to`, paused between `pause_at` and
/// `pause_at + pause_for`, until `duration`.
async fn run_relay(args: RelayArgs) -> Result<ExitCode, Error> {
	let relay = Relay::start(args.listen, args.to)
		.await
		.map_err(Error::Relay)?;
	println!("INFO relay.listen={}", relay.addr());
	println!("INFO relay.to={}", args.to);
	io::stdout().flush().map_err(Error::Stdout)?;
	let start = Instant::now();
	if let Some(pause_at) = args.pause_at {
		tokio::time::sleep_until(start + pause_at).await;
		println!("INFO relay.paused_at_ms={}", relay.pause());
		tokio::time::sleep(args.pause_for).await;
		println!("INFO relay.resumed_at_ms={}", relay.resume());
	}
	tokio::time::sleep_until(start + args.duration).await;
	Ok(ExitCode::SUCCESS)
}

/// The server's address on `way`, which must be direct.
async fn resolve(way: &Way) -> Result<SocketAddr, Error> {
	let Way::Direct { host, port } = way else {
		return Err(Error::Usage("--to must be a udp: way".into()));
	};
	let unresolved = |error| Error::Resolve(host.clone(), error);
	stencil_os::lookup(host, *port)
		.await
		.map_err(unresolved)?
		.into_iter()
		.next()
		.ok_or_else(|| {
			unresolved(io::Error::new(io::ErrorKind::NotFound, tr!("way.no_address").into_owned()))
		})
}

/// The outage, measured on the client: a link to the server through an
/// in-process [`Relay`] (its only way), cut right after a datagram was
/// heard and restored after the pause; when it stalled, was lost and was
/// back, against their bounds.
///
/// The relay cuts the path rather than the host's network, so it runs
/// without root (`xeon` has none); the server sees the relay's socket go
/// quiet, the client its path.
async fn measure_outage(args: Outage) -> Result<ExitCode, Error> {
	let row = args.row.as_str();
	let target = resolve(&args.to).await?;
	let loopback = match target {
		SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
		SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
	};
	let relay = Relay::start(SocketAddr::new(loopback, 0), target)
		.await
		.map_err(Error::Relay)?;
	println!("INFO {row}.relay={} to {target}", relay.addr());
	if args.pause < args.idle + KEEP_ALIVE + LOST_SLACK {
		println!(
			"INFO {row}.note=a pause under idle + keep-alive + {LOST_SLACK:?} may end before Lost"
		);
	}
	let book: Arc<dyn PeerBook> =
		Arc::new(StaticBook::new([(args.id, vec![Way::from(relay.addr())])]));
	let net = client(&book, SocketAddr::new(loopback, 0), &Infra::none(), Some(args.idle))?;
	let mut events = net.events();
	let link = net.maintain(args.id, BENCH);
	let mut state = link.watch();
	link_up(&link).await?;
	state.mark_unchanged();
	tokio::time::sleep(SETTLE).await;
	let conn = link.current().ok_or(Error::LinkDown(UP_WAIT))?;

	// Cut just after a datagram arrived, so the silence starts with the cut.
	let heard = conn.received();
	let deadline = Instant::now() + UP_WAIT;
	while conn.received() == heard {
		if Instant::now() >= deadline {
			return Err(Error::Silent(UP_WAIT));
		}
		tokio::time::sleep(POLL).await;
	}
	let cut = Instant::now();
	println!("INFO relay.paused_at_ms={}", relay.pause());

	let (mut last_heard, mut count) = (cut, conn.received());
	let (mut stalled, mut lost, mut resumed, mut back, mut reconnected) =
		(None, None, None, None, None);
	let (mut link_stalled, mut link_lost) = (None, None);
	let mut tick = tokio::time::interval(POLL);
	let give_up = cut + args.pause + UP_WAIT;
	while back.is_none() && Instant::now() < give_up {
		tokio::select! {
			_ = tick.tick() => {
				let now = Instant::now();
				let received = conn.received();
				if lost.is_none() && received != count {
					(last_heard, count) = (now, received);
				}
				if resumed.is_none() && now >= cut + args.pause {
					println!("INFO relay.resumed_at_ms={}", relay.resume());
					resumed = Some(now);
				}
			},
			event = events.recv() => match event {
				Ok(PeerEvent { node, alpn, kind }) if node == args.id && alpn == BENCH => {
					let now = Instant::now();
					println!("EVENT +{:.0}ms {}", ms(now.saturating_duration_since(cut)), describe(&kind));
					match kind {
						PeerEventKind::Stalled if stalled.is_none() => stalled = Some(now),
						PeerEventKind::Lost { .. } if lost.is_none() => lost = Some(now),
						PeerEventKind::Connected { .. } if resumed.is_some() && reconnected.is_none() => {
							reconnected = Some(now);
						},
						_ => {},
					}
				},
				Ok(_) | Err(RecvError::Lagged(_)) => {},
				Err(RecvError::Closed) => break,
			},
			changed = state.changed() => {
				if changed.is_err() {
					break;
				}
				let now = Instant::now();
				let current = *state.borrow_and_update();
				println!("STATE +{:.0}ms {current:?}", ms(now.saturating_duration_since(cut)));
				match current {
					LinkState::Stalled if link_stalled.is_none() => link_stalled = Some(now),
					LinkState::Lost { .. } if link_lost.is_none() => link_lost = Some(now),
					LinkState::Connected if resumed.is_some() => back = Some(now),
					_ => {},
				}
			},
		}
	}
	drop(conn);
	drop(link);
	net.shutdown().await;
	drop(relay);

	let after = |from: Instant, at: Option<Instant>| at.map(|at| at.saturating_duration_since(from));
	let stalled_heard = after(last_heard, stalled);
	let lost_heard = after(last_heard, lost);
	let back_after = resumed.and_then(|resumed| after(resumed, back));
	measure_ms(row, "stalled_after_heard_ms", stalled_heard);
	measure_ms(row, "stalled_after_cut_ms", after(cut, stalled));
	measure_ms(row, "lost_after_heard_ms", lost_heard);
	measure_ms(row, "link_stalled_after_heard_ms", after(last_heard, link_stalled));
	measure_ms(row, "link_lost_after_heard_ms", after(last_heard, link_lost));
	measure_ms(row, "back_after_resume_ms", back_after);
	measure_ms(
		row,
		"connected_event_after_resume_ms",
		resumed.and_then(|resumed| after(resumed, reconnected)),
	);
	measure(&format!("{row}.idle_ms"), ms(args.idle));
	measure(&format!("{row}.pause_ms"), ms(args.pause));

	let (low, high) = STALL_BOUNDS;
	let stall_ok = stalled_heard.is_some_and(|took| (low..=high).contains(&took));
	let mut ok = check(
		row,
		"stalled",
		stall_ok,
		&format!("{} after the last datagram heard, bound 3.0 to 3.5 s", shown(stalled_heard)),
	);
	// QUIC restarts the idle timer at the first ack-eliciting packet it
	// sends after the last one it received (RFC 9000 §10.1): the next
	// keep-alive, up to KEEP_ALIVE after the last datagram heard.
	let (low, high) = (args.idle.saturating_sub(LOST_SLACK), args.idle + KEEP_ALIVE + LOST_SLACK);
	let inside = lost
		.zip(resumed)
		.is_some_and(|(lost, resumed)| lost < resumed);
	let lost_ok = inside && lost_heard.is_some_and(|took| (low..=high).contains(&took));
	ok &= check(
		row,
		"lost",
		lost_ok,
		&format!(
			"{} after the last datagram heard, idle {:.3} s, bound {:.3} to {:.3} s, inside the \
			 outage: {inside}",
			shown(lost_heard),
			args.idle.as_secs_f64(),
			low.as_secs_f64(),
			high.as_secs_f64(),
		),
	);
	ok &= check(
		row,
		"back",
		back_after.is_some_and(|took| took <= BACK_BOUND),
		&format!("{} after the path returned, bound 2.5 s", shown(back_after)),
	);
	Ok(if ok {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	})
}

/// Runs an HTTP CONNECT proxy on `listen` (until `duration`, when given);
/// plain-HTTP requests in absolute form are forwarded.
async fn run_proxy(args: ProxyArgs) -> Result<ExitCode, Error> {
	let listener = TcpListener::bind(args.listen)
		.await
		.map_err(Error::ProxyBind)?;
	let addr = listener.local_addr().map_err(Error::ProxyBind)?;
	println!("INFO proxy.listen={addr}");
	println!("INFO proxy.mode={}", if args.inspect { "inspect" } else { "pass" });
	io::stdout().flush().map_err(Error::Stdout)?;
	let accepting = accept_proxied(listener, args.inspect);
	match args.duration {
		Some(duration) => {
			let _ = tokio::time::timeout(duration, accepting).await;
		},
		None => accepting.await,
	}
	Ok(ExitCode::SUCCESS)
}

/// Serves every connection `listener` accepts on a task of its own.
async fn accept_proxied(listener: TcpListener, inspect: bool) {
	loop {
		match listener.accept().await {
			Ok((client, from)) => {
				tokio::spawn(async move {
					if let Err(error) = proxied(client, from, inspect).await {
						println!("INFO proxy.ended from={from} error={}", chain(&error));
					}
				});
			},
			Err(error) => {
				println!("WARN proxy.accept error={error}");
				tokio::time::sleep(Duration::from_millis(100)).await;
			},
		}
	}
}

/// One proxied connection from `from`: its CONNECT request, then a tunnel
/// to the target, or (`inspect`) a TLS handshake with a minted certificate.
async fn proxied(mut client: TcpStream, from: SocketAddr, inspect: bool) -> Result<(), ProxyError> {
	let (head, early) = tokio::time::timeout(PROXY_WAIT, read_head(&mut client))
		.await
		.map_err(|_| ProxyError::Quiet)??;
	let line = head.lines().next().unwrap_or_default();
	let mut words = line.split_whitespace();
	let target = match (words.next(), words.next()) {
		(Some(method), Some(target)) if method.eq_ignore_ascii_case("CONNECT") => target,
		// A plain-HTTP request in absolute form (`GET http://host/path`,
		// which the relay link never sends): forwarded, as real proxies
		// (inspecting ones too) forward it.
		(Some(_), Some(target)) if target.starts_with("http://") => {
			return forward_plain(client, from, &head, early).await;
		},
		_ => {
			let refusal = b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n";
			let _ = client.write_all(refusal).await;
			return Err(ProxyError::Request(format!("not a CONNECT: {line}")));
		},
	};
	println!("INFO proxy.connect from={from} target={target} inspect={inspect}");
	if inspect {
		client
			.write_all(ESTABLISHED)
			.await
			.map_err(ProxyError::Io)?;
		return inspect_tls(client, from, host_of(target), early).await;
	}
	let mut upstream = match tokio::time::timeout(PROXY_WAIT, TcpStream::connect(target)).await {
		Ok(Ok(upstream)) => upstream,
		Ok(Err(error)) => {
			let refusal = b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n";
			let _ = client.write_all(refusal).await;
			return Err(ProxyError::Upstream { target: target.to_owned(), error });
		},
		Err(_) => {
			let refusal = b"HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\n\r\n";
			let _ = client.write_all(refusal).await;
			return Err(ProxyError::UpstreamTimeout(target.to_owned()));
		},
	};
	client
		.write_all(ESTABLISHED)
		.await
		.map_err(ProxyError::Io)?;
	upstream.write_all(&early).await.map_err(ProxyError::Io)?;
	let (up, down) = tokio::io::copy_bidirectional(&mut client, &mut upstream)
		.await
		.map_err(ProxyError::Io)?;
	println!("INFO proxy.closed from={from} target={target} up={up} down={down}");
	Ok(())
}

/// Forwards a plain-HTTP request whose `head` names an absolute
/// `http://` URL: the request line rewritten to the origin form, the
/// `Proxy-*` headers dropped, then bytes both ways until either side
/// closes.
async fn forward_plain(
	mut client: TcpStream,
	from: SocketAddr,
	head: &str,
	early: Vec<u8>,
) -> Result<(), ProxyError> {
	let mut lines = head.split("\r\n");
	let line = lines.next().unwrap_or_default();
	let mut words = line.split_whitespace();
	let (Some(method), Some(url), Some(version)) = (words.next(), words.next(), words.next()) else {
		return Err(ProxyError::Request(format!("malformed request line: {line}")));
	};
	let rest = url.strip_prefix("http://").unwrap_or(url);
	let (authority, path) = rest.find('/').map_or((rest, "/"), |at| rest.split_at(at));
	let target = if authority
		.rsplit_once(':')
		.is_some_and(|(_, port)| port.parse::<u16>().is_ok())
		&& !authority.ends_with(']')
	{
		authority.to_owned()
	} else {
		format!("{authority}:80")
	};
	println!("INFO proxy.forward from={from} method={method} url={url}");
	let mut upstream = match tokio::time::timeout(PROXY_WAIT, TcpStream::connect(&target)).await {
		Ok(Ok(upstream)) => upstream,
		Ok(Err(error)) => {
			let refusal = b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n";
			let _ = client.write_all(refusal).await;
			return Err(ProxyError::Upstream { target, error });
		},
		Err(_) => {
			let refusal = b"HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\n\r\n";
			let _ = client.write_all(refusal).await;
			return Err(ProxyError::UpstreamTimeout(target));
		},
	};
	let mut request = format!("{method} {path} {version}\r\n");
	for header in lines.filter(|header| !header.is_empty()) {
		let name = header.split(':').next().unwrap_or_default();
		if !name.trim().to_ascii_lowercase().starts_with("proxy-") {
			request.push_str(header);
			request.push_str("\r\n");
		}
	}
	request.push_str("\r\n");
	upstream
		.write_all(request.as_bytes())
		.await
		.map_err(ProxyError::Io)?;
	upstream.write_all(&early).await.map_err(ProxyError::Io)?;
	let (up, down) = tokio::io::copy_bidirectional(&mut client, &mut upstream)
		.await
		.map_err(ProxyError::Io)?;
	println!("INFO proxy.closed from={from} target={target} up={up} down={down}");
	Ok(())
}

/// The request head the client sends (up to the blank line) and whatever
/// it sent after it.
async fn read_head(client: &mut TcpStream) -> Result<(String, Vec<u8>), ProxyError> {
	let mut head = Vec::with_capacity(1024);
	let mut chunk = [0u8; 1024];
	loop {
		let len = client.read(&mut chunk).await.map_err(ProxyError::Io)?;
		if len == 0 {
			return Err(ProxyError::Closed);
		}
		head.extend_from_slice(&chunk[..len]);
		if let Some(end) = head.windows(4).position(|four| four == b"\r\n\r\n") {
			let early = head.split_off(end + 4);
			let head = String::from_utf8(head)
				.map_err(|_| ProxyError::Request("the request head is not text".into()))?;
			return Ok((head, early));
		}
		if head.len() > MAX_HEAD {
			return Err(ProxyError::Request("the request head is too long".into()));
		}
	}
}

/// The host of a CONNECT target (`host:port`, `[v6]:port`).
fn host_of(target: &str) -> &str {
	let host = target.rsplit_once(':').map_or(target, |(host, _)| host);
	host
		.strip_prefix('[')
		.and_then(|host| host.strip_suffix(']'))
		.unwrap_or(host)
}

/// What a TLS-inspecting proxy without a trusted root does: completes the
/// server side of the client's handshake with a certificate for `host`
/// minted on the spot, self-signed (an issuer no trust store holds), so the
/// client's verifier refuses it as it would behind Zscaler. Nothing is
/// forwarded. `pending`: what the client sent after its request.
async fn inspect_tls(
	mut client: TcpStream,
	from: SocketAddr,
	host: &str,
	mut pending: Vec<u8>,
) -> Result<(), ProxyError> {
	let mut tls = rustls::ServerConnection::new(minted(host)?).map_err(ProxyError::Tls)?;
	let mut chunk = vec![0u8; 16 << 10];
	loop {
		let mut unread: &[u8] = &pending;
		while !unread.is_empty() {
			tls.read_tls(&mut unread).map_err(ProxyError::Io)?;
			let processed = tls.process_new_packets();
			send_tls(&mut tls, &mut client).await?;
			if let Err(error) = processed {
				println!("INFO proxy.refused from={from} host={host} error={error}");
				return Ok(());
			}
		}
		pending.clear();
		if !tls.is_handshaking() {
			println!("WARN proxy.accepted_minted from={from} host={host}");
			return Ok(());
		}
		let len = tokio::time::timeout(PROXY_WAIT, client.read(&mut chunk))
			.await
			.map_err(|_| ProxyError::Quiet)?
			.map_err(ProxyError::Io)?;
		if len == 0 {
			println!("INFO proxy.hung_up from={from} host={host}");
			return Ok(());
		}
		pending.extend_from_slice(&chunk[..len]);
	}
}

/// A TLS server configuration presenting a fresh self-signed certificate
/// for `host`.
fn minted(host: &str) -> Result<Arc<rustls::ServerConfig>, ProxyError> {
	let minted =
		rcgen::generate_simple_self_signed(vec![host.to_owned()]).map_err(ProxyError::Mint)?;
	let cert = minted.cert.der().clone();
	let key = PrivateKeyDer::from(minted.signing_key);
	let config = rustls::ServerConfig::builder_with_provider(stencil_tls::provider())
		.with_safe_default_protocol_versions()
		.map_err(ProxyError::Tls)?
		.with_no_client_auth()
		.with_single_cert(vec![cert], key)
		.map_err(ProxyError::Tls)?;
	Ok(Arc::new(config))
}

/// Sends the TLS records `tls` has queued to `client`.
async fn send_tls(
	tls: &mut rustls::ServerConnection,
	client: &mut TcpStream,
) -> Result<(), ProxyError> {
	let mut out = Vec::new();
	while tls.wants_write() {
		tls.write_tls(&mut out).map_err(ProxyError::Io)?;
	}
	if !out.is_empty() {
		client.write_all(&out).await.map_err(ProxyError::Io)?;
	}
	Ok(())
}

/// Whether the relay answers within the timeout (through the proxy the
/// environment names), and if not, why, and whether a certificate it does
/// not trust is why.
async fn probe_relay(args: ProbeRelay) -> Result<ExitCode, Error> {
	let infra = infra(args.relay.as_ref(), true)?;
	if let Some(relay) = &infra.relay {
		println!("INFO relay.url={}", relay.url);
		match infra.proxy.for_target(&relay.url) {
			Ok(Some(proxy)) => println!("INFO relay.proxy={proxy}"),
			Ok(None) => println!("INFO relay.proxy=none"),
			Err(error) => println!("INFO relay.proxy_error={}", chain(&error)),
		}
	}
	match diag::probe_relay(&infra, args.timeout).await {
		Ok(()) => {
			println!("INFO relay.ok=true");
			println!("INFO relay.untrusted=false");
			Ok(ExitCode::SUCCESS)
		},
		Err(error) => {
			let untrusted = matches!(error, RelayError::Untrusted(_));
			println!("INFO relay.ok=false");
			println!("INFO relay.error={}", chain(&error));
			println!("INFO relay.untrusted={untrusted}");
			println!("INFO relay.hint={}", diag::hint(&error));
			Ok(ExitCode::FAILURE)
		},
	}
}

/// Probes each path to the bench server and prints the results.
async fn probe_punch(args: ProbePunch) -> Result<ExitCode, Error> {
	let Infra { relay, proxy } = infra(args.relay.as_ref(), true)?;
	let key = NodeKey::generate_ephemeral().map_err(Error::Key)?;
	let relaying = Relaying {
		identity: RelayIdentity::of(&key),
		target: relay.expect("probe-punch always selects a relay"),
		proxy,
		user_agent: None,
	};
	let opts = TlsOpts {
		alpns:           vec![BENCH],
		idle:            Duration::from_secs(30),
		bidi:            0,
		uni:             0,
		early_data:      false,
		client_auth:     tls::ClientAuth::Optional,
		max_udp_payload: tls::DEFAULT_UDP_PAYLOAD,
		congestion:      tls::Congestion::Cubic,
		legacy_until:    stencil_net::LEGACY_UNTIL,
	};
	let config = tls::node_client_config(&key, Some(args.id), Arc::default(), &opts, None)
		.map_err(Error::Bind)?;

	let socket = (|| {
		use socket2::{Domain, Protocol, Socket, Type};
		let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
		socket.set_only_v6(false)?;
		socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)).into())?;
		Ok(socket.into())
	})()
	.or_else(|_: io::Error| std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)))
	.map_err(Error::Bind)?;
	let bound = punch::bind(
		socket,
		tls::endpoint_config(),
		None,
		Some(relaying),
		Candidates::Interfaces,
		PunchConfig::for_client(),
	)
	.map_err(Error::Bind)?;
	let report = bound
		.punch
		.probe(args.id, config, SERVER_NAME, args.per_method)
		.await;
	bound.punch.stop();
	if let Some(link) = bound.link {
		link.stop();
	}
	let report = report.map_err(Error::ProbePunch)?;
	writeln!(io::stdout().lock(), "{report}").map_err(Error::Stdout)?;
	let reached = report
		.results
		.iter()
		.any(|(_, outcome)| matches!(outcome, MethodOutcome::Ok { .. }));
	Ok(if reached {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	})
}

/// What a roam's echoes saw.
#[derive(Clone, Copy, Debug, Default)]
struct Echoes {
	/// Echoes answered.
	answered: u64,
	/// Echoes that failed or timed out (or found no connection).
	failed:   u64,
	/// The longest time between two answered echoes.
	max_gap:  Duration,
	/// The slowest answered echo.
	slowest:  Duration,
}

/// One echo on a fresh stream of `conn`: the time to hear the byte back;
/// `None` when the stream failed.
async fn echo_once(conn: &PeerConn) -> Option<Duration> {
	let start = Instant::now();
	let mut stream = conn.open_stream().await.ok()?;
	stream.send.write_all(&[ECHO, 1]).await.ok()?;
	let mut back = [0u8; 1];
	stream.recv.read_exact(&mut back).await.ok()?;
	let took = start.elapsed();
	let _ = stream.send.finish();
	(back == [1]).then_some(took)
}

/// Echoes on `link`'s connection every [`ECHO_EVERY`] until `end`.
async fn echo_loop(link: Arc<Link>, end: Instant) -> Echoes {
	let mut tick = tokio::time::interval(ECHO_EVERY);
	tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
	let mut echoes = Echoes::default();
	let mut last = Instant::now();
	while Instant::now() < end {
		tick.tick().await;
		let answered = match link.current() {
			Some(conn) => tokio::time::timeout(ECHO_TIMEOUT, echo_once(&conn))
				.await
				.ok()
				.flatten(),
			None => None,
		};
		if let Some(took) = answered {
			let now = Instant::now();
			echoes.max_gap = echoes.max_gap.max(now.saturating_duration_since(last));
			echoes.slowest = echoes.slowest.max(took);
			echoes.answered += 1;
			last = now;
		} else {
			echoes.failed += 1;
		}
	}
	echoes.max_gap = echoes
		.max_gap
		.max(Instant::now().saturating_duration_since(last));
	echoes
}

/// Runs `cmd` with `sh -c`, for at most [`SWITCH_LIMIT`].
async fn run_switch(cmd: &str) -> io::Result<ExitStatus> {
	let mut child = tokio::process::Command::new("sh")
		.arg("-c")
		.arg(cmd)
		.kill_on_drop(true)
		.spawn()?;
	if let Ok(status) = tokio::time::timeout(SWITCH_LIMIT, child.wait()).await {
		status
	} else {
		let _ = child.kill().await;
		Err(io::Error::new(io::ErrorKind::TimedOut, "the switch command ran too long"))
	}
}

/// A maintained link echoing every [`ECHO_EVERY`] while `--switch-cmd`
/// switches the network at `--switch-after`: every event and state, the
/// largest echo gap and the longest stall; checks there was no `Lost` and
/// no stall longer than 3.5 s.
async fn measure_roam(args: Roam) -> Result<ExitCode, Error> {
	let row = args.row.as_str();
	let infra = infra(args.relay.as_ref(), args.to.contains(&Way::Relay))?;
	let book: Arc<dyn PeerBook> = Arc::new(StaticBook::new([(args.id, args.to.clone())]));
	let net = client(&book, local_for(&args.to), &infra, None)?;
	let mut events = net.events();
	let link = Arc::new(net.maintain(args.id, BENCH));
	let mut state = link.watch();
	link_up(&link).await?;
	state.mark_unchanged();
	if let Some(conn) = link.current() {
		println!("INFO {row}.way={}", conn.peer().way);
		println!("INFO {row}.path_start={}", conn.path());
	}
	let start = Instant::now();
	println!("INFO {row}.start_ms={}", unix_ms());
	let (end, switch_at) = (start + args.duration, start + args.switch_after);
	let echoes = tokio::spawn(echo_loop(Arc::clone(&link), end));
	let mut switch: Option<JoinHandle<io::Result<ExitStatus>>> = None;
	let mut stall: Option<Instant> = None;
	let (mut longest_stall, mut stalls, mut losses) = (Duration::ZERO, 0_u32, 0_u32);
	loop {
		tokio::select! {
			() = tokio::time::sleep_until(end) => break,
			() = tokio::time::sleep_until(switch_at), if switch.is_none() => {
				println!("INFO {row}.switch_at_ms={}", unix_ms());
				let cmd = args.switch_cmd.clone();
				switch = Some(tokio::spawn(async move { run_switch(&cmd).await }));
			},
			event = events.recv() => match event {
				Ok(PeerEvent { node, alpn, kind }) if node == args.id && alpn == BENCH => {
					let now = Instant::now();
					println!("EVENT +{:.0}ms {}", ms(now.saturating_duration_since(start)), describe(&kind));
					match kind {
						PeerEventKind::Stalled => {
							stalls += 1;
							if stall.is_none() {
								stall = Some(now);
							}
						},
						PeerEventKind::Resumed | PeerEventKind::Lost { .. } => {
							if matches!(kind, PeerEventKind::Lost { .. }) {
								losses += 1;
							}
							if let Some(began) = stall.take() {
								longest_stall = longest_stall.max(now.saturating_duration_since(began));
							}
						},
						PeerEventKind::Connected { .. } | PeerEventKind::PathChanged { .. } => {},
					}
				},
				Ok(_) | Err(RecvError::Lagged(_)) => {},
				Err(RecvError::Closed) => break,
			},
			changed = state.changed() => {
				if changed.is_err() {
					break;
				}
				let now = Instant::now();
				let current = *state.borrow_and_update();
				println!("STATE +{:.0}ms {current:?}", ms(now.saturating_duration_since(start)));
			},
		}
	}
	if let Some(began) = stall {
		longest_stall = longest_stall.max(Instant::now().saturating_duration_since(began));
	}
	let echoes = echoes.await.map_err(Error::Task)?;
	if let Some(switch) = switch {
		match switch.await.map_err(Error::Task)? {
			Ok(status) => println!("INFO {row}.switch_status={status}"),
			Err(error) => println!("INFO {row}.switch_error={error}"),
		}
	} else {
		println!("INFO {row}.switch_status=not run (--switch-after past --duration)");
	}
	if let Some(conn) = link.current() {
		println!("INFO {row}.path_end={}", conn.path());
	}
	drop(link);
	net.shutdown().await;

	measure(&format!("{row}.max_echo_gap_ms"), ms(echoes.max_gap));
	measure(&format!("{row}.slowest_echo_ms"), ms(echoes.slowest));
	measure(&format!("{row}.echoes"), echoes.answered as f64);
	measure(&format!("{row}.echo_failures"), echoes.failed as f64);
	measure(&format!("{row}.stalled_s"), longest_stall.as_secs_f64());
	measure(&format!("{row}.stalls"), f64::from(stalls));
	measure(&format!("{row}.lost"), f64::from(losses));
	let mut ok = check(row, "no_lost", losses == 0, &format!("{losses} Lost"));
	ok &= check(
		row,
		"stalled",
		longest_stall <= ROAM_STALL_BOUND,
		&format!("longest stall {:.3} s, bound 3.5 s", longest_stall.as_secs_f64()),
	);
	Ok(if ok {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	})
}

/// The peers in the file at `path`: lines `<node id hex> <way> [<way>...]`,
/// `#` starting a comment.
fn read_peers(path: &Path) -> Result<Vec<(NodeId, Vec<Way>)>, Error> {
	let text = std::fs::read_to_string(path)
		.map_err(|error| Error::PeersFile { path: path.to_owned(), error })?;
	let mut peers = Vec::new();
	for (at, line) in text.lines().enumerate() {
		let line = line
			.split_once('#')
			.map_or(line, |(before, _)| before)
			.trim();
		if line.is_empty() {
			continue;
		}
		let bad = |reason: String| Error::Peers { path: path.to_owned(), line: at + 1, reason };
		let mut words = line.split_whitespace();
		let id = words
			.next()
			.unwrap_or_default()
			.parse::<NodeId>()
			.map_err(|error| bad(error.to_string()))?;
		let ways = words
			.map(|word| {
				word
					.parse::<Way>()
					.map_err(|error| bad(format!("{word}: {error}")))
			})
			.collect::<Result<Vec<_>, _>>()?;
		if ways.is_empty() {
			return Err(bad(tr!("cli.field.peer_no_way", node = id.to_string())));
		}
		peers.push((id, ways));
	}
	if peers.is_empty() {
		return Err(Error::Peers {
			path:   path.to_owned(),
			line:   0,
			reason: tr!("cli.field.no_peers").into_owned(),
		});
	}
	Ok(peers)
}

/// The key of a (peer, protocol) pair in the metrics: the peer's short id
/// and the protocol.
fn pair_key(node: &NodeId, alpn: &[u8]) -> String {
	format!("{}/{}", node.short(), String::from_utf8_lossy(alpn))
}

/// The soak's event counts, from the node's event broadcast.
#[derive(Default)]
struct Counts {
	/// Per (peer, protocol): Connected, Stalled, Resumed, Lost so far.
	events: BTreeMap<String, [u64; 4]>,
	/// The `Lost` events since the last metrics line.
	lost:   Vec<Value>,
	/// Events missed by falling behind.
	lagged: u64,
}

impl Counts {
	/// Counts `event`.
	fn record(&mut self, event: &PeerEvent) {
		let key = pair_key(&event.node, event.alpn);
		let slot = match &event.kind {
			PeerEventKind::Connected { .. } => 0,
			PeerEventKind::Stalled => 1,
			PeerEventKind::Resumed => 2,
			PeerEventKind::Lost { .. } => 3,
			// The soak's links are direct from the start.
			PeerEventKind::PathChanged { .. } => return,
		};
		if let PeerEventKind::Lost { error } = &event.kind {
			self.lost.push(json!({
				"pair": key,
				"peer": event.node.short(),
				"alpn": String::from_utf8_lossy(event.alpn),
				"at_ms": unix_ms(),
				"error": error.to_string(),
			}));
		}
		self.events.entry(key).or_default()[slot] += 1;
	}

	/// The counts as a metrics object.
	fn to_json(&self) -> Value {
		let mut events = Map::new();
		for (key, [connected, stalled, resumed, lost]) in &self.events {
			events.insert(
				key.clone(),
				json!({"connected": connected, "stalled": stalled, "resumed": resumed, "lost": lost}),
			);
		}
		Value::Object(events)
	}
}

/// Counts the node's events into `counts` until it shuts down.
async fn count_events(mut events: broadcast::Receiver<PeerEvent>, counts: Arc<Mutex<Counts>>) {
	loop {
		match events.recv().await {
			Ok(event) => counts.lock().record(&event),
			Err(RecvError::Lagged(missed)) => counts.lock().lagged += missed,
			Err(RecvError::Closed) => return,
		}
	}
}

/// The soak's load, over every link.
#[derive(Default)]
struct Load {
	/// Bytes sent in acknowledged frames (prefixes included).
	sent:      AtomicU64,
	/// Frames acknowledged.
	acks:      AtomicU64,
	/// Ack latencies since the last metrics line.
	latencies: Mutex<Vec<Duration>>,
	/// Failures so far, by kind.
	errors:    Mutex<BTreeMap<&'static str, u64>>,
}

impl Load {
	/// Counts a failure of `kind`.
	fn error(&self, kind: &'static str) {
		*self.errors.lock().entry(kind).or_default() += 1;
	}
}

/// Answers every soak connection `listener` delivers: each stream's
/// frames are acknowledged with their length (8 bytes, little endian).
async fn serve_soak(mut listener: Listener) {
	while let Some(conn) = listener.accept().await {
		tokio::spawn(async move {
			while let Ok(stream) = conn.accept_stream().await {
				tokio::spawn(acknowledge(stream));
			}
		});
	}
}

/// Acknowledges `stream`'s frames until it ends.
async fn acknowledge(mut stream: BiStream) {
	while let Ok(payload) = frame::read_frame(&mut stream.recv, MAX_FRAME).await {
		let ack = (payload.len() as u64).to_le_bytes();
		if stream.send.write_all(&ack).await.is_err() {
			return;
		}
	}
	let _ = stream.send.finish();
}

/// Sends one frame of `payload` on `stream` and waits for its ack: the
/// time that took, or the kind of failure.
async fn exchange(stream: &mut BiStream, payload: &[u8]) -> Result<Duration, &'static str> {
	let start = Instant::now();
	let prefix = frame::prefix(payload.len()).map_err(|_| "frame")?;
	stream.send.write_all(&prefix).await.map_err(|_| "write")?;
	stream.send.write_all(payload).await.map_err(|_| "write")?;
	let mut ack = [0u8; 8];
	stream.recv.read_exact(&mut ack).await.map_err(|_| "ack")?;
	if u64::from_le_bytes(ack) != payload.len() as u64 {
		return Err("bad_ack");
	}
	Ok(start.elapsed())
}

/// The load on one link: every [`LOAD_EVERY`] a frame of `rate / 10` bytes
/// on a stream of the link's connection (a fresh one per connection),
/// every `blob_every` a frame of `blob_bytes`, each awaiting its ack.
async fn load_link(
	link: Arc<Link>,
	load: Arc<Load>,
	rate: u64,
	blob_every: Duration,
	blob_bytes: usize,
) {
	let small = (rate / 10).clamp(1, MAX_FRAME as u64) as usize;
	let payload = vec![0u8; small.max(blob_bytes)];
	let mut tick = tokio::time::interval(LOAD_EVERY);
	tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
	let mut next_blob = Instant::now() + blob_every;
	let mut open: Option<(usize, BiStream)> = None;
	loop {
		tick.tick().await;
		let Some(conn) = link.current() else {
			open = None;
			continue;
		};
		let id = conn.stable_id();
		if open.as_ref().is_none_or(|(on, _)| *on != id) {
			open = None;
			match tokio::time::timeout(ACK_TIMEOUT, conn.open_stream()).await {
				Ok(Ok(stream)) => open = Some((id, stream)),
				Ok(Err(_)) => {
					load.error("open");
					continue;
				},
				Err(_) => {
					load.error("open_timeout");
					continue;
				},
			}
		}
		let Some((_, stream)) = open.as_mut() else {
			continue;
		};
		let now = Instant::now();
		let len = if now >= next_blob {
			next_blob = now + blob_every;
			blob_bytes
		} else {
			small
		};
		let exchanged = tokio::time::timeout(ACK_TIMEOUT, exchange(stream, &payload[..len])).await;
		match exchanged {
			Ok(Ok(took)) => {
				load.sent.fetch_add(len as u64 + 4, Ordering::Relaxed);
				load.acks.fetch_add(1, Ordering::Relaxed);
				load.latencies.lock().push(took);
			},
			Ok(Err(kind)) => {
				load.error(kind);
				open = None;
			},
			Err(_) => {
				load.error("ack_timeout");
				open = None;
			},
		}
	}
}

/// The process's resident memory in bytes: `/proc/self/statm`'s resident
/// pages times the page size.
#[cfg(target_os = "linux")]
fn resident() -> Option<u64> {
	let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
	let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
	// SAFETY: `sysconf` reads a system setting; it touches no memory of ours.
	let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
	Some(pages * u64::try_from(page).ok()?)
}

/// The process's resident memory in bytes, as `proc_pidinfo` reports it.
#[cfg(target_os = "macos")]
fn resident() -> Option<u64> {
	let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
	let size = libc::c_int::try_from(size_of::<libc::proc_taskinfo>()).ok()?;
	// SAFETY: `proc_pidinfo` writes at most `size` bytes to `info`, which
	// holds that many.
	let written = unsafe {
		libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDTASKINFO, 0, info.as_mut_ptr().cast(), size)
	};
	if written != size {
		return None;
	}
	// SAFETY: the struct is plain integers, zeroed and then filled whole.
	let info = unsafe { info.assume_init() };
	Some(info.pti_resident_size)
}

/// The process's resident memory: unknown here.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const fn resident() -> Option<u64> {
	None
}

/// How many file descriptors the process has open (`/proc/self/fd` on
/// Linux, `/dev/fd` elsewhere; the listing's own one included).
fn open_fds() -> Option<usize> {
	let dir = if cfg!(target_os = "linux") {
		"/proc/self/fd"
	} else {
		"/dev/fd"
	};
	std::fs::read_dir(dir).ok().map(Iterator::count)
}

/// Appends `line` to the metrics file and flushes it.
fn write_line(file: &mut File, line: &Value) -> Result<(), Error> {
	writeln!(file, "{line}")
		.and_then(|()| file.flush())
		.map_err(Error::Metrics)
}

/// The soak's maintained links: each peer and protocol with its link.
type Links = [((NodeId, &'static [u8]), Arc<Link>)];

/// One minute's metrics line.
fn minute(
	name: &str,
	start: Instant,
	net: &Net,
	links: &Links,
	load: &Load,
	counts: &Mutex<Counts>,
) -> Value {
	let mut latencies = std::mem::take(&mut *load.latencies.lock());
	let ack = if latencies.is_empty() {
		Value::Null
	} else {
		json!({
			"n": latencies.len(),
			"p50_ms": ms(percentile(&mut latencies, 0.5)),
			"p99_ms": ms(percentile(&mut latencies, 0.99)),
			"max_ms": ms(percentile(&mut latencies, 1.0)),
		})
	};
	let mut states = Map::new();
	for ((node, alpn), link) in links {
		states.insert(pair_key(node, alpn), json!(state_name(*link.watch().borrow())));
	}
	let (events, lost, lagged) = {
		let mut counts = counts.lock();
		(counts.to_json(), std::mem::take(&mut counts.lost), counts.lagged)
	};
	let errors = load.errors.lock().clone();
	json!({
		"at_ms": unix_ms(),
		"uptime_s": start.elapsed().as_secs(),
		"node": name,
		"rss_bytes": resident(),
		"fds": open_fds(),
		"connections": net.connections().len(),
		"links": Value::Object(states),
		"events": events,
		"events_lagged": lagged,
		"bytes_sent": load.sent.load(Ordering::Relaxed),
		"acks": load.acks.load(Ordering::Relaxed),
		"ack": ack,
		"errors": errors,
		"lost": lost,
	})
}

/// A node of the soak mesh, for `--duration`: admits the peers of the
/// peers file (and dials them by its ways), claims `soak/1` to `soak/N`,
/// keeps a link to every peer on every one with synthetic load on each
/// ([`load_link`]), and appends a metrics line to `--metrics` every minute
/// (and one at the start), then a summary line after a clean shutdown.
///
/// The load stands in for the state plane's replication until
/// `omp-state-net` runs over the mesh.
async fn run_soak(args: Soak) -> Result<ExitCode, Error> {
	let peers = read_peers(&args.peers)?;
	let key = NodeKey::load_or_create(&args.key_dir, KeyFiles::NODE).map_err(Error::Key)?;
	let me = key.id();
	let peers: Vec<(NodeId, Vec<Way>)> = peers.into_iter().filter(|(id, _)| *id != me).collect();
	let alpns: Vec<&'static [u8]> = SOAK_ALPNS[..args.alpns].to_vec();
	let relayed = peers
		.iter()
		.flat_map(|(_, ways)| ways)
		.any(|way| *way == Way::Relay);
	let admission = Arc::new(AllowSet::new(peers.iter().map(|(id, _)| *id)));
	let book: Arc<dyn PeerBook> = Arc::new(StaticBook::new(peers.clone()));
	let mut config = NetConfig::new(key, alpns.clone(), book, admission);
	config.direct = Some(args.listen);
	config.infra = infra(None, relayed)?;
	let net = Net::bind(config).map_err(Error::Bind)?;

	let mut tasks = JoinSet::new();
	for &alpn in &alpns {
		let listener = net
			.listen(alpn, ProtocolOpts::default())
			.map_err(Error::Listen)?;
		tasks.spawn(serve_soak(listener));
	}
	let counts = Arc::new(Mutex::new(Counts::default()));
	tasks.spawn(count_events(net.events(), Arc::clone(&counts)));
	let load = Arc::new(Load::default());
	let mut links = Vec::with_capacity(peers.len() * alpns.len());
	for (peer, _) in &peers {
		for &alpn in &alpns {
			let link = Arc::new(net.maintain(*peer, alpn));
			let carry = load_link(
				Arc::clone(&link),
				Arc::clone(&load),
				args.rate,
				args.blob_every,
				args.blob_bytes,
			);
			tasks.spawn(carry);
			links.push(((*peer, alpn), link));
		}
	}
	println!("node {me}");
	println!("ways {}", joined(&net.local_ways()));
	println!(
		"INFO soak.links={} peers={} protocols={} duration_s={}",
		links.len(),
		peers.len(),
		alpns.len(),
		args.duration.as_secs()
	);
	io::stdout().flush().map_err(Error::Stdout)?;

	let mut metrics = OpenOptions::new()
		.create(true)
		.append(true)
		.open(&args.metrics)
		.map_err(Error::Metrics)?;
	let start = Instant::now();
	let end = start + args.duration;
	// The first tick is at once: a line at the start, the baseline.
	let mut tick = tokio::time::interval(METRICS_EVERY);
	tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
	loop {
		tokio::select! {
			() = tokio::time::sleep_until(end) => break,
			_ = tick.tick() => {
				let line = minute(&args.name, start, &net, &links, &load, &counts);
				write_line(&mut metrics, &line)?;
			},
		}
	}

	let stopping = unix_ms();
	let last = minute(&args.name, start, &net, &links, &load, &counts);
	write_line(&mut metrics, &last)?;
	tasks.shutdown().await;
	drop(links);
	net.shutdown().await;
	let summary = {
		let counts = counts.lock();
		json!({
			"summary": true,
			"node": args.name,
			"at_ms": unix_ms(),
			"stopping_at_ms": stopping,
			"uptime_s": start.elapsed().as_secs(),
			"bytes_sent": load.sent.load(Ordering::Relaxed),
			"acks": load.acks.load(Ordering::Relaxed),
			"errors": load.errors.lock().clone(),
			"events": counts.to_json(),
			"events_lagged": counts.lagged,
		})
	};
	write_line(&mut metrics, &summary)?;
	println!("SOAK {summary}");
	Ok(ExitCode::SUCCESS)
}
