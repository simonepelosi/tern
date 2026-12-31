//! Owns UDP mappings made through `UPnP` IGD, NAT-PMP, or PCP.

mod natpmp;
mod pcp;
mod upnp;

use std::{
	fmt, io,
	net::{Ipv4Addr, SocketAddrV4},
	time::Duration,
};

use tokio::{
	net::UdpSocket,
	time::{Instant, timeout_at},
};

const LIFETIME: u32 = 600;

/// Whether a router mapping may fall back to a permanent `UPnP` lease.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LeasePolicy {
	/// Allow a permanent lease if the gateway rejects finite leases (SOAP fault
	/// 725).
	#[default]
	AllowPermanent,
	/// Require a finite lease so mappings expire if the process exits without
	/// unmapping.
	FiniteOnly,
}

/// A router mapping protocol.
#[derive(
	Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
	/// `UPnP` Internet Gateway Device.
	Upnp,
	/// NAT Port Mapping Protocol.
	NatPmp,
	/// Port Control Protocol.
	Pcp,
}

impl Protocol {
	/// Every supported router mapping protocol.
	pub const ALL: [Self; 3] = [Self::Upnp, Self::NatPmp, Self::Pcp];

	const fn name(self) -> &'static str {
		match self {
			Self::Upnp => upnp::NAME,
			Self::NatPmp => natpmp::NAME,
			Self::Pcp => pcp::NAME,
		}
	}
}

impl fmt::Display for Protocol {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.name())
	}
}

