//! TLS for the QUIC transport: a node's self-signed certificate
//! ([`NodeKey`](crate::NodeKey)), the client's pinning verifier, the
//! transport settings both sides share ([`TlsOpts`]), and the exporter a
//! proof binds to.
//!
//! Clients pin the SHA-256 of the certificate's `SubjectPublicKeyInfo`,
//! shown as `SHA256:<base64>` ([`fingerprint`]); for a node's key that
//! follows from the node's id
//! ([`NodeId::fingerprint`](crate::NodeId::fingerprint)), so pinning one pins
//! the other.
//!
//! A node's handshake signature is a hybrid one (Ed448 and ML-DSA-44, TLS
//! scheme `0xfe48`, private use), which these verifiers check themselves
//! (rustls' provider cannot) and advertise first. A node offered it
//! presents its hybrid certificate; a peer from before the hybrid keys,
//! which does not offer it, gets the node's legacy Ed25519 certificate
//! while legacy keys are accepted ([`TlsOpts::legacy_until`]). A hybrid
//! certificate may carry an alias: the legacy Ed25519 key vouching for
//! the hybrid one, which a pin of the legacy key accepts before the
//! cutoff ([`Presented::alias`]).
//!
//! The key exchange is X25519MLKEM768 ([`stencil_tls::provider`]), so what
//! is recorded today stays unreadable to a later quantum computer, and
//! X25519 with a peer from before it ([`Conn::key_exchange`]). The client's
//! hello carries a share of each and takes two datagrams, which may arrive
//! apart, out of order or one without the other.
//!
//! QUIC lets a server answer an unproven address with three times what it
//! heard. Two datagrams allow a hybrid node's whole flight (about 6 KB), so
//! a full handshake takes one round trip; a client from before the key
//! exchange sends one datagram, and its full handshake takes two.

use std::{fmt, io, sync::Arc, time::Duration};

#[cfg(feature = "server")]
use noq::AckFrequencyConfig;
#[cfg(feature = "server")]
use noq::crypto::rustls::QuicServerConfig;
use noq::{
	IdleTimeout, MtuDiscoveryConfig, TransportConfig, VarInt, crypto::rustls::QuicClientConfig,
};
use parking_lot::Mutex;
use rustls::{
	DigitallySignedStruct, NamedGroup, SignatureScheme,
	client::{
		ClientSessionMemoryCache, ClientSessionStore, Resumption, Tls12ClientSessionValue,
		Tls13ClientSessionValue,
		danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
	},
	crypto::CryptoProvider,
	pki_types::{CertificateDer, ServerName, UnixTime},
	server::ParsedCertificate,
};
#[cfg(feature = "server")]
use rustls::{
	DistinguishedName, SignatureAlgorithm,
	client::ResolvesClientCert,
	pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer, SubjectPublicKeyInfoDer},
	server::{
		ClientHello, ResolvesServerCert, ServerSessionMemoryCache, StoresServerSessions,
		danger::{ClientCertVerified, ClientCertVerifier},
	},
	sign::{CertifiedKey, Signer, SigningKey},
};
use sha2::{Digest as _, Sha256};
use stencil_encoding::base64::{Engine as _, STANDARD_NO_PAD};
use stencil_i18n::tr;
use stencil_tls::provider;

use crate::{Conn, NodeId, ProofDomain, hybrid, id::ED25519_SPKI};
#[cfg(feature = "server")]
use crate::{NodeKey, hybrid::HybridKey};

/// How often an idle connection says it is alive (keeps NAT bindings, and
/// gives the client something to hear every second, so silence means a
/// stalled path: see [`live`](crate::live)).
pub const KEEP_ALIVE: Duration = Duration::from_secs(1);
/// Relaxed keep-alive interval on idle or backgrounded mobile links.
///
/// Lets cellular and Wi-Fi radios enter sleep states instead of transmitting
/// every second, while staying well under the 10–30 s idle timeout and
/// standard 30–60 s NAT bindings.
pub const POWER_SAVE_KEEP_ALIVE: Duration = Duration::from_secs(5);
/// The QUIC datagrams a connection buffers for its application
/// ([`crate::direct`]'s candidates datagrams).
const DATAGRAM_BUFFER: usize = 4096;
/// The congestion window a connection starts with, in bytes.
///
/// Big enough
/// that a welcome with several panes' screens goes out in the first round
/// trip instead of trickling out at slow start's pace (the default is
/// about 14 KB). Only the host sends that much at once.
pub const INITIAL_WINDOW: u64 = 64 * 1024;
/// The range a reconnect's first round-trip guess is clamped to.
///
/// The RTT the link last measured ([`client_transport`]): QUIC retries a lost
/// handshake packet after about three of them, so a known short RTT
/// retries in tens of milliseconds rather than after a second. The top is
/// noq's own default guess, for links that measured worse.
pub const INITIAL_RTT: std::ops::RangeInclusive<Duration> =
	Duration::from_millis(10)..=Duration::from_millis(333);
/// Maximum UDP payload for a 1280-byte IP MTU, including IPv6 and UDP headers.
pub const DEFAULT_UDP_PAYLOAD: u16 = 1232;

/// The settings every endpoint binds with.
///
/// They tell its peers to send it no datagram larger than
/// [`DEFAULT_UDP_PAYLOAD`], so a peer that would probe further (a build from
/// before the bound) still fits a 1280-byte network such as a tailnet;
/// [`transport`] bounds our own sends.
pub fn endpoint_config() -> noq::EndpointConfig {
	let mut config = noq::EndpointConfig::default();
	config
		.max_udp_payload_size(DEFAULT_UDP_PAYLOAD)
		.expect("a 1280-byte network's payload is a valid QUIC datagram size");
	config
}

/// How many ack-eliciting packets a node asks its peer to take per ACK it
/// sends back; QUIC's default is two.
///
/// Every ACK is a datagram the receiver sends and the sender takes in: at a
/// gigabit and a 1452-byte MTU (about 80,000 datagrams a second) one ACK per
/// two packets costs a receiver without UDP receive offload (macOS reads one
/// datagram per system call) one send per two receives, and the sender as many
/// receives. Fewer ACKs leave both more time for the data.
pub const ACK_EVERY: u32 = 10;
/// The longest a node's peer holds an ACK back.
///
/// It applies while fewer than [`ACK_EVERY`] packets came in: noq's timer
/// granularity, the shortest noq peers accept, so the tail of a burst is
/// acknowledged within a millisecond.
pub const ACK_DELAY: Duration = Duration::from_millis(1);
/// How many later packets a node's packet may fall behind before it is
/// called lost; QUIC's default is three.
///
/// Far above what
/// reordering causes, so [`REORDER_TIME`] alone decides, as with Linux
/// TCP's RACK. A Linux sender with a transmit queue per CPU (XPS) and an
/// unconnected UDP socket puts consecutive sends on whichever queue its
/// thread's CPU owns, so they overtake each other by up to a queue's
/// backlog: from such a host to a Mac over a routed gigabit LAN, at QUIC's
/// default of three, 12–13 % of packets were declared lost, two thirds of the
/// congestion events turned out spurious, and every "lost" packet was
/// sent again, capping the transfer near 800 Mbit/s.
pub const REORDER_PACKETS: u32 = 1000;
/// How long, in round trips since it was sent, a node's packet may stay
/// unacknowledged behind acknowledged later ones before it is called lost;
/// QUIC's default is 9/8.
///
/// Two tolerates
/// reordering by up to a round trip, which covers a queue's backlog (its
/// delay is part of the round trip), and is Linux RACK's widest window. A
/// packet really lost is resent at most two round trips after it left.
pub const REORDER_TIME: f32 = 2.0;

/// The QUIC and TLS settings an application fixes for its connections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsOpts {
	/// The ALPN protocols offered (client) or accepted (server).
	pub alpns:           Vec<&'static [u8]>,
	/// How long a silent connection lives.
	pub idle:            Duration,
	/// How many bidirectional streams a client may open at once toward a
	/// server.
	pub bidi:            u32,
	/// How many unidirectional streams a client may open at once toward a
	/// server.
	pub uni:             u32,
	/// Whether 0-RTT is accepted (server) and sent (client): only for a
	/// protocol whose first flight is safe to replay.
	pub early_data:      bool,
	/// Whether a server asks its clients for a node certificate
	/// ([`ClientAuth`]); clients ignore it.
	pub client_auth:     ClientAuth,
	/// The largest UDP payload path MTU discovery probes for
	/// ([`DEFAULT_UDP_PAYLOAD`] for a 1280-byte IP MTU).
	pub max_udp_payload: u16,
	/// The congestion controller the connections run.
	pub congestion:      Congestion,
	/// Until when (seconds since the Unix epoch) legacy Ed25519 node keys
	/// and the aliases by which they vouch for hybrid keys are accepted,
	/// presented and offered: [`crate::LEGACY_UNTIL`], except in tests
	/// (`0`: already past; `u64::MAX`: never).
	pub legacy_until:    u64,
}

/// The congestion controller a connection runs, starting at
/// [`INITIAL_WINDOW`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Congestion {
	/// Cubic, QUIC's default: grows its window until packets are lost, so
	/// it fills whatever queue sits before the bottleneck. The node
	/// runtime's, for bulk transfers between nodes.
	#[default]
	Cubic,
	/// `BBRv3`: paces at the bottleneck bandwidth it measures and keeps
	/// about a round trip's worth in flight, so queues on the path (a
	/// relay's, a cellular link's) stay short and an interactive packet
	/// does not wait behind bulk. noq marks it experimental. The
	/// embedding daemon's remote sessions'.
	Bbr3,
}

