//! Whose key answers at an address: a QUIC handshake to it, completed and
//! closed at once, with nothing pinned or sent.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use noq::crypto::rustls::HandshakeData;
use rustls::NamedGroup;

use crate::{
	Conn, NodeId,
	tls::{self, TlsOpts},
};

/// A probe's client endpoint for `addr`. Handshake retries can also
/// batch datagrams, so Windows needs the direct dialer's send path.
///
/// # Errors
/// When the client socket cannot be bound or registered.
pub fn endpoint(addr: SocketAddr) -> std::io::Result<noq::Endpoint> {
	let local = if addr.is_ipv6() {
		SocketAddr::from(([0u16; 8], 0))
	} else {
		SocketAddr::from(([0u8; 4], 0))
	};
	if cfg!(windows) {
		crate::live::endpoint(local)
	} else {
		noq::Endpoint::client(local)
	}
}

/// The key exchange `connecting`'s handshake agrees on, once the server
/// answered: known before its key is checked, so also of a handshake that
/// key then fails. `None` when nothing answers.
pub async fn key_exchange(connecting: &mut noq::Connecting) -> Option<NamedGroup> {
	let agreed = connecting.handshake_data().await.ok()?;
	agreed
		.downcast::<HandshakeData>()
		.ok()?
		.negotiated_key_exchange_group
}

/// The node whose key (hybrid, or Ed25519 before the cutoff) `addr`
/// presents for `alpn`.
///
/// The handshake
/// takes whichever it presents, then the probe closes the connection and
/// waits (up to `timeout`, as long as the handshake may take) for the
/// server's answering close, so the server lets the connection go at once
/// instead of holding its handshake slot until its deadline.
///
/// `None` when nothing answers in time, the handshake fails (an Ed25519
/// key past the cutoff), the server speaks no `alpn`, or its key is no
/// node's: the node is the one the completed handshake proved. The TLS
/// server name sent is `alpn` when that is a DNS name (`tern`), else
/// `stencil-node`.
pub async fn probe(addr: SocketAddr, alpn: &'static [u8], timeout: Duration) -> Option<NodeId> {
	let opts = TlsOpts {
		alpns:           vec![alpn],
		idle:            timeout,
		bidi:            0,
		uni:             0,
		early_data:      true,
		client_auth:     tls::ClientAuth::Off,
		max_udp_payload: tls::DEFAULT_UDP_PAYLOAD,
		congestion:      tls::Congestion::Cubic,
		legacy_until:    crate::LEGACY_UNTIL,
	};
	let config = tls::probe_config(Arc::default(), &opts).ok()?;
	let endpoint = endpoint(addr).ok()?;
	let name = std::str::from_utf8(alpn)
		.ok()
		.filter(|name| rustls::pki_types::ServerName::try_from(*name).is_ok())
		.unwrap_or("stencil-node");
	let connecting = endpoint.connect_with(config, addr, name).ok()?;
	let conn = tokio::time::timeout(timeout, connecting).await.ok()?.ok()?;
	let node = Conn::from(conn.clone()).peer_node();
	conn.close(0u32.into(), b"probe");
	let _ = tokio::time::timeout(timeout, endpoint.wait_all_draining()).await;
	node
}

/// [`probe`] of every address in `addrs` in parallel, blocking until all
/// are done; in the order of `addrs`.
pub fn probe_all(
	addrs: &[SocketAddr],
	alpn: &'static [u8],
	timeout: Duration,
) -> Vec<Option<NodeId>> {
	let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
	else {
		return vec![None; addrs.len()];
	};
	runtime.block_on(async {
		let probes: Vec<_> = addrs
			.iter()
			.map(|&addr| {
				tokio::spawn(tracing::Instrument::instrument(
					probe(addr, alpn, timeout),
					tracing::debug_span!("remote_probe", address = %addr),
				))
			})
			.collect();
		let mut out = Vec::with_capacity(probes.len());
		for probe in probes {
			out.push(probe.await.unwrap_or(None));
		}
		out
	})
}