/// Why a router mapping operation could not complete.
#[derive(Debug, thiserror::Error)]
pub enum PortmapError {
	/// The host has no IPv4 gateway.
	#[error("no IPv4 gateway")]
	NoGateway,
	/// The host has no local IPv4 address on the gateway's network.
	#[error("no local IPv4 address")]
	NoLocalIpv4,
	/// A socket operation failed.
	#[error(transparent)]
	Io(#[from] io::Error),
	/// A gateway operation exceeded its deadline.
	#[error("router mapping request timed out")]
	Timeout,
	/// The gateway rejected a request or sent an invalid response.
	#[error("{protocol}: {detail}")]
	Protocol {
		/// The protocol reporting the error.
		protocol: &'static str,
		/// The reason for the failure.
		detail:   String,
	},
	/// The `UPnP` gateway returned a SOAP fault.
	#[error("UPnP SOAP fault {code}: {description}")]
	SoapFault {
		/// The numeric `UPnP` error code.
		code:        u16,
		/// The gateway's description of the fault.
		description: String,
	},
	/// The gateway returned an unsuccessful HTTP status.
	#[error("UPnP HTTP {status}: {detail}")]
	Http {
		/// The HTTP status code.
		status: u16,
		/// The request or fault description.
		detail: String,
	},
	/// A `UPnP` URL is invalid or does not point to the IPv4 gateway.
	#[error("invalid UPnP gateway URL: {0}")]
	InvalidUrl(String),
	/// A PCP mapping nonce could not be generated.
	#[error("could not generate a PCP mapping nonce")]
	Random(#[source] getrandom::Error),
}

/// An owned UDP mapping, deleted explicitly or best-effort when dropped.
pub struct Mapping {
	/// The gateway protocol that created this mapping.
	pub protocol: Protocol,
	/// The router's external IPv4 address and assigned UDP port.
	pub external: SocketAddrV4,
	/// The granted lifetime, or zero for a permanent-only `UPnP` lease.
	pub lifetime: Duration,
	lease:        Option<Lease>,
}

enum Lease {
	Upnp(upnp::Lease),
	NatPmp { gateway: Ipv4Addr, lan: Ipv4Addr, port: u16 },
	Pcp { gateway: Ipv4Addr, lan: Ipv4Addr, port: u16, nonce: [u8; 12] },
}

impl Lease {
	async fn delete(&self) -> Result<(), PortmapError> {
		match self {
			Self::Upnp(lease) => lease.delete().await,
			Self::NatPmp { gateway, lan, port } => natpmp::delete(*gateway, *lan, *port).await,
			Self::Pcp { gateway, lan, port, nonce } => {
				pcp::delete(*gateway, *lan, *port, *nonce).await
			},
		}
	}
}

impl Mapping {
	/// Requests a fresh ten-minute lease and records the granted lifetime and
	/// endpoint.
	///
	/// # Errors
	/// Returns a gateway or I/O error if the mapping could not be renewed.
	pub async fn renew(&mut self) -> Result<(), PortmapError> {
		let lease = self.lease.as_ref().expect("an owned mapping has a lease");
		let (external, lifetime) = match lease {
			Lease::Upnp(lease) => (self.external, lease.add().await?),
			Lease::NatPmp { gateway, lan, port } => {
				let (assigned, lifetime) =
					natpmp::renew(*gateway, *lan, *port, self.external.port()).await?;
				(SocketAddrV4::new(*self.external.ip(), assigned), lifetime)
			},
			Lease::Pcp { gateway, lan, port, nonce } => {
				pcp::renew(*gateway, *lan, *port, *nonce, self.external).await?
			},
		};
		self.external = external;
		self.lifetime = lifetime;
		Ok(())
	}

	/// Deletes the mapping; cancellation retains best-effort drop cleanup.
	///
	/// # Errors
	/// Returns a gateway or I/O error if deletion was not confirmed.
	pub async fn delete(mut self) -> Result<(), PortmapError> {
		if let Some(lease) = self.lease.as_ref() {
			lease.delete().await?;
			self.lease = None;
		}
		Ok(())
	}

	async fn finish(
		mut self,
		grant: Result<(SocketAddrV4, Duration), PortmapError>,
	) -> Result<Self, PortmapError> {
		match grant {
			Ok((external, lifetime)) => {
				self.external = external;
				self.lifetime = lifetime;
				Ok(self)
			},
			Err(error) => {
				let _ = self.delete().await;
				Err(error)
			},
		}
	}
}

impl Drop for Mapping {
	fn drop(&mut self) {
		let Some(lease) = self.lease.take() else {
			return;
		};
		let delete = async move {
			let _ = lease.delete().await;
		};
		if let Ok(runtime) = tokio::runtime::Handle::try_current() {
			runtime.spawn(delete);
		} else {
			let _ = stencil_thread::Builder::new("punch-unmap", stencil_thread::Qos::Background)
				.spawn(move || {
					if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
						.enable_all()
						.build()
					{
						runtime.block_on(delete);
					}
				});
		}
	}
}

/// Maps `port` on the IPv4 gateway using the given protocol, LAN address and
/// lease policy.
///
/// # Errors
/// Returns an error if an address is missing or the gateway does not grant a
/// mapping.
pub async fn map(
	protocol: Protocol,
	gateway: Ipv4Addr,
	lan: Ipv4Addr,
	port: u16,
	policy: LeasePolicy,
) -> Result<Mapping, PortmapError> {
	if gateway.is_unspecified() {
		return Err(PortmapError::NoGateway);
	}
	if lan.is_unspecified() {
		return Err(PortmapError::NoLocalIpv4);
	}
	if port == 0 {
		return Err(protocol_error(protocol.name(), "cannot map UDP port zero"));
	}
	match protocol {
		Protocol::Upnp => upnp::map(gateway, lan, port, policy).await,
		Protocol::NatPmp => natpmp::map(gateway, lan, port).await,
		Protocol::Pcp => pcp::map(gateway, lan, port).await,
	}
}

/// Tries PCP, NAT-PMP, then `UPnP`, preferring a mapping with a non-private IP.
///
/// # Errors
/// Returns an error if none of the protocols can supply a mapping.
pub async fn map_any(
	gateway: Ipv4Addr,
	lan: Ipv4Addr,
	port: u16,
	policy: LeasePolicy,
) -> Result<Mapping, PortmapError> {
	let mut result = map(Protocol::Pcp, gateway, lan, port, policy).await;
	let mut private = [None; 2];
	for (next, fallback) in [Protocol::NatPmp, Protocol::Upnp]
		.into_iter()
		.zip(&mut private)
	{
		if let Ok(mapping) = result {
			if !mapping.external.ip().is_private() {
				return Ok(mapping);
			}
			// Protocols can share the same gateway mapping table. Delete before
			// trying the next protocol so cleanup cannot remove its mapping.
			*fallback = Some(mapping.protocol);
			let _ = mapping.delete().await;
		}
		result = map(next, gateway, lan, port, policy).await;
	}
	let last_error = match result {
		Ok(mapping) => {
			if !mapping.external.ip().is_private() || private == [None; 2] {
				return Ok(mapping);
			}
			let _ = mapping.delete().await;
			None
		},
		Err(error) => Some(error),
	};
	for protocol in private.into_iter().flatten() {
		if let Ok(mapping) = map(protocol, gateway, lan, port, policy).await {
			return Ok(mapping);
		}
	}
	if let Some(error) = last_error {
		Err(error)
	} else {
		// UPnP succeeded with a private address, but the more preferred
		// protocols' private mappings could not be reacquired.
		map(Protocol::Upnp, gateway, lan, port, policy).await
	}
}

fn protocol_error(protocol: &'static str, detail: impl Into<String>) -> PortmapError {
	PortmapError::Protocol { protocol, detail: detail.into() }
}

fn external_ipv4(protocol: &'static str, ip: Ipv4Addr) -> Result<Ipv4Addr, PortmapError> {
	if ip.is_unspecified()
		|| ip.is_multicast()
		|| ip.is_broadcast()
		|| ip.is_loopback()
		|| ip.is_link_local()
	{
		return Err(protocol_error(protocol, format!("invalid external IPv4 address {ip}")));
	}
	Ok(ip)
}

async fn control_socket(gateway: Ipv4Addr, lan: Ipv4Addr) -> Result<UdpSocket, PortmapError> {
	let socket = UdpSocket::bind(SocketAddrV4::new(lan, 0)).await?;
	socket.connect(SocketAddrV4::new(gateway, 5351)).await?;
	Ok(socket)
}

async fn exchange<const N: usize>(
	socket: &UdpSocket,
	request: &[u8],
	mut accept: impl FnMut(&[u8]) -> Result<bool, PortmapError>,
) -> Result<[u8; N], PortmapError> {
	let deadline = Instant::now() + Duration::from_secs(2);
	let mut delay = Duration::from_millis(250);
	let mut bytes = [0; N];
	while Instant::now() < deadline {
		timeout_at(deadline, socket.send(request))
			.await
			.map_err(|_| PortmapError::Timeout)??;
		let until = (Instant::now() + delay).min(deadline);
		while Instant::now() < until {
			let Ok(received) = timeout_at(until, socket.recv(&mut bytes)).await else {
				break;
			};
			let n = received?;
			if accept(&bytes[..n])? {
				return Ok(bytes);
			}
		}
		delay *= 2;
	}
	Err(PortmapError::Timeout)
}

const fn read_u16(bytes: &[u8], at: usize) -> u16 {
	u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

const fn read_u32(bytes: &[u8], at: usize) -> u32 {
	u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}
