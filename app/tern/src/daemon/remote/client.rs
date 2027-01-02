//! A window's link to a remote session daemon: connect (directly, or
//! through the relay to an endpoint id), authenticate, then pump the daemon
//! protocol over QUIC on a thread of its own, reconnecting with backoff when
//! the network goes (or the service restarts) and resyncing from fresh
//! snapshots.
//!
//! A host is its key: every authority `known_hosts` pins to the key of the
//! host a link names is a [`Way`] to it, and each attempt races them, the
//! link's own first ([`Link::race`]).

use std::{
	collections::VecDeque,
	fmt, io,
	net::SocketAddr,
	path::PathBuf,
	sync::{
		Arc, LazyLock, Weak,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
	time::Duration,
};

use bytes::Bytes;
use flume::Sender;
use noq::{RecvStream, SendStream};
use parking_lot::Mutex;
#[cfg(desktop)]
use rustls::NamedGroup;
use stencil_hash::HashMap;
#[cfg(desktop)]
use stencil_net::PathKind;
use stencil_net::{
	Conn, Interfaces, Network, NodeId, NodeIdKind,
	frame::{read_frame, read_frame_or_eof, read_stream_header, write_frame},
	live::{self, Liveness, Watchdog},
	pins::KnownHosts,
	proof::{
		self, agent,
		ssh::{Credential, KeySource, Skipped},
		ssh_config,
	},
	race,
	tls::{self, Presented, TlsOpts},
};
use stencil_sshkey::PrivateKey;
use tern_plugins::catalog::Catalog;
use tokio::{sync::mpsc, time::Instant};

#[cfg(desktop)]
use super::proto::Build;
use super::{
	HostSpec, addresses, media_route,
	pages::{PageProxy, Tunnels},
	profile,
	proto::{self, ClientMsg, ServerMsg},
	relay,
	service::Service,
	spec,
};
use crate::{
	daemon::{
		client::{
			BoundedQueue, Client, LinkState, PushOutcome, SEND_BUDGET, Shared, Transport, Update,
			Welcome,
		},
		identity::Identity,
		sync::HistoryGate,
		wire::{self, ClientKind, DecodeError, Reply, Request},
	},
	settings::RemoteLocalhost,
};

/// How a client proves who it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Auth {
	/// Tailscale when the host is on the tailnet, and SSH keys from
	/// `ssh-agent` (`ssh_config`'s `IdentityAgent` for the host, else
	/// `$SSH_AUTH_SOCK`), its `IdentityFile`s and
	/// `~/.ssh/id_{ed25519,ecdsa,rsa}`; only the configured ones under its
	/// `IdentitiesOnly`.
	Auto,
	/// Only keys `ssh-agent` holds.
	Agent,
	/// Only this unencrypted private key file.
	KeyFile(PathBuf),
	/// Only the Tailscale identity.
	Tailscale,
}

/// How to connect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
	/// How to authenticate.
	pub auth:         Auth,
	/// Where pinned host keys live.
	pub known_hosts:  PathBuf,
	/// How long logging in may take (the welcome then takes as long as
	/// the host keeps sending it, within limits), and how long a silent
	/// connection is given before it counts as lost.
	pub timeout:      Duration,
	/// The window key the window attaches as (empty: the first window):
	/// the host keeps a structure per window key.
	pub window:       String,
	/// Show every window's sessions of the host at once
	/// ([`Request::Hello`]'s `every`) rather than the window `window`'s:
	/// on by default on a phone, whose one window stands for the host.
	pub every:        bool,
	/// A "Connect from mobile" code's one-time secret (base64url), sent in
	/// the hello until the host first accepts the client: the host then
	/// authorizes the client's first key ([`super::pair`]).
	pub pair:         Option<String>,
	/// Offer the bound login ([`profile::ALPN_BOUND`]: the proof goes in
	/// the hello, a round trip sooner) before the challenged one. On by
	/// default; off, the client logs in as builds before it did.
	pub bound:        bool,
	/// Until when (Unix seconds) legacy Ed25519 host keys are accepted, and
	/// the old keys by which upgraded hosts vouch for their new ones
	/// ([`stencil_net::LEGACY_UNTIL`]; tests set their own).
	pub legacy_until: u64,
}

impl Default for Options {
	fn default() -> Self {
		Self {
			auth:         Auth::Auto,
			known_hosts:  super::known_hosts_path().unwrap_or_else(|| PathBuf::from("known_hosts")),
			timeout:      Duration::from_secs(10),
			window:       String::new(),
			every:        cfg!(not(hosts)),
			pair:         None,
			bound:        true,
			legacy_until: stencil_net::LEGACY_UNTIL,
		}
	}
}

/// Why connecting failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectError {
	/// First contact: the host's key is not pinned. Show the fingerprint,
	/// [`trust`] it if the user agrees, and connect again.
	UnknownHost {
		/// The key the host presented.
		fingerprint: String,
	},
	/// The host presented another key than the pinned one: possibly an
	/// attack. Never retried.
	HostKeyMismatch {
		/// The authority (`host:port`) the key is pinned for.
		authority: String,
		/// The pinned fingerprint.
		expected:  String,
		/// The presented one.
		got:       String,
	},
	/// The host refused: no key or identity the policy lets act as the
	/// user, a proof it did not accept, or a session that could not start.
	Denied(Box<Denial>),
	/// Nothing to authenticate with (no agent keys, no key files, not on
	/// the tailnet; hosts reached by endpoint id take only SSH keys).
	NoCredentials(String),
	/// The host answered, but time ran out while a key was asked to sign the
	/// login: an agent waiting on a hardware key or a confirmation.
	Unsigned {
		/// The key asked.
		key:     OfferedKey,
		/// How long the whole attempt was given.
		timeout: Duration,
	},
	/// The host did not answer (name, network, timeout).
	Unreachable(Unreachable),
	/// The only way was the relay, which the setting keeps off.
	RelayOff,
	/// The host answered with something unexpected.
	Protocol(String),
	/// The host's pinned key is a legacy Ed25519 one, accepted no longer
	/// ([`Options::legacy_until`]): the host runs a Tern from before hybrid
	/// host keys, or this device never connected while its old key still
	/// vouched for its new one. Never retried.
	LegacyHost {
		/// The authority (`host:port`, or the endpoint id) dialed.
		authority: String,
	},
}

/// A refusal, with everything the client knows of it.
///
/// The host answers every failed authentication with the same words after
/// the same delay (an unauthenticated peer learns nothing of its users,
/// keys or policy), so which check failed is in the host's log, not here;
/// what is here is what to look up there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Denial {
	/// The user the client asked to act as (`None`: the host's default).
	pub user:      Option<String>,
	/// The SSH keys offered, in order.
	pub keys:      Vec<OfferedKey>,
	/// Whether the client offered its Tailscale identity too.
	pub tailscale: bool,
	/// When in the handshake the refusal came.
	pub stage:     DenialStage,
	/// The host's words.
	pub reason:    String,
}

/// An SSH key a client offered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferedKey {
	/// Its algorithm (`ssh-ed25519`, `ecdsa-sha2-nistp256`, …).
	pub algorithm:   String,
	/// Its `SHA256:` fingerprint, as `ssh-keygen -l` shows it.
	pub fingerprint: String,
}

/// When in the handshake a refusal came: the protocol shows the client
/// this much by design (a challenge names the key the host accepted).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DenialStage {
	/// Right after the hello: the host challenged no key, so none offered
	/// is both in the user's `authorized_keys` and allowed by an `[[allow]]`
	/// rule of the host's access policy to act as the user (and the
	/// Tailscale identity, if offered, did not count either).
	Hello,
	/// After the proof: the host challenged `key` (listed and allowed for
	/// `user`) and did not accept its signature.
	Proof {
		/// The key challenged.
		key:  OfferedKey,
		/// The user the proof was for.
		user: String,
	},
	/// After authenticating: the login (PAM, the account) or the user's
	/// session daemon failed.
	Session {
		/// The user, when the host said (by challenging a key for them).
		user: Option<String>,
		/// What failed, as the host said (`None` from a host before it
		/// said).
		why:  Option<String>,
	},
}

/// A connection attempt that got no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreachable {
	/// The ways it went, in the order it took them (none: it failed before
	/// dialing).
	pub ways:      Vec<Way>,
	/// How long it waited, when it ran out of time.
	pub timeout:   Option<Duration>,
	/// What went wrong (the first way's, when several went unanswered).
	pub why:       String,
	/// A way through the relay was not taken: the setting keeps it off.
	pub relay_off: bool,
}

/// A way to a host: every authority `known_hosts` pins to the host's key is
/// one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Way {
	/// QUIC over UDP straight to this address.
	Udp(SocketAddr),
	/// QUIC through the relay to this endpoint id.
	Relay {
		/// The host's endpoint id.
		id:    String,
		/// The relay this client dials through (`None`: none configured).
		relay: Option<String>,
	},
}

impl fmt::Display for ConnectError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::UnknownHost { fingerprint } => {
				write!(f, "This host is not known yet; its key is {fingerprint}")
			},
			Self::HostKeyMismatch { authority, expected, got } => write!(
				f,
				"The key of {authority} changed: it presented {got}, but {expected} is pinned. \
				 Someone may be intercepting the connection. If the host's key was replaced on \
				 purpose, check that {got} is what `tern remote host-key` prints on the host (`sudo \
				 tern remote host-key` for the system service), then pin it by running this on this \
				 device: tern remote trust {authority} {got}"
			),
			Self::Denied(denial) => write!(f, "The host refused: {denial}"),
			Self::NoCredentials(why) => write!(f, "Nothing to log in with: {why}"),
			Self::Unsigned { key, timeout } => write!(
				f,
				"The host answered, but the key {key} did not sign the login within {} s. If it is a \
				 hardware key, check that it is connected and unlocked, and touch it when it asks; to \
				 log in with another key, name that one with IdentityFile and IdentitiesOnly for this \
				 host in ~/.ssh/config",
				timeout.as_secs_f32()
			),
			Self::Unreachable(unreachable) => write!(f, "The host did not answer: {unreachable}"),
			Self::RelayOff => write!(
				f,
				"The host did not answer: {}",
				stencil_i18n::tr!("daemon.remote_relay.off_no_address")
			),
			Self::Protocol(why) => write!(f, "The host answered unexpectedly: {why}"),
			Self::LegacyHost { authority } => write!(
				f,
				"{authority} is pinned to a legacy Ed25519 host key, which this Tern no longer \
				 accepts: the host runs a Tern from before post-quantum host keys, or this device did \
				 not connect to it before January 7, 2027 to learn its new key. Update Tern on the \
				 host (`tern remote update` there), then connect by the endpoint id `tern remote \
				 host-key` prints there, or check the fingerprint it prints and pin it by running \
				 this on this device: tern remote trust {authority} <fingerprint>"
			),
		}
	}
}

impl fmt::Display for Denial {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let who = self.user.as_deref().unwrap_or("its default user");
		let keys = self
			.keys
			.iter()
			.map(ToString::to_string)
			.collect::<Vec<_>>()
			.join(", ");
		let log = "the host log: `journalctl --user -u tern-remote` for a systemd user service, \
		           `sudo journalctl -u tern-remote` for a systemd system service, or the output of \
		           `tern remote serve` when run directly";
		match &self.stage {
			DenialStage::Hello => {
				write!(f, "{} as {who}", self.reason)?;
				match (keys.is_empty(), self.tailscale) {
					(true, _) => f.write_str(" (only the Tailscale identity was offered)")?,
					(false, true) => write!(f, " (offered the Tailscale identity and {keys})")?,
					(false, false) => write!(f, " (offered {keys})")?,
				}
				let Some(first) = self.keys.first() else {
					return write!(
						f,
						". Tailscale logins need an access policy with `tailscale = true` and an \
						 [[allow]] rule for your identity; the user service needs `--access` to load \
						 that policy. Check {log}"
					);
				};
				let user = self
					.user
					.as_deref()
					.map_or_default(|user| format!(" --user {user}"));
				write!(
					f,
					". The key must be in the service's authorized keys file (`~/.ssh/authorized_keys` \
					 by default, or `--authorized-keys` for a user service). The system service, or a \
					 user service started with `--access`, also needs a rule allowing the login. On \
					 the host, run `tern remote doctor --host --mode user --key {key}{user}` as the \
					 service user, or `sudo tern remote doctor --host --mode system --key {key}{user}` \
					 for the system service. Check {log}",
					key = first.fingerprint
				)
			},
			DenialStage::Proof { key, user } => write!(
				f,
				"{} as {user}: it accepted the key {key} but not its signature. Check {log}",
				self.reason
			),
			DenialStage::Session { user, why: Some(why) } => {
				write!(f, "{} as {}: {why}", self.reason, user.as_deref().unwrap_or(who))
			},
			DenialStage::Session { user, why: None } => write!(
				f,
				"{} as {}: it authenticated you, but the login failed (PAM, the account or the \
				 session daemon). Check {log}",
				self.reason,
				user.as_deref().unwrap_or(who)
			),
		}
	}
}

impl fmt::Display for OfferedKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{} {}", self.algorithm, self.fingerprint)
	}
}

impl OfferedKey {
	/// The key `credential` signs with.
	fn of(credential: &Credential) -> Self {
		let key = credential.public();
		Self { algorithm: key.algorithm().to_owned(), fingerprint: key.fingerprint() }
	}
}

impl fmt::Display for Unreachable {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self.timeout {
			Some(timeout) => write!(f, "no answer within {} s", timeout.as_secs_f32())?,
			None => f.write_str(&self.why)?,
		}
		for (at, way) in self.ways.iter().enumerate() {
			write!(f, "{}{way}", if at == 0 { " " } else { " nor " })?;
		}
		// Silence over UDP alone: the usual sign of UDP that does not get
		// through.
		'udp: {
			let mut ports = Vec::new();
			for way in &self.ways {
				match way {
					Way::Udp(addr) if !ports.contains(&addr.port()) => ports.push(addr.port()),
					Way::Udp(_) => {},
					Way::Relay { .. } => break 'udp,
				}
			}
			if self.timeout.is_none() || ports.is_empty() {
				break 'udp;
			}
			let noun = if ports.len() == 1 { "port" } else { "ports" };
			let ports = ports
				.iter()
				.map(ToString::to_string)
				.collect::<Vec<_>>()
				.join(", ");
			write!(
				f,
				" (UDP {noun} {ports} must reach the host and its replies come back; SSH and TCP \
				 tunnels don't carry it. A host that only SSH reaches can be reached by its endpoint \
				 id through the relay instead"
			)?;
			if self.relay_off {
				f.write_str(", once Use Stencil's relay is on in Settings › Hosts")?;
			}
			f.write_str(")")?;
		}
		// A host older than 0.9.9 answers only the transport this client no
		// longer dials, and nothing says its version before it answers.
		if !self.ways.is_empty() {
			f.write_str(
				". A host running a Tern older than 0.9.9 must be updated there (`tern remote update` \
				 on the host) or set up again from this machine",
			)?;
		}
		Ok(())
	}
}

impl fmt::Display for Way {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Udp(addr) => write!(f, "over UDP to {addr}"),
			Self::Relay { id, relay: Some(relay) } => {
				write!(f, "through the relay {relay} to endpoint {id}")
			},
			Self::Relay { id, relay: None } => {
				write!(f, "to endpoint {id} (no relay configured)")
			},
		}
	}
}

impl Unreachable {
	/// No answer, for `why`, before the way is known.
	fn new(why: impl fmt::Display) -> Self {
		Self { ways: Vec::new(), timeout: None, why: why.to_string(), relay_off: false }
	}
}

impl std::error::Error for ConnectError {}

impl ConnectError {
	/// [`Self::Unreachable`] for `why`.
	fn unreachable(why: impl fmt::Display) -> Self {
		Self::Unreachable(Unreachable::new(why))
	}

	/// A handshake answer [`proto::read_server`] could not read: the host
	/// did answer when it answered what this build doesn't read (an older
	/// Tern, say), which is [`Self::Protocol`]; else the stream broke.
	fn answer(error: io::Error) -> Self {
		if error.kind() == io::ErrorKind::InvalidData {
			Self::Protocol(error.to_string())
		} else {
			Self::unreachable(error)
		}
	}

	/// The same error, saying it went by `ways` when it is
	/// [`Self::Unreachable`] and says nothing of its ways.
	fn via(self, ways: &[Way]) -> Self {
		match self {
			Self::Unreachable(unreachable) if unreachable.ways.is_empty() => {
				Self::Unreachable(Unreachable { ways: ways.to_vec(), ..unreachable })
			},
			other => other,
		}
	}

	/// Whether retrying cannot help (the user must act). A host closing
	/// the connection — a service restarting, say — is not such a case.
	pub const fn fatal(&self) -> bool {
		matches!(
			self,
			Self::UnknownHost { .. }
				| Self::HostKeyMismatch { .. }
				| Self::Denied(_)
				| Self::NoCredentials(_)
				| Self::LegacyHost { .. }
		)
	}
}

/// Pins `fingerprint` for `spec`'s host in the default `known_hosts`
/// (after the user accepted [`ConnectError::UnknownHost`]).
///
/// # Errors
/// When there is no config directory, the fingerprint is malformed or the
/// file cannot be written.
pub fn trust(spec: &HostSpec, fingerprint: &str) -> io::Result<()> {
	let path = super::known_hosts_path().ok_or_else(|| {
		io::Error::other(stencil_i18n::tr!("daemon.remote_client.no_config_directory",).into_owned())
	})?;
	KnownHosts::at(path).trust(&spec.authority(), fingerprint)
}

/// Starts linking this process to the relay when `spec`'s host has a way
/// through it.
///
/// A way through the relay is an endpoint id, or a key the `known_hosts` of
/// `options` pins to one. The link comes up on a thread of its own, so it
/// is up, or on its way, by the time a connection needs it. Returns at
/// once; does nothing once the process is linked or linking.
pub fn warm_relay(spec: &HostSpec, options: &Options) {
	let (spec, known_hosts) = (spec.clone(), options.known_hosts.clone());
	relay::warm(move || {
		if spec.endpoint_id().is_some() {
			return true;
		}
		let known = KnownHosts::at(known_hosts);
		known.pinned(&spec.authority()).is_some_and(|key| {
			known
				.ways(&key)
				.iter()
				.any(|authority| spec::endpoint_id(authority).is_some())
		})
	});
}

/// Connects to `spec` with [`Options::default`].
///
/// # Errors
/// See [`ConnectError`].
pub fn connect(spec: &HostSpec) -> Result<(Client, Welcome), ConnectError> {
	connect_with(spec, &Options::default())
}

