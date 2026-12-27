//! The relay: how two nodes reach each other when no direct way answers.
//!
//! Each node
//! keeps one link to its relay ([`RelayLink`]): a WebSocket over TLS on TCP
//! 443 (plain for an `http://` test relay), through an HTTP proxy when the
//! network has one. The relay knows
//! nodes only by the ids they proved on their link (on v4 a hybrid id and,
//! until the legacy cutoff, the Ed25519 alias beside it; before v4 an
//! Ed25519 id alone); it forwards opaque QUIC datagrams between two nodes
//! that asked for a route, naming each to the other in the generation the
//! dialer addressed, tells a node the hybrid key a peer proved, and the
//! nodes' own TLS (mutual, by node key) runs end to end over it. What the
//! two say: `proto`.
//!
//! Endpoint binding ([`crate::punch::bind`]), the RFC 7983 socket mux and
//! NAT traversal live in [`crate::punch`]; the link carries its punch
//! signaling (v3 and later) and, as a last resort, relayed datagrams.
//!
//! The node's QUIC endpoint sends relayed datagrams like any other: a
//! relayed peer has a synthetic socket address ([`is_relayed`]) that the
//! endpoint's socket hands to the link instead of the network.
//!
//! The relay itself is a Go service (the platform repo's `apps/relay`, route
//! `/node`); `testing::relay` is a routing-only stand-in for tests.

pub mod diag;
mod link;
pub(crate) mod proto;
pub(crate) mod ws;

use std::{
	fmt, io,
	net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
	sync::Arc,
	time::Duration,
};

use http::HeaderValue;
pub(crate) use link::Relayed;
pub use link::{IncomingSignal, Reaching, RelayLink, SignalReject, SignalRejectKind, Stages};
pub use proto::ProtoError;
use rustls::pki_types::CertificateDer;
use stencil_i18n::tr;
use tokio_websockets::{CloseCode, Message};
use tracing::field::DebugValue;
use url::Url;

use crate::{
	NodeId, NodeIdKind, NodeKey,
	hybrid::HybridKey,
	infra::{ProxyError, ProxyMode},
};

/// Who a node is to its relay: its hybrid id and, while it has one, the
/// legacy Ed25519 id registered beside it (its alias), with the keys that
/// prove them on every link.
///
/// A node runtime's identity is its node key's ([`RelayIdentity::of`]); a
/// client process that only dials (Tern's client) registers a throwaway
/// one ([`RelayIdentity::ephemeral`]), as the relay routes to whatever id
/// a link proved.
#[derive(Clone)]
pub struct RelayIdentity {
	/// The hybrid key that proves it.
	hybrid:       Arc<HybridKey>,
	/// The legacy Ed25519 key that proves its alias.
	legacy:       Option<Legacy>,
	/// Until when the alias is used ([`RelayIdentity::with_legacy_until`]).
	legacy_until: u64,
}

/// A relay identity's legacy Ed25519 alias.
#[derive(Clone)]
struct Legacy {
	/// The key that signs the alias's proofs.
	signing: ed25519_dalek::SigningKey,
	/// The node it proves.
	id:      NodeId,
}

impl RelayIdentity {
	/// The identity of the node `key` is: its hybrid id, and its Ed25519 id
	/// as the alias while it has that key.
	pub fn of(key: &NodeKey) -> Self {
		Self {
			hybrid:       Arc::clone(key.hybrid()),
			legacy:       key.legacy_seed().map(Legacy::of),
			legacy_until: crate::LEGACY_UNTIL,
		}
	}

	/// A fresh identity of a node nobody knows: for a process that only
	/// dials through the relay. Before the cutoff ([`crate::LEGACY_UNTIL`])
	/// it has a throwaway Ed25519 alias too, held in memory only, so it
	/// still reaches nodes from before the hybrid keys; from then on it has
	/// none ([`RelayIdentity::ephemeral_until`]).
	///
	/// # Errors
	/// When the system has no randomness to give.
	pub fn ephemeral() -> Result<Self, getrandom::Error> {
		Self::ephemeral_until(crate::LEGACY_UNTIL)
	}