impl Congestion {
	/// The controller's factory, as noq's transport takes it.
	pub fn factory(self) -> Arc<dyn noq::congestion::ControllerFactory + Send + Sync> {
		match self {
			Self::Cubic => congestion(),
			Self::Bbr3 => {
				let mut bbr = noq::congestion::Bbr3Config::default();
				bbr.initial_window(INITIAL_WINDOW);
				Arc::new(bbr)
			},
		}
	}
}

/// Whether a server asks the client for a certificate.
///
/// The embedding
/// daemon's remote sessions pass `Off` (the client proves itself inside
/// the connection), the node runtime `Optional` (a direct peer's
/// certificate names its node; the runtime closes conns without one).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClientAuth {
	/// No certificate is asked for.
	Off,
	/// A certificate is asked for; a client may present none.
	Optional,
	/// A client without a certificate fails the handshake.
	Required,
}

/// `SHA256:<base64>` of a `SubjectPublicKeyInfo`.
pub fn fingerprint(spki: &[u8]) -> String {
	format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(spki)))
}

/// The node whose key `spki` (a DER `SubjectPublicKeyInfo`) is: a hybrid
/// key's (by its algorithm and length; a handshake signature proves the
/// rest) or an Ed25519 key's; `None` for any other key.
pub(crate) fn node_key(spki: &[u8]) -> Option<NodeId> {
	if hybrid::is_spki(spki) {
		return Some(hybrid::id(spki));
	}
	spki
		.strip_prefix(&ED25519_SPKI[..])?
		.as_array()
		.copied()
		.map(NodeId::Ed25519)
}

/// The node whose key certificate `der` carries ([`node_key`]).
pub(crate) fn cert_node(der: &CertificateDer<'_>) -> Option<NodeId> {
	let cert = ParsedCertificate::try_from(der).ok()?;
	node_key(cert.subject_public_key_info().as_ref())
}

/// The legacy node that vouches for hybrid `node` in its certificate `der`
/// (a valid alias), while legacy keys are accepted (`legacy`).
pub(crate) fn cert_alias(der: &[u8], node: NodeId, legacy: bool) -> Option<NodeId> {
	match node {
		NodeId::Hybrid(digest) if legacy => hybrid::cert_alias(der, &digest),
		_ => None,
	}
}

/// A legacy cutoff and the clock it is read against: every cutoff decision
/// of a TLS configuration (the certificate presented, the keys and aliases
/// accepted, the sessions resumed) asks it.
#[derive(Clone)]
pub(crate) struct Cutoff {
	/// Until when (seconds since the Unix epoch) legacy keys are accepted.
	until: u64,
	/// Seconds since the Unix epoch, now.
	now:   Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl Cutoff {
	/// The cutoff `until` on the system clock.
	pub(crate) fn system(until: u64) -> Self {
		Self { until, now: Arc::new(crate::unix_now) }
	}

	/// The cutoff `until` on the clock `now`: a test's.
	#[cfg(test)]
	pub(crate) fn on(until: u64, now: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
		Self { until, now }
	}

	/// Whether legacy keys and aliases are still accepted.
	pub(crate) fn legacy(&self) -> bool {
		(self.now)() < self.until
	}
}

impl fmt::Debug for Cutoff {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Cutoff")
			.field("until", &self.until)
			.finish_non_exhaustive()
	}
}

/// What a server presented in its handshake, as the client's verifier
/// found it ([`client_config`], [`probe_config`]).
///
/// Diagnostic only: it is filled in as soon as the certificate arrives,
/// before the handshake signature is checked, so also for a handshake that
/// then fails (a refused or unpinned key, a forged signature). Show it in
/// an error; pin or re-pin from it only once the connection succeeded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Presented {
	/// `SHA256:<base64>` of its certificate's key.
	pub fingerprint: String,
	/// The node that key is (hybrid, or a legacy Ed25519 one); `None` for
	/// another kind of key.
	pub node:        Option<NodeId>,
	/// The legacy Ed25519 node that vouches for the hybrid key in its
	/// certificate (a valid alias), while legacy keys are accepted: the
	/// node a pin from before the hybrid keys names, so the caller re-pins
	/// to [`Presented::node`] once the connection succeeded.
	pub alias:       Option<NodeId>,
}

impl Presented {
	/// What certificate `der` (`cert`, parsed) presents, aliases counting
	/// while `legacy`.
	fn of(der: &CertificateDer<'_>, cert: &ParsedCertificate<'_>, legacy: bool) -> Self {
		let spki = cert.subject_public_key_info();
		let node = node_key(spki.as_ref());
		Self {
			fingerprint: fingerprint(spki.as_ref()),
			node,
			alias: node.and_then(|node| cert_alias(der, node, legacy)),
		}
	}
}

/// What a client accepts of a server ([`Pinned`]).
#[derive(Debug)]
enum Trust {
	/// Any key (a probe, or a node's dial without an expectation).
	Any,
	/// Keys of these fingerprints, or hybrid keys their aliases vouch for
	/// (pins).
	Fingerprints(Vec<String>),
	/// This node's key: a hybrid id's key, or an Ed25519 id's, or a hybrid
	/// key that id vouches for as its alias (a node's dial).
	Node(NodeId),
}

impl Trust {
	/// Whether `presented` is trusted.
	fn admits(&self, presented: &Presented) -> bool {
		match self {
			Self::Any => true,
			Self::Fingerprints(trusted) => {
				trusted.contains(&presented.fingerprint)
					|| presented
						.alias
						.is_some_and(|alias| trusted.contains(&alias.fingerprint()))
			},
			Self::Node(expect) => {
				presented.node == Some(*expect)
					|| (expect.kind() == crate::NodeIdKind::Ed25519 && presented.alias == Some(*expect))
			},
		}
	}
}

/// How many sessions a client or server keeps for resumption (rustls'
/// default).
const SESSIONS: usize = 256;

/// Resumption state under a cutoff: what was stored while legacy keys were
/// accepted is dropped, all at once, the first time it is used after the
/// cutoff. A session proven under the legacy rules (an Ed25519 key, an
/// alias) is resumed without its certificate being checked again, so none
/// made before the cutoff is resumed after it.
struct Sessions<S: ?Sized> {
	/// The cutoff.
	cutoff: Cutoff,
	/// A fresh store.
	fresh:  fn() -> Arc<S>,
	/// Whether the store was made before the cutoff, and the store.
	store:  Mutex<(bool, Arc<S>)>,
}

impl<S: ?Sized> Sessions<S> {
	/// Sessions under `cutoff`, kept in stores `fresh` makes.
	fn new(cutoff: Cutoff, fresh: fn() -> Arc<S>) -> Self {
		let store = Mutex::new((cutoff.legacy(), fresh()));
		Self { cutoff, fresh, store }
	}

	/// The store to use now: a fresh one once the cutoff passed, if the
	/// current one was made before it.
	fn current(&self) -> Arc<S> {
		let mut store = self.store.lock();
		if store.0 && !self.cutoff.legacy() {
			*store = (false, (self.fresh)());
		}
		Arc::clone(&store.1)
	}
}

impl<S: ?Sized> fmt::Debug for Sessions<S> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Sessions")
			.field("cutoff", &self.cutoff)
			.finish_non_exhaustive()
	}
}

/// A client's session store under `cutoff` ([`Sessions`]).
fn client_sessions(cutoff: Cutoff) -> Arc<Sessions<dyn ClientSessionStore>> {
	Arc::new(Sessions::new(cutoff, || -> Arc<dyn ClientSessionStore> {
		Arc::new(ClientSessionMemoryCache::new(SESSIONS))
	}))
}

impl ClientSessionStore for Sessions<dyn ClientSessionStore> {
	/// Not kept: every hello offers the hybrid key exchange with X25519
	/// beside it, which costs an older server no round trip. The hint would
	/// offer X25519 alone to a server that took it once, and cost the server
	/// a round trip once it is updated.
	fn set_kx_hint(&self, _server_name: ServerName<'static>, _group: NamedGroup) {}

	fn kx_hint(&self, _server_name: &ServerName<'_>) -> Option<NamedGroup> {
		None
	}

	fn set_tls12_session(&self, server_name: ServerName<'static>, value: Tls12ClientSessionValue) {
		self.current().set_tls12_session(server_name, value);
	}

	fn tls12_session(&self, server_name: &ServerName<'_>) -> Option<Tls12ClientSessionValue> {
		self.current().tls12_session(server_name)
	}

	fn remove_tls12_session(&self, server_name: &ServerName<'static>) {
		self.current().remove_tls12_session(server_name);
	}

	fn insert_tls13_ticket(&self, server_name: ServerName<'static>, value: Tls13ClientSessionValue) {
		self.current().insert_tls13_ticket(server_name, value);
	}

	fn take_tls13_ticket(
		&self,
		server_name: &ServerName<'static>,
	) -> Option<Tls13ClientSessionValue> {
		self.current().take_tls13_ticket(server_name)
	}
}

/// A server's session storage under `cutoff` ([`Sessions`]).
#[cfg(feature = "server")]
fn server_sessions(cutoff: Cutoff) -> Arc<Sessions<dyn StoresServerSessions>> {
	Arc::new(Sessions::new(cutoff, || -> Arc<dyn StoresServerSessions> {
		ServerSessionMemoryCache::new(SESSIONS)
	}))
}

#[cfg(feature = "server")]
impl StoresServerSessions for Sessions<dyn StoresServerSessions> {
	fn put(&self, key: Vec<u8>, value: Vec<u8>) -> bool {
		self.current().put(key, value)
	}

	fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
		self.current().get(key)
	}

	fn take(&self, key: &[u8]) -> Option<Vec<u8>> {
		self.current().take(key)
	}

	fn can_cache(&self) -> bool {
		self.current().can_cache()
	}
}