/// Connects to `spec`: checks the pin, authenticates, shakes hands.
///
/// The welcome has arrived when this returns; pane screens stream in
/// behind it. Blocks (call it off the UI thread); the link then lives on a
/// thread of its own until every clone of the [`Client`] is gone or
/// detached.
///
/// # Errors
/// See [`ConnectError`].
pub fn connect_with(spec: &HostSpec, options: &Options) -> Result<(Client, Welcome), ConnectError> {
	#[cfg(unix)]
	if spec.is_demo() {
		return crate::daemon::demo::connect(&options.window, options.every)
			.map_err(ConnectError::unreachable);
	}
	let known = KnownHosts::at(&options.known_hosts);
	let link = Link::new(spec, options, &known);
	let (pinned, seen, trusted) = (link.pinned.clone(), Arc::clone(&link.seen), link.trusted());
	let (tx, rx) = mpsc::unbounded_channel();
	let (retry, retries) = mpsc::unbounded_channel();
	let (closed, mut closed_rx) = tokio::sync::watch::channel(false);
	let mut shared = Shared::new(Remote {
		tx,
		queued: Arc::clone(&link.queued),
		rtt: Arc::clone(&link.rtt),
		retry,
		closed,
		tunnels: Arc::clone(&link.tunnels),
	});
	shared.every = options.every;
	let shared = Arc::new(shared);
	let (first_tx, first_rx) = flume::bounded(1);
	let weak = Arc::downgrade(&shared);
	stencil_thread::Builder::new(format!("tern-remote-{}", spec.name()), stencil_thread::Qos::User)
		.spawn(move || {
			let runtime = match tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
			{
				Ok(runtime) => runtime,
				Err(error) => {
					let _ = first_tx.send(Err(ConnectError::unreachable(error)));
					return;
				},
			};
			runtime.block_on(link.run(weak, rx, retries, &mut closed_rx, first_tx));
		})
		.map_err(ConnectError::unreachable)?;
	match first_rx.recv() {
		Ok(Ok(welcome)) => {
			let presented = seen.lock().clone();
			match rekey_moved(spec, options, &trusted, presented.as_ref()) {
				Some(moved) => {
					let pinned = known.pinned(&moved.authority());
					remember(&moved, &known, pinned.as_deref(), presented.map(|p| p.fingerprint));
					if moved != *spec {
						shared.moved(moved);
					}
				},
				None => {
					remember(spec, &known, pinned.as_deref(), presented.map(|p| p.fingerprint));
				},
			}
			Ok((Client::from_shared(shared), welcome))
		},
		Ok(Err(error)) => Err(error),
		Err(_) => Err(ConnectError::unreachable("the connection thread stopped")),
	}
}

/// The agent socket for a host `ssh` configures ([`agent::socket`]), where
/// `$SSH_AUTH_SOCK` is the one the user's login shell sets, as `ssh` in a
/// terminal finds it: an app opened from the Dock or a desktop menu has the
/// system's agent in its own environment, not the one the user's startup
/// files point at (Bitwarden, 1Password, gpg-agent; tern-sdk#551). Blocks
/// until the login shell has answered.
pub(super) fn agent_socket(ssh: &ssh_config::HostConfig) -> Option<std::path::PathBuf> {
	#[cfg(all(unix, desktop))]
	if let None | Some(ssh_config::IdentityAgent::Env(_)) = &ssh.agent {
		let name = match &ssh.agent {
			Some(ssh_config::IdentityAgent::Env(name)) => name.as_str(),
			_ => "SSH_AUTH_SOCK",
		};
		if let Some(socket) = stencil_login::env::shell_var(name).filter(|s| !s.is_empty()) {
			return Some(std::path::PathBuf::from(socket));
		}
	}
	agent::socket(ssh)
}

/// The keys `source` offers before any other ([`proof::ssh::inventory`]'s
/// `preferred`): for `Auto` this device's key, none otherwise. Blocks.
pub(super) fn preferred_keys(source: &KeySource) -> Vec<PrivateKey> {
	if *source == KeySource::Auto {
		device_key().into_iter().collect()
	} else {
		Vec::new()
	}
}

/// This device's key: on iOS, which has neither agent nor `~/.ssh`, made
/// on first use; elsewhere only one Send to cloud already made (a cloud
/// machine authorizes it).
fn device_key() -> Option<PrivateKey> {
	let secrets = stencil_secrets::secrets();
	#[cfg(not(hosts))]
	let key = crate::device::key(&secrets).map(Some);
	#[cfg(hosts)]
	let key = crate::device::stored(&secrets);
	key.inspect_err(|error| tracing::debug!(error = %error, "device key unavailable"))
		.ok()
		.flatten()
}

/// Dials `spec`, checks its pinned key and authenticates, then hangs up
/// before the daemon's hello: whether a login would work — the identity
/// chain the host verified — and why not (`tern remote doctor`). Pins
/// nothing; a host whose key is not pinned (nor vouched for) is
/// [`ConnectError::UnknownHost`] before any key is offered. Blocks. The
/// host does log the client in (and starts its session daemon) before
/// accepting it.
///
/// # Errors
/// See [`ConnectError`].
#[cfg(desktop)]
pub(super) fn probe(spec: &HostSpec, options: &Options) -> Result<Identity, ConnectError> {
	probe_with(spec, options, None).map(|(identity, _)| identity)
}

/// What [`probe_with`] saw of its connection's path after the login.
#[cfg(desktop)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PathSeen {
	/// The path carrying the connection when the login succeeded.
	pub at_login:     PathKind,
	/// How long after the login it was on a direct path (zero when it
	/// logged in on one); `None` when it was not within the wait.
	pub direct_after: Option<Duration>,
	/// The key exchange the connection's handshake agreed on.
	pub key_exchange: Option<NamedGroup>,
}

/// [`probe`], then, with `watch`, waits up to it for the connection to be
/// on a direct path (a host reached through the relay advertises its
/// addresses only after the login), and says what it saw.
#[cfg(desktop)]
pub(super) fn probe_with(
	spec: &HostSpec,
	options: &Options,
	watch: Option<Duration>,
) -> Result<(Identity, Option<PathSeen>), ConnectError> {
	let mut link = Link::new(spec, options, &KnownHosts::at(&options.known_hosts));
	// The diagnosis is of the way `spec` names, not of the host's others.
	link.ways.truncate(1);
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.map_err(ConnectError::unreachable)?;
	runtime.block_on(async {
		let dialer = link.dialer()?;
		let progress = Progress::default();
		let login = link.login(&dialer, &progress, None, None);
		let outcome = tokio::time::timeout(options.timeout, login).await;
		let login = settle(outcome, &progress, options.timeout)?;
		let seen = match watch {
			Some(within) => Some(direct_within(&login.conn, within).await),
			None => None,
		};
		login.conn.close(0, b"bye");
		let _ = tokio::time::timeout(options.timeout, dialer.endpoints.wait_idle()).await;
		Ok((login.identity, seen))
	})
}

/// Waits up to `within` for `conn` to be on a direct path.
#[cfg(desktop)]
async fn direct_within(conn: &Conn, within: Duration) -> PathSeen {
	let at_login = conn.path();
	let key_exchange = conn.key_exchange();
	if at_login == PathKind::Direct {
		return PathSeen { at_login, direct_after: Some(Duration::ZERO), key_exchange };
	}
	let start = tokio::time::Instant::now();
	let mut changes = conn.path_changes();
	let moved = tokio::time::timeout(within, async {
		while conn.path() != PathKind::Direct {
			if changes.changed().await.is_err() {
				return false;
			}
		}
		true
	})
	.await;
	let direct_after = matches!(moved, Ok(true)).then(|| start.elapsed());
	PathSeen { at_login, direct_after, key_exchange }
}

/// Logs in to `spec`'s service asking to update it, and runs `then` on the
/// login (on the link's runtime) before hanging up.
#[cfg(desktop)]
fn update_login<T>(
	spec: &HostSpec,
	options: &Options,
	then: impl AsyncFnOnce(&mut Login) -> Result<T, String>,
) -> Result<T, String> {
	let mut link = Link::new(spec, options, &KnownHosts::at(&options.known_hosts));
	link.update = true;
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.map_err(|e| e.to_string())?;
	runtime.block_on(async {
		let dialer = link.dialer().map_err(|e| e.to_string())?;
		let progress = Progress::default();
		let login = link.login(&dialer, &progress, None, None);
		let outcome = tokio::time::timeout(options.timeout, login).await;
		let mut login = settle(outcome, &progress, options.timeout).map_err(|e| e.to_string())?;
		let presented = link.seen.lock().clone();
		rekey_moved(spec, options, &link.trusted(), presented.as_ref());
		let result = then(&mut login).await;
		login.conn.close(0, b"bye");
		let _ = tokio::time::timeout(options.timeout, dialer.endpoints.wait_idle()).await;
		result
	})
}

/// What `spec`'s Tern service is ([`Service::default`] from one too old to
/// say), asked on a login that starts no session there (a service too old
/// to know such logins starts one all the same). Blocks.
///
/// # Errors
/// What connecting failed with, for people.
#[cfg(desktop)]
pub(super) fn service_of(spec: &HostSpec, options: &Options) -> Result<Service, String> {
	update_login(spec, options, async |login: &mut Login| {
		Ok(login.service.clone().unwrap_or_default())
	})
}

/// Has `spec`'s Tern service install the newest build of its target and
/// start again as it, reporting the download's progress (bytes, size): a
/// user's own service installs `build` (resolved for its target), the
/// system service the newest build the build service names. `Ok(true)` once
/// installed (the host's windows reconnect at once), `Ok(false)` when it
/// runs that build already. Blocks.
///
/// # Errors
/// Connecting failed, the service takes no updates over the link (saying
/// what to do instead), or it could not install the build (its words).
#[cfg(desktop)]
pub(super) fn update_service(
	spec: &HostSpec,
	options: &Options,
	build: &Build,
	progress: &mut dyn FnMut(u64, u64),
) -> Result<bool, String> {
	update_login(spec, options, async |login: &mut Login| {
		let service = login.service.clone().unwrap_or_default();
		// Another window may have updated the service since we resolved the
		// build.
		if !service.commit.is_empty() && service.commit == build.commit {
			return Ok(false);
		}
		let asked = if service.updates {
			ClientMsg::Update(build.clone())
		} else if service.fetches {
			ClientMsg::Fetch
		} else if service.silent() {
			return Err(String::from(
				"The host runs a Tern from before updates over the link: run tern remote update there.",
			));
		} else if service.system {
			return Err(String::from(
				"The host runs Tern's system service from before it updated over the link: run sudo \
				 tern remote update there.",
			));
		} else {
			return Err(String::from("The host's Tern can't update itself over the link."));
		};
		let broken = |e: io::Error| format!("The host stopped answering: {e}");
		proto::write_msg(&mut login.send, &asked)
			.await
			.map_err(broken)?;
		loop {
			match proto::read_server(&mut login.recv).await.map_err(broken)? {
				ServerMsg::UpdateProgress { downloaded, size } => progress(downloaded, size),
				ServerMsg::Updated(outcome) => return outcome,
				other => {
					return Err(stencil_i18n::tr!(
						"daemon.remote_client.host_answered_update_unexpectedly",
						other = format!("{:?}", other),
					));
				},
			}
		}
	})
}

/// After a login to `spec` trusting keys `trusted`, in which the host
/// presented `presented`: when what it proved is a new key its old,
/// trusted one vouched for (an alias), moves the host to the new key
/// everywhere this device keeps it ([`super::rekey`]) and returns the spec
/// as the new key names it (`spec` itself when not by endpoint id); `None`
/// when the host did not move.
fn rekey_moved(
	spec: &HostSpec,
	options: &Options,
	trusted: &[String],
	presented: Option<&Presented>,
) -> Option<HostSpec> {
	let presented = presented?;
	let (old, new) = (presented.alias?, presented.node?);
	if trusted.contains(&presented.fingerprint) || !trusted.contains(&old.fingerprint()) {
		return None;
	}
	super::rekey(old, new, &options.known_hosts);
	Some(spec.rekeyed(old, new).unwrap_or_else(|| spec.clone()))
}

/// Pins what a first connection to `spec` proved, unless `pinned` already
/// says so: an endpoint id's key (the id is the key, so the host is trusted
/// when later reached by name too), or the key a host reached by name
/// presented (`seen`), which an endpoint id vouched for.
fn remember(spec: &HostSpec, known: &KnownHosts, pinned: Option<&str>, seen: Option<String>) {
	let proven = spec.endpoint_id().map(|id| id.fingerprint()).or(seen);
	if let Some(fingerprint) = proven
		&& pinned != Some(fingerprint.as_str())
		&& let Err(error) = known.trust(&spec.authority(), &fingerprint)
	{
		tracing::warn!(error = %error, "cannot pin remote host key");
	}
}

/// Whether legacy Ed25519 keys are still accepted under `until` (Unix
/// seconds, [`Options::legacy_until`]).
fn legacy_accepted(until: u64) -> bool {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map_or(0, |since| since.as_secs())
		< until
}

/// What the client asks of the link.
enum Outgoing {
	/// An encoded daemon request.
	Frame(Vec<u8>),
	/// Native, instance-pinned input; numbered in the order it goes out.
	Plugin {
		input:  wire::PluginInput,
		/// Only a lost user action warrants a warning, not e.g. a hover.
		intent: bool,
	},
	/// An encoded git request ([`Request::Git`]) and the git epoch it was
	/// made in ([`Shared::git_current`]): once the link dropped since, it
	/// is dropped instead of reaching the next connection.
	Git {
		/// The request.
		frame: Vec<u8>,
		/// Its epoch.
		epoch: u64,
	},
	/// An encoded sync request ([`Request::Sync`], [`Request::HistoryPage`],
	/// [`Request::Shown`]) and the connection it was made for
	/// ([`Shared::pull_current`]): once the link dropped since, it is
	/// dropped instead of reaching the next connection, which syncs afresh.
	Pull {
		/// The request.
		frame:      Vec<u8>,
		/// Its connection.
		generation: u64,
	},
	/// Disconnect for good.
	Close,
}

impl Outgoing {
	/// Bytes reserved against [`BoundedQueue`].
	fn len(&self) -> usize {
		match self {
			Self::Frame(frame) | Self::Git { frame, .. } | Self::Pull { frame, .. } => frame.len(),
			Self::Plugin { input, .. } => input.reservation(),
			Self::Close => 0,
		}
	}
}

/// An issued input stays charged to the send budget until its receipt,
/// not just until QUIC accepts its bytes locally.
struct PendingInput {
	sequence: u64,
	reserved: usize,
	frame:    Bytes,
	intent:   bool,
}

/// The last user action on a link without receipts. A slow write can
/// outlive many replies, so start looking for progress only once it ends.
#[derive(Default)]
enum LegacyInput {
	#[default]
	Idle,
	Writing,
	Written {
		received: u64,
		at:       Instant,
	},
}

/// The link's request stream outlives individual connections. The daemon
/// sees each connection in order, and returns receipts on control in that
/// same order. On a fresh connection the unanswered suffix goes first.
struct Requests<'a> {
	rx:       mpsc::UnboundedReceiver<Outgoing>,
	queued:   &'a BoundedQueue,
	writer:   u64,
	sequence: u64,
	pending:  VecDeque<PendingInput>,
	/// How many at the front have gone to this connection's writer.
	sent:     usize,
	tracked:  bool,
	legacy:   LegacyInput,
	/// Report a run of refused inputs (e.g. after a plugin reload) once.
	refused:  bool,
}

impl<'a> Requests<'a> {
	fn new(rx: mpsc::UnboundedReceiver<Outgoing>, queued: &'a BoundedQueue) -> Self {
		use std::hash::{BuildHasher as _, Hasher as _};
		let writer = std::collections::hash_map::RandomState::new()
			.build_hasher()
			.finish();
		Self {
			rx,
			queued,
			writer,
			sequence: 0,
			pending: VecDeque::new(),
			sent: 0,
			tracked: false,
			legacy: LegacyInput::Idle,
			refused: false,
		}
	}

	/// A new welcome, not a stalled connection answering again. A downgrade
	/// cannot safely replay what the previous daemon may have applied.
	fn connected(&mut self, state: &Shared) {
		self.sent = 0;
		self.refused = false;
		self.tracked = state.level() >= wire::PLUGIN_UI_ACK_LEVEL;
		if !self.tracked {
			let mut lost = false;
			for input in self.pending.drain(..) {
				self.queued.took(input.reserved);
				lost |= input.intent;
			}
			if lost {
				state.push(Update::InputLost);
				state.wake();
			}
		}
	}

	fn written(&mut self, sample: impl FnOnce() -> (u64, Instant)) {
		if matches!(self.legacy, LegacyInput::Writing) {
			let (received, at) = sample();
			self.legacy = LegacyInput::Written { received, at };
		}
	}

	/// A legacy host cannot confirm delivery. Once it has answered beyond
	/// a round trip after the write, no longer warn on a later disconnect.
	fn heard(&mut self, received: u64, now: Instant, rtt: Option<Duration>) {
		if let LegacyInput::Written { received: before, at } = self.legacy
			&& received != before
			&& now.duration_since(at) >= rtt.unwrap_or(TICK)
		{
			self.legacy = LegacyInput::Idle;
		}
	}

	fn disconnected(&mut self, state: &Shared) {
		if !matches!(std::mem::take(&mut self.legacy), LegacyInput::Idle) {
			state.push(Update::InputLost);
		}
	}

	/// Cancel-safe for the pump's select: once a live frame is taken there
	/// is no await before it is handed to the writer.
	async fn next(&mut self, shared: &Weak<Shared>) -> Option<Bytes> {
		if let Some(input) = self.pending.get(self.sent) {
			self.sent += 1;
			return Some(input.frame.clone());
		}
		loop {
			let outgoing = self.rx.recv().await?;
			let reserved = outgoing.len();
			let frame = match outgoing {
				Outgoing::Plugin { input, intent } if self.tracked => {
					self.sequence += 1;
					let sequence = self.sequence;
					let frame = Bytes::from(input.encode(self.writer, sequence));
					self.pending.push_back(PendingInput {
						sequence,
						reserved,
						frame: frame.clone(),
						intent,
					});
					self.sent += 1;
					return Some(frame);
				},
				Outgoing::Plugin { input, intent } => {
					if intent {
						self.legacy = LegacyInput::Writing;
					}
					Some(input.encode(0, 0).into())
				},
				Outgoing::Frame(frame) => Some(frame.into()),
				Outgoing::Git { frame, epoch } => {
					shared.upgrade()?.git_current(epoch).then(|| frame.into())
				},
				Outgoing::Pull { frame, generation } => shared
					.upgrade()?
					.pull_current(generation)
					.then(|| frame.into()),
				Outgoing::Close => return None,
			};
			self.queued.took(reserved);
			if frame.is_some() {
				return frame;
			}
		}
	}

	fn ack(&mut self, sequence: u64, accepted: bool, state: &Shared) {
		if self.sent != 0
			&& let Some(input) = self.pending.pop_front_if(|i| i.sequence == sequence)
		{
			self.queued.took(input.reserved);
			self.sent -= 1;
			if input.intent {
				if !accepted && !self.refused {
					state.push(Update::InputLost);
				}
				self.refused = !accepted;
			}
		}
	}

	/// Reopen an overflowed queue. Its budget includes unanswered input;
	/// the frame that triggered overflow was itself refused by the sender.
	fn drain_overflow(&mut self, shared: &Weak<Shared>) -> bool {
		if !self.queued.is_closed() {
			return true;
		}
		while let Ok(item) = self.rx.try_recv() {
			if matches!(item, Outgoing::Close) {
				return false;
			}
		}
		self.pending.clear();
		self.sent = 0;
		self.queued.reopen();
		if let Some(state) = shared.upgrade() {
			state.push(Update::InputLost);
			state.wake();
		}
		true
	}
}

/// What the window asks of the link beside its requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
	/// Connect afresh now ([`Client::reconnect`]).
	Retry,
	/// The app came back to the front ([`Client::check_link`]): make sure
	/// the connection still answers.
	Check,
	/// The mobile app entered the background: pause reconnect loops and relax
	/// keep-alives to avoid waking the cellular/Wi-Fi radio.
	Background,
	/// The mobile app returned to the foreground: resume reconnects / liveness
	/// checks.
	Foreground,
}

