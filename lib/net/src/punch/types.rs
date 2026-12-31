//! Shared types for NAT traversal and its signaling protocol.

use std::{
	borrow::Cow,
	fmt,
	net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4},
	str::FromStr,
	time::Duration,
};

use serde::{Deserialize, Serialize};

use super::{
	portmap::Protocol,
	seal::{OVERHEAD, SealError},
};
use crate::{
	NodeId,
	relay::{RelayError, proto::MAX_SIGNAL},
};

const MAX_WIRE_SIGNAL: usize = MAX_SIGNAL - OVERHEAD;

/// One way to establish a connection to a peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Method {
	/// Connect on the local network.
	Lan,
	/// Connect through a shared NAT's public address.
	Hairpin,
	/// Connect over native `IPv6`.
	Ipv6,
	/// Use a router mapping created through `UPnP`.
	Upnp,
	/// Use a router mapping created through NAT-PMP.
	NatPmp,
	/// Use a router mapping created through PCP.
	Pcp,
	/// Punch a path with UDP probes before connecting.
	UdpPunch,
	/// Punch a path with concurrent QUIC handshakes.
	QuicPunch,
	/// Punch a path by guessing the peer's public port.
	PortGuess,
	/// Connect over the relay.
	Relay,
}

impl Method {
	/// All methods, in preference order.
	pub const ALL: [Self; 10] = [
		Self::Lan,
		Self::Hairpin,
		Self::Ipv6,
		Self::Upnp,
		Self::NatPmp,
		Self::Pcp,
		Self::UdpPunch,
		Self::QuicPunch,
		Self::PortGuess,
		Self::Relay,
	];
	/// Direct methods, in preference order.
	pub const DIRECT: [Self; 9] = [
		Self::Lan,
		Self::Hairpin,
		Self::Ipv6,
		Self::Upnp,
		Self::NatPmp,
		Self::Pcp,
		Self::UdpPunch,
		Self::QuicPunch,
		Self::PortGuess,
	];

	/// The stable name used in signaling and diagnostics.
	pub const fn name(self) -> &'static str {
		match self {
			Self::Lan => "lan",
			Self::Hairpin => "hairpin",
			Self::Ipv6 => "ipv6",
			Self::Upnp => "upnp",
			Self::NatPmp => "nat-pmp",
			Self::Pcp => "pcp",
			Self::UdpPunch => "udp-punch",
			Self::QuicPunch => "quic-punch",
			Self::PortGuess => "port-guess",
			Self::Relay => "relay",
		}
	}

	/// Looks up a method by its stable name.
	pub fn from_name(name: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|method| method.name() == name)
	}
}

impl fmt::Display for Method {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.pad(self.name())
	}
}

/// The host's NAT behavior as seen by outside observers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Nat {
	/// The observed address is the host's local address.
	Open,
	/// The public mapping is stable across destinations.
	Easy,
	/// The public mapping varies by destination.
	Hard,
	/// There were not enough observations to classify the NAT.
	#[default]
	Unknown,
}

impl Nat {
	/// The stable name used in signaling and diagnostics.
	pub const fn name(self) -> &'static str {
		match self {
			Self::Open => "open",
			Self::Easy => "easy",
			Self::Hard => "hard",
			Self::Unknown => "unknown",
		}
	}
}

impl fmt::Display for Nat {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.pad(self.name())
	}
}

/// A UDP port the local router mapped for this socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouterMapping {
	/// The protocol that granted the mapping.
	pub protocol:    Protocol,
	/// The mapped address on the router's WAN side.
	pub external:    SocketAddrV4,
	/// Whether the WAN address is private or shared carrier space.
	pub private_wan: bool,
}

impl RouterMapping {
	/// Whether an address is RFC 1918 private or in `100.64.0.0/10`.
	pub const fn is_private_wan(ip: Ipv4Addr) -> bool {
		ip.is_private() || matches!(ip.octets(), [100, 64..=127, ..])
	}
}

/// Local network observations used to assemble an offer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
	/// A private address suitable for LAN connections.
	pub lan:          Option<Ipv4Addr>,
	/// The address of the outbound `IPv4` interface.
	pub local_v4:     Option<Ipv4Addr>,
	/// The public `IPv4` address, when known.
	pub public_v4:    Option<Ipv4Addr>,
	/// The socket's reflected `IPv4` address and port, when known.
	pub reflexive_v4: Option<SocketAddr>,
	/// A routable local `IPv6` address.
	pub ipv6:         Option<Ipv6Addr>,
	/// The local router address, never sent to the peer.
	#[serde(skip)]
	pub gateway:      Option<Ipv4Addr>,
	/// The NAT behavior inferred from outside observations.
	pub nat:          Nat,
	/// A port mapping granted by the local router.
	pub mapped:       Option<RouterMapping>,
}