/// `opts`'s ALPNs as rustls takes them.
fn alpns(opts: &TlsOpts) -> Vec<Vec<u8>> {
	opts.alpns.iter().map(|alpn| alpn.to_vec()).collect()
}

/// Transport settings: keep-alives, the idle timeout that declares a path
/// dead, `opts`' congestion controller ([`TlsOpts::congestion`]) and MTU
/// bound, stream limits (`uni`: how many streams the peer may open toward
/// us at once; `opts`' for a server, [`client_settings`]' for a client),
/// and the paths a connection may add beside its handshake's
/// ([`crate::direct`]: multipath and n0's NAT traversal, negotiated, so a
/// peer without them keeps one path).
pub(crate) fn transport(opts: &TlsOpts, bidi: u32, uni: u32) -> TransportConfig {
	let mut config = TransportConfig::default();
	let mut mtu = MtuDiscoveryConfig::default();
	mtu.upper_bound(opts.max_udp_payload);
	config.mtu_discovery_config(Some(mtu));
	// Use per-path default keep-alive rather than a fixed connection-wide
	// interval so callers can relax/tighten keep-alive dynamically at runtime
	// (`Conn::set_keep_alive_interval`, e.g. on mobile battery/idle) without
	// rebuilding the connection.
	config.default_path_keep_alive_interval(Some(KEEP_ALIVE));
	config.max_concurrent_multipath_paths(crate::direct::MAX_PATHS);
	config.max_remote_nat_traversal_addresses(
		u8::try_from(crate::direct::MAX_CANDIDATES).unwrap_or(u8::MAX),
	);
	// Datagrams carry only a dialer's direct candidates (a few hundred
	// bytes), which the acceptor reads now and then.
	config.datagram_receive_buffer_size(Some(DATAGRAM_BUFFER));
	config.congestion_controller_factory(opts.congestion.factory());
	config.max_idle_timeout(IdleTimeout::try_from(opts.idle).ok());
	config.max_concurrent_bidi_streams(VarInt::from_u32(bidi));
	config.max_concurrent_uni_streams(VarInt::from_u32(uni));
	config
}

/// The client's transport settings for `opts` ([`transport`]), its first
/// round trip guessed at `rtt` (clamped to [`INITIAL_RTT`]) when the link
/// measured one before, else at noq's default.
pub fn client_transport(opts: &TlsOpts, rtt: Option<Duration>) -> Arc<TransportConfig> {
	Arc::new(client_settings(opts, rtt))
}

/// [`client_transport`]'s settings, before they are shared: for the node
/// dialer, which tunes them [`for_nodes`].
fn client_settings(opts: &TlsOpts, rtt: Option<Duration>) -> TransportConfig {
	let mut config = transport(opts, 0, 1 << 16);
	if let Some(rtt) = rtt {
		config.initial_rtt(rtt.clamp(*INITIAL_RTT.start(), *INITIAL_RTT.end()));
	}
	config
}

/// `config` as node transports have it, server and dialer alike.
///
/// Loss is
/// detected by time, tolerant of reordering ([`REORDER_PACKETS`],
/// [`REORDER_TIME`]), and the peer is asked (QUIC ACK frequency extension,
/// which noq peers support) for an ACK per [`ACK_EVERY`] packets or after
/// [`ACK_DELAY`], and for no immediate ACK on a packet out of order short
/// of what the loss detection counts (the extension's reordering threshold
/// is the packet threshold less one), so reordering does not multiply
/// ACKs either.
#[cfg(feature = "server")]
pub(crate) fn for_nodes(config: &mut TransportConfig) {
	config.packet_threshold(REORDER_PACKETS);
	config.time_threshold(REORDER_TIME);
	let mut acks = AckFrequencyConfig::default();
	acks.ack_eliciting_threshold(VarInt::from_u32(ACK_EVERY - 1));
	acks.max_ack_delay(Some(ACK_DELAY));
	acks.reordering_threshold(VarInt::from_u32(REORDER_PACKETS - 1));
	config.ack_frequency_config(Some(acks));
}

/// Cubic (QUIC's default) starting at [`INITIAL_WINDOW`]:
/// [`Congestion::Cubic`].
fn congestion() -> Arc<noq::congestion::CubicConfig> {
	let mut cubic = noq::congestion::CubicConfig::default();
	cubic.initial_window(INITIAL_WINDOW);
	Arc::new(cubic)
}

/// The server's QUIC settings.
///
/// Its certificates (the hybrid one when the client offers
/// its scheme, carrying its legacy key's alias before the cutoff; else the
/// legacy Ed25519 one while `opts` accepts it), TLS 1.3 only, 0-RTT
/// accepted (the handshake's first flight carries only the client's hello;
/// nothing acts on it before the exporter-bound proof) when
/// [`TlsOpts::early_data`] says, the ALPNs and stream credit of `opts`.
/// Sessions stored before the cutoff are not resumed after it.
///
/// # Errors
/// When rustls rejects the key.
#[cfg(feature = "server")]
pub fn server_config(host: &NodeKey, opts: &TlsOpts) -> io::Result<noq::ServerConfig> {
	server_config_on(host, opts, &Cutoff::system(opts.legacy_until), provider())
}

/// [`server_config`] under `cutoff`, with `provider`'s key exchanges.
#[cfg(feature = "server")]
fn server_config_on(
	host: &NodeKey,
	opts: &TlsOpts,
	cutoff: &Cutoff,
	provider: Arc<CryptoProvider>,
) -> io::Result<noq::ServerConfig> {
	let tls_error = |e: rustls::Error| io::Error::other(e.to_string());
	let certs = NodeCerts::of(host, cutoff.clone(), &provider).map_err(tls_error)?;
	let builder = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
		.with_protocol_versions(&[&rustls::version::TLS13])
		.map_err(tls_error)?;
	let builder = match opts.client_auth {
		ClientAuth::Off => builder.with_no_client_auth(),
		ClientAuth::Optional | ClientAuth::Required => {
			builder.with_client_cert_verifier(Arc::new(NodeCertVerifier {
				mandatory: opts.client_auth == ClientAuth::Required,
				cutoff: cutoff.clone(),
				provider,
			}))
		},
	};
	let mut tls = builder.with_cert_resolver(Arc::new(certs));
	tls.session_storage = server_sessions(cutoff.clone());
	tls.alpn_protocols = alpns(opts);
	tls.max_early_data_size = if opts.early_data { u32::MAX } else { 0 };
	let quic = QuicServerConfig::try_from(tls).map_err(|e| io::Error::other(e.to_string()))?;
	let mut config = noq::ServerConfig::with_crypto(Arc::new(quic));
	let mut server_transport = transport(opts, opts.bidi, opts.uni);
	// Only the dialing client sends keep-alives; the accepting server answers
	// them with ACKs and lets mobile clients relax their radio cadence without
	// server-side 1 s pings waking the phone every second.
	server_transport.default_path_keep_alive_interval(None);
	config.transport_config(Arc::new(server_transport));
	Ok(config)
}

/// A node's certificates as a TLS end presents them: the hybrid one to a
/// peer that offers [`hybrid::SCHEME`] (with the alias before the cutoff,
/// when the node has one; without it after), else the legacy Ed25519 one
/// before the cutoff (a peer from before the hybrid keys), else none.
#[cfg(feature = "server")]
#[derive(Debug)]
struct NodeCerts {
	/// The hybrid certificate without an alias, and the key.
	hybrid: Arc<CertifiedKey>,
	/// The hybrid certificate with the alias, and the key, when the node
	/// has a legacy key.
	alias:  Option<Arc<CertifiedKey>>,
	/// The legacy Ed25519 certificate and key, when the node has them.
	legacy: Option<Arc<CertifiedKey>>,
	/// The cutoff.
	cutoff: Cutoff,
}

#[cfg(feature = "server")]
impl NodeCerts {
	/// The certificates of `key` under `cutoff`.
	fn of(key: &NodeKey, cutoff: Cutoff, provider: &CryptoProvider) -> Result<Self, rustls::Error> {
		let signer: Arc<dyn SigningKey> = Arc::new(HybridSigner(Arc::clone(key.hybrid())));
		let hybrid = |cert: &CertificateDer<'static>| {
			Arc::new(CertifiedKey::new(vec![cert.clone()], Arc::clone(&signer)))
		};
		let legacy = key
			.legacy_cert()
			.map(|(der, cert)| {
				let der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der.to_vec()));
				let signer = provider.key_provider.load_private_key(der)?;
				Ok::<_, rustls::Error>(Arc::new(CertifiedKey::new(vec![cert.clone()], signer)))
			})
			.transpose()?;
		Ok(Self { hybrid: hybrid(key.cert()), alias: key.alias_cert().map(hybrid), legacy, cutoff })
	}

	/// The certificate for a peer that takes signatures of `offered`.
	fn pick(&self, offered: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
		let legacy = self.cutoff.legacy();
		if offered.contains(&hybrid::SCHEME) {
			let alias = self.alias.as_ref().filter(|_| legacy);
			Some(Arc::clone(alias.unwrap_or(&self.hybrid)))
		} else if legacy {
			self.legacy.clone()
		} else {
			None
		}
	}
}

#[cfg(feature = "server")]
impl ResolvesServerCert for NodeCerts {
	fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
		self.pick(hello.signature_schemes())
	}
}

#[cfg(feature = "server")]
impl ResolvesClientCert for NodeCerts {
	fn resolve(
		&self,
		_root_hint_subjects: &[&[u8]],
		sigschemes: &[SignatureScheme],
	) -> Option<Arc<CertifiedKey>> {
		self.pick(sigschemes)
	}

	fn has_certs(&self) -> bool {
		true
	}
}