/// The [`Transport`] of a remote client: requests queue for the link's
/// thread (and wait out outages there).
struct Remote {
	/// To the link.
	tx:      mpsc::UnboundedSender<Outgoing>,
	/// Non-blocking byte budget for `tx`.
	queued:  Arc<BoundedQueue>,
	/// Smoothed RTT in microseconds (0: unknown).
	rtt:     Arc<AtomicU64>,
	/// The window's asks ([`Ask`]): beside the requests, which wait out a
	/// stalled write or an outage.
	retry:   mpsc::UnboundedSender<Ask>,
	/// Signals [`Transport::close`] out-of-band so a parked background wait
	/// can wake without draining the `tx` request FIFO.
	closed:  tokio::sync::watch::Sender<bool>,
	/// What the link shares with its page proxy.
	tunnels: Arc<Tunnels>,
}

impl Remote {
	/// Enqueues `item` under the shared non-blocking byte
	/// budget; on overflow, closes the queue, logs a warning, and sends
	/// [`Ask::Retry`] so the link resets and reconnects without blocking.
	fn enqueue(&self, item: Outgoing) {
		let len = item.len();
		if let PushOutcome::Overflow { waiting } =
			self.queued.push(len, || self.tx.send(item).is_ok())
		{
			tracing::warn!(
				waiting,
				frame = len,
				budget = self.queued.budget(),
				"remote send backlog exceeded; resetting link"
			);
			let _ = self.retry.send(Ask::Retry);
		}
	}
}

impl Transport for Remote {
	fn send(&self, request: &Request) {
		match request {
			Request::PluginUiInput { pane, input, writer, sequence } => {
				let packed = match wire::PluginInput::new(*pane, input) {
					Ok(packed) => packed,
					Err(error) => {
						tracing::warn!(%error, "dropping invalid plugin input");
						return;
					},
				};
				if input.headless {
					self.enqueue(Outgoing::Frame(packed.encode(*writer, *sequence)));
				} else {
					let intent = matches!(
						input.event.name.as_str(),
						"input"
							| "change"
							| "click"
							| "dblclick"
							| "submit"
							| "keydown"
							| "keyup"
							| "shortcut"
							| "drop"
					);
					self.enqueue(Outgoing::Plugin { input: packed, intent });
				}
			},
			_ => self.enqueue(Outgoing::Frame(request.encode())),
		}
	}

	fn send_git(&self, request: &Request, epoch: u64) {
		self.enqueue(Outgoing::Git { frame: request.encode(), epoch });
	}

	fn send_pull(&self, request: &Request, generation: u64) {
		self.enqueue(Outgoing::Pull { frame: request.encode(), generation });
	}

	fn close(&self) {
		self.closed.send_replace(true);
		let _ = self.tx.send(Outgoing::Close);
	}

	fn rtt(&self) -> Option<Duration> {
		match self.rtt.load(Ordering::Relaxed) {
			0 => None,
			micros => Some(Duration::from_micros(micros)),
		}
	}

	fn reconnect(&self) {
		let _ = self.retry.send(Ask::Retry);
	}

	fn check(&self) {
		let _ = self.retry.send(Ask::Check);
		self.tunnels.origins().relisten();
	}

	fn set_background(&self, background: bool) {
		let _ = self.retry.send(if background {
			Ask::Background
		} else {
			Ask::Foreground
		});
	}

	fn page_proxy(&self, localhost: RemoteLocalhost) -> Option<PageProxy> {
		self
			.tunnels
			.proxy(localhost)
			.inspect_err(|error| tracing::warn!(error = %error, "cannot start the page proxy"))
			.ok()
	}

	fn page_addresses(
		&self,
		forward: bool,
		wake: &dyn Fn() -> stencil_thread::Wake,
	) -> Option<stencil_webview::WebAddresses> {
		Some(super::origin::Origins::route(&self.tunnels, forward, wake))
	}

	#[cfg(desktop)]
	fn forward_page(
		&self,
		url: &str,
		wake: &dyn Fn() -> stencil_thread::Wake,
	) -> io::Result<super::LocalPage> {
		// The server started here is the one pages ask for files through.
		let _ = self.tunnels.origins().wake.get_or_init(wake);
		self.tunnels.origin()?.forward_page(url)
	}

	#[cfg(desktop)]
	fn forwarded_ports(&self) -> Vec<super::ForwardedPort> {
		self
			.tunnels
			.origins()
			.started()
			.map_or_default(|origin| origin.forwarded())
	}

	#[cfg(desktop)]
	fn stop_forward(&self, port: &super::ForwardedPort) {
		if let Some(origin) = self.tunnels.origins().started() {
			origin.stop_forward(port);
		}
	}

	fn page_asks(&self) -> Vec<super::FileAsk> {
		self.tunnels.origins().asks()
	}
}

/// A live, authenticated connection.
struct Session {
	/// The QUIC connection.
	conn:      Conn,
	/// Frames for the control stream's writer ([`write_control`]).
	frames:    mpsc::UnboundedSender<Bytes>,
	/// How each frame handed to the writer went, in order.
	written:   mpsc::UnboundedReceiver<io::Result<()>>,
	/// Replies from the control and pane streams, in stream order.
	replies:   mpsc::UnboundedReceiver<Reply>,
	/// This connection's scrollback, kept behind each pane's screen.
	histories: HistoryGate,
	/// What the host's streams carried, compressed and not.
	tally:     Arc<proto::Tally>,
}

impl Session {
	/// Logs how the connection went as it ends (`why`): the path's
	/// statistics and what the host's streams carried.
	fn ended(&self, why: &str) {
		tracing::info!(
			why,
			stats = %self.conn.link_stats(),
			received = %self.tally,
			"remote session ended"
		);
	}
}

/// Starts the control stream's writer: it writes each frame handed to it,
/// in order, and answers each with the outcome. A write waiting on the
/// peer (for flow-control credit a dead path never grants) then never
/// holds up the pump's stall watch; the pump hands over one frame at a
/// time, so what it has not handed over stays in its queue, which outlives
/// the connection.
fn write_control(
	mut control: SendStream,
) -> (mpsc::UnboundedSender<Bytes>, mpsc::UnboundedReceiver<io::Result<()>>) {
	let (frames, mut queue) = mpsc::unbounded_channel::<Bytes>();
	let (done, written) = mpsc::unbounded_channel();
	tokio::spawn(tracing::Instrument::instrument(
		async move {
			while let Some(frame) = queue.recv().await {
				let outcome = write_frame(&mut control, &frame).await;
				let failed = outcome.is_err();
				if done.send(outcome).is_err() || failed {
					return;
				}
			}
		},
		tracing::trace_span!("remote_control_writer"),
	));
	(frames, written)
}

/// The link: connects and reconnects.
struct Link {
	/// Where.
	spec:    HostSpec,
	/// How.
	options: Options,
	/// The key pinned for the spec's authority, if any.
	pinned:  Option<String>,
	/// The host's key as the link knows it: an endpoint id's (the id is the
	/// key), else the pinned one.
	key:     Option<String>,
	/// Keys trusted without asking when nothing is pinned: those of the
	/// endpoint ids in `known_hosts`.
	vouched: Vec<String>,
	/// Whether the host's key is a legacy Ed25519 one: an Ed25519 endpoint
	/// id is a way to it.
	legacy:  bool,
	/// Every way to the host, the spec first: the other authorities
	/// `known_hosts` pins to its key, each with the spec's user.
	ways:    Vec<HostSpec>,
	/// What the host presented on the connection last logged in over
	/// (`None`: a resumed session).
	seen:    Arc<Mutex<Option<Presented>>>,
	/// Where the smoothed RTT goes.
	rtt:     Arc<AtomicU64>,
	/// Where the direct addresses relayed connections moved to are kept
	/// ([`addresses`], beside `known_hosts`).
	memo:    PathBuf,
	/// Its logins ask to update the service rather than for a session.
	update:  bool,
	/// The pairing secret its hellos carry until a login is accepted
	/// ([`Options::pair`]): spent then, so reconnects go without it.
	pair:    Mutex<Option<String>>,
	/// The window key its hellos ask for: [`Options::window`], then the one
	/// the host's last welcome gave (it may hand a window sessions it kept
	/// under another key), so a reconnect gets the same sessions back.
	window:  Mutex<String>,
	/// What it shares with its page proxy: its runtime and connection.
	tunnels: Arc<Tunnels>,
	/// Non-blocking byte budget shared with [`Remote`].
	queued:  Arc<BoundedQueue>,
}

/// How a link reaches its host: a lane per way, and what they dial from,
/// kept across attempts.
struct Dialer {
	/// The lanes, the spec's first ([`Link::ways`]).
	lanes:     Vec<Lane>,
	/// The lanes' ways as a race takes them ([`race::race`]), in order:
	/// every lane's but `early`'s.
	ways:      Vec<stencil_net::Way>,
	/// The lane each of `ways` is.
	raced:     Vec<usize>,
	/// The relay lane that runs beside the race rather than in it, when the
	/// first lane is a remembered direct address ([`Lane::remembered`]): it
	/// starts [`race::STAGGER`] after that one (at once when it fails),
	/// whatever the other ways' names take to resolve.
	early:     Option<usize>,
	/// What direct lanes dial from: the IPv4 endpoint and the IPv6 one,
	/// each made when a way first needs it.
	endpoints: race::Dialer,
}

/// A way to the host, and what dialing it keeps between attempts.
struct Lane {
	/// The host as this way names it.
	spec:       HostSpec,
	/// How it is dialed.
	leg:        Leg,
	/// What the host presented in this way's last handshake.
	seen:       Arc<Mutex<Option<Presented>>>,
	/// The host's endpoint id and direct address when this lane is the
	/// direct address a relayed connection moved to before
	/// ([`addresses::remembered`]), forgotten when it fails or the relay
	/// beats it.
	remembered: Option<(NodeId, SocketAddr)>,
}

/// How a [`Lane`] is dialed.
enum Leg {
	/// Straight to its address, with TLS and transport settings of its own
	/// (they keep the session tickets that make reconnects quick, and leave
	/// what the host presented in the lane's `seen`).
	Direct(noq::ClientConfig),
	/// Through the relay to the host's endpoint id, with TLS settings that
	/// pin the key the id is.
	Relay(NodeId, noq::ClientConfig),
}

/// How far a connection attempt got, which outlives it to say what it was
/// waiting for when it ran out of time ([`settle`]).
#[derive(Default)]
struct Progress {
	/// The ways dialed so far, in order; only the winner's once one won.
	tried:     Mutex<Vec<Way>>,
	/// The key signing now.
	signing:   Mutex<Option<OfferedKey>>,
	/// A way through the relay was not taken: the setting keeps it off.
	relay_off: AtomicBool,
}

/// What the lanes of one connection attempt share.
struct Attempt<'a> {
	/// The ways dialed so far ([`Progress::tried`]).
	tried:       &'a Mutex<Vec<Way>>,
	/// Where to say a way through the relay was not taken
	/// ([`Progress::relay_off`]).
	relay_off:   &'a AtomicBool,
	/// The round trip direct handshakes start from: a reconnect's last
	/// measured one ([`tls::client_transport`]).
	rtt:         Option<Duration>,
	/// The keys to offer and those skipped, loaded when a way first needs
	/// them.
	credentials: tokio::sync::OnceCell<(Vec<Credential>, Vec<Skipped>)>,
	/// This machine's private networks, listed when a way first asks.
	interfaces:  LazyLock<Interfaces>,
	/// When it started.
	start:       Instant,
	/// How the relay was when a relay lane dialed.
	relay:       Mutex<RelayUp>,
	/// The remembered direct lane failed: the relay starts at once.
	lost:        tokio::sync::Notify,
}

/// How the relay link was for a connection attempt, as the log says it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RelayUp {
	/// No relay lane dialed.
	#[default]
	Unused,
	/// Up when its lane dialed ([`relay::warm`], or an earlier connection).
	Warm,
	/// Up, and the route asked for, this long into the attempt.
	After(Duration),
}

impl fmt::Display for RelayUp {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Unused => f.write_str("unused"),
			Self::Warm => f.write_str("warm"),
			Self::After(after) => write!(f, "{}", after.as_millis()),
		}
	}
}

/// Where a login's time went, from its attempt's start ([`Timing::log`]).
#[derive(Clone, Debug)]
struct Timing {
	/// The relay link: unused, warm, or up after (ms).
	relay:     RelayUp,
	/// The way that answered first.
	way:       Way,
	/// When its handshake completed.
	answered:  Duration,
	/// When the host accepted the login.
	logged_in: Duration,
	/// When its welcome came (zero before then).
	welcomed:  Duration,
}

impl Timing {
	/// Logs `what` (a connection, a reconnection) with where its time went
	/// and when the welcome came, in ms from the attempt's start: the relay
	/// link up (or `warm`, or `unused`), the first way's answer (and which
	/// way), the login, the welcome.
	fn log(&self, what: &str) {
		tracing::info!(
			relay = %self.relay,
			way = %self.way,
			answered_ms = self.answered.as_millis(),
			logged_in_ms = self.logged_in.as_millis(),
			welcomed_ms = self.welcomed.as_millis(),
			"{what}"
		);
	}
}

/// A way's handshake, done as far as the host's key.
struct Reached {
	/// The lane's index.
	lane:      usize,
	/// The QUIC connection.
	conn:      Conn,
	/// Whether the host takes the 0-RTT data the hello may go as, when the
	/// connection is a resumed session's yet unconfirmed.
	early:     Option<noq::ZeroRttAccepted>,
	/// Which way it went.
	way:       Way,
	/// Whether the Tailscale identity is offered that way.
	tailscale: bool,
}

/// The largest daemon hello a login's hello carries
/// ([`ClientMsg::Hello`]'s `greeting`): far within
/// [`proto::MAX_AUTH_FRAME`] beside the keys and the chain. A larger one
/// goes on the stream once the host accepted.
const MAX_GREETING: usize = 16 << 10;
/// How often [`watched`] looks at the handshake, and the least time between two
/// of [`Link::pump`]'s looks at the connection ([`look_after`]).
const TICK: Duration = Duration::from_millis(250);
/// The silence after the app came back to the front ([`Ask::Check`]) past
/// which a connection counts as stalled: a keep-alive interval and a half,
/// as a live one answers the first keep-alive, a direct path's move to a
/// fresh socket, or an initialised relay link's immediate check by then.
const WAKE_STALL: Duration = Duration::from_millis(1500);
/// How long a mobile client connection stays idle (no replies received and no
/// requests sent) before relaxing its QUIC keep-alive from [`tls::KEEP_ALIVE`]
/// (1 s) to [`tls::POWER_SAVE_KEEP_ALIVE`] (5 s), letting cellular and Wi-Fi
/// radios sleep between packets.
const MOBILE_IDLE_AFTER: Duration = Duration::from_secs(15);
/// Keep-alive interval to use for a connection on a `mobile` client given
/// whether the app is `backgrounded` and how long `idle` since the last
/// application traffic.
fn desired_keep_alive(
	mobile: bool,
	backgrounded: bool,
	idle: Duration,
	timeout: Duration,
) -> Duration {
	if !mobile {
		return tls::KEEP_ALIVE;
	}
	if backgrounded || idle >= MOBILE_IDLE_AFTER {
		// Keep comfortably below half the idle timeout so a single dropped
		// keep-alive never expires the connection prematurely.
		let cap = (timeout / 2).max(tls::KEEP_ALIVE);
		tls::POWER_SAVE_KEEP_ALIVE.min(cap)
	} else {
		tls::KEEP_ALIVE
	}
}
/// Stall silence threshold matching active `keep_alive` cadence and `rtt`.
fn stall_window(rtt: Option<Duration>, keep_alive: Duration) -> Duration {
	live::stall_after(rtt).max(keep_alive.saturating_mul(3))
}
/// How long [`Link::pump`] waits before it looks again at what the connection
/// heard: a quarter of the silence that would count as a stall (`quiet`), at
/// least [`TICK`], so a stall is noticed within a quarter of its window.
fn look_after(quiet: Duration) -> Duration {
	(quiet / 4).max(TICK)
}
/// The most a handshake may take in all while the host keeps sending its
/// welcome ([`Watch`]): a link that only trickles gets a fresh attempt
/// rather than holding this one forever.
const WELCOME_MOST: Duration = Duration::from_mins(2);

/// A reconnect's attempts: which comes next.
#[derive(Clone, Copy, Debug, Default)]
struct Retries {
	/// Attempts started so far (since the user last asked).
	started: u32,
}

impl Retries {
	/// Starts the next attempt: its number, from 1 (its [`live::backoff`]).
	const fn next_attempt(&mut self) -> u32 {
		self.started += 1;
		self.started
	}

	/// The user asked to retry: the next attempt is the first again, with
	/// no backoff.
	const fn restart(&mut self) {
		self.started = 0;
	}
}

/// How long a handshake past its login may go on: until the attempt's
/// deadline, and past it while the host keeps sending (the welcome of a
/// large session over a slow link), but not once it went quiet for the
/// stall window nor past [`WELCOME_MOST`] in all.
#[derive(Clone, Copy, Debug)]
struct Watch {
	/// Stream frames received so far ([`Conn::streamed`]).
	heard: u64,
	/// When that count last moved (or the login ended).
	moved: Instant,
	/// The attempt's own deadline.
	due:   Instant,
	/// When it ends however much arrives.
	most:  Instant,
}

/// Why a handshake ran out of time ([`Watch::check`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Late {
	/// Nothing came for this long, past the deadline.
	Quiet(Duration),
	/// It was still coming after [`WELCOME_MOST`].
	Slow,
}

impl fmt::Display for Late {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Quiet(quiet) => {
				write!(f, "it went quiet for {:.0} s while sending the session", quiet.as_secs_f32())
			},
			Self::Slow => {
				write!(f, "it was still sending the session after {} s", WELCOME_MOST.as_secs())
			},
		}
	}
}

impl Watch {
	/// For an attempt that started at `start` with `deadline`, its login
	/// ending at `now` with `heard` stream frames received.
	fn new(heard: u64, start: Instant, deadline: Duration, now: Instant) -> Self {
		Self { heard, moved: now, due: start + deadline, most: start + WELCOME_MOST }
	}

	/// Notes that `heard` stream frames have arrived by `now`; `Err` once
	/// the handshake should end: quiet for `quiet` past its deadline, or
	/// past [`WELCOME_MOST`].
	fn check(&mut self, heard: u64, now: Instant, quiet: Duration) -> Result<(), Late> {
		if heard != self.heard {
			self.heard = heard;
			self.moved = now;
		}
		if now >= self.most {
			return Err(Late::Slow);
		}
		if now >= self.due && now.duration_since(self.moved) >= quiet {
			return Err(Late::Quiet(quiet));
		}
		Ok(())
	}
}

/// The process's relay client, made on first use (off the loop: making it
/// blocks until it is bound). Asked for each time: turning the setting off
/// stops it.
async fn relay_client() -> Result<relay::Client, ConnectError> {
	match stencil_os::unblock(stencil_thread::Qos::User, relay::client).await {
		Ok(made) => made.map_err(|e| ConnectError::unreachable(format!("relay: {e}"))),
		Err(e) => Err(ConnectError::unreachable(e)),
	}
}