/// A peer's candidate addresses and traversal capabilities.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
	/// The peer's observed NAT behavior.
	pub nat:        Nat,
	/// The port of the shared UDP socket before NAT translation.
	pub local_port: u16,
	/// Local network addresses for the socket.
	#[serde(default)]
	pub lan:        Vec<SocketAddr>,
	/// `IPv6` addresses for the socket.
	#[serde(default)]
	pub ipv6:       Vec<SocketAddr>,
	/// The socket address observed by a STUN server.
	#[serde(default)]
	pub reflexive:  Option<SocketAddr>,
	/// A port mapping granted by the peer's router.
	#[serde(default)]
	pub mapped:     Option<RouterMapping>,
	/// Additional explicitly configured addresses.
	#[serde(default)]
	pub fixed:      Vec<SocketAddr>,
	/// Whether the peer supports port guessing.
	#[serde(default)]
	pub port_guess: bool,
}

impl Offer {
	/// The reflected `IPv4` address or a non-private router mapping.
	pub fn public_v4(&self) -> Option<Ipv4Addr> {
		if let Some(SocketAddr::V4(reflexive)) = self.reflexive {
			return Some(*reflexive.ip());
		}
		let mapping = self.mapped?;
		let ip = *mapping.external.ip();
		(!mapping.private_wan && !RouterMapping::is_private_wan(ip)).then_some(ip)
	}
}

/// A message exchanged before a direct connection is established.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "kebab-case")]
pub enum WireSignal {
	/// Opens a punch attempt.
	Knock {
		/// The attempt identifier.
		attempt: String,
		/// The initiator's candidates.
		offer:   Offer,
	},
	/// Responds to a punch attempt.
	Answer {
		/// The attempt being answered.
		attempt: String,
		/// The responder's candidates.
		offer:   Offer,
		/// Whether the responder cannot start another attempt.
		#[serde(default)]
		busy:    bool,
	},
	/// Requests a probe of one method.
	ProbeReq {
		/// The attempt identifier.
		attempt: String,
		/// The method to probe.
		method:  Method,
		/// The initiator's candidates.
		offer:   Offer,
	},
	/// Acknowledges a method probe or declines it with a reason.
	ProbeAck {
		/// The attempt being answered.
		attempt: String,
		/// The requested method.
		method:  Method,
		/// The responder's candidates.
		offer:   Offer,
		/// Why the method will not be probed, if applicable.
		#[serde(default)]
		skip:    Option<String>,
	},
}

/// Why a punch signal could not be encoded or decoded.
#[derive(Debug, thiserror::Error)]
pub enum WireSignalError {
	/// The signal would exceed the relay limit once sealed.
	#[error("punch signal exceeds the relay limit when sealed")]
	TooLong,
	/// The signal could not be represented or read as JSON.
	#[error(transparent)]
	Json(#[from] serde_json::Error),
}

impl WireSignal {
	/// Encodes this signal as JSON, leaving room for the seal envelope.
	pub fn encode(&self) -> Result<Vec<u8>, WireSignalError> {
		let json = serde_json::to_vec(self)?;
		if json.len() > MAX_WIRE_SIGNAL {
			return Err(WireSignalError::TooLong);
		}
		Ok(json)
	}

	/// Decodes a JSON signal within the relay's sealed payload budget.
	pub fn decode(json: &[u8]) -> Result<Self, WireSignalError> {
		if json.len() > MAX_WIRE_SIGNAL {
			return Err(WireSignalError::TooLong);
		}
		Ok(serde_json::from_slice(json)?)
	}
}

/// A STUN server by name or `IPv4` address. A name is resolved again for
/// every discovery round.
///
/// Written `stun.example.com`, `stun.example.com:3479` or `192.0.2.1:3478`,
/// optionally after `stun:`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StunServer {
	/// A host name or `IPv4` address.
	pub(super) host: Cow<'static, str>,
	/// Its UDP port.
	pub(super) port: u16,
}

/// Text that names no [`StunServer`].
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is not a STUN server: write its name or IPv4 address, with :port if not 3478")]
pub struct InvalidStunServer(String);

impl StunServer {
	/// The port a server named without one is asked on (RFC 8489 §18.6).
	const DEFAULT_PORT: u16 = 3478;

	/// The server `host` on `port`.
	pub(super) const fn new(host: &'static str, port: u16) -> Self {
		Self { host: Cow::Borrowed(host), port }
	}
}