/// A node's hybrid key signing its handshakes ([`hybrid::SCHEME`]).
#[cfg(feature = "server")]
#[derive(Clone, Debug)]
struct HybridSigner(Arc<HybridKey>);

#[cfg(feature = "server")]
impl SigningKey for HybridSigner {
	fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
		offered
			.contains(&hybrid::SCHEME)
			.then(|| Box::new(self.clone()) as Box<dyn Signer>)
	}

	fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
		Some(SubjectPublicKeyInfoDer::from(&self.0.spki()[..]))
	}

	fn algorithm(&self) -> SignatureAlgorithm {
		SignatureAlgorithm::Unknown(0)
	}
}

#[cfg(feature = "server")]
impl Signer for HybridSigner {
	fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
		Ok(self.0.sign(message))
	}

	fn scheme(&self) -> SignatureScheme {
		hybrid::SCHEME
	}
}

/// Checks a TLS 1.3 handshake signature: a hybrid one ([`hybrid::SCHEME`])
/// here, an Ed25519 one only before `cutoff`, any other by `provider`.
fn verify_signature(
	message: &[u8],
	cert: &CertificateDer<'_>,
	dss: &DigitallySignedStruct,
	cutoff: &Cutoff,
	provider: &CryptoProvider,
) -> Result<HandshakeSignatureValid, rustls::Error> {
	if dss.scheme == hybrid::SCHEME {
		let cert = ParsedCertificate::try_from(cert)?;
		let key = hybrid::PublicKey::parse(cert.subject_public_key_info().as_ref())
			.ok_or(rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
		return if key.verify(message, dss.signature()) {
			Ok(HandshakeSignatureValid::assertion())
		} else {
			Err(rustls::Error::InvalidCertificate(rustls::CertificateError::BadSignature))
		};
	}
	if dss.scheme == SignatureScheme::ED25519 && !cutoff.legacy() {
		return Err(legacy_refused());
	}
	rustls::crypto::verify_tls13_signature(
		message,
		cert,
		dss,
		&provider.signature_verification_algorithms,
	)
}

/// The signature schemes a verifier takes, the hybrid one first: of a
/// node's keys alone (`nodes_only`), or every scheme `provider` checks;
/// Ed25519 only before `cutoff`.
fn verify_schemes(
	nodes_only: bool,
	cutoff: &Cutoff,
	provider: &CryptoProvider,
) -> Vec<SignatureScheme> {
	let legacy = cutoff.legacy();
	let mut schemes = vec![hybrid::SCHEME];
	if nodes_only {
		if legacy {
			schemes.push(SignatureScheme::ED25519);
		}
	} else {
		schemes.extend(
			provider
				.signature_verification_algorithms
				.supported_schemes()
				.into_iter()
				.filter(|&scheme| legacy || scheme != SignatureScheme::ED25519),
		);
	}
	schemes
}

/// A legacy Ed25519 key, presented after the cutoff.
fn legacy_refused() -> rustls::Error {
	rustls::Error::General(tr!("tls.legacy_refused").into_owned())
}

/// Accepts any client certificate over a node's key (the key is the
/// node's identity: no chain, validity or names are checked) whose holder
/// signs the handshake with that key: a hybrid key, or an Ed25519 one
/// before the cutoff; installed by [`server_config`] for
/// [`ClientAuth::Optional`] and [`ClientAuth::Required`].
#[cfg(feature = "server")]
#[derive(Debug)]
struct NodeCertVerifier {
	/// Whether a client without a certificate fails the handshake.
	mandatory: bool,
	/// Until when Ed25519 keys are accepted.
	cutoff:    Cutoff,
	/// Signature algorithms for an Ed25519 handshake signature.
	provider:  Arc<CryptoProvider>,
}

#[cfg(feature = "server")]
impl ClientCertVerifier for NodeCertVerifier {
	fn client_auth_mandatory(&self) -> bool {
		self.mandatory
	}

	fn root_hint_subjects(&self) -> &[DistinguishedName] {
		&[]
	}

	fn verify_client_cert(
		&self,
		end_entity: &CertificateDer<'_>,
		_intermediates: &[CertificateDer<'_>],
		_now: UnixTime,
	) -> Result<ClientCertVerified, rustls::Error> {
		let cert = ParsedCertificate::try_from(end_entity)?;
		match node_key(cert.subject_public_key_info().as_ref()) {
			Some(NodeId::Hybrid(_)) => Ok(ClientCertVerified::assertion()),
			Some(NodeId::Ed25519(_)) if self.cutoff.legacy() => Ok(ClientCertVerified::assertion()),
			Some(NodeId::Ed25519(_)) => Err(legacy_refused()),
			None => Err(rustls::Error::InvalidCertificate(
				rustls::CertificateError::ApplicationVerificationFailure,
			)),
		}
	}

	fn verify_tls12_signature(
		&self,
		_message: &[u8],
		_cert: &CertificateDer<'_>,
		_dss: &DigitallySignedStruct,
	) -> Result<HandshakeSignatureValid, rustls::Error> {
		Err(rustls::Error::General(String::from("QUIC is TLS 1.3 only")))
	}

	fn verify_tls13_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &DigitallySignedStruct,
	) -> Result<HandshakeSignatureValid, rustls::Error> {
		verify_signature(message, cert, dss, &self.cutoff, &self.provider)
	}

	fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
		verify_schemes(true, &self.cutoff, &self.provider)
	}
}

/// A node dialing a node (the node runtime's dialer).
///
/// Presents `key`'s
/// certificate (mTLS, so a direct server learns which node called: the
/// hybrid one, or to a server from before the hybrid keys the legacy one
/// while `opts` accepts it) and accepts exactly the node `expect` (its
/// key; for an Ed25519 id before the cutoff also a hybrid key that id
/// vouches for as its alias; `None`: any node's key, for an explicit dial
/// without an expectation); what the server presented is left in `seen`
/// ([`Presented`]: diagnostic only). ALPNs, 0-RTT, the idle timeout and
/// the cutoff come from `opts`; the transport is [`client_transport`]'s
/// for `rtt` (the server may open uni streams, such as the runtime's ready
/// stream; keep-alive every [`KEEP_ALIVE`]) tuned for nodes
/// ([`ACK_EVERY`], [`REORDER_PACKETS`], [`REORDER_TIME`]).
///
/// # Errors
/// When rustls rejects the key or cannot build the configuration.
#[cfg(feature = "server")]
pub fn node_client_config(
	key: &NodeKey,
	expect: Option<NodeId>,
	seen: Arc<Mutex<Option<Presented>>>,
	opts: &TlsOpts,
	rtt: Option<Duration>,
) -> io::Result<noq::ClientConfig> {
	let tls_error = |e: rustls::Error| io::Error::other(e.to_string());
	let cutoff = Cutoff::system(opts.legacy_until);
	let provider = provider();
	let certs = NodeCerts::of(key, cutoff.clone(), &provider).map_err(tls_error)?;
	let verifier = Pinned {
		trust: expect.map_or(Trust::Any, Trust::Node),
		seen,
		nodes_only: true,
		cutoff: cutoff.clone(),
		provider: Arc::clone(&provider),
	};
	let tls = rustls::ClientConfig::builder_with_provider(provider)
		.with_protocol_versions(&[&rustls::version::TLS13])
		.map_err(tls_error)?
		.dangerous()
		.with_custom_certificate_verifier(Arc::new(verifier))
		.with_client_cert_resolver(Arc::new(certs));
	let mut transport = client_settings(opts, rtt);
	for_nodes(&mut transport);
	finish_client(tls, opts, &cutoff, Arc::new(transport))
}

/// The client's QUIC settings.
///
/// The server must present one of `trusted`
/// (fingerprints; none accepts nothing), or before the cutoff a hybrid key
/// that one of them vouches for as its alias ([`Presented::alias`]: the
/// caller re-pins once the connection succeeded). What it presented is
/// left in `seen` ([`Presented`]: diagnostic only). Session tickets are
/// kept (those from before the cutoff not past it), so a reconnect resumes
/// and can send its hello as 0-RTT when [`TlsOpts::early_data`] says.
/// `opts` gives the ALPNs, the idle timeout and the cutoff.
///
/// # Errors
/// When rustls cannot build the configuration.
pub fn client_config(
	trusted: Vec<String>,
	seen: Arc<Mutex<Option<Presented>>>,
	opts: &TlsOpts,
) -> io::Result<noq::ClientConfig> {
	let cutoff = Cutoff::system(opts.legacy_until);
	quic_client(Trust::Fingerprints(trusted), seen, opts, &cutoff, provider())
}

/// A discovery probe's QUIC settings.
///
/// Whatever key the server presents
/// (proven by its handshake signature; an Ed25519 one only before the
/// cutoff) completes the handshake and is left in `seen` ([`Presented`]:
/// diagnostic only; the connection names the proven peer). A probe sends
/// nothing over the connection; it closes it as soon as it is up.
///
/// # Errors
/// When rustls cannot build the configuration.
pub fn probe_config(
	seen: Arc<Mutex<Option<Presented>>>,
	opts: &TlsOpts,
) -> io::Result<noq::ClientConfig> {
	quic_client(Trust::Any, seen, opts, &Cutoff::system(opts.legacy_until), provider())
}

/// [`client_config`] or [`probe_config`], trusting `trust` under `cutoff`,
/// with `provider`'s key exchanges.
fn quic_client(
	trust: Trust,
	seen: Arc<Mutex<Option<Presented>>>,
	opts: &TlsOpts,
	cutoff: &Cutoff,
	provider: Arc<CryptoProvider>,
) -> io::Result<noq::ClientConfig> {
	let verifier = Pinned {
		trust,
		seen,
		nodes_only: false,
		cutoff: cutoff.clone(),
		provider: Arc::clone(&provider),
	};
	let tls = rustls::ClientConfig::builder_with_provider(provider)
		.with_protocol_versions(&[&rustls::version::TLS13])
		.map_err(|e| io::Error::other(e.to_string()))?
		.dangerous()
		.with_custom_certificate_verifier(Arc::new(verifier))
		.with_no_client_auth();
	finish_client(tls, opts, cutoff, client_transport(opts, None))
}