/// A connection authenticated by [`Link::login`], its control stream
/// ready for the daemon's hello (or already carrying it).
struct Login {
	/// The QUIC connection.
	conn:     Conn,
	/// The control stream's sending half.
	send:     SendStream,
	/// Its receiving half.
	recv:     RecvStream,
	/// The identity chain the host verified.
	#[cfg_attr(not(desktop), expect(dead_code, reason = "only the desktop probes read it"))]
	identity: Identity,
	/// What the service said it is (`None`: a build before updates over
	/// the link).
	service:  Option<Service>,
	/// What the host sends in from here on, as it accepted.
	codec:    proto::Codec,
	/// Whether nothing is left of the daemon's hello to write: it went out
	/// with the hello or right behind the proof, or [`Link::login`] was
	/// given none.
	greeted:  bool,
	/// Where its time went.
	timing:   Timing,
}

impl Link {
	/// A link to `spec` checking the host's key against `known`.
	fn new(spec: &HostSpec, options: &Options, known: &KnownHosts) -> Self {
		let pinned = known.pinned(&spec.authority());
		// A host reached by name whose key is an endpoint id already known
		// (the id is the key) needs no confirmation.
		let vouched = if pinned.is_none() && spec.endpoint_id().is_none() {
			known
				.entries()
				.iter()
				.filter_map(|(authority, _)| spec::endpoint_id(authority))
				.map(|id| id.fingerprint())
				.collect()
		} else {
			Vec::new()
		};
		let key = spec
			.endpoint_id()
			.map(|id| id.fingerprint())
			.or_else(|| pinned.clone());
		// A host is its key: whatever else is pinned to it reaches it too.
		let mut ways = vec![spec.clone()];
		for authority in key.as_deref().map_or_default(|key| known.ways(key)) {
			let Ok(way) = authority.parse::<HostSpec>() else {
				continue;
			};
			let way = HostSpec { user: spec.user.clone(), ..way };
			if !ways.iter().any(|w| w.authority() == way.authority()) {
				ways.push(way);
			}
		}
		let legacy = ways.iter().any(|way| {
			way.endpoint_id()
				.is_some_and(|id| id.kind() == NodeIdKind::Ed25519)
		});
		Self {
			spec: spec.clone(),
			options: options.clone(),
			pinned,
			key,
			vouched,
			legacy,
			ways,
			seen: Arc::new(Mutex::new(None)),
			rtt: Arc::new(AtomicU64::new(0)),
			memo: addresses::beside(&options.known_hosts),
			update: false,
			pair: Mutex::new(options.pair.clone()),
			window: Mutex::new(options.window.clone()),
			tunnels: Arc::default(),
			queued: Arc::new(BoundedQueue::new(SEND_BUDGET)),
		}
	}

	/// Connects, reports the first handshake on `first`, then pumps and
	/// reconnects (at once when `retry` hears the window ask) until the
	/// client is gone, detaches or the host refuses.
	#[tracing::instrument(level = "debug", skip_all, name = "remote_client")]
	async fn run(
		self,
		shared: Weak<Shared>,
		requests: mpsc::UnboundedReceiver<Outgoing>,
		mut retry: mpsc::UnboundedReceiver<Ask>,
		closed: &mut tokio::sync::watch::Receiver<bool>,
		first: Sender<Result<Welcome, ConnectError>>,
	) {
		self.tunnels.runs_on(tokio::runtime::Handle::current());
		let mut dialer = match self.dialer() {
			Ok(dialer) => dialer,
			Err(error) => {
				let _ = first.send(Err(error));
				return;
			},
		};
		let mut session = match self
			.establish(&dialer, &shared, self.options.timeout, None)
			.await
		{
			Ok((session, welcome, timing)) => {
				let _ = first.send(Ok(welcome));
				timing.log("remote client connected");
				session
			},
			Err(error) => {
				let _ = first.send(Err(error));
				return;
			},
		};
		let mut backgrounded = false;
		let mut requests = Requests::new(requests, &self.queued);
		loop {
			let Some(state) = shared.upgrade() else {
				return;
			};
			requests.connected(&state);
			drop(state);
			let lost = match self
				.pump(&dialer, &mut session, &shared, &mut requests, &mut retry, &mut backgrounded)
				.await
			{
				Pumped::Lost(why) => {
					tracing::warn!("remote connection lost");
					session.ended(&why);
					why
				},
				Pumped::Done => {
					tracing::info!("remote client disconnected");
					session.ended("the client left");
					session.conn.close(0, b"bye");
					// The shared relay client sends the close on its own.
					dialer.endpoints.wait_idle().await;
					return;
				},
			};
			let Some(state) = shared.upgrade() else {
				return;
			};
			requests.disconnected(&state);
			state.end_pending("the connection dropped");
			drop(state);
			if !requests.drain_overflow(&shared) {
				return;
			}
			match self
				.reconnect(
					&mut dialer,
					&shared,
					&mut requests,
					&mut retry,
					closed,
					lost,
					&mut backgrounded,
				)
				.await
			{
				Some(next) => session = next,
				None => return,
			}
		}
	}

	/// The keys its connections trust: the host's, else (nothing pinned)
	/// those vouched for.
	fn trusted(&self) -> Vec<String> {
		self.key.iter().chain(&self.vouched).cloned().collect()
	}

	/// Tern's TLS settings for its connections, legacy keys accepted until
	/// the options say.
	fn tls(&self) -> TlsOpts {
		TlsOpts {
			legacy_until: self.options.legacy_until,
			..profile::tls(self.options.timeout, self.options.bound)
		}
	}

	/// Builds a direct lane for the remembered direct `addr` of relay host `id`.
	fn remembered_lane(
		&self,
		spec: &HostSpec,
		id: NodeId,
		addr: SocketAddr,
	) -> Result<Lane, ConnectError> {
		let seen = Arc::new(Mutex::new(None));
		let config = tls::client_config(vec![id.fingerprint()], Arc::clone(&seen), &self.tls())
			.map_err(|e| ConnectError::Protocol(e.to_string()))?;
		let host = addr.ip().to_canonical().to_string();
		let direct = HostSpec { host, port: addr.port(), user: spec.user.clone() };
		Ok(Lane { spec: direct, leg: Leg::Direct(config), seen, remembered: Some((id, addr)) })
	}

	/// How to reach the host: a lane per way, an endpoint id's through the
	/// process's relay client, any other straight to its address, trusting
	/// the host's key (or, nothing pinned, those vouched for). An endpoint
	/// id that is no key fails the spec's way, and leaves out another.
	#[tracing::instrument(level = "debug", skip_all, name = "remote_dialer")]
	fn dialer(&self) -> Result<Dialer, ConnectError> {
		// Past the cutoff a legacy key proves nothing, nor vouches for a new
		// one: no way to the host can be trusted.
		if self.legacy && !legacy_accepted(self.options.legacy_until) {
			return Err(ConnectError::LegacyHost { authority: self.spec.authority() });
		}
		let trusted = self.trusted();
		let mut lanes = Vec::with_capacity(self.ways.len());
		for (at, spec) in self.ways.iter().enumerate() {
			let seen = Arc::new(Mutex::new(None));
			let config = |trusted: Vec<String>| {
				tls::client_config(trusted, Arc::clone(&seen), &self.tls())
					.map_err(|e| ConnectError::Protocol(e.to_string()))
			};
			let leg = match spec.endpoint_id() {
				Some(id) if id.is_valid() => {
					// The direct address a relayed connection to this host
					// moved to before: tried first, pinned to the same key.
					if let Some(addr) = addresses::remembered(&self.memo, id) {
						lanes.push(self.remembered_lane(spec, id, addr)?);
					}
					Leg::Relay(id, config(vec![id.fingerprint()])?)
				},
				Some(_) if at == 0 => {
					return Err(ConnectError::Protocol(format!("{}: no host key", spec.host)));
				},
				Some(_) => continue,
				None => Leg::Direct(config(trusted.clone())?),
			};
			lanes.push(Lane { spec: spec.clone(), leg, seen, remembered: None });
		}
		let (ways, raced, early) = layout_lanes(&lanes);
		tracing::debug!(ways = lanes.len(), "remote dialer ready");
		Ok(Dialer { lanes, ways, raced, early, endpoints: race::Dialer::new() })
	}

	/// Refreshes remembered direct lanes on `dialer` between reconnect
	/// attempts: drops lanes whose address was forgotten, picks up newly
	/// remembered addresses, and preserves unchanged lanes in place so their
	/// TLS session caches stay warm.
	fn refresh_remembered(&self, dialer: &mut Dialer) {
		let mut current_remembered: HashMap<NodeId, Lane> = HashMap::default();
		let mut base_lanes = Vec::with_capacity(dialer.lanes.len());
		for lane in std::mem::take(&mut dialer.lanes) {
			if let Some((id, _)) = lane.remembered {
				current_remembered.entry(id).or_insert(lane);
			} else {
				base_lanes.push(lane);
			}
		}

		let mut changed = false;
		let mut rebuilt = Vec::with_capacity(base_lanes.len() + current_remembered.len());
		for lane in base_lanes {
			if let Leg::Relay(id, _) = &lane.leg {
				let effective = addresses::remembered(&self.memo, *id);
				let existing = current_remembered.remove(id);
				match (effective, existing) {
					(Some(addr), Some(prev)) if prev.remembered == Some((*id, addr)) => {
						rebuilt.push(prev);
					},
					(Some(addr), prev) => match self.remembered_lane(&lane.spec, *id, addr) {
						Ok(new_lane) => {
							rebuilt.push(new_lane);
							changed = true;
						},
						Err(error) => {
							tracing::debug!(host = %id, %error, "cannot refresh remembered direct lane");
							changed |= prev.is_some();
						},
					},
					(None, Some(_)) => changed = true,
					(None, None) => {},
				}
			}
			rebuilt.push(lane);
		}
		if !current_remembered.is_empty() {
			changed = true;
		}
		dialer.lanes = rebuilt;
		if changed {
			let (ways, raced, early) = layout_lanes(&dialer.lanes);
			dialer.ways = ways;
			dialer.raced = raced;
			dialer.early = early;
			tracing::debug!(ways = dialer.lanes.len(), "remote dialer ways refreshed");
		}
	}

	/// Applies replies and sends requests until the connection drops
	/// ([`Pumped::Lost`]) or the client leaves ([`Pumped::Done`]).
	///
	/// A connection that hears nothing for [`live::stall_after`] its round
	/// trip (keep-alives make sure a live one hears something every second)
	/// is [`LinkState::Stalled`]: a direct one moves to a fresh socket, in
	/// case the network under the old one went, and requests keep going
	/// into the connection, which delivers them when the path is back. The
	/// first packet heard after that makes it [`LinkState::Connected`]
	/// again — the same connection, so nothing is resynced; a path that
	/// stays dead ends at the idle timeout and the link reconnects, or
	/// sooner when the user asks (`retry`; an ask while the connection
	/// answers is dropped).
	///
	/// The app coming back to the front ([`Ask::Check`]) puts the
	/// connection on notice: its clocks stopped while the device slept, so
	/// neither the stall watch nor the idle timeout counted the time the
	/// host may have hung up in. A direct one moves to a fresh socket at
	/// once and any initialised relay link is asked to prove itself right
	/// away; then, silent for [`WAKE_STALL`], it is stalled, and silent
	/// for [`live::stall_after`] its round trip, it reconnects without
	/// waiting out the idle timeout ([`Options::timeout`]).
	async fn pump(
		&self,
		dialer: &Dialer,
		session: &mut Session,
		shared: &Weak<Shared>,
		requests: &mut Requests<'_>,
		retry: &mut mpsc::UnboundedReceiver<Ask>,
		backgrounded: &mut bool,
	) -> Pumped {
		// The first look is immediate; each look schedules the next
		// ([`look_after`]).
		let mut look = std::pin::pin!(tokio::time::sleep(Duration::ZERO));
		let started = Instant::now();
		// The datagrams received so far, when that count last moved, and
		// whether the connection stalled since.
		let mut watch = Watchdog::new(session.conn.received(), started);
		// Last application-level traffic (reply received or request sent).
		let mut last_activity = started;
		// Current keep-alive cadence configured on the connection.
		let mobile = cfg!(not(hosts));
		let mut keep_alive =
			desired_keep_alive(mobile, *backgrounded, Duration::ZERO, self.options.timeout);
		if keep_alive != tls::KEEP_ALIVE {
			session.conn.set_keep_alive_interval(Some(keep_alive));
		}
		// The app came back to the front and nothing was heard since.
		let mut woke = false;
		// A frame is with the writer: the next request waits in the queue.
		let mut writing = false;
		let gone = || String::from("the control stream closed");
		loop {
			tokio::select! {
				reply = session.replies.recv() => {
					let Some(reply) = reply else {
						let why = session.conn.close_reason().map_or_else(|| String::from("the connection dropped"), |e| e.to_string());
						return Pumped::Lost(why);
					};
					let Some(state) = shared.upgrade() else {
						return Pumped::Done;
					};
					last_activity = Instant::now();
					if mobile && !*backgrounded && keep_alive != tls::KEEP_ALIVE {
						keep_alive = tls::KEEP_ALIVE;
						session.conn.set_keep_alive_interval(Some(keep_alive));
					}
					let mut pass = |reply| match reply {
						Reply::PluginUiAck { sequence, accepted } => requests.ack(sequence, accepted, &state),
						other => session.histories.pass(other, |r| state.apply(r)),
					};
					pass(reply);
					while let Ok(more) = session.replies.try_recv() {
						pass(more);
					}
					state.wake();
				},
				frame = requests.next(shared), if !writing => {
					let Some(frame) = frame else { return Pumped::Done };
					if session.frames.send(frame).is_err() {
						return Pumped::Lost(gone());
					}
					last_activity = Instant::now();
					if mobile && !*backgrounded && keep_alive != tls::KEEP_ALIVE {
						keep_alive = tls::KEEP_ALIVE;
						session.conn.set_keep_alive_interval(Some(keep_alive));
					}
					writing = true;
				},
				written = session.written.recv(), if writing => match written {
					Some(Ok(())) => {
						requests.written(|| (session.conn.received(), Instant::now()));
						writing = false;
					},
					Some(Err(error)) => return Pumped::Lost(error.to_string()),
					None => return Pumped::Lost(gone()),
				},
				Some(ask) = retry.recv() => {
					match ask {
						Ask::Background => *backgrounded = true,
						Ask::Foreground | Ask::Check => *backgrounded = false,
						Ask::Retry => {},
					}
					if self.queued.is_closed() {
						tracing::warn!("remote send backlog exceeded; closing link to reconnect");
						session.conn.close(0, b"bye");
						return Pumped::Lost(String::from("send backlog exceeded"));
					}
					match ask {
						Ask::Background => {
							let target = desired_keep_alive(
								mobile,
								true,
								last_activity.elapsed(),
								self.options.timeout,
							);
							if target != keep_alive {
								keep_alive = target;
								session.conn.set_keep_alive_interval(Some(keep_alive));
							}
							continue;
						},
						Ask::Retry if *backgrounded => continue,
						Ask::Foreground | Ask::Check | Ask::Retry => {},
					}
					if watch.is_stalled() {
						tracing::info!(?ask, "remote link reconnecting as asked");
						session.conn.close(0, b"bye");
						return Pumped::Lost(String::from("reconnecting as asked"));
					}
					if matches!(ask, Ask::Check | Ask::Foreground) {
						tracing::debug!("remote link checked after the app came back");
						woke = true;
						last_activity = Instant::now();
						if keep_alive != tls::KEEP_ALIVE {
							keep_alive = tls::KEEP_ALIVE;
							session.conn.set_keep_alive_interval(Some(keep_alive));
						}
						watch.reset(session.conn.received(), Instant::now());
						dialer.endpoints.rebind();
						relay::check();
						// Probe immediately so returning from a relaxed 5 s
						// keep-alive answers within WAKE_STALL and rearms the
						// tighter 1 s keep-alive timer right away.
						session.conn.ping();
						look.as_mut().reset(tokio::time::Instant::now() + look_after(WAKE_STALL));
					}
				},
				() = &mut look => {
					let Some(state) = shared.upgrade() else {
						return Pumped::Done;
					};
					let rtt = session.conn.rtt();
					if let Some(rtt) = rtt {
						let micros = u64::try_from(rtt.as_micros()).unwrap_or(u64::MAX).max(1);
						self.rtt.store(micros, Ordering::Relaxed);
					}
					let received = session.conn.received();
					let now = Instant::now();
					let target_keep = desired_keep_alive(
						mobile,
						*backgrounded,
						now.saturating_duration_since(last_activity),
						self.options.timeout,
					);
					if target_keep != keep_alive && !woke {
						keep_alive = target_keep;
						session.conn.set_keep_alive_interval(Some(keep_alive));
					}
					let stall = stall_window(rtt, keep_alive);
					let quiet = if woke { WAKE_STALL } else { stall };
					look.as_mut().reset(tokio::time::Instant::now() + look_after(quiet));
					if watch.moved(received) {
						requests.heard(received, now, rtt);
						woke = false;
					} else if woke && watch.silent(now) >= live::stall_after(rtt) {
						tracing::info!(
							silent_ms = watch.silent(now).as_millis(),
							"remote link silent since the app came back"
						);
						session.conn.close(0, b"bye");
						return Pumped::Lost(String::from("no answer since the app came back"));
					}
					match watch.heard(received, now, quiet) {
						Some(Liveness::Resumed) => {
							tracing::info!("remote link answering again");
							state.push(Update::Link(LinkState::Connected));
							state.wake();
						},
						Some(Liveness::Stalled) => {
							tracing::info!(
								silent_ms = watch.silent(now).as_millis(),
								"remote link stalled"
							);
							state.push(Update::Link(LinkState::Stalled));
							state.wake();
							dialer.endpoints.rebind();
							// A relayed path recovers with the relay link,
							// which is asked to prove itself (and redialed
							// when it cannot).
							relay::check();
						},
						None => {},
					}
				},
			}
		}
	}

