//! Whether a node's relay answers ([`probe_relay`]), and what to tell
//! someone when it does not ([`hint`]).

use std::time::Duration;

use stencil_i18n::tr;

use super::{RelayError, link};
use crate::infra::Infra;

/// What to tell someone whose relay is out of reach.
pub const PROXY_HINT: &str = "behind an HTTP proxy? give the service HTTPS_PROXY (and NO_PROXY)";
/// What to tell someone whose relay presented a certificate the OS trust
/// store does not vouch for.
pub const TRUST_HINT: &str = "a TLS-inspecting proxy (Zscaler and the like)? install its root \
                              certificate in the system trust store (the System keychain on macOS)";

/// What to tell someone whose relay failed with `error`: [`TRUST_HINT`]
/// for a certificate this host does not trust, else [`PROXY_HINT`].
pub const fn hint(error: &RelayError) -> &'static str {
	match error {
		RelayError::Untrusted(_) => TRUST_HINT,
		_ => PROXY_HINT,
	}
}

/// The relay hint in the active locale, for display to the user.
pub fn hint_localized(error: &RelayError) -> std::borrow::Cow<'static, str> {
	match error {
		RelayError::Untrusted(_) => tr!("relay_hint.trust"),
		_ => tr!("relay_hint.proxy", https_proxy = "HTTPS_PROXY", no_proxy = "NO_PROXY").into(),
	}
}

/// Whether `infra`'s relay answers within `timeout`.
///
/// It checks TCP (through its proxy's `CONNECT`,
/// [`crate::infra::proxy_for`]) and the relay's TLS handshake (none for a
/// plain `http://` relay), as the node's link checks them.
///
/// # Errors
/// Why it did not: [`RelayError::NoRelay`] without one, the proxy's
/// refusal, a certificate this host does not trust
/// ([`RelayError::Untrusted`], through a TLS-inspecting proxy), or what
/// else failed.
pub async fn probe_relay(infra: &Infra, timeout: Duration) -> Result<(), RelayError> {
	let target = infra.relay.as_ref().ok_or(RelayError::NoRelay)?;
	let tls = link::client_tls(target)?;
	tokio::time::timeout(timeout, link::open(target, tls.as_ref(), &infra.proxy))
		.await
		.map_err(|_| RelayError::Timeout(timeout))?
		.map(drop)
}

#[cfg(all(test, feature = "server"))]
mod tests {
	use std::{net::Ipv4Addr, sync::Arc};

	use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
	use tokio::{
		io::{AsyncReadExt as _, AsyncWriteExt as _},
		net::{TcpListener, TcpStream},
	};
	use url::Url;

	use super::*;
	use crate::{infra::ProxyMode, relay::RelayTarget};

	/// Reads a request head from `socket`, whole.
	async fn request(socket: &mut TcpStream) -> Vec<u8> {
		let mut request = Vec::new();
		let mut byte = [0; 1];
		while !request.ends_with(b"\r\n\r\n") {
			socket.read_exact(&mut byte).await.expect("the request");
			request.push(byte[0]);
		}
		request
	}

	/// A proxy on loopback serving one client with `serve`, and the
	/// infrastructure that reaches `relay.example` through it.
	async fn behind_proxy<F, Fut>(serve: F) -> (Infra, tokio::task::JoinHandle<()>)
	where
		F: FnOnce(TcpStream) -> Fut + Send + 'static,
		Fut: Future<Output = ()> + Send,
	{
		let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
			.await
			.expect("a listener");
		let port = listener.local_addr().expect("bound").port();
		let serving = tokio::spawn(async move {
			let (socket, _) = listener.accept().await.expect("a client");
			serve(socket).await;
		});
		let proxy = Url::parse(&format!("http://127.0.0.1:{port}")).expect("a proxy URL");
		let relay = Url::parse("https://relay.example").expect("a relay URL");
		let infra = Infra { relay: Some(RelayTarget::new(relay)), proxy: ProxyMode::Url(proxy) };
		(infra, serving)
	}

	/// The field matrix's TLS-inspecting-proxy row (tern-wip's
	/// net/TESTING.md): through a proxy that presents its own certificate
	/// for the relay, the relay reads as untrusted, and the hint says to
	/// install the proxy's root.
	#[tokio::test]
	async fn a_relay_behind_an_inspecting_proxy_reads_as_untrusted() {
		let (infra, proxying) = behind_proxy(|mut socket| async move {
			let head = request(&mut socket).await;
			assert!(head.starts_with(b"CONNECT relay.example:443 "), "a CONNECT for the relay");
			socket
				.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
				.await
				.expect("the answer");
			let minted = rcgen::generate_simple_self_signed(vec![String::from("relay.example")])
				.expect("a certificate");
			let key =
				PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(minted.signing_key.serialize_der()));
			let cert: CertificateDer<'static> = minted.cert.der().clone();
			let config = rustls::ServerConfig::builder_with_provider(stencil_tls::provider())
				.with_safe_default_protocol_versions()
				.expect("TLS versions")
				.with_no_client_auth()
				.with_single_cert(vec![cert], key)
				.expect("a server config");
			let _ = tokio_rustls::TlsAcceptor::from(Arc::new(config))
				.accept(socket)
				.await;
		})
		.await;
		let error = probe_relay(&infra, Duration::from_secs(10))
			.await
			.expect_err("the minted certificate is refused");
		proxying.await.expect("the proxy ends");
		assert!(matches!(error, RelayError::Untrusted(_)), "{error:?}");
		assert_eq!(hint(&error), TRUST_HINT);
	}

	/// A proxy that refuses the tunnel says so with its status line, read
	/// whole even when the proxy closes right after answering.
	#[tokio::test]
	async fn a_proxy_that_refuses_the_tunnel_says_so() {
		let (infra, proxying) = behind_proxy(|mut socket| async move {
			let _ = request(&mut socket).await;
			let _ = socket.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await;
		})
		.await;
		let error = probe_relay(&infra, Duration::from_secs(10))
			.await
			.expect_err("no tunnel");
		proxying.await.expect("the proxy ends");
		let RelayError::Proxy { status } = &error else {
			panic!("the proxy's refusal, not {error:?}");
		};
		assert_eq!(status, "HTTP/1.1 403 Forbidden");
		assert_eq!(hint(&error), PROXY_HINT);
	}
}