/// `tls` with `opts`'s ALPNs and 0-RTT and sessions kept under `cutoff`,
/// as QUIC client settings over `transport`.
fn finish_client(
	mut tls: rustls::ClientConfig,
	opts: &TlsOpts,
	cutoff: &Cutoff,
	transport: Arc<TransportConfig>,
) -> io::Result<noq::ClientConfig> {
	tls.alpn_protocols = alpns(opts);
	tls.enable_early_data = opts.early_data;
	tls.resumption = Resumption::store(client_sessions(cutoff.clone()));
	let quic = QuicClientConfig::try_from(tls).map_err(|e| io::Error::other(e.to_string()))?;
	let mut config = noq::ClientConfig::new(Arc::new(quic));
	config.transport_config(transport);
	Ok(config)
}

/// Accepts exactly the trusted keys ([`Trust`]), or hybrid keys their
/// legacy keys vouch for before the cutoff; the certificate's other
/// contents (names, validity) mean nothing here. Ed25519 keys are refused
/// after the cutoff.
#[derive(Debug)]
struct Pinned {
	/// What it accepts.
	trust:      Trust,
	/// What the server presented.
	seen:       Arc<Mutex<Option<Presented>>>,
	/// Whether a key other than a node's fails the handshake (a node's
	/// dial: a node is its key).
	nodes_only: bool,
	/// Until when Ed25519 keys and aliases are accepted.
	cutoff:     Cutoff,
	/// Signature algorithms for a handshake signature other than hybrid.
	provider:   Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
	fn verify_server_cert(
		&self,
		end_entity: &CertificateDer<'_>,
		_intermediates: &[CertificateDer<'_>],
		_server_name: &ServerName<'_>,
		_ocsp_response: &[u8],
		_now: UnixTime,
	) -> Result<ServerCertVerified, rustls::Error> {
		let cert = ParsedCertificate::try_from(end_entity)?;
		let legacy = self.cutoff.legacy();
		let presented = Presented::of(end_entity, &cert, legacy);
		let trusted = self.trust.admits(&presented);
		let node = presented.node;
		*self.seen.lock() = Some(presented);
		match node {
			Some(NodeId::Ed25519(_)) if !legacy => Err(legacy_refused()),
			None if self.nodes_only => {
				Err(rustls::Error::General(String::from("the host key is not a node's key")))
			},
			_ if trusted => Ok(ServerCertVerified::assertion()),
			_ => Err(rustls::Error::General(String::from("the host key is not the pinned one"))),
		}
	}

	fn verify_tls12_signature(
		&self,
		_message: &[u8],
		_cert: &CertificateDer<'_>,
		_dss: &DigitallySignedStruct,
	) -> Result<HandshakeSignatureValid, rustls::Error> {
		Err(rustls::Error::General(String::from("QUIC is TLS 1.3 only")))
	}

	fn verify_tls13_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &DigitallySignedStruct,
	) -> Result<HandshakeSignatureValid, rustls::Error> {
		verify_signature(message, cert, dss, &self.cutoff, &self.provider)
	}

	fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
		verify_schemes(self.nodes_only, &self.cutoff, &self.provider)
	}
}

/// 32 bytes both ends of `conn` derive from its TLS secrets (with
/// `domain`'s exporter label) and nobody else can: a proof signs them,
/// binding it to this connection.
///
/// # Errors
/// When the handshake has not completed.
pub fn exporter(conn: &Conn, domain: &ProofDomain) -> io::Result<[u8; 32]> {
	let mut out = [0; 32];
	if !conn.export_keying_material(&mut out, domain.exporter_label, b"") {
		return Err(io::Error::other(tr!("tls.no_exporter").into_owned()));
	}
	Ok(out)
}

// The host key is the service's.
#[cfg(all(test, unix, feature = "server"))]
mod tests {
	use std::net::{Ipv4Addr, SocketAddr};

	use super::*;
	use crate::{
		KeyFiles,
		testing::shim::{Fault, Shim},
	};

	#[test]
	fn seeded_keys_mix_both_inputs_and_keep_existing_keys() {
		let root = tempfile::tempdir().unwrap();
		let first = NodeKey::load_or_create_seeded_random(
			&root.path().join("a"),
			KeyFiles::NODE,
			&[1; 32],
			&[2; 32],
		)
		.unwrap();
		let random_changed = NodeKey::load_or_create_seeded_random(
			&root.path().join("b"),
			KeyFiles::NODE,
			&[1; 32],
			&[3; 32],
		)
		.unwrap();
		let seed_changed = NodeKey::load_or_create_seeded_random(
			&root.path().join("c"),
			KeyFiles::NODE,
			&[4; 32],
			&[2; 32],
		)
		.unwrap();
		assert_ne!(first.fingerprint(), random_changed.fingerprint());
		assert_ne!(first.fingerprint(), seed_changed.fingerprint());
		let kept = NodeKey::load_or_create_seeded_random(
			&root.path().join("a"),
			KeyFiles::NODE,
			&[5; 32],
			&[6; 32],
		)
		.unwrap();
		assert_eq!(first.fingerprint(), kept.fingerprint());
	}

	#[test]
	fn the_host_key_is_made_once_and_kept() {
		let dir = tempfile::tempdir().expect("tmp");
		let etc = dir.path().join("etc");
		let first = NodeKey::load_or_create(&etc, KeyFiles::NODE).expect("created");
		assert!(first.fingerprint().starts_with("SHA256:"));
		assert_eq!(first.legacy_id(), None, "a new node has no Ed25519 key");
		assert!(!etc.join("node_key").exists() && !etc.join("node_cert.der").exists());
		let again = NodeKey::load_or_create(&etc, KeyFiles::NODE).expect("loaded");
		assert_eq!(first.fingerprint(), again.fingerprint());
		let mode = std::os::unix::fs::PermissionsExt::mode(
			&std::fs::metadata(etc.join("node_key_v2"))
				.expect("key")
				.permissions(),
		);
		assert_eq!(mode & 0o077, 0, "the key is private");
		// The certificate carries the fingerprinted key.
		let cert = ParsedCertificate::try_from(again.cert()).expect("parses");
		assert_eq!(fingerprint(cert.subject_public_key_info().as_ref()), first.fingerprint());
		// The node's id is the same key: it pins what a connection presents.
		assert_eq!(again.id().fingerprint(), first.fingerprint());
		assert_eq!(cert_node(again.cert()), Some(first.id()));
	}

	/// A node from before the hybrid keys gets one beside its Ed25519 key,
	/// which it keeps (its certificate re-made when lost) and with which it
	/// vouches for the new key.
	#[test]
	fn an_ed25519_node_is_upgraded_and_keeps_its_key() {
		let dir = tempfile::tempdir().expect("tmp");
		let etc = dir.path().join("etc");
		std::fs::create_dir(&etc).expect("mkdir");
		let old = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).expect("key");
		std::fs::write(etc.join("node_key"), old.serialize_der()).expect("write");
		let upgraded = NodeKey::load_or_create(&etc, KeyFiles::NODE).expect("upgraded");
		let legacy = upgraded.legacy_id().expect("the Ed25519 key is kept");
		assert_eq!(upgraded.id().kind(), crate::NodeIdKind::Hybrid);
		assert_eq!(upgraded.legacy_fingerprint(), Some(legacy.fingerprint().as_str()));
		assert!(etc.join("node_key_v2").exists() && etc.join("node_cert.der").exists());
		let NodeId::Hybrid(digest) = upgraded.id() else {
			unreachable!()
		};
		let alias_cert = upgraded.alias_cert().expect("an alias certificate");
		assert_eq!(hybrid::cert_alias(alias_cert, &digest), Some(legacy), "the alias");
		assert_eq!(hybrid::cert_alias(upgraded.cert(), &digest), None, "and one without");