	/// [`RelayIdentity::ephemeral`] under the cutoff `legacy_until`
	/// (seconds since the Unix epoch; `0` and `u64::MAX` in tests): an
	/// Ed25519 alias is minted only before it.
	///
	/// # Errors
	/// When the system has no randomness to give.
	pub fn ephemeral_until(legacy_until: u64) -> Result<Self, getrandom::Error> {
		let legacy = if crate::legacy_accepted(legacy_until) {
			let mut seed = [0u8; 32];
			getrandom::fill(&mut seed)?;
			Some(Legacy::of(&seed))
		} else {
			None
		};
		Ok(Self { hybrid: Arc::new(HybridKey::generate()?), legacy, legacy_until })
	}

	/// The identity with its alias used until `legacy_until` (seconds since
	/// the Unix epoch; [`crate::LEGACY_UNTIL`] by default, `0` in tests of
	/// what follows the cutoff), as
	/// [`TlsOpts::legacy_until`](crate::tls::TlsOpts::legacy_until) is.
	#[must_use]
	pub const fn with_legacy_until(mut self, legacy_until: u64) -> Self {
		self.legacy_until = legacy_until;
		self
	}

	/// The hybrid node it proves.
	pub fn id(&self) -> NodeId {
		self.hybrid.id()
	}

	/// The legacy Ed25519 node it proves beside, when it has that key and
	/// legacy ids are still accepted.
	pub fn legacy_id(&self) -> Option<NodeId> {
		self.legacy().map(|legacy| legacy.id)
	}

	/// Its id of `kind`: the hybrid id, or the legacy one
	/// ([`RelayIdentity::legacy_id`]). What a peer of that kind knows it by,
	/// as the relay names it to that peer.
	pub fn id_of(&self, kind: NodeIdKind) -> Option<NodeId> {
		match kind {
			NodeIdKind::Hybrid => Some(self.id()),
			NodeIdKind::Ed25519 => self.legacy_id(),
		}
	}

	/// The hybrid key: the v4 proofs' and `punch::seal` v2's.
	pub(crate) fn hybrid(&self) -> &HybridKey {
		&self.hybrid
	}

	/// The legacy alias, while it has one and legacy ids are accepted.
	fn legacy(&self) -> Option<&Legacy> {
		self
			.legacy
			.as_ref()
			.filter(|_| crate::legacy_accepted(self.legacy_until))
	}

	/// The legacy Ed25519 key, while it has one and legacy ids are accepted
	/// (what `punch::seal` v1 turns into its X25519 key).
	pub(crate) fn legacy_key(&self) -> Option<&ed25519_dalek::SigningKey> {
		self.legacy().map(|legacy| &legacy.signing)
	}

	/// The legacy Ed25519 key's signature of `message` (`proto`'s v1
	/// proofs), when it has that key.
	pub(crate) fn legacy_sign(&self, message: &[u8]) -> Option<[u8; 64]> {
		use ed25519_dalek::Signer as _;
		self.legacy_key().map(|key| key.sign(message).to_bytes())
	}
}

impl Legacy {
	/// The alias of the Ed25519 `seed`.
	fn of(seed: &[u8; 32]) -> Self {
		Self {
			signing: ed25519_dalek::SigningKey::from_bytes(seed),
			id:      NodeId::legacy_from_seed(seed),
		}
	}
}

impl fmt::Debug for RelayIdentity {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("RelayIdentity")
			.field("id", &self.id())
			.field("legacy", &self.legacy_id())
			.finish_non_exhaustive()
	}
}

/// How an endpoint identifies itself and reaches its relay
/// ([`crate::punch::bind`]).
#[derive(Clone, Debug)]
pub struct Relaying {
	/// Who the endpoint's node is to the relay.
	pub identity:   RelayIdentity,
	/// The relay.
	pub target:     RelayTarget,
	/// The proxy the relay is reached through.
	pub proxy:      ProxyMode,
	/// The application's `User-Agent` on WebSocket upgrades, if it identifies
	/// itself.
	pub user_agent: Option<HeaderValue>,
}

/// The first three groups of the IPv6 ULA prefix relayed peers' synthetic
/// addresses take (`fd5e:7e1c:a1a7::/48`).
const SYNTHETIC_V6: [u16; 3] = [0xfd5e, 0x7e1c, 0xa1a7];
/// The first octet of the IPv4 range (`240.0.0.0/8`, in the reserved
/// `240.0.0.0/4`) an IPv4-only endpoint's relayed peers take.
const SYNTHETIC_V4: u8 = 240;
/// The port of every synthetic address.
const SYNTHETIC_PORT: u16 = 1;