impl From<SocketAddr> for StunServer {
	fn from(addr: SocketAddr) -> Self {
		Self { host: Cow::Owned(addr.ip().to_string()), port: addr.port() }
	}
}

impl FromStr for StunServer {
	type Err = InvalidStunServer;

	fn from_str(text: &str) -> Result<Self, Self::Err> {
		let invalid = || InvalidStunServer(text.to_owned());
		let server = text.trim();
		let server = server.strip_prefix("stun:").unwrap_or(server);
		let (host, port) = match server.split_once(':') {
			Some((host, port)) => (host, port.parse().map_err(|_| invalid())?),
			None => (server, Self::DEFAULT_PORT),
		};
		let named = !host.is_empty()
			&& host
				.bytes()
				.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'));
		if !named || port == 0 {
			return Err(invalid());
		}
		Ok(Self { host: Cow::Owned(host.to_owned()), port })
	}
}

/// Settings for discovering addresses and starting punch attempts.
#[derive(Clone, Debug)]
pub struct PunchConfig {
	/// `None` uses the built-in public STUN servers; an empty list disables
	/// STUN. [`Puncher::set_stun_servers`](super::Puncher::set_stun_servers)
	/// changes it later.
	pub stun_servers:              Option<Vec<StunServer>>,
	/// Whether to request a port mapping from the local router.
	pub portmap:                   bool,
	/// Whether to connect through the relay when direct methods fail.
	pub allow_relay_fallback:      bool,
	/// Maximum number of simultaneous punch attempts.
	pub max_concurrent_punches:    usize,
	/// Maximum number of simultaneous port-guess attempts.
	pub max_concurrent_port_guess: usize,
	/// Delay before starting the second tier of methods.
	pub tier2_delay:               Duration,
	/// Delay before starting the third tier of methods.
	pub tier3_delay:               Duration,
	/// Number of sockets to open for a port-guess attempt.
	pub port_guess_sockets:        u16,
	/// Override the NAT discovered for this host.
	pub force_nat:                 Option<Nat>,
}

impl PunchConfig {
	/// Defaults for a host that accepts connections.
	pub const fn for_server() -> Self {
		Self {
			stun_servers: None,
			portmap: true,
			allow_relay_fallback: true,
			max_concurrent_punches: 16,
			max_concurrent_port_guess: 2,
			tier2_delay: Duration::from_millis(700),
			tier3_delay: Duration::from_secs(2),
			#[cfg(any(target_os = "ios", target_os = "android"))]
			port_guess_sockets: 64,
			#[cfg(not(any(target_os = "ios", target_os = "android")))]
			port_guess_sockets: 256,
			force_nat: None,
		}
	}

	/// Defaults for a dialing client.
	///
	/// Router mapping is enabled on desktop targets and disabled on mobile
	/// targets, where gateway discovery can trigger the Local Network dialog.
	pub const fn for_client() -> Self {
		let mut config = Self::for_server();
		config.portmap = cfg!(desktop);
		config
	}
}

impl Default for PunchConfig {
	fn default() -> Self {
		Self::for_client()
	}
}

/// The outcome of probing one connection method.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MethodOutcome {
	/// The method reached the peer.
	Ok {
		/// Time spent establishing the path.
		elapsed: Duration,
		/// Local socket address of the established path.
		local:   SocketAddr,
		/// Peer socket address of the established path.
		peer:    SocketAddr,
	},
	/// The method ran but did not reach the peer.
	Failed {
		/// Why this method failed.
		reason: String,
	},
	/// The method did not run.
	Skipped {
		/// Why this method was skipped.
		reason: String,
	},
}

/// Diagnostic results for probing paths to one peer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeReport {
	/// The peer whose paths were probed.
	pub peer:            NodeId,
	/// The local host's NAT behavior.
	pub local_nat:       Nat,
	/// The peer's reported NAT behavior.
	pub peer_nat:        Nat,
	/// The local public `IPv4` address, when known.
	pub local_public_v4: Option<Ipv4Addr>,
	/// The peer's public `IPv4` address, when known.
	pub peer_public_v4:  Option<Ipv4Addr>,
	/// The result for each method, in display order.
	pub results:         Vec<(Method, MethodOutcome)>,
}