	/// Tries again with backoff until it works, the host refuses for good
	/// (`None` after [`LinkState::Failed`] and [`Update::Lost`]), or the
	/// client is gone. The user asking (`retry`) ends the wait between
	/// attempts and starts the count over; an attempt in flight goes on (a
	/// quiet host ends it soon enough), and the next one follows at once.
	/// The app coming back to the front replaces it: phones cut the network
	/// of an app that left, so its packets went nowhere, and by now it sends
	/// them again only seconds apart.
	/// Direct ways' attempts start from the round trip the lost connection
	/// measured ([`tls::client_transport`]), so a lost handshake packet is
	/// sent again within a few round trips rather than after a second.
	#[tracing::instrument(level = "debug", skip_all, name = "remote_reconnect")]
	#[expect(
		clippy::too_many_arguments,
		reason = "link loop state passed explicitly for testability"
	)]
	async fn reconnect(
		&self,
		dialer: &mut Dialer,
		shared: &Weak<Shared>,
		requests: &mut Requests<'_>,
		retry: &mut mpsc::UnboundedReceiver<Ask>,
		closed: &mut tokio::sync::watch::Receiver<bool>,
		mut error: String,
		backgrounded: &mut bool,
	) -> Option<Session> {
		let measured = match self.rtt.swap(0, Ordering::Relaxed) {
			0 => None,
			micros => Some(Duration::from_micros(micros)),
		};
		let mut retries = Retries::default();
		loop {
			// Asked while the last attempt ran: track background/foreground
			// state and restart retries when active.
			while let Ok(ask) = retry.try_recv() {
				match ask {
					Ask::Background => *backgrounded = true,
					Ask::Foreground | Ask::Check => {
						*backgrounded = false;
						retries.restart();
					},
					Ask::Retry => retries.restart(),
				}
			}
			// Do not burn mobile battery redialing dead hosts while the app
			// is backgrounded: sleep until foreground/check or client close,
			// preserving the request FIFO untouched.
			if *backgrounded {
				if wait_while_backgrounded(closed, retry, backgrounded).await {
					return None;
				}
				retries.restart();
				continue;
			}
			let attempt = retries.next_attempt();
			tracing::debug!(attempt, "reconnecting remote client");
			{
				let state = shared.upgrade()?;
				state.push(Update::Link(LinkState::Reconnecting { attempt, error: error.clone() }));
				state.wake();
			}
			let backoff = live::backoff(attempt);
			if wait_out(backoff, retry, backgrounded).await {
				retries.restart();
				continue;
			}
			if *closed.borrow() || requests.rx.is_closed() || shared.strong_count() == 0 {
				return None;
			}
			if !requests.drain_overflow(shared) {
				return None;
			}
			dialer.endpoints.rebind();
			relay::check();
			self.refresh_remembered(dialer);
			let deadline = self
				.options
				.timeout
				.min(live::reconnect_deadline(attempt, measured));
			let started = Instant::now();
			let outcome = tokio::select! {
				outcome = self.establish(dialer, shared, deadline, measured) => outcome,
				() = came_back(retry, &mut retries, backgrounded) => continue,
			};
			match outcome {
				Ok((session, welcome, timing)) => {
					if !requests.drain_overflow(shared) {
						session.conn.close(0, b"bye");
						return None;
					}
					let state = shared.upgrade()?;
					// Before the layout, whose panes open the lenses the plugins
					// claim. None is told too: this daemon may be an older build.
					let catalog = welcome
						.plugins
						.unwrap_or_else(|| Catalog::default().to_json());
					state.push(Update::Plugins { catalog, plugin: String::new() });
					// None kept is told too: the window's next edit goes over
					// none, not over a revision this daemon no longer has.
					let layout = welcome.layout.unwrap_or_else(|| String::from("{}"));
					state.push(Update::Layout { json: layout, revision: 0 });
					if state.focused() {
						state.claim_sizes();
					}
					state.reconnected();
					timing.log("remote client reconnected");
					state.push(Update::Link(LinkState::Connected));
					state.wake();
					return Some(session);
				},
				Err(failure) if failure.fatal() => {
					let state = shared.upgrade()?;
					tracing::warn!(kind = ?std::mem::discriminant(&failure), "remote reconnect refused");
					requests.rx.close();
					if requests.pending.iter().any(|input| input.intent)
						|| std::iter::from_fn(|| requests.rx.try_recv().ok())
							.any(|item| matches!(item, Outgoing::Plugin { intent: true, .. }))
					{
						state.push(Update::InputLost);
					}
					state.push(Update::Link(LinkState::Failed(failure.to_string())));
					state.end_feed();
					state.push(Update::Lost);
					state.wake();
					return None;
				},
				Err(failure) => {
					error = failure.to_string();
					tracing::info!(
						attempt,
						backoff_ms = backoff.as_millis(),
						took_ms = started.elapsed().as_millis(),
						%error,
						"remote reconnect attempt failed"
					);
				},
			}
		}
	}

	/// Connects and authenticates (the daemon's hello right behind the
	/// proof) within `deadline`, then reads the welcome for as long as the
	/// host keeps sending ([`Watch`]): a large one over a slow link takes
	/// what it takes, while a host gone quiet past `deadline` fails the
	/// attempt, its connection closed so it stops sending. Pane snapshots
	/// are not waited for: they stream in behind it and [`Self::pump`]
	/// applies them, so a slow link is connected as soon as it is welcomed
	/// rather than timing out while screens transfer. Direct handshakes
	/// start from `rtt` when given ([`Attempt::rtt`]). Says where the
	/// login's time went.
	#[tracing::instrument(level = "debug", skip_all, name = "remote_establish")]
	async fn establish(
		&self,
		dialer: &Dialer,
		shared: &Weak<Shared>,
		deadline: Duration,
		rtt: Option<Duration>,
	) -> Result<(Session, Welcome, Timing), ConnectError> {
		let start = Instant::now();
		let progress = Progress::default();
		let login = async {
			let hello = Request::Hello {
				version:  wire::VERSION,
				identity: None,
				kind:     ClientKind::Window,
				window:   self.window.lock().clone(),
				fresh:    false,
				every:    self.options.every,
				native:   false,
			}
			.encode();
			let Login { conn, mut send, recv, greeted, service, codec, timing, .. } = self
				.login(dialer, &progress, rtt, Some(hello.as_slice()))
				.await?;
			// Before the welcome reaches the session: what it shows of the
			// host's Tern is this connection's.
			if let Some(state) = shared.upgrade() {
				state.serviced(service.unwrap_or_default());
			}
			self.tunnels.connected(&conn);
			if !greeted {
				write_frame(&mut send, &hello)
					.await
					.map_err(ConnectError::unreachable)?;
			}
			let tally = Arc::new(proto::Tally::default());
			let replies = receive(&conn, recv, codec, &tally).map_err(ConnectError::unreachable)?;
			let (frames, written) = write_control(send);
			let histories = HistoryGate::new();
			Ok((Session { conn, frames, written, replies, histories, tally }, timing))
		};
		let outcome = tokio::time::timeout(deadline, login).await;
		let (mut session, mut timing) = settle(outcome, &progress, deadline)?;
		let conn = session.conn.clone();
		let watch = Watch::new(conn.streamed(), start, deadline, Instant::now());
		let welcomed = watched(watch, &conn, welcome(&mut session, shared)).await;
		match welcomed {
			Ok(welcome) => {
				if let Some(key) = &welcome.window {
					self.window.lock().clone_from(key);
				}
				timing.welcomed = start.elapsed();
				Ok((session, welcome, timing))
			},
			Err(error) => {
				// What the host still sends would only slow the next attempt.
				conn.close(0, b"bye");
				Err(error.via(&progress.tried.lock()))
			},
		}
	}

	/// Dials the host — its one way, else racing its ways ([`Self::race`]),
	/// noting in `progress` those dialed, then only the one that answered —
	/// checks its key, says hello and authenticates, the keys loading while
	/// it dials. Where the host picked the bound login
	/// ([`profile::ALPN_BOUND`]) the hello carries the first key's proof and
	/// the daemon's `hello` frame, and the host answers at once; otherwise
	/// the frame goes right behind the challenged proof ([`authenticate`]).
	/// Direct handshakes start from `rtt` when given.
	async fn login(
		&self,
		dialer: &Dialer,
		progress: &Progress,
		rtt: Option<Duration>,
		mut hello: Option<&[u8]>,
	) -> Result<Login, ConnectError> {
		let attempt = Attempt {
			tried: &progress.tried,
			relay_off: &progress.relay_off,
			rtt,
			credentials: tokio::sync::OnceCell::new(),
			interfaces: LazyLock::new(Interfaces::current),
			start: Instant::now(),
			relay: Mutex::new(RelayUp::Unused),
			lost: tokio::sync::Notify::new(),
		};
		// One way says hello as 0-RTT data when it can; a race says it on
		// the winner alone, so a pairing secret goes out once.
		let Reached { lane, conn, early, way, tailscale } = match dialer.lanes.len() {
			1 => self.reach(dialer, 0, None, &attempt, true).await?,
			_ => self.race(dialer, &attempt).await?,
		};
		let answered = attempt.start.elapsed();
		{
			let mut tried = progress.tried.lock();
			tried.clear();
			tried.push(way.clone());
		}
		let lane = &dialer.lanes[lane];
		let (credentials, _) = self.keys(&attempt).await?;
		let keys: Vec<String> = credentials.iter().map(Credential::openssh).collect();
		// The bound login: the host chose it, the handshake is complete
		// (no 0-RTT data waiting on it), and no Tailscale identity is tried
		// before the keys (a host that takes it asks for no proof).
		let bound =
			early.is_none() && !tailscale && conn.alpn().as_deref() == Some(profile::ALPN_BOUND);
		let (proof, greeting) = match credentials.first() {
			Some(credential) if bound => {
				let exporter =
					tls::exporter(&conn, &profile::BOUND).map_err(ConnectError::unreachable)?;
				let user = self.spec.user.as_deref().unwrap_or_default();
				let message = profile::bound_transcript(&exporter, user, &keys[0]);
				let signature = sign(credential, profile::BOUND, message, &progress.signing).await?;
				let greeting = hello
					.take_if(|frame| frame.len() <= MAX_GREETING)
					.map(Bytes::copy_from_slice);
				(Some(signature), greeting)
			},
			_ => (None, None),
		};
		let message = ClientMsg::Hello {
			version: proto::VERSION,
			user: self.spec.user.clone(),
			tailscale,
			keys,
			prior: Identity::from_env().map_or_default(|i| i.hops),
			update: self.update,
			pair: self.pair.lock().clone(),
			proof,
			// An update's news is read as handshake messages: raw.
			compress: if self.update {
				Vec::new()
			} else {
				proto::Codec::offers()
			},
			greeting,
		};
		let (mut send, mut recv) = greet(&conn, early, &message)
			.await
			.map_err(|e| self.host_error(&lane.seen, e))?;
		let presented = lane.seen.lock().clone();
		*self.seen.lock() = presented;
		let asked = Asked {
			user: self.spec.user.as_deref(),
			tailscale,
			credentials,
			signing: &progress.signing,
		};
		let (identity, service, codec) =
			authenticate(&conn, &mut send, &mut recv, &asked, &mut hello).await?;
		// The host took the code: it is spent.
		self.pair.lock().take();
		let timing = Timing {
			relay: *attempt.relay.lock(),
			way,
			answered,
			logged_in: attempt.start.elapsed(),
			welcomed: Duration::ZERO,
		};
		Ok(Login { conn, send, recv, identity, service, codec, greeted: hello.is_none(), timing })
	}

	/// The keys to offer in `attempt` and those skipped, loaded when a way
	/// first needs them ([`Self::credentials`]).
	async fn keys<'a>(
		&self,
		attempt: &'a Attempt<'_>,
	) -> Result<&'a (Vec<Credential>, Vec<Skipped>), ConnectError> {
		attempt
			.credentials
			.get_or_try_init(|| self.credentials())
			.await
	}

	/// The keys to offer, and those skipped ([`proof::ssh::inventory`]).
	async fn credentials(&self) -> Result<(Vec<Credential>, Vec<Skipped>), ConnectError> {
		let source = match &self.options.auth {
			Auth::Tailscale => return Ok((Vec::new(), Vec::new())),
			Auth::Auto => KeySource::Auto,
			Auth::Agent => KeySource::Agent,
			Auth::KeyFile(path) => KeySource::File(path.clone()),
		};
		let (host, user) = (self.spec.host.clone(), self.spec.user.clone());
		stencil_os::unblock(stencil_thread::Qos::User, move || {
			let home = crate::session::home_dir();
			let ssh = ssh_config::lookup(&home, &host, user.as_deref());
			proof::ssh::inventory(
				&source,
				agent_socket(&ssh).as_deref(),
				&ssh,
				&home,
				preferred_keys(&source),
			)
		})
		.await
		.map_err(|e| ConnectError::NoCredentials(e.to_string()))?
		.map_err(|e| ConnectError::NoCredentials(e.to_string()))
	}

	/// Dials lane `index` as far as the host's key, noting its way in the
	/// attempt's `tried`: resolves it to the first address the system gives
	/// (unless `resolved` says where it is and over which network, or why
	/// it is nowhere), and shakes hands, 0-RTT allowed when `early`
	/// ([`Self::dial`]), while the keys load and it checks there is
	/// something to log in with that way. A key that is not the host's is
	/// [`ConnectError::UnknownHost`] or [`ConnectError::HostKeyMismatch`];
	/// an unanswered dial names its way.
	async fn reach(
		&self,
		dialer: &Dialer,
		index: usize,
		resolved: Option<race::Resolved>,
		attempt: &Attempt<'_>,
		early: bool,
	) -> Result<Reached, ConnectError> {
		let lane = &dialer.lanes[index];
		let offers = matches!(self.options.auth, Auth::Auto | Auth::Tailscale);
		let (way, addr, tailscale) = match &lane.leg {
			Leg::Direct(_) => {
				let unresolved =
					|e: io::Error| ConnectError::unreachable(format!("{}: {e}", lane.spec.host));
				let (addr, network) = if let Some(resolved) = resolved {
					resolved.map_err(unresolved)?
				} else {
					let addr = race::resolve(&lane.spec.host, lane.spec.port)
						.await
						.map_err(unresolved)?;
					(addr, offers.then(|| attempt.interfaces.toward(addr)).flatten())
				};
				(Way::Udp(addr), Some(addr), offers && network == Some(Network::Tailscale))
			},
			Leg::Relay(..) if !relay::allowed() => {
				attempt.relay_off.store(true, Ordering::Relaxed);
				return Err(ConnectError::RelayOff);
			},
			// Tailscale identities never reach a host through the relay.
			Leg::Relay(..) if self.options.auth == Auth::Tailscale => {
				return Err(ConnectError::NoCredentials(String::from(
					"a host reached by endpoint id takes SSH keys, not Tailscale identities",
				)));
			},
			Leg::Relay(..) => {
				let relay = relay::infra().relay.map(|target| target.url.to_string());
				(Way::Relay { id: lane.spec.host.clone(), relay }, None, false)
			},
		};
		attempt.tried.lock().push(way.clone());
		*lane.seen.lock() = None;
		// The keys are wanted once the handshake is done: they load while
		// it runs.
		let keys = async {
			let (credentials, skipped) = self.keys(attempt).await?;
			if credentials.is_empty() && !tailscale {
				return Err(ConnectError::NoCredentials(no_keys(addr.is_some(), skipped)));
			}
			Ok(())
		};
		let dialed = async {
			self
				.dial(dialer, lane, addr, attempt, early)
				.await
				.map_err(|e| {
					self
						.host_error(&lane.seen, e)
						.via(std::slice::from_ref(&way))
				})
		};
		let ((), (conn, early)) = tokio::try_join!(keys, dialed)?;
		Ok(Reached { lane: index, conn, early, way, tailscale })
	}

	/// The QUIC handshake over `lane` (to `addr` directly, else through
	/// the relay, noting in `attempt` when the relay link was up),
	/// with the settings the lane keeps, a direct one's first round trip
	/// guessed at the attempt's `rtt` when given. With `early`, a resumed
	/// session returns at once with its 0-RTT acceptance to come, so the
	/// hello can go as early data; otherwise it completes, the host's key
	/// checked (over the relay the endpoint id is the key the lane's TLS
	/// pins).
	async fn dial(
		&self,
		dialer: &Dialer,
		lane: &Lane,
		addr: Option<SocketAddr>,
		attempt: &Attempt<'_>,
		early: bool,
	) -> Result<(Conn, Option<noq::ZeroRttAccepted>), ConnectError> {
		let unreachable = |e: &dyn fmt::Display| ConnectError::unreachable(e);
		let rtt = attempt.rtt;
		match &lane.leg {
			Leg::Direct(config) => {
				let addr = addr.ok_or_else(|| unreachable(&"no address"))?;
				let endpoint = dialer
					.endpoints
					.endpoint(addr.is_ipv6())
					.map_err(ConnectError::unreachable)?;
				let mut config = config.clone();
				if rtt.is_some() {
					config.transport_config(tls::client_transport(&self.tls(), rtt));
				}
				let mut connecting = endpoint
					.connect_with(config, addr, "tern")
					.map_err(|e| unreachable(&e))?;
				if early {
					match connecting.into_0rtt() {
						Ok((conn, accepted)) => return Ok((Conn::from(conn), Some(accepted))),
						Err(full) => connecting = full,
					}
				}
				// Silence until the idle timeout (the options' timeout) is the
				// usual sign of UDP that does not get through.
				let conn = connecting.await.map_err(|e| match e {
					noq::ConnectionError::TimedOut => ConnectError::Unreachable(Unreachable {
						ways:      Vec::new(),
						timeout:   Some(self.options.timeout),
						why:       e.to_string(),
						relay_off: false,
					}),
					e => unreachable(&e),
				})?;
				Ok((Conn::from(conn), None))
			},
			Leg::Relay(id, config) => {
				let client = relay_client().await?;
				let memo = self.memo.clone();
				let (conn, up) =
					relay::connect(&client, *id, config.clone(), self.options.timeout, memo)
						.await
						.map_err(|e| unreachable(&e))?;
				*attempt.relay.lock() = up.map_or(RelayUp::Warm, |at| {
					RelayUp::After(Instant::from_std(at).saturating_duration_since(attempt.start))
				});
				Ok((conn, None))
			},
		}
	}

	/// Races the ways (more than one, [`race::race`]): the spec's at once,
	/// the others in [`race::order`] once their names resolved, each
	/// [`race::STAGGER`] after the one before (at once when one fails), each
	/// a handshake as far as the host's key, without early data. A
	/// remembered direct address's relay lane ([`Dialer::early`]) runs
	/// beside that race, [`race::STAGGER`] behind the address (at once when
	/// it fails). The first there wins; the others are dropped, closing
	/// their connections. A remembered address that failed or lost is
	/// forgotten (the connection remembers the address it moves to). When
	/// every way fails: a key that is not the host's, else the ways that
	/// went unanswered ([`failed`]).
	async fn race(&self, dialer: &Dialer, attempt: &Attempt<'_>) -> Result<Reached, ConnectError> {
		let raced = race::race(
			&dialer.ways,
			|addr| attempt.interfaces.toward(addr),
			race::STAGGER,
			move |at, resolved| async move {
				let index = dialer.raced[at];
				let reached = self.reach(dialer, index, resolved, attempt, false).await;
				if let Err(error) = &reached {
					tracing::debug!(error = %error, "remote way failed");
					if let Some((id, _)) = dialer.lanes[index].remembered {
						self.forget(id);
						attempt.lost.notify_one();
					}
				}
				reached
			},
		);
		let outcome = match dialer.early {
			None => raced.await.map(|(_, reached)| reached).map_err(failed),
			Some(index) => {
				let relayed = async {
					tokio::select! {
						() = tokio::time::sleep(race::STAGGER) => {},
						() = attempt.lost.notified() => {},
					}
					let reached = self.reach(dialer, index, None, attempt, false).await;
					reached.inspect_err(|error| tracing::debug!(error = %error, "remote way failed"))
				};
				beside(raced, relayed).await
			},
		};
		// A remembered address the relay beat, given a head start, is
		// stale.
		if dialer.early.is_some()
			&& let Some((id, _)) = dialer.lanes[0].remembered
			&& outcome.as_ref().is_ok_and(|reached| reached.lane != 0)
		{
			self.forget(id);
		}
		if let Ok(reached) = &outcome {
			tracing::debug!(way = %reached.way, "remote way answered first");
		}
		outcome
	}

	/// Forgets the direct address remembered for host `id` immediately in
	/// memory and persists the removal off the loop, unless the relay is off:
	/// the address may then be the only way back.
	fn forget(&self, id: NodeId) {
		if relay::allowed() {
			addresses::forget_in_background(&self.memo, id);
		}
	}

	/// A failed handshake as the user should see it, `seen` holding the key
	/// the host presented in it: a host whose key is not pinned is
	/// [`ConnectError::UnknownHost`], one whose key changed
	/// [`ConnectError::HostKeyMismatch`].
	fn host_error(&self, seen: &Mutex<Option<Presented>>, error: ConnectError) -> ConnectError {
		let Some(Presented { fingerprint: got, .. }) = seen.lock().take() else {
			return error;
		};
		match &self.key {
			None if self.vouched.contains(&got) => error,
			None => ConnectError::UnknownHost { fingerprint: got },
			Some(expected) if *expected != got => ConnectError::HostKeyMismatch {
				authority: self.spec.authority(),
				expected: expected.clone(),
				got,
			},
			Some(_) => error,
		}
	}
}