		std::fs::remove_file(etc.join("node_cert.der")).expect("rm");
		let again = NodeKey::load_or_create(&etc, KeyFiles::NODE).expect("loaded");
		assert_eq!((again.id(), again.legacy_id()), (upgraded.id(), Some(legacy)));
		let (_, cert) = again.legacy_cert().expect("the legacy certificate");
		assert_eq!(cert_node(cert), Some(legacy), "re-made over the same key");
	}

	/// The certificate a node presents follows the offered schemes and the
	/// cutoff: the hybrid one with its alias before it, without after; the
	/// legacy one to a peer without the hybrid scheme, before it only.
	#[test]
	fn the_certificate_follows_the_offered_schemes_and_the_cutoff() {
		let provider = provider();
		let key = NodeKey::generate_ephemeral_with_legacy().expect("key");
		let NodeId::Hybrid(digest) = key.id() else {
			unreachable!()
		};
		// The node and the alias the picked certificate names.
		let picked = |legacy_until, offered: &[SignatureScheme]| {
			NodeCerts::of(&key, Cutoff::system(legacy_until), &provider)
				.expect("certs")
				.pick(offered)
				.map(|certified| {
					let cert = certified.end_entity_cert().expect("cert");
					(cert_node(cert), hybrid::cert_alias(cert, &digest))
				})
		};
		let both = [SignatureScheme::ED25519, hybrid::SCHEME];
		assert_eq!(picked(u64::MAX, &both), Some((Some(key.id()), key.legacy_id())));
		assert_eq!(picked(0, &both), Some((Some(key.id()), None)), "no alias after the cutoff");
		let ed25519 = [SignatureScheme::ED25519];
		assert_eq!(picked(u64::MAX, &ed25519), Some((key.legacy_id(), None)));
		assert_eq!(picked(0, &ed25519), None, "legacy refused after the cutoff");
		let hybrid_only = NodeKey::generate_ephemeral().expect("key");
		let certs = NodeCerts::of(&hybrid_only, Cutoff::system(u64::MAX), &provider).expect("certs");
		assert!(certs.pick(&ed25519).is_none(), "no legacy key to present");
	}

	/// A node's dial accepts its expected node only: by its key, or for an
	/// Ed25519 id by the alias that id vouches with; never because a hybrid
	/// id's fingerprint happens to be pinned elsewhere, nor a hybrid id
	/// through an alias.
	#[test]
	fn a_node_dial_trusts_the_expected_id_by_kind() {
		let hybrid = NodeId::Hybrid([1; 32]);
		let legacy = NodeId::Ed25519([2; 32]);
		let presented = |node, alias| Presented { fingerprint: String::new(), node, alias };
		assert!(Trust::Node(hybrid).admits(&presented(Some(hybrid), None)));
		assert!(Trust::Node(legacy).admits(&presented(Some(legacy), None)));
		assert!(Trust::Node(legacy).admits(&presented(Some(hybrid), Some(legacy))));
		assert!(!Trust::Node(hybrid).admits(&presented(Some(legacy), Some(hybrid))));
		assert!(!Trust::Node(hybrid).admits(&presented(Some(NodeId::Hybrid([3; 32])), None)));
		assert!(!Trust::Node(legacy).admits(&presented(Some(hybrid), None)), "no alias, no match");
	}

	/// Settings of a node that asks its clients for their certificate.
	fn node_opts() -> TlsOpts {
		TlsOpts {
			alpns:           vec![b"node".as_slice()],
			idle:            Duration::from_secs(10),
			bidi:            4,
			uni:             4,
			early_data:      true,
			client_auth:     ClientAuth::Optional,
			max_udp_payload: DEFAULT_UDP_PAYLOAD,
			congestion:      Congestion::Cubic,
			legacy_until:    u64::MAX,
		}
	}

	/// A node with `key` on loopback, asking for client certificates.
	fn serve(key: &NodeKey) -> noq::Endpoint {
		let config = server_config(key, &node_opts()).expect("server config");
		noq::Endpoint::server(config, SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).expect("bind")
	}

	/// A dialing endpoint on loopback.
	fn client() -> noq::Endpoint {
		noq::Endpoint::client(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).expect("client")
	}

	/// The next handshake `server` completes, or why it failed.
	async fn accept(server: &noq::Endpoint) -> Result<Conn, noq::ConnectionError> {
		server
			.accept()
			.await
			.expect("incoming")
			.await
			.map(Conn::from)
	}

	/// The provider of a node from before the post-quantum key exchange.
	fn classical_only() -> Arc<CryptoProvider> {
		let mut provider = CryptoProvider::clone(&provider());
		provider
			.kx_groups
			.retain(|group| group.name() != NamedGroup::X25519MLKEM768);
		Arc::new(provider)
	}

	/// An endpoint with `key` on loopback whose node has `provider`.
	fn serve_with(key: &NodeKey, provider: Arc<CryptoProvider>) -> noq::Endpoint {
		let cutoff = Cutoff::system(u64::MAX);
		let config = server_config_on(key, &node_opts(), &cutoff, provider).expect("server config");
		noq::Endpoint::server(config, SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).expect("bind")
	}

	/// The settings of a client with `provider` that trusts `key`.
	fn trusting(key: &NodeKey, provider: Arc<CryptoProvider>) -> noq::ClientConfig {
		let trust = Trust::Fingerprints(vec![key.fingerprint().to_owned()]);
		let cutoff = Cutoff::system(u64::MAX);
		quic_client(trust, Arc::default(), &node_opts(), &cutoff, provider).expect("client config")
	}

	#[tokio::test]
	async fn nodes_agree_on_the_post_quantum_key_exchange_and_x25519_with_one_from_before_it() {
		let key = NodeKey::generate_ephemeral().expect("key");
		let (hybrid, classical) = (NamedGroup::X25519MLKEM768, NamedGroup::X25519);
		for (dialer, host, group) in [
			(provider(), provider(), hybrid),
			(provider(), classical_only(), classical),
			(classical_only(), provider(), classical),
		] {
			let server = serve_with(&key, host);
			let client = client();
			let dialing = client
				.connect_with(trusting(&key, dialer), server.local_addr().expect("addr"), "node")
				.expect("dial");
			let (dialed, accepted) = tokio::join!(dialing, accept(&server));
			let dialed = Conn::from(dialed.expect("dialed"));
			assert_eq!(dialed.key_exchange(), Some(group), "the dialer's");
			assert_eq!(accepted.expect("accepted").key_exchange(), Some(group), "the server's");
		}
	}

	/// The hello's two datagrams allow the server its whole flight, and one
	/// from before the post-quantum key exchange answers the X25519 share
	/// rather than ask for another hello.
	#[tokio::test]
	async fn a_full_handshake_takes_one_round_trip() {
		const ONE_WAY: Duration = Duration::from_millis(150);
		let key = NodeKey::generate_ephemeral().expect("key");
		for host in [provider(), classical_only()] {
			let server = serve_with(&key, host);
			let shim = Shim::start(server.local_addr().expect("addr"))
				.await
				.expect("shim");
			shim.set_latency(ONE_WAY);
			let client = client();
			let config = trusting(&key, provider());
			let start = tokio::time::Instant::now();
			let dialing = client
				.connect_with(config, shim.addr(), "node")
				.expect("dial");
			let dialed = async { (dialing.await, start.elapsed()) };
			let ((dialed, took), accepted) = tokio::join!(dialed, accept(&server));
			let group = Conn::from(dialed.expect("dialed")).key_exchange();
			accepted.expect("accepted");
			assert!(took < ONE_WAY * 4, "{group:?}: under two round trips, not {took:?}");
		}
	}

	/// Either datagram of the hello may be lost: the server acknowledges the
	/// other, so the lost one goes again within a few round trips instead of
	/// after the second an unanswered dial waits.
	#[tokio::test]
	async fn a_dial_survives_the_loss_of_either_half_of_its_hello() {
		let key = NodeKey::generate_ephemeral().expect("key");
		for half in [1, 2] {
			let server = serve(&key);
			let shim = Shim::start(server.local_addr().expect("addr"))
				.await
				.expect("shim");
			shim.set(Fault::Lose(half));
			let client = client();
			let config = trusting(&key, provider());
			let start = tokio::time::Instant::now();
			let dialing = client
				.connect_with(config, shim.addr(), "node")
				.expect("dial");
			let (dialed, accepted) = tokio::join!(dialing, accept(&server));
			let took = start.elapsed();
			let dialed = Conn::from(dialed.expect("dialed"));
			accepted.expect("accepted");
			assert_eq!(dialed.key_exchange(), Some(NamedGroup::X25519MLKEM768));
			assert_eq!(shim.dropped(), (1, 0), "datagram {half} was lost");
			assert!(took < Duration::from_millis(900), "datagram {half} lost: {took:?}");
		}
	}

	#[tokio::test]
	async fn a_node_certificate_proves_the_client_on_a_direct_connection() {
		let server_key = NodeKey::generate_ephemeral().expect("key");
		let client_key = NodeKey::generate_ephemeral().expect("key");
		let server = serve(&server_key);
		let client = client();
		let seen = Arc::new(Mutex::new(None));
		let config = node_client_config(
			&client_key,
			Some(server_key.id()),
			Arc::clone(&seen),
			&node_opts(),
			None,
		)
		.expect("client config");
		let dialing = client
			.connect_with(config, server.local_addr().expect("addr"), "node")
			.expect("dial");
		let (dialed, accepted) = tokio::join!(dialing, accept(&server));
		let dialed = Conn::from(dialed.expect("dialed"));
		let accepted = accepted.expect("accepted");
		assert_eq!(accepted.peer_node(), Some(client_key.id()));
		assert_eq!(dialed.peer_node(), Some(server_key.id()));
		let seen = seen.lock().clone().expect("presented");
		assert_eq!((seen.node, seen.alias), (Some(server_key.id()), None));
	}

	/// A dial and a pin of an upgraded node's legacy id reach its hybrid
	/// key through its alias before the cutoff, and report both ids; after
	/// it the alias counts for nothing. The server names an upgraded client
	/// by its hybrid id and its alias likewise.
	#[tokio::test]
	async fn a_legacy_pin_reaches_the_hybrid_key_through_its_alias_until_the_cutoff() {
		let server_key = NodeKey::generate_ephemeral_with_legacy().expect("key");
		let client_key = NodeKey::generate_ephemeral_with_legacy().expect("key");
		let legacy = server_key.legacy_id().expect("legacy");
		let server = serve(&server_key);
		let addr = server.local_addr().expect("addr");
		let client = client();

		let seen = Arc::new(Mutex::new(None));
		let config =
			node_client_config(&client_key, Some(legacy), Arc::clone(&seen), &node_opts(), None)
				.expect("client config");
		let dialing = client.connect_with(config, addr, "node").expect("dial");
		let (dialed, accepted) = tokio::join!(dialing, accept(&server));
		let dialed = Conn::from(dialed.expect("dialed through the alias"));
		assert_eq!(dialed.peer_node(), Some(server_key.id()), "the proven key is the hybrid one");
		assert_eq!(dialed.peer_alias(u64::MAX), Some(legacy));
		assert_eq!(dialed.peer_alias(0), None, "aliases are ignored after the cutoff");
		let presented = seen.lock().clone().expect("presented");
		assert_eq!((presented.node, presented.alias), (Some(server_key.id()), Some(legacy)));
		assert_eq!(presented.fingerprint, server_key.fingerprint());
		let accepted = accepted.expect("accepted");
		assert_eq!(accepted.peer_node(), Some(client_key.id()));
		assert_eq!(accepted.peer_alias(u64::MAX), client_key.legacy_id());

		let pinned = vec![legacy.fingerprint()];
		let seen = Arc::new(Mutex::new(None));
		let config =
			client_config(pinned.clone(), Arc::clone(&seen), &node_opts()).expect("client config");
		let dialing = client.connect_with(config, addr, "node").expect("dial");
		let (dialed, _accepted) = tokio::join!(dialing, accept(&server));
		dialed.expect("a pin of the legacy key takes the alias");
		assert_eq!(seen.lock().clone().expect("presented").alias, Some(legacy));

		let past = TlsOpts { legacy_until: 0, ..node_opts() };
		let seen = Arc::new(Mutex::new(None));
		let config = client_config(pinned, Arc::clone(&seen), &past).expect("client config");
		let dialing = client.connect_with(config, addr, "node").expect("dial");
		let (dialed, _accepted) = tokio::join!(dialing, accept(&server));
		assert!(dialed.is_err(), "the alias counts for nothing after the cutoff");
		let presented = seen.lock().clone().expect("presented");
		assert_eq!((presented.node, presented.alias), (Some(server_key.id()), None));
	}

	/// Takes signatures of Ed25519 keys only, as a client from before the
	/// hybrid keys does.
	#[derive(Debug)]
	struct Ed25519Only(Pinned);

	impl ServerCertVerifier for Ed25519Only {
		fn verify_server_cert(
			&self,
			end_entity: &CertificateDer<'_>,
			intermediates: &[CertificateDer<'_>],
			server_name: &ServerName<'_>,
			ocsp_response: &[u8],
			now: UnixTime,
		) -> Result<ServerCertVerified, rustls::Error> {
			self
				.0
				.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
		}

		fn verify_tls12_signature(
			&self,
			message: &[u8],
			cert: &CertificateDer<'_>,
			dss: &DigitallySignedStruct,
		) -> Result<HandshakeSignatureValid, rustls::Error> {
			self.0.verify_tls12_signature(message, cert, dss)
		}

		fn verify_tls13_signature(
			&self,
			message: &[u8],
			cert: &CertificateDer<'_>,
			dss: &DigitallySignedStruct,
		) -> Result<HandshakeSignatureValid, rustls::Error> {
			self.0.verify_tls13_signature(message, cert, dss)
		}

		fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
			vec![SignatureScheme::ED25519]
		}
	}

	/// A client from before the hybrid keys gets an upgraded node's legacy
	/// certificate until the cutoff, and none after it.
	#[tokio::test]
	async fn a_legacy_client_gets_the_legacy_certificate_until_the_cutoff() {
		let key = NodeKey::generate_ephemeral_with_legacy().expect("key");
		let legacy = key.legacy_id().expect("legacy");
		for (legacy_until, served) in [(u64::MAX, true), (0, false)] {
			let opts = TlsOpts { legacy_until, ..node_opts() };
			let config = server_config(&key, &opts).expect("server config");
			let server = noq::Endpoint::server(config, SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
				.expect("bind");
			let seen = Arc::new(Mutex::new(None));
			let verifier = Ed25519Only(Pinned {
				trust:      Trust::Fingerprints(vec![legacy.fingerprint()]),
				seen:       Arc::clone(&seen),
				nodes_only: true,
				cutoff:     Cutoff::system(u64::MAX),
				provider:   provider(),
			});
			let tls = rustls::ClientConfig::builder_with_provider(provider())
				.with_protocol_versions(&[&rustls::version::TLS13])
				.expect("tls 1.3")
				.dangerous()
				.with_custom_certificate_verifier(Arc::new(verifier))
				.with_no_client_auth();
			let cutoff = Cutoff::system(u64::MAX);
			let config =
				finish_client(tls, &opts, &cutoff, client_transport(&opts, None)).expect("config");
			let dialing = client()
				.connect_with(config, server.local_addr().expect("addr"), "node")
				.expect("dial");
			let (dialed, _accepted) = tokio::join!(dialing, accept(&server));
			assert_eq!(dialed.is_ok(), served, "legacy until {legacy_until}");
			if served {
				assert_eq!(Conn::from(dialed.expect("dialed")).peer_node(), Some(legacy));
			} else {
				assert_eq!(*seen.lock(), None, "no certificate was presented");
			}
		}
	}

	/// Presents one fixed certificate whatever the server asks.
	#[derive(Debug)]
	struct Spoof(Arc<rustls::sign::CertifiedKey>);

	impl rustls::client::ResolvesClientCert for Spoof {
		fn resolve(
			&self,
			_root_hint_subjects: &[&[u8]],
			_sigschemes: &[SignatureScheme],
		) -> Option<Arc<rustls::sign::CertifiedKey>> {
			Some(Arc::clone(&self.0))
		}

		fn has_certs(&self) -> bool {
			true
		}
	}

	/// A client presenting key A's certificate while holding only key B
	/// cannot sign the handshake for A: the server fails it and never
	/// yields the connection.
	#[tokio::test]
	async fn a_client_certificate_for_another_key_fails_the_handshake() {
		let server_key = NodeKey::generate_ephemeral().expect("key");
		let claimed = NodeKey::generate_ephemeral().expect("key");
		let holder = NodeKey::generate_ephemeral().expect("key");
		let server = serve(&server_key);
		let accepting = server.clone();
		let accepted = tokio::spawn(async move {
			accepting
				.accept()
				.await?
				.await
				.ok()
				.map(|conn| Conn::from(conn).peer_node())
		});
		let signer = Arc::new(HybridSigner(Arc::clone(holder.hybrid())));
		let spoof = rustls::sign::CertifiedKey::new(vec![claimed.cert().clone()], signer);
		let verifier = Pinned {
			trust:      Trust::Any,
			seen:       Arc::default(),
			nodes_only: false,
			cutoff:     Cutoff::system(u64::MAX),
			provider:   provider(),
		};
		let tls = rustls::ClientConfig::builder_with_provider(provider())
			.with_protocol_versions(&[&rustls::version::TLS13])
			.expect("tls 1.3")
			.dangerous()
			.with_custom_certificate_verifier(Arc::new(verifier))
			.with_client_cert_resolver(Arc::new(Spoof(Arc::new(spoof))));
		let opts = node_opts();
		let transport = client_transport(&opts, None);
		let config =
			finish_client(tls, &opts, &Cutoff::system(u64::MAX), transport).expect("client config");
		let client = client();
		let dialing = client
			.connect_with(config, server.local_addr().expect("addr"), "node")
			.expect("dial");
		// The client's half of the handshake may finish before the server
		// checks its signature; then the connection dies right after.
		let error = match dialing.await {
			Err(error) => error,
			Ok(conn) => conn.closed().await,
		};
		assert!(
			matches!(
				error,
				noq::ConnectionError::TransportError(_) | noq::ConnectionError::ConnectionClosed(_)
			),
			"{error}"
		);
		assert_eq!(accepted.await.expect("join"), None, "the server yielded no connection");
		println!("MEASURE tls.spoofed_client_rejected=1");
	}

	/// A session stored before the cutoff is not resumed after it, on
	/// either end: with the cutoff at 100 and each end's clock at 50, a
	/// reconnect resumes (its 0-RTT is accepted); once the server's clock
	/// reads 150 it no longer takes the client's ticket (0-RTT refused, a
	/// full handshake); once the client's does too, the client offers none.
	#[tokio::test]
	async fn sessions_from_before_the_cutoff_are_not_resumed_after_it() {
		use std::sync::atomic::{AtomicU64, Ordering};

		let clock = |at: &Arc<AtomicU64>| {
			let at = Arc::clone(at);
			Cutoff::on(100, Arc::new(move || at.load(Ordering::Relaxed)))
		};
		let (server_now, client_now) = (Arc::new(AtomicU64::new(50)), Arc::new(AtomicU64::new(50)));
		let key = NodeKey::generate_ephemeral().expect("key");
		let opts = node_opts();
		let config =
			server_config_on(&key, &opts, &clock(&server_now), provider()).expect("server config");
		let server =
			noq::Endpoint::server(config, SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).expect("bind");
		let accepting = server.clone();
		let served = tokio::spawn(async move {
			let mut conns = Vec::new();
			while let Some(incoming) = accepting.accept().await {
				let Ok(conn) = incoming.await else { continue };
				if let Ok(mut ready) = conn.open_uni().await {
					let _ = ready.write_all(&[1]).await;
					let _ = ready.finish();
				}
				conns.push(conn);
			}
			conns.len()
		});
		let trusted = Trust::Fingerprints(vec![key.fingerprint().to_owned()]);
		let config = quic_client(trusted, Arc::default(), &opts, &clock(&client_now), provider())
			.expect("client config");
		let client = client();
		let addr = server.local_addr().expect("addr");
		// A dial that hears the server's ready byte (its tickets came
		// before it); whether it offered 0-RTT and the server took it.
		let dial = || async {
			let connecting = client
				.connect_with(config.clone(), addr, "node")
				.expect("dial");
			let (conn, early) = match connecting.into_0rtt() {
				Ok((conn, accepted)) => (conn, Some(accepted.await)),
				Err(connecting) => (connecting.await.expect("a full handshake"), None),
			};
			let mut ready = conn.accept_uni().await.expect("ready stream");
			assert_eq!(ready.read_to_end(1).await.expect("read"), [1]);
			early
		};
		assert_eq!(dial().await, None, "the first dial has no session to resume");
		assert_eq!(dial().await, Some(true), "before the cutoff a session resumes");
		server_now.store(150, Ordering::Relaxed);
		assert_eq!(dial().await, Some(false), "the server drops its sessions from before it");
		client_now.store(150, Ordering::Relaxed);
		assert_eq!(dial().await, None, "the client drops its tickets from before it");
		assert_eq!(dial().await, Some(true), "sessions made after the cutoff resume");
		server.close(0u32.into(), b"done");
		served.abort();
	}

	/// The second connection resumes the first's session (proven by its
	/// 0-RTT ticket); rustls carries the client certificate in the ticket,
	/// so the server still names the client.
	#[tokio::test]
	async fn a_resumed_session_still_names_its_client() {
		let server_key = NodeKey::generate_ephemeral().expect("key");
		let client_key = NodeKey::generate_ephemeral().expect("key");
		let server = serve(&server_key);
		let accepting = server.clone();
		let served = tokio::spawn(async move {
			let mut conns = Vec::new();
			for _ in 0..2 {
				let conn = accept(&accepting).await.expect("accepted");
				let mut ready = conn.open_uni().await.expect("uni");
				ready.write_all(&[1]).await.expect("write");
				ready.finish().expect("finish");
				conns.push(conn);
			}
			conns
		});
		let expect = Some(server_key.id());
		let config = node_client_config(&client_key, expect, Arc::default(), &node_opts(), None)
			.expect("client config");
		let client = client();
		let addr = server.local_addr().expect("addr");
		let first = client
			.connect_with(config.clone(), addr, "node")
			.expect("dial")
			.await
			.expect("first");
		let mut ready = first.accept_uni().await.expect("ready stream");
		assert_eq!(ready.read_to_end(1).await.expect("read"), [1]);
		let connecting = client.connect_with(config, addr, "node").expect("dial");
		let Ok((second, _)) = connecting.into_0rtt() else {
			panic!("the second connection did not resume the first's session");
		};
		let mut ready = second.accept_uni().await.expect("ready stream");
		assert_eq!(ready.read_to_end(1).await.expect("read"), [1]);
		let conns = served.await.expect("join");
		assert_eq!(conns[0].peer_node(), Some(client_key.id()));
		assert_eq!(conns[1].peer_node(), Some(client_key.id()), "the resumed conn is named");
		println!("MEASURE tls.resumed_client_named=1");
	}

	/// `Optional` lets a client without a certificate through, unnamed (the
	/// node runtime closes such conns).
	#[tokio::test]
	async fn an_optional_client_certificate_may_be_absent() {
		let server_key = NodeKey::generate_ephemeral().expect("key");
		let server = serve(&server_key);
		let client = client();
		let config =
			client_config(vec![server_key.fingerprint().to_owned()], Arc::default(), &node_opts())
				.expect("client config");
		let dialing = client
			.connect_with(config, server.local_addr().expect("addr"), "node")
			.expect("dial");
		let (dialed, accepted) = tokio::join!(dialing, accept(&server));
		dialed.expect("dialed");
		assert_eq!(accepted.expect("accepted").peer_node(), None);
	}

	/// A connection runs the controller its options name, on both ends:
	/// once data flowed, `BBRv3` estimates the path's bandwidth and Cubic
	/// makes no estimate; either way the link's stats count what went over.
	#[tokio::test]
	async fn connections_run_the_congestion_controller_their_options_name() {
		const SENT: usize = 256 << 10;
		for congestion in [Congestion::Cubic, Congestion::Bbr3] {
			let opts = TlsOpts { congestion, ..node_opts() };
			let key = NodeKey::generate_ephemeral().expect("key");
			let config = server_config(&key, &opts).expect("server config");
			let server = noq::Endpoint::server(config, SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
				.expect("bind");
			let client = client();
			let config = client_config(vec![key.fingerprint().to_owned()], Arc::default(), &opts)
				.expect("client config");
			let dialing = client
				.connect_with(config, server.local_addr().expect("addr"), "node")
				.expect("dial");
			let (dialed, accepted) = tokio::join!(dialing, accept(&server));
			let dialed = Conn::from(dialed.expect("dialed"));
			let host = accepted.expect("accepted");

			let mut up = dialed.open_uni().await.expect("open");
			up.write_all(&vec![1; SENT]).await.expect("write");
			up.finish().expect("finish");
			let mut down = host.open_uni().await.expect("open");
			down.write_all(&vec![2; SENT]).await.expect("write");
			down.finish().expect("finish");
			let (mut from_client, mut from_host) =
				tokio::try_join!(host.accept_uni(), dialed.accept_uni()).expect("accept");
			let (from_client, from_host) =
				tokio::try_join!(from_client.read_to_end(SENT), from_host.read_to_end(SENT))
					.expect("read");
			assert_eq!((from_client.len(), from_host.len()), (SENT, SENT));
			// Every byte acknowledged, so each sender's controller took the
			// deliveries in.
			tokio::try_join!(up.stopped(), down.stopped()).expect("acknowledged");

			for (end, conn) in [("client", &dialed), ("host", &host)] {
				let stats = conn.link_stats();
				assert!(stats.rtt.is_some(), "{congestion:?} {end}: {stats}");
				assert!(stats.cwnd > 0, "{congestion:?} {end}: {stats}");
				assert!(stats.sent_bytes >= SENT as u64, "{congestion:?} {end}: {stats}");
				assert!(stats.received_bytes >= SENT as u64, "{congestion:?} {end}: {stats}");
				assert_eq!(
					stats.bandwidth.is_some(),
					congestion == Congestion::Bbr3,
					"{congestion:?} {end}: {stats}"
				);
			}
		}
	}

	/// A `BBRv3` connection that trickled (keystrokes, a round trip apart)
	/// keeps its initial window, so a paste after them still leaves in its
	/// first round trips: the trickle is app-limited, and its delivery rates
	/// neither end Startup nor become the path's bandwidth
	/// (`vendor/noq-proto.patch`). Unpatched, the window sank to four packets
	/// paced at the trickle's rate, and a 320 KB paste over a 40 ms round
	/// trip took two seconds instead of a tenth of one.
	#[tokio::test]
	async fn a_bbr3_connection_that_trickled_keeps_its_initial_window() {
		let opts = TlsOpts {
			congestion: Congestion::Bbr3,
			max_udp_payload: DEFAULT_UDP_PAYLOAD,
			..node_opts()
		};
		let key = NodeKey::generate_ephemeral().expect("key");
		let config = server_config(&key, &opts).expect("server config");
		let server =
			noq::Endpoint::server(config, SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).expect("bind");
		let shim = Shim::start(server.local_addr().expect("addr"))
			.await
			.expect("shim");
		shim.set_latency(Duration::from_millis(5));
		let config = client_config(vec![key.fingerprint().to_owned()], Arc::default(), &opts)
			.expect("client config");
		let client = client();
		let dialing = client
			.connect_with(config, shim.addr(), "node")
			.expect("dial");
		let (dialed, accepted) = tokio::join!(dialing, accept(&server));
		let dialed = Conn::from(dialed.expect("dialed"));
		let _host = accepted.expect("accepted");

		let mut keys = dialed.open_uni().await.expect("open");
		for _ in 0..100 {
			keys.write_all(&[b'k'; 16]).await.expect("keystroke");
			tokio::time::sleep(Duration::from_millis(12)).await;
		}
		let stats = dialed.link_stats();
		assert!(stats.cwnd >= INITIAL_WINDOW, "the window after keystrokes: {stats}");
	}

	/// Relaxing the client's keep-alive interval reduces idle UDP datagrams
	/// on the wire because the server sends no keep-alives of its own, while
	/// the connection stays alive and `ping()` elicits an immediate reply.
	#[tokio::test]
	async fn relaxed_keep_alive_reduces_idle_packets_and_ping_wakes_immediately() {
		let opts = node_opts();
		let key = NodeKey::generate_ephemeral().expect("key");
		let config = server_config(&key, &opts).expect("server config");
		let server =
			noq::Endpoint::server(config, SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).expect("bind");
		let config = client_config(vec![key.fingerprint().to_owned()], Arc::default(), &opts)
			.expect("client config");
		let client = client();
		let dialing = client
			.connect_with(config, server.local_addr().expect("addr"), "node")
			.expect("dial");
		let (dialed, accepted) = tokio::join!(dialing, accept(&server));
		let dialed = Conn::from(dialed.expect("dialed"));
		let _host = accepted.expect("accepted");

		// Switch to relaxed 5 s keep-alive and rearm the timer with a ping.
		dialed.set_keep_alive_interval(Some(POWER_SAVE_KEEP_ALIVE));
		dialed.ping();
		tokio::time::sleep(Duration::from_millis(150)).await;
		let before = dialed.received();
		// Over 2.2 s of silence, a 1 s keep-alive (or a server sending its
		// own 1 s keep-alive) would deliver >= 2 datagrams; with 5 s client
		// keep-alive and no server keep-alive, zero datagrams arrive.
		tokio::time::sleep(Duration::from_millis(2_200)).await;
		let during_idle = dialed.received() - before;
		assert_eq!(during_idle, 0, "expected zero keep-alive packets over 2.2 s at 5 s cadence");
		assert!(dialed.close_reason().is_none(), "connection stays alive");

		// Restoring 1 s keep-alive and sending an immediate ping elicits an
		// ACK well within WAKE_STALL.
		dialed.set_keep_alive_interval(None);
		dialed.ping();
		tokio::time::sleep(Duration::from_millis(150)).await;
		assert!(dialed.received() > before, "immediate ping after foreground return elicits a reply");
	}
}
