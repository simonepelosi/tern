//! ureq agents: the settings each starts from ([`config`]), and name lookups
//! on the blocking pool ([`agent`]).
//!
//! ureq takes ring's TLS provider unless told otherwise, which has no
//! post-quantum key exchange. [`config`] and [`tls`] name
//! [`stencil_tls::provider`]; `clippy.toml` bans ureq's own constructors, so
//! every agent begins with one of them.
//!
//! ureq's own resolver looks a name up on a fresh `std::thread` whenever a
//! request has a deadline, and panics when the OS refuses that thread (out of
//! memory or thread slots). [`Resolver`] queues the lookup on
//! [`blocking`](crate::blocking) instead, whose threads are reused: no
//! thread starts per request, and a refused one only makes the lookup wait.

use std::io;

use ureq::{
	Agent,
	config::{Config, ConfigBuilder},
	http::Uri,
	tls::{RootCerts, TlsConfig, TlsProvider},
	typestate::AgentScope,
	unversioned::{
		resolver::{self, DefaultResolver, ResolvedSocketAddrs},
		transport::{DefaultConnector, NextTimeout, time::Duration},
	},
};

use crate::{Qos, blocking};

/// What an agent's settings start from: ureq's defaults, with [`tls`]
/// trusting the platform's certificates.
pub fn config() -> ConfigBuilder<AgentScope> {
	#[expect(clippy::disallowed_methods, reason = "the one place agents' settings start")]
	let config = Agent::config_builder();
	config.tls_config(tls(RootCerts::PlatformVerifier))
}

/// TLS through rustls with [`stencil_tls::provider`], trusting `roots`.
pub fn tls(roots: RootCerts) -> TlsConfig {
	#[expect(clippy::disallowed_methods, reason = "the one place agents' TLS settings start")]
	let tls = TlsConfig::builder();
	tls.provider(TlsProvider::Rustls)
		.root_certs(roots)
		.unversioned_rustls_crypto_provider(stencil_tls::provider())
		.build()
}

/// An agent with ureq's own connector (TCP, proxies, TLS) and [`Resolver`].
pub fn agent(config: Config) -> Agent {
	Agent::with_parts(config, DefaultConnector::default(), Resolver)
}

/// ureq's [`DefaultResolver`], with the lookup a deadline bounds run on the
/// blocking pool.
#[derive(Clone, Copy, Debug, Default)]
pub struct Resolver;

impl resolver::Resolver for Resolver {
	fn resolve(
		&self,
		uri: &Uri,
		config: &Config,
		timeout: NextTimeout,
	) -> Result<ResolvedSocketAddrs, ureq::Error> {
		// Without a deadline ureq looks up on the calling thread.
		if timeout.after.is_not_happening() {
			return DefaultResolver::default().resolve(uri, config, timeout);
		}
		let (uri, config) = (uri.clone(), config.clone());
		let unbounded = NextTimeout { after: Duration::NotHappening, ..timeout };
		let (sender, receiver) = flume::bounded(1);
		blocking::run(Qos::User, move || {
			// The caller gave up at its deadline while the lookup was queued.
			if !sender.is_disconnected() {
				let _ = sender.send(DefaultResolver::default().resolve(&uri, &config, unbounded));
			}
		})?;
		match receiver.recv_timeout(*timeout.after) {
			Ok(resolved) => resolved,
			Err(flume::RecvTimeoutError::Timeout) => Err(ureq::Error::Timeout(timeout.reason)),
			Err(flume::RecvTimeoutError::Disconnected) => {
				Err(io::Error::other("the name lookup ended without an answer").into())
			},
		}
	}
}

#[cfg(test)]
mod tests {
	use std::{
		io::{BufRead as _, BufReader, Write as _},
		net::{Ipv4Addr, TcpListener},
		sync::Arc,
		time::Duration,
	};

	use rustls::{
		NamedGroup, ServerConfig, ServerConnection, StreamOwned,
		pki_types::{CertificateDer, PrivateKeyDer},
	};
	use ureq::tls::{Certificate, RootCerts};

	use super::{agent, config, tls};
	use crate::{Builder, Qos};

	/// Answers one HTTPS request on `listener` with `ok`: the key exchange
	/// its connection agreed on.
	fn answer(
		listener: &TcpListener,
		cert: CertificateDer<'static>,
		key: PrivateKeyDer<'static>,
	) -> Option<NamedGroup> {
		let tls = ServerConfig::builder_with_provider(stencil_tls::provider())
			.with_safe_default_protocol_versions()
			.expect("TLS versions")
			.with_no_client_auth()
			.with_single_cert(vec![cert], key)
			.expect("a server config");
		let (tcp, _) = listener.accept().expect("a connection");
		let conn = ServerConnection::new(Arc::new(tls)).expect("a server");
		let mut stream = BufReader::new(StreamOwned::new(conn, tcp));
		let mut line = String::new();
		while line != "\r\n" {
			line.clear();
			assert_ne!(stream.read_line(&mut line).expect("a request"), 0, "the request ends early");
		}
		let stream = stream.get_mut();
		stream
			.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
			.expect("an answer");
		stream.conn.send_close_notify();
		stream.flush().expect("sent");
		stream
			.conn
			.negotiated_key_exchange_group()
			.map(|group| group.name())
	}

	#[test]
	fn an_https_request_agrees_on_the_post_quantum_key_exchange() {
		let minted = rcgen::generate_simple_self_signed(vec![Ipv4Addr::LOCALHOST.to_string()])
			.expect("a certificate");
		let cert = minted.cert.der().clone();
		let key = PrivateKeyDer::Pkcs8(minted.signing_key.serialize_der().into());
		let roots = RootCerts::new_with_certs(&[Certificate::from_der(&cert).to_owned()]);
		let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a listener");
		let url = format!("https://{}/", listener.local_addr().expect("its address"));
		let server = Builder::new("https-test", Qos::User)
			.spawn(move || answer(&listener, cert, key))
			.expect("a thread");
		let config = config()
			.tls_config(tls(roots))
			.proxy(None)
			.timeout_global(Some(Duration::from_secs(10)))
			.build();
		let body = agent(config)
			.get(&url)
			.call()
			.expect("a response")
			.body_mut()
			.read_to_string()
			.expect("a body");
		assert_eq!(body, "ok");
		assert_eq!(server.join().expect("the server"), Some(NamedGroup::X25519MLKEM768));
	}
}