/// Derives `ways`, `raced` indices, and the parallel `early` relay lane index
/// for `lanes`.
fn layout_lanes(lanes: &[Lane]) -> (Vec<stencil_net::Way>, Vec<usize>, Option<usize>) {
	// The spec's remembered direct address goes first, its relay lane
	// (pushed right behind it) beside the race: never behind the other
	// ways' lookups.
	let early = (lanes.first().is_some_and(|lane| lane.remembered.is_some())
		&& lanes
			.get(1)
			.is_some_and(|lane| matches!(lane.leg, Leg::Relay(..))))
	.then_some(1);
	let raced: Vec<usize> = (0..lanes.len()).filter(|&at| Some(at) != early).collect();
	let ways = raced
		.iter()
		.map(|&at| {
			let lane = &lanes[at];
			match &lane.leg {
				Leg::Direct(_) => {
					stencil_net::Way::Direct { host: lane.spec.host.clone(), port: lane.spec.port }
				},
				Leg::Relay(..) => stencil_net::Way::Relay,
			}
		})
		.collect();
	(ways, raced, early)
}

/// Why there is no key to offer a host dialed directly (`direct`) or by its
/// endpoint id: what was looked at, then each key `skipped` and its reason.
fn no_keys(direct: bool, skipped: &[Skipped]) -> String {
	let mut why = String::from(if direct {
		"no usable SSH key in ssh-agent or ~/.ssh, and the host is not on the tailnet"
	} else {
		"no usable SSH key in ssh-agent or ~/.ssh (a host reached by endpoint id takes SSH keys only)"
	});
	for Skipped { key, reason } in skipped {
		why.push_str("; ");
		why.push_str(key);
		why.push_str(": ");
		why.push_str(reason);
	}
	why
}

/// An attempt's outcome as the user should see it: out of time after
/// `deadline`, waiting for a key to sign or for the host, and an unanswered
/// one naming the ways it went (`progress`).
fn settle<T>(
	outcome: Result<Result<T, ConnectError>, tokio::time::error::Elapsed>,
	progress: &Progress,
	deadline: Duration,
) -> Result<T, ConnectError> {
	outcome
		.unwrap_or_else(|_| {
			let signing = progress.signing.lock().take();
			Err(match signing {
				Some(key) => ConnectError::Unsigned { key, timeout: deadline },
				None => ConnectError::Unreachable(Unreachable {
					ways:      Vec::new(),
					timeout:   Some(deadline),
					why:       String::from("timed out"),
					relay_off: false,
				}),
			})
		})
		.map_err(|error| {
			let error = error.via(&progress.tried.lock());
			match error {
				ConnectError::Unreachable(unreachable) => ConnectError::Unreachable(Unreachable {
					relay_off: progress.relay_off.load(Ordering::Relaxed),
					..unreachable
				}),
				other => other,
			}
		})
}

/// Opens the control stream on `conn` and says `hello` on it: as early data
/// when `early` (a resumed session's 0-RTT acceptance, to come) is given,
/// and again once the host turned that down.
async fn greet(
	conn: &Conn,
	early: Option<noq::ZeroRttAccepted>,
	hello: &ClientMsg,
) -> Result<(SendStream, RecvStream), ConnectError> {
	let unreachable = |e: &dyn fmt::Display| ConnectError::unreachable(e);
	let open = || async move {
		let (mut send, recv) = conn.open_bi().await.map_err(|e| unreachable(&e))?;
		proto::write_msg(&mut send, hello)
			.await
			.map_err(|e| unreachable(&e))?;
		Ok::<_, ConnectError>((send, recv))
	};
	let first = open().await;
	let rejected = match early {
		Some(accepted) => !accepted.await,
		None => false,
	};
	// Rejected 0-RTT data is gone: say hello again.
	if rejected { open().await } else { first }
}

/// What a race comes to when every way failed (`failures`, in the order
/// the ways started): a key that is not the host's (the user must act),
/// else the unanswered ways as one, else the first way's failure.
fn failed(mut failures: Vec<ConnectError>) -> ConnectError {
	let mismatch = failures
		.iter()
		.position(|e| matches!(e, ConnectError::HostKeyMismatch { .. }));
	let unknown = || {
		failures
			.iter()
			.position(|e| matches!(e, ConnectError::UnknownHost { .. }))
	};
	if let Some(at) = mismatch.or_else(unknown) {
		return failures.swap_remove(at);
	}
	// A relay lane that may not be taken says nothing another way's failure
	// does not say better.
	let off = |error: &ConnectError| matches!(error, ConnectError::RelayOff);
	if !failures.iter().all(off) {
		failures.retain(|error| !off(error));
	}
	let mut unanswered = failures.iter().filter_map(|error| match error {
		ConnectError::Unreachable(unreachable) if !unreachable.ways.is_empty() => Some(unreachable),
		_ => None,
	});
	if let Some(lead) = unanswered.next() {
		let mut all = lead.clone();
		for other in unanswered {
			all.ways.extend(other.ways.iter().cloned());
			all.timeout = all.timeout.zip(other.timeout).map(|(a, b)| a.max(b));
		}
		return ConnectError::Unreachable(all);
	}
	failures
		.into_iter()
		.next()
		.unwrap_or_else(|| ConnectError::unreachable("no way to the host"))
}

/// Runs `work`, a handshake past its login on `conn`, while `watch` lets
/// it, the host unheard for at most [`live::stall_after`] the round trip.
async fn watched<T>(
	mut watch: Watch,
	conn: &Conn,
	work: impl Future<Output = Result<T, ConnectError>> + Send,
) -> Result<T, ConnectError> {
	let mut work = std::pin::pin!(work);
	let mut tick = tokio::time::interval(TICK);
	tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	loop {
		tokio::select! {
			outcome = &mut work => return outcome,
			_ = tick.tick() => {
				let quiet = live::stall_after(conn.rtt());
				let checked = watch.check(conn.streamed(), Instant::now(), quiet);
				checked.map_err(ConnectError::unreachable)?;
			},
		}
	}
}

/// The first of `race` (a [`race::race`]) and `other` (one more way,
/// dialed beside it) to succeed. When both fail: every failure as one
/// ([`failed`]), in the order the ways started (the race's first, the
/// other way, the race's others).
async fn beside(
	race: impl Future<Output = Result<(usize, Reached), Vec<ConnectError>>>,
	other: impl Future<Output = Result<Reached, ConnectError>>,
) -> Result<Reached, ConnectError> {
	let (mut race, mut other) = (std::pin::pin!(race), std::pin::pin!(other));
	let (mut raced, mut othered) = (None, None);
	while raced.is_none() || othered.is_none() {
		tokio::select! {
			outcome = &mut race, if raced.is_none() => match outcome {
				Ok((_, reached)) => return Ok(reached),
				Err(failures) => raced = Some(failures),
			},
			outcome = &mut other, if othered.is_none() => match outcome {
				Ok(reached) => return Ok(reached),
				Err(error) => othered = Some(error),
			},
		}
	}
	let mut failures: Vec<ConnectError> = raced.unwrap_or_default();
	if let Some(error) = othered {
		failures.insert(failures.len().min(1), error);
	}
	Err(failed(failures))
}

/// Returns once the app came back to the front ([`Ask::Check`] /
/// [`Ask::Foreground`]) or entered the background ([`Ask::Background`], so an
/// in-flight reconnect stops waking the radio).
async fn came_back(
	retry: &mut mpsc::UnboundedReceiver<Ask>,
	retries: &mut Retries,
	backgrounded: &mut bool,
) {
	while let Some(ask) = retry.recv().await {
		match ask {
			Ask::Background => {
				*backgrounded = true;
				return;
			},
			Ask::Foreground => {
				*backgrounded = false;
				retries.restart();
				return;
			},
			Ask::Check => {
				*backgrounded = false;
				retries.restart();
				return;
			},
			Ask::Retry => retries.restart(),
		}
	}
	std::future::pending::<()>().await;
}

/// Waits out `backoff` before a reconnect attempt; true when the window
/// asked meanwhile (on `retry`: the user's retry, or the app leaving/returning
/// to front), which ends the wait.
async fn wait_out(
	backoff: Duration,
	retry: &mut mpsc::UnboundedReceiver<Ask>,
	backgrounded: &mut bool,
) -> bool {
	tokio::select! {
		() = tokio::time::sleep(backoff) => false,
		Some(ask) = retry.recv() => {
			match ask {
				Ask::Background => *backgrounded = true,
				Ask::Foreground | Ask::Check => *backgrounded = false,
				Ask::Retry => {},
			}
			true
		},
	}
}

/// Waits without polling while the mobile app is backgrounded; returns `true`
/// if the client closed in the meantime, `false` once the app returns to the
/// foreground ([`Ask::Foreground`] / [`Ask::Check`]).
///
/// Leaves the outgoing request channel untouched so queued [`Outgoing::Frame`]s
/// stay in FIFO order with their [`BoundedQueue`] byte accounting intact, and
/// ignores internal [`Ask::Retry`] signals (such as send-budget overflow from
/// [`Remote::enqueue`]) so background mode is never cleared prematurely.
async fn wait_while_backgrounded(
	closed: &mut tokio::sync::watch::Receiver<bool>,
	retry: &mut mpsc::UnboundedReceiver<Ask>,
	backgrounded: &mut bool,
) -> bool {
	if *closed.borrow_and_update() {
		return true;
	}
	loop {
		tokio::select! {
			ask = retry.recv() => match ask {
				Some(Ask::Background | Ask::Retry) => {},
				Some(Ask::Foreground | Ask::Check) => {
					*backgrounded = false;
					return false;
				},
				None => return true,
			},
			changed = closed.changed() => {
				if changed.is_err() || *closed.borrow_and_update() {
					return true;
				}
			},
		}
	}
}

/// What [`Link::pump`] ended with.
enum Pumped {
	/// The connection dropped, why.
	Lost(String),
	/// The client left.
	Done,
}

/// What a hello asked for.
struct Asked<'a> {
	/// The user to act as (`None`: the host's default).
	user:        Option<&'a str>,
	/// Whether the Tailscale identity was offered.
	tailscale:   bool,
	/// The keys offered, in order.
	credentials: &'a [Credential],
	/// Where the key signing now is noted ([`Progress::signing`]).
	signing:     &'a Mutex<Option<OfferedKey>>,
}

/// Answers the server's challenge until it accepts, returning the identity
/// chain it verified (it comes again, as the daemon records it, in the
/// welcome). A refusal says what was asked and offered, and when it came.
///
/// `hello`, the daemon's hello frame, is taken and written right behind
/// the proof, saving the round trip to [`ServerMsg::Accepted`]: the host
/// challenges once, reads nothing more of the stream before it accepts,
/// and on a refusal closes the connection with the frame unread (a host
/// that accepts a Tailscale identity sends no challenge, and the frame
/// stays for the caller to write). After a hello carrying the bound proof
/// the host answers at once, or challenges another key than the first (the
/// frame, then, went with the hello).
async fn authenticate(
	conn: &Conn,
	send: &mut SendStream,
	recv: &mut RecvStream,
	asked: &Asked<'_>,
	hello: &mut Option<&[u8]>,
) -> Result<(Identity, Option<Service>, proto::Codec), ConnectError> {
	let broken = |e: io::Error| ConnectError::unreachable(e);
	let credentials = asked.credentials;
	// The key challenged and the user it was for.
	let mut challenged: Option<(&Credential, String)> = None;
	loop {
		match proto::read_server(recv)
			.await
			.map_err(ConnectError::answer)?
		{
			ServerMsg::Challenge { nonce, key, user } => {
				let credential = usize::try_from(key)
					.ok()
					.and_then(|k| credentials.get(k))
					.ok_or_else(|| {
						ConnectError::Protocol(String::from("challenged for a key never offered"))
					})?;
				challenged = Some((credential, user.clone()));
				let exporter = tls::exporter(conn, &profile::DOMAIN).map_err(broken)?;
				let message = proof::ssh::transcript(
					&profile::DOMAIN,
					&exporter,
					&nonce,
					&user,
					&credential.openssh(),
				);
				let signature = sign(credential, profile::DOMAIN, message, asked.signing).await?;
				proto::write_msg(send, &ClientMsg::Proof { signature })
					.await
					.map_err(broken)?;
				if let Some(frame) = hello.take() {
					write_frame(send, frame).await.map_err(broken)?;
				}
			},
			ServerMsg::Accepted { identity, compress, service } => {
				return Ok((identity, service, compress));
			},
			ServerMsg::UpdateProgress { .. } | ServerMsg::Updated(_) => {
				return Err(ConnectError::Protocol(String::from("update news before the acceptance")));
			},
			ServerMsg::Denied { reason, detail } => {
				let stage = match challenged {
					_ if reason == proto::NO_SESSION => DenialStage::Session {
						user: challenged
							.map(|(_, user)| user)
							.or_else(|| asked.user.map(str::to_owned)),
						why:  Some(detail).filter(|d| !d.is_empty()),
					},
					None => DenialStage::Hello,
					Some((credential, user)) => {
						DenialStage::Proof { key: OfferedKey::of(credential), user }
					},
				};
				return Err(ConnectError::Denied(Box::new(Denial {
					user: asked.user.map(str::to_owned),
					keys: credentials.iter().map(OfferedKey::of).collect(),
					tailscale: asked.tailscale,
					stage,
					reason,
				})));
			},
		}
	}
}

/// `credential`'s SSHSIG over `message` in `domain`, made off the loop:
/// signing may wait on the agent (a confirmation, a hardware key). While it
/// does, `signing` names the key.
async fn sign(
	credential: &Credential,
	domain: stencil_net::ProofDomain,
	message: Vec<u8>,
	signing: &Mutex<Option<OfferedKey>>,
) -> Result<String, ConnectError> {
	*signing.lock() = Some(OfferedKey::of(credential));
	let credential = credential.clone();
	let signed =
		stencil_os::unblock(stencil_thread::Qos::User, move || credential.sign(&domain, &message))
			.await;
	*signing.lock() = None;
	signed
		.map_err(|e| ConnectError::NoCredentials(e.to_string()))?
		.map_err(|e| ConnectError::NoCredentials(e.to_string()))
}

/// Starts the readers: the control stream's frames, and every pane and
/// screen stream the server opens, into one channel (each stream's order
/// kept). What the host sends is in `codec` (the control stream from here
/// on, each stream it opens after its header), its bytes counted in
/// `tally`.
///
/// # Errors
/// When Zstandard cannot make its context.
fn receive(
	conn: &Conn,
	control: RecvStream,
	codec: proto::Codec,
	tally: &Arc<proto::Tally>,
) -> io::Result<mpsc::UnboundedReceiver<Reply>> {
	let (tx, rx) = mpsc::unbounded_channel();
	let tx_control = tx.clone();
	let mut control = proto::Reader::new(control, codec, Arc::clone(tally))?;
	tokio::spawn(tracing::Instrument::instrument(
		async move {
			while let Ok(payload) = read_frame(&mut control, wire::MAX_FRAME).await {
				let bytes = payload.len();
				match Reply::decode(Bytes::from(payload)) {
					Ok(reply) => {
						if tx_control.send(reply).is_err() {
							return;
						}
					},
					Err(DecodeError::Unknown) => {
						tracing::debug!("reply of a newer protocol ignored");
					},
					Err(error @ DecodeError::Malformed) => {
						tracing::warn!(error = %error, bytes, "malformed remote control reply");
					},
				}
			}
		},
		tracing::trace_span!("remote_control_reader"),
	));
	let conn = conn.clone();
	let tally = Arc::clone(tally);
	tokio::spawn(tracing::Instrument::instrument(
		async move {
			while let Ok(mut stream) = conn.accept_uni().await {
				let tx = tx.clone();
				let tally = Arc::clone(&tally);
				let conn = conn.clone();
				tokio::spawn(tracing::Instrument::instrument(
					async move {
						let stream_id = stream.id();
						let mut id = None;
						let mut route = None;
						let read: io::Result<()> = async {
							id = Some(read_stream_header(&mut stream).await?);
							let mut stream = proto::Reader::new(stream, codec, tally)?;
							while let Some(payload) =
								read_frame_or_eof(&mut stream, wire::MAX_FRAME).await?
							{
								match Reply::decode(Bytes::from(payload)) {
									Ok(reply) => {
										// The wire header names only an id, not its
										// route.
										route = route.or_else(|| reply.route());
										if tx.send(reply).is_err() {
											break;
										}
									},
									Err(DecodeError::Unknown) => {
										tracing::debug!("reply of a newer protocol ignored");
									},
									Err(error @ DecodeError::Malformed) => {
										return Err(io::Error::new(io::ErrorKind::InvalidData, error));
									},
								}
							}
							Ok(())
						}
						.await;
						if let Err(error) = read
							&& conn.close_reason().is_none()
						{
							tracing::warn!(%stream_id, ?id, ?route, %error, "remote reply stream failed");
							// Until we know it's media, it could carry ordered pane
							// data.
							if !route.is_some_and(media_route) {
								conn.close(1, b"reply stream failed");
							}
						}
					},
					tracing::trace_span!("remote_stream_reader"),
				));
			}
			// The connection is gone: the readers' senders drop with it, which
			// ends the pump.
		},
		tracing::debug_span!("remote_stream_accept"),
	));
	Ok(rx)
}

/// Waits for the welcome, applying whatever arrives before it. Pane streams
/// are not ordered with the control stream, so a snapshot may come before
/// the welcome; the rest come after and [`Link::pump`] applies them (each
/// becomes the pane's screen on arrival, a late one included); scrollback
/// waits for its own pane's snapshot ([`HistoryGate`]).
async fn welcome(session: &mut Session, shared: &Weak<Shared>) -> Result<Welcome, ConnectError> {
	let closed = || ConnectError::unreachable("the host closed the connection");
	loop {
		match session.replies.recv().await.ok_or_else(closed)? {
			Reply::Welcome {
				ids,
				layout,
				identity,
				conn,
				build,
				version,
				plugins,
				window,
				room,
				panes: _,
			} => {
				let state = shared.upgrade().ok_or_else(closed)?;
				// Each welcome (a reconnect may reach another build) says
				// what runs there: git sessions and resource ceilings among
				// the rest.
				state.welcomed(conn, version, room);
				return Ok(Welcome { ids, layout, identity, conn, build, version, plugins, window });
			},
			other => {
				let state = shared.upgrade().ok_or_else(closed)?;
				session.histories.pass(other, |r| state.apply(r));
			},
		}
	}
}

#[cfg(all(test, hosts))]
mod tests {
	use std::path::Path;

	use stencil_git::{
		GitConfig,
		ops::Op,
		repos::Link as _,
		worker::{Event, Job},
	};
	use stencil_net::live::{RECONNECT_DEADLINE, STALL, backoff};

	use super::*;
	use crate::daemon::git::GitRequest;

	#[test]
	fn denied_key_login_offers_commands_for_both_service_modes() {
		let message = Denial {
			user:      Some(String::from("alice")),
			keys:      vec![OfferedKey {
				algorithm:   String::from("ssh-ed25519"),
				fingerprint: String::from("SHA256:device"),
			}],
			tailscale: true,
			stage:     DenialStage::Hello,
			reason:    String::from("permission denied"),
		}
		.to_string();
		assert!(
			message
				.contains("`tern remote doctor --host --mode user --key SHA256:device --user alice`")
		);
		assert!(message.contains(
			"`sudo tern remote doctor --host --mode system --key SHA256:device --user alice`"
		));
		assert!(message.contains("`journalctl --user -u tern-remote`"));
		assert!(message.contains("`--authorized-keys`"));
	}

