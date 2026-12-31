//! The client process's way through the relay: one endpoint linked to the
//! relay with a throwaway identity, shared by all its links ([`client`]),
//! on a thread and runtime of its own that outlive any one link; and
//! dialing a host by its endpoint id over it ([`connect`]).
//!
//! It uses Tern's relay ([`default_infra`]) unless a test hook
//! ([`use_relay`]) says otherwise.
//!
//! [`Settings::relay`](crate::settings::Settings::relay) ([`allowed`]) says
//! whether this machine may use a relay at all. Off, [`infra`] names none, so
//! no client is made, warmed or probed; one already made stops, its
//! connections closing so their links reconnect by direct ways. No STUN
//! server or router is asked either: only that client and a relayed service
//! ask them.
//!
//! A running client or service learns of a change without polling
//! ([`changed_from`]): from a watch on `settings.json` (macOS, Linux and
//! Windows) and from this process's own saves ([`settings_changed`]). Where
//! the file cannot be watched, a change made elsewhere applies at the next
//! dial or start.
//!
//! A connection made through the relay moves to a direct path once one
//! answers (the host advertises its addresses after login; `stencil_net`'s
//! `direct`), and the direct address it moved to is remembered beside
//! `known_hosts` ([`super::addresses`]): the next dial to that host, in
//! this process or a later one, tries it first, the relay right behind.
//!
//! The client is made on first use, or ahead of it ([`warm`]) as soon as
//! the app knows it will dial a host through the relay.

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use std::sync::Arc;
use std::{
	path::{Path, PathBuf},
	sync::{
		LazyLock,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

use parking_lot::Mutex;
use stencil_net::{
	Conn, NodeId, PathKind,
	direct::{Candidates, Direct},
	infra::{Infra, ProxyMode},
	punch::{self, Method, PunchConfig, PunchError, Puncher, StunServer},
	relay::{RelayError, RelayIdentity, RelayLink, RelayTarget, Relaying},
	tls,
};
use tokio::sync::watch;
use ureq::http::HeaderValue;

use super::addresses;
use crate::settings::Settings;

/// A client process's relayed endpoint, its link and the runtime they
/// live on.
#[derive(Clone, Debug)]
pub(super) struct Client {
	/// Runs the endpoint's and the link's tasks (and each dial).
	pub runtime: tokio::runtime::Handle,
	/// Its link to the relay.
	pub link:    RelayLink,
	/// Its direct paths: what a relayed connection moves to.
	pub direct:  Direct,
	/// Punches direct paths to hosts before (or beside) the relay.
	pub punch:   Puncher,
	/// The relay and the proxy it is reached through.
	#[cfg_attr(not(desktop), expect(dead_code, reason = "only the desktop doctor reads it"))]
	pub infra:   Infra,
}

#[cfg(desktop)]
impl Client {
	/// The relay's URL.
	pub(super) fn url(&self) -> Option<&url::Url> {
		self.infra.relay.as_ref().map(|target| &target.url)
	}
}

/// Why a host could not be reached through the relay.
#[derive(Debug, thiserror::Error)]
pub(super) enum DialError {
	/// The relay could not route to the host (unreachable relay, the host
	/// not linked to it, an untrusted certificate).
	#[error("{}", stencil_i18n::tr!(
		"daemon.remote_relay.through_relay",
		value_1 = stencil_i18n::Arg::display(&_0),
	))]
	Relay(#[source] RelayError),
	/// QUIC refused to start the connection.
	#[error("{}", stencil_i18n::tr!("daemon.remote_relay.start_connection"))]
	Connect(#[source] noq::ConnectError),
	/// The handshake failed.
	#[error("{}", stencil_i18n::tr!(
		"daemon.remote_relay.connection_through_relay_failed",
		value_1 = stencil_i18n::Arg::display(&_0),
	))]
	Connection(#[source] noq::ConnectionError),
	/// The dial's task ended before it did (the relay's runtime stopped).
	#[error("{}", stencil_i18n::tr!("daemon.remote_relay.relay_s_runtime_stopped"))]
	Stopped,
}

