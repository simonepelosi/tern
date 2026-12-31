//! The client process's way through the relay: one endpoint linked to the
//! relay with a throwaway identity, shared by all its links ([`client`]),
//! on a thread and runtime of its own that outlive any one link; and
//! dialing a host by its endpoint id over it ([`connect`]).
//!
//! It uses Tern's relay ([`default_infra`]) unless a test hook
//! ([`use_relay`]) says otherwise.
//!
//! A connection made through the relay moves to a direct path once one
//! answers (the host advertises its addresses after login; `stencil_net`'s
//! `direct`), and the direct address it moved to is remembered beside
//! `known_hosts` ([`super::addresses`]): the next dial to that host, in
//! this process or a later one, tries it first, the relay right behind.
//!
//! The client is made on first use, or ahead of it ([`warm`]) as soon as
//! the app knows it will dial a host through the relay.

use std::{
	path::PathBuf,
	sync::atomic::{AtomicBool, Ordering},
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

/// The process's client, once made.
static CLIENT: Mutex<Option<Client>> = Mutex::new(None);

/// Tern's relay: the node route (`/node`) of the omp relay service (the
/// platform repo's `apps/relay`). Until that route is deployed, a node on
/// the default configuration keeps redialing it quietly in the background.
const RELAY: &str = "https://my.omp.sh";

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
/// the test hook's.
pub(super) fn infra() -> Infra {
	OVERRIDE.lock().clone().unwrap_or_else(default_infra)
}

/// Identifies both Tern dialers and `tern remote serve` on node upgrades.
pub(super) fn user_agent() -> HeaderValue {
	HeaderValue::try_from(format!("Tern/{}", crate::VERSION)).expect("a valid Tern version header")
}

/// The process's client: made on first use (a fresh identity, no server
/// role), on a thread and runtime of its own; later links and reconnects
/// share it. Blocks until it is bound.
///
/// # Errors
/// When it cannot be made (tried again next time), or no relay is
/// configured.
pub(super) fn client() -> Result<Client, String> {
	let _span = tracing::debug_span!("relay_client").entered();
	let mut slot = CLIENT.lock();
	if let Some(client) = &*slot {
		return Ok(client.clone());
	}
	let infra = infra();
	let Some(target) = infra.relay.clone() else {
		return Err(String::from("no relay configured"));
	};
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
				let made = bind(relaying).map(|(link, direct, punch)| Client {
					runtime: tokio::runtime::Handle::current(),
					link,
					direct,
					punch,
					infra,
				});
				match &made {
					Ok(_) => tracing::info!("relay client started"),
					Err(error) => tracing::warn!(error = %error, "cannot start the relay client"),
				}
				let serving = made.is_ok();
				let _ = tx.send(made);
				if serving {
					std::future::pending::<()>().await;
				}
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
fn bind(relaying: Relaying) -> Result<(RelayLink, Direct, Puncher), String> {
	let socket = stencil_net::live::bind_dual_stack_udp(0).map_err(|e| e.to_string())?;
	let punch::Bound { link, direct, punch, .. } = punch::bind(
		socket,
		tls::endpoint_config(),
		None,
		Some(relaying),
		Candidates::Interfaces,
		punch_config(),
	)
	.map_err(|e| e.to_string())?;
	let link = link.ok_or_else(|| String::from("no relay link"))?;
	Ok((link, direct, punch))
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