	#[cfg(desktop)]
	async fn reply_link(codec: proto::Codec) -> (Conn, SendStream, mpsc::UnboundedReceiver<Reply>) {
		let (host, peer) = super::super::loopback_link().await;
		let (mut opening, control) = peer.open_bi().await.expect("control stream");
		opening.write_all(b"!").await.expect("opens control");
		let (send, _recv) = host.accept_bi().await.expect("server control");
		let replies = receive(&peer, control, codec, &Arc::default()).expect("start readers");
		(host, send, replies)
	}

	#[cfg(desktop)]
	#[tokio::test]
	async fn a_failed_reply_reader_closes_the_connection_for_resync() {
		let oversized = (u32::try_from(wire::MAX_FRAME).expect("wire limit") + 1).to_le_bytes();
		let cases: &[(&str, proto::Codec, &[u8])] = &[
			("reset", proto::Codec::None, &[]),
			("truncated stream header", proto::Codec::None, &[7]),
			("truncated prefix", proto::Codec::None, &[1, 0]),
			("truncated payload", proto::Codec::None, &[2, 0, 0, 0, 1]),
			("oversize", proto::Codec::None, &oversized),
			("malformed protobuf", proto::Codec::None, &[1, 0, 0, 0, 0]),
			("invalid Zstd data", proto::Codec::Zstd, &[0; 8]),
		];
		for &(case, codec, bytes) in cases {
			tokio::time::timeout(Duration::from_secs(3), async {
				let (host, _control, mut replies) = reply_link(codec).await;
				let mut pane = host.open_uni().await.expect("pane stream");
				if case != "truncated stream header" {
					pane
						.write_all(&7u64.to_le_bytes())
						.await
						.expect("stream header");
				}
				if case == "reset" {
					let frame = Reply::Output { pane: 7, seq: 1, bytes: Bytes::new(), credit: 0 };
					write_frame(&mut pane, &frame.encode())
						.await
						.expect("output frame");
					assert!(matches!(replies.recv().await, Some(Reply::Output { pane: 7, .. })));
					pane.reset(9u32.into()).expect("reset pane stream");
				} else {
					pane.write_all(bytes).await.expect("bad frame");
					pane.finish().expect("FIN");
				}
				assert!(replies.recv().await.is_none(), "the pump must see the reply inbox close");
				assert!(matches!(
					host.closed().await,
					noq::ConnectionError::ApplicationClosed(close) if close.reason == b"reply stream failed"[..]
				));
			})
			.await
			.unwrap_or_else(|_| panic!("failed stream case {case} left the reply inbox open"));
		}
	}

	#[cfg(desktop)]
	#[tokio::test]
	async fn pane_eof_and_a_failed_media_reader_leave_sibling_replies_live() {
		tokio::time::timeout(Duration::from_secs(3), async {
			let (host, _control, mut replies) = reply_link(proto::Codec::None).await;
			let mut pane = host.open_uni().await.expect("pane stream");
			pane
				.write_all(&7u64.to_le_bytes())
				.await
				.expect("pane header");
			let output = |pane| Reply::Output { pane, seq: 1, bytes: Bytes::new(), credit: 0 };
			write_frame(&mut pane, &output(7).encode())
				.await
				.expect("pane output");
			pane.finish().expect("orderly pane EOF");
			assert!(matches!(replies.recv().await, Some(Reply::Output { pane: 7, .. })));

			let mut media = host.open_uni().await.expect("screen stream");
			media
				.write_all(&7u64.to_le_bytes())
				.await
				.expect("screen header");
			let screen = Reply::Screen { id: 7, event: stencil_screen::proto::Event::Cursor(None) };
			write_frame(&mut media, &screen.encode())
				.await
				.expect("screen reply");
			assert!(matches!(replies.recv().await, Some(Reply::Screen { id: 7, .. })));
			write_frame(&mut media, &[0])
				.await
				.expect("malformed reply");
			assert!(
				media
					.stopped()
					.await
					.expect("connection stays open")
					.is_some()
			);

			let mut sibling = host.open_uni().await.expect("sibling stream");
			sibling
				.write_all(&8u64.to_le_bytes())
				.await
				.expect("sibling header");
			write_frame(&mut sibling, &output(8).encode())
				.await
				.expect("sibling output");
			assert!(matches!(replies.recv().await, Some(Reply::Output { pane: 8, .. })));
		})
		.await
		.expect("media failure must not stop sibling output");
	}

	fn input(value: &str) -> tern_plugins::replica::UiInput {
		tern_plugins::replica::UiInput::new(
			42,
			false,
			tern_plugins::replica::UiEvent::named("field", "input", value),
		)
	}

	fn input_link(queued: &Arc<BoundedQueue>) -> (Arc<Shared>, Client, Requests<'_>) {
		let (tx, rx) = mpsc::unbounded_channel();
		let (retry, _) = mpsc::unbounded_channel();
		let (closed, _closed_rx) = tokio::sync::watch::channel(false);
		let state = Arc::new(Shared::new(Remote {
			tx,
			queued: Arc::clone(queued),
			rtt: Arc::new(AtomicU64::new(0)),
			retry,
			closed,
			tunnels: Arc::default(),
		}));
		state.welcomed(1, wire::VERSION, None);
		let mut requests = Requests::new(rx, queued);
		requests.connected(&state);
		let client = Client::from_shared(Arc::clone(&state));
		(state, client, requests)
	}

	#[tokio::test(flavor = "current_thread")]
	async fn plugin_input_reconnect_retries_only_unanswered_events_before_new_input() {
		let budget = Arc::new(BoundedQueue::new(SEND_BUDGET));
		let (state, client, mut requests) = input_link(&budget);
		let weak = Arc::downgrade(&state);
		let mut sent = Vec::new();
		for value in ["a", "ab", "abc"] {
			client.plugin_ui_input(1, input(value));
			sent.push(requests.next(&weak).await.unwrap());
		}
		let sequence = |frame: &Bytes, value: &str| {
			let Request::PluginUiInput { input: event, writer, sequence, .. } =
				Request::decode(frame.clone()).unwrap()
			else {
				panic!("expected plugin input");
			};
			assert_eq!(event, input(value));
			(writer, sequence)
		};
		let (writer, first) = sequence(&sent[0], "a");
		assert_ne!(first, 0);
		requests.ack(first, true, &state);
		// No fresh welcome on a short stall: no reissue on this stream.
		client.plugin_ui_input(1, input("abcd"));
		let d = requests.next(&weak).await.unwrap();
		assert_eq!(sequence(&d, "abcd"), (writer, first + 3));
		state.end_pending("the connection dropped");
		client.plugin_ui_input(1, input("abcde"));
		state.welcomed(2, wire::PLUGIN_UI_ACK_LEVEL, None);
		requests.connected(&state);
		assert_eq!(requests.next(&weak).await.unwrap(), sent[1]);
		requests.ack(first + 1, true, &state);
		// The second connection fails before finishing the replay.
		requests.connected(&state);
		assert_eq!(requests.next(&weak).await.unwrap(), sent[2]);
		assert_eq!(requests.next(&weak).await.unwrap(), d);
		let e = requests.next(&weak).await.unwrap();
		assert_eq!(sequence(&e, "abcde"), (writer, first + 4));
		for seq in first + 2..=first + 4 {
			requests.ack(seq, true, &state);
		}
		requests.connected(&state);
		requests.rx.close();
		assert!(requests.next(&weak).await.is_none());
		assert!(!client.updates().contains(&Update::InputLost));
	}

	#[tokio::test(flavor = "current_thread")]
	async fn plugin_input_reconnect_reports_rejection_and_never_replays_to_an_older_host() {
		let budget = Arc::new(BoundedQueue::new(SEND_BUDGET));
		let (state, client, mut requests) = input_link(&budget);
		let weak = Arc::downgrade(&state);
		client.plugin_ui_input(1, input("old instance"));
		let frame = requests.next(&weak).await.unwrap();
		let Request::PluginUiInput { sequence, .. } = Request::decode(frame).unwrap() else {
			panic!("expected plugin input");
		};
		requests.ack(sequence, false, &state);
		assert!(client.updates().contains(&Update::InputLost));
		client.plugin_ui_input(1, input("no receipt"));
		requests.next(&weak).await.unwrap();
		// Level 103 shipped surface chunks, but never sends plugin receipts.
		state.welcomed(2, 103, None);
		requests.connected(&state);
		assert!(client.updates().contains(&Update::InputLost));
		client.plugin_ui_input(1, input("legacy"));
		let frame = requests.next(&weak).await.unwrap();
		assert_eq!(Request::decode(frame).unwrap(), Request::PluginUiInput {
			pane:     1,
			input:    input("legacy"),
			writer:   0,
			sequence: 0,
		});
		requests.disconnected(&state);
		assert!(client.updates().contains(&Update::InputLost));
		requests.connected(&state);
		requests.rx.close();
		assert!(requests.next(&weak).await.is_none());
	}

	#[tokio::test(flavor = "current_thread")]
	async fn plugin_input_oversized_paste_cannot_block_or_replay_a_later_edit() {
		let budget = Arc::new(BoundedQueue::new(128));
		let (state, client, mut requests) = input_link(&budget);
		let weak = Arc::downgrade(&state);
		for headless in [false, true] {
			let mut paste = input("");
			paste.headless = headless;
			paste.event.value = "x".repeat(tern_plugins::replica::MAX_PACKET / 2 + 1);
			client.plugin_ui_input(1, paste);
		}
		client.plugin_ui_input(1, input("edited"));
		requests.rx.close();
		let frame = requests.next(&weak).await.unwrap();
		let Request::PluginUiInput { input: edit, sequence, .. } = Request::decode(frame).unwrap()
		else {
			panic!("expected plugin input");
		};
		assert_eq!(edit, input("edited"));
		requests.ack(sequence, true, &state);
		requests.connected(&state);
		assert!(requests.next(&weak).await.is_none());
		assert!(!budget.is_closed());
	}

	#[tokio::test(flavor = "current_thread")]
	async fn plugin_input_refused_passive_events_release_budget_without_masking_a_lost_click() {
		let budget = Arc::new(BoundedQueue::new(128));
		let (state, client, mut requests) = input_link(&budget);
		let weak = Arc::downgrade(&state);
		for name in ["pointermove", "pointerleave", "blur", "focusout", "scroll", "click"] {
			let mut event = input("");
			event.event.name = name.into();
			client.plugin_ui_input(1, event);
			assert!(!budget.is_closed());
			let frame = requests.next(&weak).await.unwrap();
			let Request::PluginUiInput { sequence, .. } = Request::decode(frame).unwrap() else {
				panic!("expected plugin input");
			};
			requests.ack(sequence, false, &state);
			assert_eq!(client.updates().contains(&Update::InputLost), name == "click", "{name}");
		}
	}

	#[tokio::test(flavor = "current_thread")]
	async fn plugin_input_legacy_loss_requires_a_write_still_in_flight() {
		let budget = Arc::new(BoundedQueue::new(SEND_BUDGET));
		let (state, client, mut requests) = input_link(&budget);
		let weak = Arc::downgrade(&state);
		state.welcomed(2, wire::PLUGIN_UI_ACK_LEVEL - 1, None);
		let rtt = Duration::from_millis(200);
		for (received, elapsed, lost) in [(10, 3600, true), (11, 0, true), (11, 3600, false)] {
			requests.connected(&state);
			client.plugin_ui_input(1, input("legacy"));
			requests.next(&weak).await.unwrap();
			let at = Instant::now();
			requests.written(|| (10, at));
			requests.heard(received, at + Duration::from_secs(elapsed), Some(rtt));
			requests.disconnected(&state);
			assert_eq!(client.updates().contains(&Update::InputLost), lost);
		}
	}

	#[tokio::test(flavor = "current_thread")]
	async fn plugin_input_reconnect_bounds_unconfirmed_bytes_and_reports_overflow() {
		let budget = Arc::new(BoundedQueue::new(1024));
		let (state, client, mut requests) = input_link(&budget);
		let weak = Arc::downgrade(&state);
		client.plugin_ui_input(1, input(&"a".repeat(600)));
		requests.next(&weak).await.unwrap();
		client.plugin_ui_input(1, input(&"b".repeat(600)));
		assert!(requests.drain_overflow(&weak));
		assert!(client.updates().contains(&Update::InputLost));
		requests.connected(&state);
		client.plugin_ui_input(1, input("new"));
		let frame = requests.next(&weak).await.unwrap();
		assert!(
			matches!(Request::decode(frame), Ok(Request::PluginUiInput { input: event, .. }) if event == input("new"))
		);
	}

	/// Git requests still queued on the link when it drops never reach the
	/// next connection: the mutation reported failed does not run there,
	/// and the reopen's open comes before any job of its engine.
	#[tokio::test(flavor = "current_thread")]
	async fn git_requests_queued_before_a_drop_never_reach_the_next_connection() {
		let budget = Arc::new(BoundedQueue::new(SEND_BUDGET));
		let (shared, client, mut requests) = input_link(&budget);
		shared.welcomed(0, wire::GIT_LEVEL, None);
		let engine =
			client
				.git_link("box")
				.open(Path::new("/srv/x"), GitConfig::default(), Default::default());
		let open = engine.submit(Job::Open);
		let op = engine.submit(Job::Op(Op::StageAll));
		let read = engine.submit(Job::HeadMessage);

		// The link drops with all three still queued, then comes back.
		shared.end_pending("the connection dropped");
		let drained = engine.drain();
		assert!(
			matches!(drained[..], [(t, Event::Done { result: Err(_), .. })] if t == op),
			"{drained:?}"
		);
		shared.reconnected();
		let weak = Arc::downgrade(&shared);
		let mut sent = Vec::new();
		requests.rx.close();
		while let Some(frame) = requests.next(&weak).await {
			if let Ok(Request::Git { json, .. }) = Request::decode(frame) {
				sent.push(serde_json::from_str::<GitRequest>(&json).expect("git request JSON"));
			}
		}
		assert_eq!(sent.len(), 2, "{sent:?}");
		assert!(matches!(sent[0], GitRequest::Open { ticket, .. } if ticket == open), "{sent:?}");
		assert!(
			matches!(sent[1], GitRequest::Job { ticket, job: Job::HeadMessage } if ticket == read),
			"{sent:?}"
		);
	}