/// The process's client, once made, while the setting allows one.
static CLIENT: Mutex<Option<Client>> = Mutex::new(None);

/// Tern's relay: the node route (`/node`) of the omp relay service (the
/// platform repo's `apps/relay`). Until that route is deployed, a node on
/// the default configuration keeps redialing it quietly in the background.
const RELAY: &str = "https://my.omp.sh";

/// How long changes to the settings have to be quiet before they are acted
/// on: a burst of writes, or a file read half written, counts as what it ends
/// as.
const SETTLE: Duration = Duration::from_millis(300);

/// How long a stopped client waits for its connections' closes to go out.
const CLOSE_WAIT: Duration = Duration::from_secs(1);

/// Sent whenever the settings may have changed ([`settings_changed`]).
static CHANGED: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::Sender::new(()));

/// The folder whose `settings.json` decides, in place of the configuration
/// directory, when the test hook ([`use_settings`]) names one.
static SETTINGS: Mutex<Option<PathBuf>> = Mutex::new(None);

/// [`Settings::relay`](crate::settings::Settings::relay) as the file has it
/// now; a save still queued counts once written ([`settings_changed`]).
pub(super) fn allowed() -> bool {
	let dir = SETTINGS.lock().clone().or_else(crate::settings::config_dir);
	dir.is_none_or(|dir| Settings::saved_relay_in(&dir))
}

/// The relay `--relay value` names: none for `none`.
///
/// # Errors
/// `value` is neither `none` nor a URL.
#[cfg(desktop)]
pub(super) fn named(value: &str) -> Result<Infra, url::ParseError> {
	if value == "none" {
		Ok(Infra::none())
	} else {
		value.parse().map(Infra::relay)
	}
}

/// What an installed service's `--relay value` names, trusting its
/// `--relay-ca` file `ca` for it: one that names nothing usable is no relay.
#[cfg(desktop)]
pub(super) fn of_installed(value: &str, ca: Option<&Path>) -> Infra {
	let mut infra = named(value).unwrap_or_else(|_| Infra::none());
	if let (Some(target), Some(ca)) = (&mut infra.relay, ca) {
		// A file the service cannot use either leaves the relay untrusted.
		target.ca = super::serve::relay_ca(ca).ok();
	}
	infra
}

/// The settings may have changed: this process saved or reloaded them, or
/// their file changed.
pub fn settings_changed() {
	CHANGED.send_replace(());
}

/// Resolves once [`allowed`] settles on something other than `was`, the value
/// the caller's client or service was built from.
pub(super) async fn changed_from(was: bool) {
	// Watched before the value is compared, so no change falls in between.
	let changes = CHANGED.subscribe();
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	let _watch = watch_file(settings_changed);
	settled_from(was, changes).await;
}

/// [`changed_from`], told of changes by `changes` alone.
async fn settled_from(was: bool, mut changes: watch::Receiver<()>) {
	loop {
		if allowed() != was {
			while matches!(tokio::time::timeout(SETTLE, changes.changed()).await, Ok(Ok(()))) {}
			if allowed() != was {
				return;
			}
		}
		// [`CHANGED`] is never dropped.
		if changes.changed().await.is_err() {
			std::future::pending::<()>().await;
		}
	}
}

/// Watches `settings.json`, calling `changed` at each change, until
/// dropped.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn watch_file(changed: impl Fn() + Send + 'static) -> Option<stencil_os::watch::FileWatch> {
	let path = SETTINGS
		.lock()
		.as_ref()
		.map(|dir| dir.join("settings.json"))
		.or_else(crate::settings::file)?;
	let watch = stencil_os::watch::files(SETTLE / 4, move |_| changed())
		.inspect_err(|error| {
			tracing::warn!(
				error = %error,
				"cannot watch the settings: the relay setting applies at the next dial or start"
			);
		})
		.ok()?;
	watch.add(&path);
	Some(watch)
}