impl fmt::Display for ProbeReport {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		writeln!(f, "Peer: {}", self.peer)?;
		for (label, nat, public_v4) in [
			("Local", self.local_nat, self.local_public_v4),
			("Peer", self.peer_nat, self.peer_public_v4),
		] {
			write!(f, "{label} NAT: {nat}, public IPv4: ")?;
			if let Some(ip) = public_v4 {
				writeln!(f, "{ip}")?;
			} else {
				writeln!(f, "-")?;
			}
		}
		writeln!(f)?;
		write!(f, "{:<10}  {:<7}  {:>9}  Details", "Method", "Status", "Time (ms)")?;
		for (method, outcome) in &self.results {
			write!(f, "\n{method:<10}  ")?;
			match outcome {
				MethodOutcome::Ok { elapsed, local, peer } => {
					let millis = elapsed.as_millis();
					write!(f, "{:<7}  {millis:>9}  peer {peer}, local {local}", "ok")?;
				},
				MethodOutcome::Failed { reason } => {
					write!(f, "{:<7}  {:>9}  {reason}", "failed", "-")?;
				},
				MethodOutcome::Skipped { reason } => {
					write!(f, "{:<7}  {:>9}  {reason}", "skipped", "-")?;
				},
			}
		}
		Ok(())
	}
}