	/// A pane's scrollback waits for that pane's own screen, not for a
	/// count of screens another window's new pane can fill up.
	#[test]
	fn scrollback_waits_for_its_own_panes_snapshot() {
		let snapshot = |pane| Reply::Snapshot {
			pane,
			cols: 80,
			rows: 24,
			exited: None,
			keep_open: false,
			screen: Bytes::new(),
			instance: 0,
			restart_id: 0,
		};
		let history = |pane, text: &'static str| Reply::History {
			pane,
			cols: 80,
			bytes: Bytes::from(text),
			top: 0,
			more: false,
			generation: 0,
			request: 0,
		};
		let mut histories = HistoryGate::default();
		let mut applied = Vec::new();
		for reply in [
			history(2, "b"),
			history(1, "a"),
			snapshot(1),
			// Another window spawned pane 3 while pane 2's screen is late.
			snapshot(3),
			history(2, "b again"),
			snapshot(2),
			history(1, "a again"),
		] {
			histories.pass(reply, |r| applied.push(r));
		}
		assert_eq!(applied, [
			snapshot(1),
			history(1, "a"),
			snapshot(3),
			snapshot(2),
			history(2, "b"),
			history(2, "b again"),
			history(1, "a again"),
		]);
	}

	/// A pulled pane resumed on a new connection gets no screen: its
	/// `Synced` lets the scrollback pages it asks for through.
	#[test]
	fn a_resumed_panes_pages_pass_after_its_synced() {
		let synced = |pane, gone| Reply::Synced {
			pane,
			seq: 9,
			lines: 0,
			replayed: true,
			gone,
			generation: 0,
			child_pid: None,
		};
		let page = |pane| Reply::History {
			pane,
			cols: 80,
			bytes: Bytes::from_static(b"page"),
			top: 10,
			more: true,
			generation: 0,
			request: 0,
		};
		let mut histories = HistoryGate::default();
		let mut applied = Vec::new();
		for reply in [synced(1, false), page(1), synced(2, true), page(2)] {
			histories.pass(reply, |r| applied.push(r));
		}
		assert_eq!(applied, [synced(1, false), page(1), synced(2, true)]);
	}

	#[test]
	fn remote_overflow_does_not_block_and_requests_retry() {
		let (tx, _rx) = mpsc::unbounded_channel();
		let (retry, mut asked) = mpsc::unbounded_channel();
		let (closed, _closed_rx) = tokio::sync::watch::channel(false);
		let queued = Arc::new(BoundedQueue::new(1024));
		let remote = Remote {
			tx,
			queued: Arc::clone(&queued),
			rtt: Arc::new(AtomicU64::new(0)),
			retry,
			closed,
			tunnels: Arc::default(),
		};
		let req = |len| Request::Input { pane: 1, bytes: Bytes::from(vec![b'a'; len]) };
		remote.send(&req(600));
		assert!(!queued.is_closed());
		assert!(asked.try_recv().is_err());

		// Exceeding the budget returns immediately, closes the queue, and signals
		// retry.
		remote.send(&req(600));
		assert!(queued.is_closed());
		assert_eq!(asked.try_recv().ok(), Some(Ask::Retry));

		// Subsequent sends drop quietly without signaling duplicate retries.
		remote.send(&req(600));
		assert!(asked.try_recv().is_err());
	}

	/// A welcome trickling in over a slow link goes on long past the
	/// reconnect's deadline; once the host goes quiet, the attempt ends
	/// after the stall window, not before.
	#[test]
	fn a_slow_welcome_goes_on_while_it_arrives_and_ends_once_the_host_goes_quiet() {
		let start = Instant::now();
		let at = |ms: u64| start + Duration::from_millis(ms);
		// Logged in after 1 s of the 4 s.
		let mut watch = Watch::new(10, start, RECONNECT_DEADLINE, at(1_000));
		// A stream frame a second for a minute, checked every tick.
		let mut heard = 10;
		for ms in (1_000..61_000).step_by(250) {
			if ms % 1_000 == 0 {
				heard += 1;
			}
			assert_eq!(watch.check(heard, at(ms), STALL), Ok(()), "at {ms} ms");
		}
		// The last frame came at 60 s.
		assert_eq!(watch.check(heard, at(62_750), STALL), Ok(()));
		assert_eq!(watch.check(heard, at(63_000), STALL), Err(Late::Quiet(STALL)));
	}

	/// A host that sends nothing after the login fails the attempt at its
	/// deadline: quiet longer than the stall window, but the deadline is
	/// the least a welcome is given.
	#[test]
	fn a_host_silent_after_the_login_fails_at_the_deadline() {
		let start = Instant::now();
		let at = |ms: u64| start + Duration::from_millis(ms);
		let mut watch = Watch::new(7, start, RECONNECT_DEADLINE, at(500));
		assert_eq!(watch.check(7, at(3_750), STALL), Ok(()));
		assert_eq!(watch.check(7, at(4_000), STALL), Err(Late::Quiet(STALL)));
	}

	/// A host that never stops trickling still gets a fresh attempt once
	/// the handshake ran for [`WELCOME_MOST`].
	#[test]
	fn a_welcome_that_only_trickles_ends_at_the_cap() {
		let start = Instant::now();
		let mut watch = Watch::new(0, start, RECONNECT_DEADLINE, start);
		let mut elapsed = Duration::ZERO;
		let late = loop {
			elapsed += TICK;
			let heard = u64::try_from(elapsed.as_millis()).expect("millis");
			if let Err(late) = watch.check(heard, start + elapsed, STALL) {
				break late;
			}
		};
		assert_eq!((elapsed, late), (WELCOME_MOST, Late::Slow));
	}

	/// The link looks a few times per stall window, never faster than a tick.
	#[test]
	fn a_link_looks_four_times_per_quiet_window_but_never_more_often_than_a_tick() {
		assert_eq!(look_after(live::STALL), Duration::from_millis(750));
		assert_eq!(look_after(WAKE_STALL), Duration::from_millis(375));
		assert_eq!(
			look_after(live::stall_after(Some(Duration::from_secs(2)))),
			Duration::from_secs(2)
		);
		assert_eq!(look_after(Duration::from_millis(400)), TICK);
	}

	/// The user's retry starts the count over: after attempts that wait
	/// seconds apart, the next one is the first again and waits for
	/// nothing.
	#[test]
	fn a_retry_starts_the_attempts_over_without_backoff() {
		let mut retries = Retries::default();
		let mut late = 0;
		for _ in 0..6 {
			late = retries.next_attempt();
		}
		assert!(backoff(late) >= Duration::from_secs(1), "attempt {late} waits");
		retries.restart();
		let first = retries.next_attempt();
		assert_eq!((first, backoff(first)), (1, Duration::ZERO));
	}

	/// The user's retry, through the client as the host menus ask, ends
	/// the wait before the next reconnect attempt at once, whatever its
	/// backoff; unasked, the wait runs its course.
	#[test]
	fn a_retry_ends_the_wait_before_the_next_attempt() {
		let (tx, _) = mpsc::unbounded_channel();
		let (retry, mut asked) = mpsc::unbounded_channel();
		let (closed, _closed_rx) = tokio::sync::watch::channel(false);
		let rtt = Arc::new(AtomicU64::new(0));
		let shared = Arc::new(Shared::new(Remote {
			tx,
			queued: Arc::new(BoundedQueue::new(SEND_BUDGET)),
			rtt,
			retry,
			closed,
			tunnels: Arc::default(),
		}));
		let client = Client::from_shared(shared);
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.expect("runtime");
		runtime.block_on(async {
			let mut backgrounded = false;
			assert!(!wait_out(Duration::from_millis(10), &mut asked, &mut backgrounded).await);
			assert!(!backgrounded);
			client.reconnect();
			let long = wait_out(Duration::from_secs(3600), &mut asked, &mut backgrounded);
			let ended = tokio::time::timeout(Duration::from_secs(30), long)
				.await
				.expect("the retry ends the wait");
			assert!(ended, "the wait ended for the retry");
		});
	}

	/// The app coming back to the front ends the wait before the next
	/// reconnect attempt as a retry does: the network it slept through is
	/// likely back.
	#[test]
	fn the_app_back_in_front_ends_the_wait_before_the_next_attempt() {
		let (tx, _) = mpsc::unbounded_channel();
		let (retry, mut asked) = mpsc::unbounded_channel();
		let (closed, _closed_rx) = tokio::sync::watch::channel(false);
		let rtt = Arc::new(AtomicU64::new(0));
		let shared = Arc::new(Shared::new(Remote {
			tx,
			queued: Arc::new(BoundedQueue::new(SEND_BUDGET)),
			rtt,
			retry,
			closed,
			tunnels: Arc::default(),
		}));
		let client = Client::from_shared(shared);
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.expect("runtime");
		runtime.block_on(async {
			let mut backgrounded = false;
			client.check_link();
			let long = wait_out(Duration::from_secs(3600), &mut asked, &mut backgrounded);
			let ended = tokio::time::timeout(Duration::from_secs(30), long)
				.await
				.expect("the check ends the wait");
			assert!(ended, "the wait ended for the check");
		});
	}

	/// Mobile clients relax QUIC keep-alives after idle or in the background
	/// (capped to half the idle timeout) while desktop links keep 1 s
	/// keep-alives, and the stall window scales proportionally so relaxed
	/// links never false-stall.
	#[test]
	fn mobile_keep_alive_relaxes_when_idle_or_backgrounded_and_scales_stall_window() {
		let timeout = Duration::from_secs(10);
		// Desktop stays at 1 s regardless of idle or background flag.
		assert_eq!(
			desired_keep_alive(false, false, Duration::from_secs(60), timeout),
			tls::KEEP_ALIVE
		);
		assert_eq!(desired_keep_alive(false, true, Duration::ZERO, timeout), tls::KEEP_ALIVE);

		// Mobile starts at 1 s while active, relaxes to 5 s once idle or
		// backgrounded.
		assert_eq!(desired_keep_alive(true, false, Duration::from_secs(5), timeout), tls::KEEP_ALIVE);
		assert_eq!(
			desired_keep_alive(true, false, MOBILE_IDLE_AFTER, timeout),
			tls::POWER_SAVE_KEEP_ALIVE
		);
		assert_eq!(
			desired_keep_alive(true, true, Duration::ZERO, timeout),
			tls::POWER_SAVE_KEEP_ALIVE
		);
		// Short custom timeout clamps relaxed keep-alive to timeout / 2.
		assert_eq!(
			desired_keep_alive(true, true, Duration::ZERO, Duration::from_secs(6)),
			Duration::from_secs(3)
		);
		// Stall window is at least 3× the active keep-alive interval.
		assert_eq!(stall_window(None, tls::KEEP_ALIVE), live::STALL);
		assert_eq!(stall_window(None, tls::POWER_SAVE_KEEP_ALIVE), Duration::from_secs(15));
	}

	/// Entering the background pauses reconnect retries without waking the
	/// radio until foreground returns (or the client closes), ignoring
	/// internal [`Ask::Retry`] signals while keeping queued requests in FIFO
	/// order with their [`BoundedQueue`] accounting intact.
	#[test]
	fn backgrounding_pauses_reconnect_wait_until_foreground_or_close() {
		let (tx, rx) = mpsc::unbounded_channel();
		let (retry, mut asked) = mpsc::unbounded_channel();
		let (closed_tx, mut closed_rx) = tokio::sync::watch::channel(false);
		let queued = Arc::new(BoundedQueue::new(SEND_BUDGET));
		let rtt = Arc::new(AtomicU64::new(0));
		let shared = Arc::new(Shared::new(Remote {
			tx,
			queued: Arc::clone(&queued),
			rtt,
			retry,
			closed: closed_tx,
			tunnels: Arc::default(),
		}));
		let weak = Arc::downgrade(&shared);
		let client = Client::from_shared(shared);
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.expect("runtime");
		runtime.block_on(async {
			let mut backgrounded = false;
			// Enqueue a request just before entering background.
			client.input(1, b"before");
			client.set_background(true);
			assert!(wait_out(Duration::from_secs(3600), &mut asked, &mut backgrounded).await);
			assert!(backgrounded);

			// Enqueue another request and send Ask::Retry while parked:
			// neither must wake the background wait or clear `backgrounded`.
			client.input(1, b"during");
			client.reconnect();
			let parked = wait_while_backgrounded(&mut closed_rx, &mut asked, &mut backgrounded);
			assert!(
				tokio::time::timeout(Duration::from_millis(30), parked)
					.await
					.is_err(),
				"Ask::Retry and queued frames must not wake parked background wait"
			);
			assert!(backgrounded, "Ask::Retry must not clear backgrounded phase");
			let charged = queued.waiting().expect("queue still open");
			assert!(charged > 0, "queued frames remain accounted in BoundedQueue");

			// Returning to foreground resumes reconnects and preserves every
			// queued frame in FIFO order so pump delivers them and clears the
			// BoundedQueue byte count.
			client.set_background(false);
			let closed = wait_while_backgrounded(&mut closed_rx, &mut asked, &mut backgrounded).await;
			assert!(!closed, "foreground resumes reconnects");
			assert!(!backgrounded);

			let mut requests = Requests::new(rx, &queued);
			requests.rx.close();
			let mut delivered = Vec::new();
			while let Some(frame) = requests.next(&weak).await {
				delivered.push(frame);
			}
			assert_eq!(
				delivered,
				vec![
					Request::Input { pane: 1, bytes: Bytes::from_static(b"before") }.encode(),
					Request::Input { pane: 1, bytes: Bytes::from_static(b"during") }.encode(),
				],
				"queued frames before and during background stay intact in FIFO order"
			);
			assert_eq!(queued.waiting(), Some(0), "BoundedQueue byte budget fully released");

			// Overflow-triggered Ask::Retry from Remote::enqueue while parked
			// must not clear `backgrounded` or wake the background wait either.
			backgrounded = true;
			let (ov_tx, _ov_requests) = mpsc::unbounded_channel();
			let (ov_retry, mut ov_asked) = mpsc::unbounded_channel();
			let (ov_closed_tx, mut ov_closed_rx) = tokio::sync::watch::channel(false);
			let ov_remote = Remote {
				tx:      ov_tx,
				queued:  Arc::new(BoundedQueue::new(64)),
				rtt:     Arc::new(AtomicU64::new(0)),
				retry:   ov_retry,
				closed:  ov_closed_tx,
				tunnels: Arc::default(),
			};
			let chunk = Request::Input { pane: 1, bytes: Bytes::from(vec![b'x'; 40]) };
			ov_remote.send(&chunk);
			ov_remote.send(&chunk);
			assert!(ov_remote.queued.is_closed(), "overflow closed queue and sent Ask::Retry");
			assert!(
				tokio::time::timeout(
					Duration::from_millis(30),
					wait_while_backgrounded(&mut ov_closed_rx, &mut ov_asked, &mut backgrounded),
				)
				.await
				.is_err(),
				"send-budget overflow Ask::Retry must not wake parked background wait"
			);
			assert!(backgrounded, "overflow Ask::Retry must not clear backgrounded phase");

			// Closing the client wakes and terminates the background wait via
			// the out-of-band close signal even with unread frames queued.
			client.input(1, b"trailing");
			client.detach();
			let closed = wait_while_backgrounded(&mut closed_rx, &mut asked, &mut backgrounded).await;
			assert!(closed, "detach ends backgrounded wait");
		});
	}

	/// An agent whose hardware key never signs is told apart from a host
	/// that never answers, before and after the signature is asked for.
	#[cfg(unix)]
	#[tokio::test(flavor = "current_thread")]
	async fn an_attempt_out_of_time_names_the_key_it_waited_for() {
		use std::io::{Read as _, Write as _};

		let dir = tempfile::tempdir().expect("tmp");
		let socket = dir.path().join("agent.sock");
		let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
		let key = PrivateKey::ed25519("card").expect("key");
		// Lists the key, then takes the request to sign and says nothing
		// until the client is gone.
		let mut identities = vec![12, 0, 0, 0, 1];
		stencil_sshkey::put_string(&mut identities, key.public().blob());
		stencil_sshkey::put_string(&mut identities, b"card");
		let (done, over) = flume::bounded::<()>(1);
		stencil_thread::Builder::new("test-agent", stencil_thread::Qos::User)
			.spawn(move || {
				let (mut listing, _) = listener.accept().expect("a client");
				let mut request = [0; 5];
				listing.read_exact(&mut request).expect("a request");
				let mut reply = Vec::new();
				stencil_sshkey::put_string(&mut reply, &identities);
				listing.write_all(&reply).expect("the identities");
				let _signing = listener.accept().expect("a client");
				let _ = over.recv();
			})
			.expect("spawn");
		let (keys, _) = proof::ssh::inventory(
			&KeySource::Agent,
			Some(&socket),
			&ssh_config::HostConfig::default(),
			dir.path(),
			Vec::new(),
		)
		.expect("the agent answers");

		let progress = Progress::default();
		let limit = Duration::from_millis(100);
		let signed = sign(&keys[0], profile::BOUND, b"login".to_vec(), &progress.signing);
		let outcome = tokio::time::timeout(limit, signed).await;
		let error = settle(outcome, &progress, limit).expect_err("no signature");
		assert_eq!(error, ConnectError::Unsigned {
			key:     OfferedKey::of(&keys[0]),
			timeout: limit,
		});
		assert!(!error.fatal(), "the key may be touched the next time");
		drop(done);

		// Once a key signed, silence is the host's again.
		let file = Credential::from_key(key);
		sign(&file, profile::BOUND, b"login".to_vec(), &progress.signing)
			.await
			.expect("signs");
		let silent = tokio::time::timeout(limit, std::future::pending::<Result<(), _>>()).await;
		let error = settle(silent, &progress, limit).expect_err("no answer");
		assert!(matches!(error, ConnectError::Unreachable(_)), "{error:?}");
	}

	/// Having no key to offer says what became of each one looked at.
	#[test]
	fn no_key_to_offer_names_the_configured_key_and_why() {
		let skipped = [Skipped {
			key:    String::from("/home/me/.ssh/personal.pub"),
			reason: String::from("not in ssh-agent"),
		}];
		let why = no_keys(true, &skipped);
		assert!(why.ends_with("tailnet; /home/me/.ssh/personal.pub: not in ssh-agent"), "{why}");
	}

	/// When every way fails, a key that is not the host's is what the user
	/// must hear; else the ways that went unanswered, named together.
	#[test]
	fn a_race_lost_on_every_way_names_the_wrong_key_or_every_silent_way() {
		let udp = |port: u16| Way::Udp(SocketAddr::from(([100u8, 96, 0, 7], port)));
		let relayed = Way::Relay { id: String::from("ab12"), relay: None };
		let silent = |way: &Way| {
			ConnectError::Unreachable(Unreachable {
				ways:      vec![way.clone()],
				timeout:   Some(Duration::from_secs(4)),
				why:       String::from("timed out"),
				relay_off: false,
			})
		};
		let none = ConnectError::NoCredentials(String::from("no keys"));
		let both = failed(vec![silent(&udp(8376)), none.clone(), silent(&relayed)]);
		assert_eq!(
			both.to_string(),
			"The host did not answer: no answer within 4 s over UDP to 100.96.0.7:8376 nor to \
			 endpoint ab12 (no relay configured). A host running a Tern older than 0.9.9 must be \
			 updated there (`tern remote update` on the host) or set up again from this machine"
		);
		let mismatch = ConnectError::HostKeyMismatch {
			authority: String::from("host:8376"),
			expected:  String::from("SHA256:a"),
			got:       String::from("SHA256:b"),
		};
		let unknown = ConnectError::UnknownHost { fingerprint: String::from("SHA256:c") };
		assert_eq!(failed(vec![silent(&udp(8376)), unknown, mismatch.clone()]), mismatch);
		assert_eq!(failed(vec![none.clone()]), none, "no way dialed: the first failure");
		// Silence over UDP alone says what UDP needs.
		let udp_only = failed(vec![silent(&udp(8376)), silent(&udp(9000))]).to_string();
		assert!(
			udp_only.contains(" nor over UDP to 100.96.0.7:9000 (UDP ports 8376, 9000 must"),
			"{udp_only}"
		);
	}

	/// A Tern 0.3.0 or older refuses the protobuf hello in JSON: the host
	/// answered, so that is no unreachable host (which setup and the cloud
	/// retry), while an answer cut short is.
	#[tokio::test(flavor = "current_thread")]
	async fn a_json_era_service_answered_and_a_cut_answer_did_not() {
		let mut json = Vec::new();
		write_frame(&mut json, br#"{"type":"denied","reason":"permission denied"}"#)
			.await
			.expect("write");
		let read = proto::read_server(&mut json.as_slice()).await;
		let error = read
			.map_err(ConnectError::answer)
			.expect_err("JSON is no answer");
		assert!(matches!(error, ConnectError::Protocol(_)), "{error:?}");
		let cut = &json[..json.len() - 1];
		let read = proto::read_server(&mut &cut[..]).await;
		let error = read
			.map_err(ConnectError::answer)
			.expect_err("half a frame");
		assert!(matches!(error, ConnectError::Unreachable(_)), "{error:?}");
	}

	#[test]
	fn refresh_remembered_follows_disk_and_keeps_unchanged_lanes() {
		let dir = tempfile::tempdir().expect("tmp");
		// Not the developer's relay setting.
		crate::daemon::remote::use_settings(dir.path());
		let known_hosts = dir.path().join("known_hosts");
		let id = NodeId::from_seed(&[7; 32]);
		let spec: HostSpec = format!("alice@{id}").parse().expect("spec");
		let options = Options { known_hosts: known_hosts.clone(), ..Options::default() };
		let link_a = Link::new(&spec, &options, &KnownHosts::at(known_hosts.clone()));
		let link_b = Link::new(&spec, &options, &KnownHosts::at(known_hosts));

		let old_addr: SocketAddr = "192.168.1.10:8376".parse().expect("addr");
		let new_addr: SocketAddr = "192.168.1.20:8376".parse().expect("addr");
		addresses::remember(&link_a.memo, id, old_addr);

		let mut dialer_a = link_a.dialer().expect("dialer_a");
		let mut dialer_b = link_b.dialer().expect("dialer_b");
		assert_eq!(dialer_a.lanes.len(), 2);
		assert_eq!(dialer_a.lanes[0].remembered, Some((id, old_addr)));
		assert_eq!(dialer_a.early, Some(1));
		assert_eq!(dialer_b.lanes[0].remembered, Some((id, old_addr)));

		// Calling `forget` updates shared process memory immediately so every
		// link sharing `known_hosts` drops the stale lane on the next refresh.
		link_a.forget(id);
		link_a.refresh_remembered(&mut dialer_a);
		link_b.refresh_remembered(&mut dialer_b);
		assert_eq!(dialer_a.lanes.len(), 1);
		assert_eq!(dialer_a.early, None);
		assert!(matches!(dialer_a.ways.as_slice(), [stencil_net::Way::Relay]));
		assert_eq!(dialer_b.lanes.len(), 1);
		assert_eq!(dialer_b.early, None);

		// Learning a new direct address picks it up immediately on reconnect.
		addresses::remember_in_background(&link_a.memo, id, new_addr);
		link_a.refresh_remembered(&mut dialer_a);
		link_b.refresh_remembered(&mut dialer_b);
		assert_eq!(dialer_a.lanes.len(), 2);
		assert_eq!(dialer_a.lanes[0].remembered, Some((id, new_addr)));
		assert_eq!(dialer_a.early, Some(1));
		assert_eq!(dialer_b.lanes[0].remembered, Some((id, new_addr)));

		// Refreshing when nothing changed preserves the existing lane (and its
		// TLS session state) in place.
		let before_seen = Arc::clone(&dialer_a.lanes[0].seen);
		link_a.refresh_remembered(&mut dialer_a);
		assert!(Arc::ptr_eq(&before_seen, &dialer_a.lanes[0].seen));

		// Forgetting clears the direct lane cleanly and re-learning picks it up
		// again.
		addresses::forget(&link_a.memo, id);
		link_a.refresh_remembered(&mut dialer_a);
		assert_eq!(dialer_a.lanes.len(), 1);
		assert_eq!(dialer_a.early, None);

		addresses::remember(&link_a.memo, id, new_addr);
		link_a.refresh_remembered(&mut dialer_a);
		assert_eq!(dialer_a.lanes.len(), 2);
		assert_eq!(dialer_a.lanes[0].remembered, Some((id, new_addr)));
	}
}