/// A window's watch on `settings.json`, whose relay switch it follows.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub struct Switch {
	/// What was read off the window's thread.
	seen:   Arc<Seen>,
	/// The watch.
	_watch: Option<stencil_os::watch::FileWatch>,
}

/// What a [`Switch`]'s reads leave for its window.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[derive(Default)]
struct Seen {
	/// Held from a read to its store, so the newest read is stored last.
	reading: Mutex<()>,
	/// What the file said, until the window takes it, and the switches it
	/// includes ([`crate::settings::relay_turns`] before the read).
	value:   Mutex<Option<(Option<u64>, bool)>>,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl Switch {
	/// Watches the file, reading it at each change and then waking `wake`.
	pub(crate) fn new(wake: stencil_thread::Wake) -> Self {
		let seen = Arc::<Seen>::default();
		let look = {
			let seen = Arc::clone(&seen);
			move || {
				let reading = seen.reading.lock();
				let turns = crate::settings::relay_turns();
				let on = allowed();
				*seen.value.lock() = Some((turns, on));
				drop(reading);
				wake.wake();
			}
		};
		let watch = watch_file(look.clone());
		// Looked at once: the file may have changed since it was loaded.
		if let Err(error) =
			stencil_thread::Builder::new("tern-relay-look", stencil_thread::Qos::User).spawn(look)
		{
			tracing::warn!(error = %error, "cannot read the relay setting");
		}
		Self { seen, _watch: watch }
	}

	/// What the file said, when it was read since the last look. A read that
	/// a switch of this process's own outdates, or that saw the file without
	/// one, is dropped: the switch's write brings the next.
	pub(crate) fn moved(&self) -> Option<bool> {
		let (turns, on) = self.seen.value.lock().take()?;
		(turns.is_some() && turns == crate::settings::relay_turns()).then_some(on)
	}
}

/// Refuses what only the relay can reach (a cloud machine) while the setting
/// is off, before anything is created or resumed. Blocks.
///
/// # Errors
/// What to tell the user.
#[cfg(desktop)]
pub fn cloud_gate() -> Result<(), String> {
	allowed().ok_or_else(|| stencil_i18n::tr!("daemon.remote_relay.cloud_needs_relay").into_owned())
}

/// Asks the process's relay client, if made, to prove its link and refresh
/// its NAT discovery now.
pub(super) fn check() {
	if let Some(client) = CLIENT.try_lock().and_then(|slot| slot.clone()) {
		client.link.check();
		client.punch.refresh();
	}
}

/// Tern's relay ([`RELAY`]), through the environment's proxy: where clients
/// dial hosts by endpoint id and `tern remote serve` links by default.
pub(super) fn default_infra() -> Infra {
	Infra::relay(url::Url::parse(RELAY).expect("a valid relay URL"))
}

/// What the test hook ([`use_relay`]) puts in place of Tern's relay.
static OVERRIDE: Mutex<Option<Infra>> = Mutex::new(None);

/// The STUN servers settings name ([`stun_servers`]): `None` for the
/// built-in ones, nobody when empty.
type StunChoice = Option<Vec<StunServer>>;

/// What the settings last named ([`use_stun_servers`]); `None` before any
/// were taken on.
static STUN_SERVERS: Mutex<Option<StunChoice>> = Mutex::new(None);

/// How long a list of STUN servers rests before it is asked: its names are
/// saved as they are typed, and half a name is no server's.
const TYPED: Duration = Duration::from_secs(2);

/// A thread is making the client ahead of its first use ([`warm`]).
static WARMING: AtomicBool = AtomicBool::new(false);

/// Starts making the process's [`client`] on a thread of its own when
/// `needed` (asked on that thread) says a dial will want it, so the link to
/// the relay is up, or on its way, by the time the dial needs it. Returns
/// at once; does nothing when the client is made, being made, or being
/// warmed already.
pub(super) fn warm(needed: impl FnOnce() -> bool + Send + 'static) {
	// Locked: a dial is making it now.
	if !CLIENT.try_lock().is_some_and(|slot| slot.is_none()) {
		return;
	}
	if WARMING.swap(true, Ordering::AcqRel) {
		return;
	}
	let spawned =
		stencil_thread::Builder::new("tern-relay-warm", stencil_thread::Qos::User).spawn(move || {
			if needed()
				&& let Err(error) = client()
			{
				tracing::debug!(error = %error, "cannot warm the relay client");
			}
			WARMING.store(false, Ordering::Release);
		});
	if spawned.is_err() {
		WARMING.store(false, Ordering::Release);
	}
}

/// The relay this process dials through and how it reaches it: Tern's, or
/// the test hook's; none while the setting is off.
pub(super) fn infra() -> Infra {
	if !allowed() {
		return Infra::none();
	}
	OVERRIDE.lock().clone().unwrap_or_else(default_infra)
}

/// Identifies both Tern dialers and `tern remote serve` on node upgrades.
pub(super) fn user_agent() -> HeaderValue {
	HeaderValue::try_from(format!("Tern/{}", crate::VERSION)).expect("a valid Tern version header")
}

/// The process's client: made on first use (a fresh identity, no server
/// role), on a thread and runtime of its own; later links and reconnects
/// share it. Turning the setting off stops it, closing its connections; the
/// next call once it is on makes another. Blocks until it is bound.
///
/// # Errors
/// When it cannot be made (tried again next time), or no relay is
/// configured or allowed.
pub(super) fn client() -> Result<Client, String> {
	let _span = tracing::debug_span!("relay_client").entered();
	let infra = infra();
	let Some(target) = infra.relay.clone() else {
		return Err(String::from("no relay configured"));
	};
	let mut slot = CLIENT.lock();
	if let Some(client) = &*slot {
		return Ok(client.clone());
	}
	let identity = RelayIdentity::ephemeral().map_err(|e| e.to_string())?;
	let (tx, rx) = flume::bounded(1);
	stencil_thread::Builder::new("tern-relay", stencil_thread::Qos::User)
		.spawn(move || {
			let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.inspect_err(|error| {
					tracing::error!(error = %error, "cannot start the relay runtime");
					let _ = tx.send(Err(error.to_string()));
				})
			else {
				return;
			};
			runtime.block_on(async move {
				let relaying = Relaying {
					identity,
					target,
					proxy: infra.proxy.clone(),
					user_agent: Some(user_agent()),
				};
				let bound = match bind(relaying) {
					Ok(bound) => bound,
					Err(error) => {
						tracing::warn!(error = %error, "cannot start the relay client");
						let _ = tx.send(Err(error));
						return;
					},
				};
				let (punch::Bound { endpoint, direct, punch, .. }, link) = bound;
				tracing::info!("relay client started");
				let _ = tx.send(Ok(Client {
					runtime: tokio::runtime::Handle::current(),
					link: link.clone(),
					direct,
					punch: punch.clone(),
					infra,
				}));
				changed_from(true).await;
				// The link goes first, so nothing more is said to the relay.
				// The slot is this client's: only its thread empties it.
				*CLIENT.lock() = None;
				link.stop();
				punch.stop();
				// The connections made here close, and their links reconnect by
				// their direct ways.
				tracing::info!("relay client stopped: the relay is off");
				endpoint.close(noq::VarInt::from_u32(0), b"relay off");
				let _ = tokio::time::timeout(CLOSE_WAIT, endpoint.wait_idle()).await;
			});
		})
		.map_err(|e| e.to_string())?;
	let client = rx
		.recv()
		.map_err(|_| String::from("the relay thread stopped"))??;
	*slot = Some(client.clone());
	Ok(client)
}

/// How the client finds addresses to punch from. Beside the test hook's
/// relay it asks no public STUN server: whether two processes of one machine
/// then seem to share a network depends on the NAT the tests run behind.
fn punch_config() -> PunchConfig {
	let stun_servers = if OVERRIDE.lock().is_some() {
		Some(Vec::new())
	} else {
		let taken = STUN_SERVERS.lock().clone();
		taken.unwrap_or_else(|| stun_servers(&Settings::load()))
	};
	PunchConfig { stun_servers, ..PunchConfig::for_client() }
}

/// The servers [`Settings::stun_servers`] names: `None` for the built-in
/// ones. Entries that name none are left out, so a list of mistakes asks
/// nobody.
pub(super) fn stun_servers(settings: &Settings) -> StunChoice {
	settings.stun_servers.as_ref().map(|servers| {
		servers
			.iter()
			.filter_map(|server| {
				server
					.parse()
					.inspect_err(|error| tracing::debug!(%error, "STUN server left out"))
					.ok()
			})
			.collect()
	})
}

/// Has the process's relay client, if made, ask the STUN servers `settings`
/// name from now on: at once when that is nobody or the built-in ones, else
/// once the list has rested ([`TYPED`]).
pub fn use_stun_servers(settings: &Settings) {
	let servers = stun_servers(settings);
	if STUN_SERVERS.lock().replace(servers.clone()).as_ref() == Some(&servers)
		|| OVERRIDE.lock().is_some()
	{
		return;
	}
	let Some(client) = CLIENT.lock().clone() else {
		return;
	};
	let punch = client.punch.clone();
	client.runtime.spawn(async move {
		if servers.as_ref().is_some_and(|servers| !servers.is_empty()) {
			tokio::time::sleep(TYPED).await;
		}
		// A later change has its own turn.
		if STUN_SERVERS.lock().as_ref() == Some(&servers) {
			punch.set_stun_servers(servers);
		}
	});
}

/// An endpoint on a fresh port of every address (IPv6 dual-stack, IPv4
/// when that fails), linked to the relay `relaying` names, its direct paths
/// advertising this host's addresses.
fn bind(relaying: Relaying) -> Result<(punch::Bound, RelayLink), String> {
	let socket = stencil_net::live::bind_dual_stack_udp(0).map_err(|e| e.to_string())?;
	let bound = punch::bind(
		socket,
		tls::endpoint_config(),
		None,
		Some(relaying),
		Candidates::Interfaces,
		punch_config(),
	)
	.map_err(|e| e.to_string())?;
	let link = bound
		.link
		.clone()
		.ok_or_else(|| String::from("no relay link"))?;
	Ok((bound, link))
}

/// Connects `client` to the host whose endpoint id is `id` with `config`
/// (which pins the host's key), on the client's runtime: asks the relay for
/// a route to the host and starts the QUIC handshake through it at once,
/// the route's refusal (no such host linked, the link down, no route
/// within `timeout`) ending it. The connection moves to a direct path once
/// one answers, and its moves are logged and remembered in `memo`
/// ([`addresses`]). With the connection: when the link was up and the
/// route asked for, `None` when the link was up already.
///
/// # Errors
/// Which part of the way failed.
pub(super) async fn connect(
	client: &Client,
	id: NodeId,
	config: noq::ClientConfig,
	timeout: Duration,
	memo: PathBuf,
) -> Result<(Conn, Option<std::time::Instant>), DialError> {
	let (punch, direct) = (client.punch.clone(), client.direct.clone());
	client
		.runtime
		.spawn(async move {
			let punched = punch.connect(id, config, "tern", timeout).await.map_err(|error| match error {
				PunchError::Relay(e) => DialError::Relay(e),
				PunchError::Connect(e) => DialError::Connect(e),
				PunchError::Connection(e) => DialError::Connection(e),
				PunchError::Timeout(d) => DialError::Relay(RelayError::Timeout(d)),
				PunchError::Seal(_) | PunchError::Exhausted(_) => DialError::Relay(RelayError::Timeout(timeout)),
			})?;
			let method = punched.method;
			let relay_up = punched.relay_up;
			let conn = punched.into_conn(&direct);
			if method == Method::Relay {
				follow(id, &conn, memo);
			} else {
				let addr = conn.active().addr;
				tracing::info!(host = %id, method = %method, addr = ?addr, "remote connection punched directly");
				if let Some(addr) = addr {
					addresses::remember_in_background(&memo, id, addr);
				}
			}
			Ok((conn, relay_up))
		})
		.await
		.unwrap_or(Err(DialError::Stopped))
}

/// Logs each move of `conn` (to host `id`) between paths, as its
/// [`Conn::path`] reports it, and remembers the direct address it moves
/// to in `memo`. Ends with the connection.
fn follow(id: NodeId, conn: &Conn, memo: PathBuf) {
	let mut changes = conn.path_changes();
	tokio::spawn(async move {
		while changes.changed().await.is_ok() {
			let active = *changes.borrow_and_update();
			match (active.kind, active.addr) {
				(PathKind::Direct, Some(addr)) => {
					addresses::remember_in_background(&memo, id, addr);
					let rtt = active.rtt.map(|rtt| rtt.as_millis());
					tracing::info!(host = %id, %addr, rtt_ms = ?rtt, "remote connection now direct");
				},
				(PathKind::Direct, None) => tracing::info!(host = %id, "remote connection now direct"),
				(PathKind::Relayed, _) => {
					tracing::info!(host = %id, "remote connection back on the relay");
				},
			}
		}
	});
}

/// Test hook, not part of the interface: this process reads
/// [`Settings::relay`](crate::settings::Settings::relay) from
/// `settings.json` in `dir`, not from the user's configuration directory.
#[doc(hidden)]
pub fn use_settings(dir: &Path) {
	*SETTINGS.lock() = Some(dir.to_path_buf());
}

/// Test hook, not part of the interface: this process dials through the
/// relay at `url` in place of Stencil's, trusting `ca` (a DER certificate,
/// a test relay's self-signed one) for it when given, reached through the
/// environment's proxy. Call it before the first connection by endpoint
/// id.
///
/// # Errors
/// When `url` is not a URL.
#[doc(hidden)]
pub fn use_relay(url: &str, ca: Option<&[u8]>) -> Result<(), String> {
	let url = url::Url::parse(url).map_err(|e| format!("{url}: {e}"))?;
	let ca = ca.map(|der| rustls::pki_types::CertificateDer::from(der.to_vec()));
	let infra = Infra { relay: Some(RelayTarget { url, ca }), proxy: ProxyMode::Environment };
	*OVERRIDE.lock() = Some(infra);
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Told of changes by this process alone (no file watch), a client or
	/// service acts on what the setting settles at: not at all for a switch
	/// turned back at once.
	#[test]
	fn a_change_is_acted_on_once_it_settles() {
		let dir = tempfile::tempdir().expect("tmp");
		use_settings(dir.path());
		let set = |on: bool| {
			std::fs::write(dir.path().join("settings.json"), format!(r#"{{"relay":{on}}}"#))
				.expect("settings");
			settings_changed();
		};
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.expect("runtime");
		runtime.block_on(async {
			let mut changed = std::pin::pin!(settled_from(true, CHANGED.subscribe()));
			set(false);
			set(true);
			let early = tokio::time::timeout(SETTLE * 3, &mut changed).await;
			assert!(early.is_err(), "it ended where it began");
			set(false);
			tokio::time::timeout(Duration::from_secs(10), changed)
				.await
				.expect("off for good");
		});
	}
}