/// Where a node's relay is, and what certificate it must present.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayTarget {
	/// The relay's URL: `https://host[:port]` (443 by default); an
	/// `http://` one (a test relay) gets a plain link. The link goes to
	/// the URL's host at the path `/node`, whatever path the URL names.
	pub url: Url,
	/// A certificate to trust for it instead of the system's roots (a test
	/// relay's self-signed one); `None`: the OS trust store, which also
	/// holds a TLS-inspecting proxy's root where one is installed.
	pub ca:  Option<CertificateDer<'static>>,
}

impl RelayTarget {
	/// The relay at `url`, trusted through the OS trust store.
	pub const fn new(url: Url) -> Self {
		Self { url, ca: None }
	}
}

/// Why a node could not reach a peer through its relay, or its relay at
/// all.
#[derive(Clone, Debug, thiserror::Error)]
pub enum RelayError {
	/// The node has no relay.
	#[error("{}", tr!("relay.no_relay"))]
	NoRelay,
	/// A way through the relay was dialed without the node it is to.
	#[error("{}", tr!("relay.no_id"))]
	NoId,
	/// The relay URL is not `https://host[:port]` (or `http://`).
	#[error(
		"{}",
		tr!(
			"relay.bad_url",
			url = .0.as_str(), https = "https://host[:port]", http = "http://",
		)
	)]
	BadUrl(Url),
	/// The proxy the environment names cannot carry the link.
	#[error("{}", tr!("relay.proxy_setting"))]
	ProxySetting(#[from] ProxyError),
	/// The proxy is an `https://` one: TLS to the proxy itself is not
	/// supported.
	#[error("{}", tr!("relay.https_proxy", proxy = .proxy, https = "https://", http = "http://"))]
	HttpsProxy {
		/// The proxy, without its credentials.
		proxy: String,
	},
	/// TCP to the relay (or its proxy) failed.
	#[error("{}", tr!("relay.unreachable", at = .at))]
	Unreachable {
		/// The host and port dialed.
		at:    String,
		/// Why.
		#[source]
		error: Arc<io::Error>,
	},
	/// The proxy refused the tunnel, or answered something else.
	#[error("{}", tr!("relay.proxy", status = .status))]
	Proxy {
		/// Its status line (or what came instead).
		status: String,
	},
	/// The relay's certificate is not trusted: often a TLS-inspecting
	/// proxy whose root is not installed in the OS trust store.
	#[error("{}", tr!("relay.untrusted"))]
	Untrusted(#[source] Arc<io::Error>),
	/// The TLS handshake failed otherwise.
	#[error("{}", tr!("relay.tls"))]
	Tls(#[source] Arc<io::Error>),
	/// The WebSocket upgrade failed.
	#[error("{}", tr!("relay.upgrade"))]
	Upgrade(#[source] Arc<tokio_websockets::Error>),
	/// The relay ended the link, and asked to wait `retry_after`.
	#[error("{}", tr!("relay.closed", reason = *.reason))]
	Closed {
		/// Why ([`proto::Reason`]'s name).
		reason:      &'static str,
		/// How long it asked the node to wait.
		retry_after: Duration,
	},
	/// The link broke (the TCP stream or the WebSocket failed).
	#[error("{}", tr!("relay.broken"))]
	Broken(#[source] Arc<tokio_websockets::Error>),
	/// The relay ended the link without its protocol's reason
	/// ([`RelayError::Closed`]); with the WebSocket close frame, when it sent
	/// one that says something, for the log.
	#[error("{}", tr!("relay.ended"))]
	Ended(Option<CloseFrame>),
	/// The relay sent something the protocol does not allow.
	#[error("{}", tr!("relay.protocol"))]
	Protocol(#[from] ProtoError),
	/// The peer has no link to the relay.
	#[error("{}", tr!("relay.no_peer", node = .0.to_string()))]
	NoPeer(NodeId),
	/// No answer in time.
	#[error("{}", tr!("relay.timeout", duration = format!("{:?}", .0)))]
	Timeout(Duration),
	/// The relay speaks only protocols (v1–v3) that register Ed25519 ids,
	/// and this node has no Ed25519 key.
	#[error("{}", tr!("relay.hybrid_only"))]
	HybridOnly,
}

impl RelayError {
	/// The HTTP status the relay (or what is in front of it) refused the
	/// WebSocket upgrade with.
	fn upgrade_status(&self) -> Option<u16> {
		use tokio_websockets::{Error, upgrade};
		match self {
			Self::Upgrade(error) => match **error {
				Error::Upgrade(upgrade::Error::DidNotSwitchProtocols(status)) => Some(status),
				_ => None,
			},
			_ => None,
		}
	}

	/// The WebSocket close frame the relay ended the link with.
	const fn close_frame(&self) -> Option<&CloseFrame> {
		match self {
			Self::Ended(close) => close.as_ref(),
			_ => None,
		}
	}
}

/// What a WebSocket close frame says. The reason is the sender's own text:
/// the protocol limits it to 123 bytes, but logs must still escape it.
#[derive(Clone, Debug)]
pub struct CloseFrame {
	/// The close code (RFC 6455, section 7.4).
	code:   u16,
	/// The reason, often empty.
	reason: String,
}

impl CloseFrame {
	/// What `message` says; `None` when it is not a close message or
	/// carries no code.
	fn of(message: &Message) -> Option<Self> {
		let (code, reason) = message.as_close()?;
		(code != CloseCode::NO_STATUS_RECEIVED)
			.then(|| Self { code: code.into(), reason: reason.to_owned() })
	}

	/// The reason for the log, quoted and escaped; `None` when empty.
	fn shown_reason(&self) -> Option<DebugValue<&str>> {
		(!self.reason.is_empty()).then(|| tracing::field::debug(self.reason.as_str()))
	}
}

/// Whether `addr` is a relayed peer's synthetic address (of an IPv6
/// endpoint, an IPv4 one, or IPv4-mapped): what tells a relayed
/// connection from a direct one.
pub fn is_relayed(addr: SocketAddr) -> bool {
	is_relayed_ip(addr.ip())
}

/// [`is_relayed`] for the address alone (the failure limiter counts a
/// relayed peer by its own address, not by its synthetic `/64`).
pub fn is_relayed_ip(ip: IpAddr) -> bool {
	match ip.to_canonical() {
		IpAddr::V6(ip) => ip.segments()[..3] == SYNTHETIC_V6,
		IpAddr::V4(ip) => ip.octets()[0] == SYNTHETIC_V4,
	}
}

/// The `n`th synthetic address (`n` from 1) for an endpoint of the IPv6
/// family when `v6`, else of IPv4 (24 bits of `n`).
fn synthetic(v6: bool, n: u64) -> SocketAddr {
	let ip = if v6 {
		let [a, b, c] = SYNTHETIC_V6;
		let n = n.to_be_bytes();
		let group = |at: usize| u16::from_be_bytes([n[at], n[at + 1]]);
		IpAddr::V6(Ipv6Addr::new(a, b, c, 0, group(0), group(2), group(4), group(6)))
	} else {
		let [_, _, _, _, _, x, y, z] = n.to_be_bytes();
		IpAddr::V4(Ipv4Addr::new(SYNTHETIC_V4, x, y, z))
	};
	SocketAddr::new(ip, SYNTHETIC_PORT)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Synthetic addresses of either family read as relayed (IPv4 ones also
	/// mapped into IPv6, as an IPv6 endpoint would show them); real ones,
	/// the ULA next door and the broadcast address do not.
	#[test]
	fn synthetic_addresses_and_only_they_read_as_relayed() {
		for n in [1, 2, 0xffff, 0x00ff_ffff] {
			let v6 = synthetic(true, n);
			let v4 = synthetic(false, n);
			assert!(is_relayed(v6), "{v6}");
			assert!(is_relayed(v4), "{v4}");
			let mapped = match v4.ip() {
				IpAddr::V4(ip) => SocketAddr::new(IpAddr::V6(ip.to_ipv6_mapped()), 1),
				IpAddr::V6(_) => unreachable!("an IPv4 endpoint's address"),
			};
			assert!(is_relayed(mapped), "{mapped}");
		}
		assert_ne!(synthetic(true, 1), synthetic(true, 2));
		assert_ne!(synthetic(false, 1), synthetic(false, 2));
		for real in ["192.168.1.69:8377", "[fd7a:115c:a1e0::5]:1", "[fd5e:7e1c:a1a8::1]:1", "[::1]:1"]
		{
			let real: SocketAddr = real.parse().expect("address");
			assert!(!is_relayed(real), "{real}");
		}
		assert!(!is_relayed_ip(IpAddr::V4(Ipv4Addr::BROADCAST)));
	}
}
