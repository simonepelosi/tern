//! The crypto provider of every TLS end in the workspace ([`provider`]).
//!
//! Traffic recorded today could be read once a large quantum computer breaks
//! the elliptic-curve key exchange it began with. The provider therefore
//! prefers X25519MLKEM768, whose secret holds as long as either X25519 or
//! ML-KEM-768 does, and keeps the classical groups for peers without it.
//!
//! A client's first `ClientHello` carries two key shares, the hybrid one and
//! its X25519 part, so a peer that knows only X25519 answers without a round
//! trip more. That hello is about 1.5 KB: over QUIC it takes two datagrams.
//!
//! `clippy.toml` bans what would make a configuration without the provider:
//! rustls' own `builder()`s and ring's provider, and ureq's (its agents come
//! from `stencil_thread::ureq`).

mod hybrid_kx;

use std::sync::{Arc, LazyLock};

use rustls::crypto::CryptoProvider;

/// ring, with the X25519MLKEM768 key exchange ahead of its own (X25519,
/// P-256, P-384).
///
/// One shared provider: every call returns the same one.
pub fn provider() -> Arc<CryptoProvider> {
	static PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
		#[expect(clippy::disallowed_methods, reason = "what the provider is made from")]
		let mut provider = rustls::crypto::ring::default_provider();
		provider.kx_groups.insert(0, hybrid_kx::X25519_MLKEM768);
		Arc::new(provider)
	});
	Arc::clone(&PROVIDER)
}