/// Why a punch attempt did not establish a connection.
#[derive(Debug, thiserror::Error)]
pub enum PunchError {
	/// The relay could not carry the punch signaling or connection.
	#[error(transparent)]
	Relay(#[from] RelayError),
	/// An offer could not be sealed or authenticated.
	#[error(transparent)]
	Seal(#[from] SealError),
	/// QUIC could not start a connection.
	#[error(transparent)]
	Connect(#[from] noq::ConnectError),
	/// A QUIC connection failed after starting.
	#[error(transparent)]
	Connection(#[from] noq::ConnectionError),
	/// No method succeeded within the overall time limit.
	#[error("punch timed out after {0:?}")]
	Timeout(Duration),
	/// All eligible methods failed, with their reasons.
	#[error("punch methods exhausted: {0:?}")]
	Exhausted(Vec<(Method, String)>),
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn stun_servers_read_as_people_write_them() {
		let server = |text: &str| {
			text
				.parse::<StunServer>()
				.map(|server| (server.host.into_owned(), server.port))
		};
		for (text, host, port) in [
			("stun.example.com", "stun.example.com", 3478),
			(" stun:stun.example.com:3479 ", "stun.example.com", 3479),
			("192.0.2.1:19302", "192.0.2.1", 19302),
		] {
			assert_eq!(server(text), Ok((host.to_owned(), port)), "{text:?}");
		}
		for text in [
			"",
			":3478",
			"stun.example.com:",
			"stun.example.com:0",
			"a:b:1",
			"[2001:db8::1]:3478",
			"a/b",
		] {
			assert!(server(text).is_err(), "{text:?}");
		}
	}

	#[test]
	fn method_names_round_trip() {
		let names = [
			"lan",
			"hairpin",
			"ipv6",
			"upnp",
			"nat-pmp",
			"pcp",
			"udp-punch",
			"quic-punch",
			"port-guess",
			"relay",
		];
		for (method, name) in Method::ALL.into_iter().zip(names) {
			assert_eq!(method.name(), name);
			assert_eq!(Method::from_name(name), Some(method));
		}
		assert_eq!(Method::DIRECT, Method::ALL[..9]);
		assert_eq!(Method::from_name("unknown"), None);
	}

	#[test]
	fn wire_signals_round_trip() {
		let attempt = String::from("attempt-1");
		let offer = Offer {
			nat:        Nat::Easy,
			local_port: 4321,
			lan:        vec!["192.168.1.2:4321".parse().unwrap()],
			ipv6:       vec!["[2001:db8::2]:4321".parse().unwrap()],
			reflexive:  Some("192.0.2.2:50000".parse().unwrap()),
			mapped:     Some(RouterMapping {
				protocol:    Protocol::NatPmp,
				external:    "192.0.2.2:4321".parse().unwrap(),
				private_wan: false,
			}),
			fixed:      vec!["192.0.2.3:4321".parse().unwrap()],
			port_guess: true,
		};
		let signals = [
			("knock", WireSignal::Knock { attempt: attempt.clone(), offer: offer.clone() }),
			("answer", WireSignal::Answer {
				attempt: attempt.clone(),
				offer:   offer.clone(),
				busy:    true,
			}),
			("probe-req", WireSignal::ProbeReq {
				attempt: attempt.clone(),
				method:  Method::NatPmp,
				offer:   offer.clone(),
			}),
			("probe-ack", WireSignal::ProbeAck {
				attempt,
				method: Method::NatPmp,
				offer,
				skip: Some(String::from("no router mapping")),
			}),
		];
		for (kind, signal) in signals {
			let encoded = signal.encode().unwrap();
			let json: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
			assert_eq!(json["k"], kind);
			assert_eq!(WireSignal::decode(&encoded).unwrap(), signal);
		}
	}

	#[test]
	fn wire_signals_reserve_room_for_the_seal() {
		let offer = Offer::default();
		let base = WireSignal::Knock { attempt: String::new(), offer: offer.clone() };
		let mut attempt = "a".repeat(MAX_SIGNAL - OVERHEAD - base.encode().unwrap().len());
		let at_limit = WireSignal::Knock { attempt: attempt.clone(), offer: offer.clone() };
		let encoded = at_limit.encode().unwrap();
		assert_eq!(encoded.len() + OVERHEAD, MAX_SIGNAL);
		assert_eq!(WireSignal::decode(&encoded).unwrap(), at_limit);

		attempt.push('a');
		let over_limit = WireSignal::Knock { attempt, offer };
		assert!(matches!(over_limit.encode(), Err(WireSignalError::TooLong)));
		let json = serde_json::to_vec(&over_limit).unwrap();
		assert!(matches!(WireSignal::decode(&json), Err(WireSignalError::TooLong)));
	}

	#[test]
	fn host_gateway_does_not_cross_the_wire() {
		let host = HostInfo {
			gateway: Some(Ipv4Addr::new(192, 168, 1, 1)),
			lan: Some(Ipv4Addr::new(192, 168, 1, 2)),
			..HostInfo::default()
		};
		let json = serde_json::to_value(&host).unwrap();
		assert!(json.get("gateway").is_none());
		let decoded: HostInfo = serde_json::from_value(json).unwrap();
		assert_eq!(decoded, HostInfo { gateway: None, ..host });
	}

	#[test]
	fn private_wan_includes_rfc1918_and_cgnat() {
		for (ip, private) in [
			([10, 0, 0, 1], true),
			([172, 16, 0, 1], true),
			([192, 168, 1, 1], true),
			([100, 64, 0, 0], true),
			([100, 127, 255, 255], true),
			([100, 63, 255, 255], false),
			([100, 128, 0, 0], false),
			([8, 8, 8, 8], false),
		] {
			assert_eq!(RouterMapping::is_private_wan(Ipv4Addr::from(ip)), private, "{ip:?}");
		}
	}

	#[test]
	fn offer_prefers_reflection_and_excludes_private_mappings() {
		let mut offer = Offer {
			reflexive: Some("192.0.2.10:4321".parse().unwrap()),
			mapped: Some(RouterMapping {
				protocol:    Protocol::Pcp,
				external:    "192.0.2.11:4321".parse().unwrap(),
				private_wan: false,
			}),
			..Offer::default()
		};
		assert_eq!(offer.public_v4(), Some(Ipv4Addr::new(192, 0, 2, 10)));
		offer.reflexive = Some("[2001:db8::1]:4321".parse().unwrap());
		assert_eq!(offer.public_v4(), Some(Ipv4Addr::new(192, 0, 2, 11)));
		offer.mapped.as_mut().unwrap().external = "100.64.0.1:4321".parse().unwrap();
		assert_eq!(offer.public_v4(), None);
	}

	#[test]
	fn probe_report_formats_an_aligned_table() {
		let peer = NodeId::Hybrid([0x42; 32]);
		let report = ProbeReport {
			peer,
			local_nat: Nat::Easy,
			peer_nat: Nat::Hard,
			local_public_v4: Some(Ipv4Addr::new(192, 0, 2, 20)),
			peer_public_v4: None,
			results: vec![
				(Method::Lan, MethodOutcome::Ok {
					elapsed: Duration::from_millis(12),
					local:   "192.168.1.2:4321".parse().unwrap(),
					peer:    "192.168.1.3:4322".parse().unwrap(),
				}),
				(Method::Hairpin, MethodOutcome::Failed { reason: String::from("timed out") }),
				(Method::QuicPunch, MethodOutcome::Skipped { reason: String::from("no candidate") }),
			],
		};
		let text = report.to_string();
		let mut lines = text.lines();
		let heading = format!("Peer: {peer}");
		assert_eq!(lines.next(), Some(heading.as_str()));
		assert_eq!(lines.collect::<Vec<_>>(), [
			"Local NAT: easy, public IPv4: 192.0.2.20",
			"Peer NAT: hard, public IPv4: -",
			"",
			"Method      Status   Time (ms)  Details",
			"lan         ok              12  peer 192.168.1.3:4322, local 192.168.1.2:4321",
			"hairpin     failed           -  timed out",
			"quic-punch  skipped          -  no candidate",
		]);
	}
}
