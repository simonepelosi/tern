//! The X25519MLKEM768 key exchange (draft-ietf-tls-ecdhe-mlkem, code point
//! 0x11ec) in pure Rust: ML-KEM-768 from `ml-kem`, X25519 from rustls' ring
//! provider, which has no ML-KEM of its own.
//!
//! Shares and secrets put the ML-KEM part first: the client's share is the
//! encapsulation key then the X25519 public key, the server's the ciphertext
//! then the X25519 public key, the secret the ML-KEM shared key then the
//! X25519 shared secret.
//!
//! What each half refuses:
//! - a share of any other length;
//! - an encapsulation key with a coefficient outside the field (FIPS 203 §7.2's
//!   modulus check, `ml-kem`'s when it reads the key);
//! - an X25519 key of small order, whose shared secret is all zeros (ring's).
//!
//! A ciphertext of the right length is never refused: a tampered one yields
//! an unrelated key (FIPS 203's implicit rejection), and the handshake then
//! fails as it does for any other forged message.
//!
//! Seeds, the encapsulated message and the shared keys are wiped here,
//! decapsulation keys by `ml-kem` and rustls' secrets by rustls.

use ml_kem::{
	B32, Decapsulate as _, KeyExport as _, Seed, TryKeyInit as _,
	ml_kem_768::{DecapsulationKey, EncapsulationKey},
};
use rustls::{
	Error, NamedGroup, PeerMisbehaved, ProtocolVersion,
	crypto::{
		ActiveKeyExchange, CompletedKeyExchange, SharedSecret, SupportedKxGroup,
		ring::kx_group::X25519,
	},
	ffdhe_groups::FfdheGroup,
};
use zeroize::Zeroizing;

/// Bytes of an ML-KEM-768 encapsulation key.
const ENCAPSULATION_KEY_LEN: usize = 1184;
/// Bytes of an ML-KEM-768 ciphertext.
const CIPHERTEXT_LEN: usize = 1088;
/// Bytes of an X25519 public key.
const X25519_LEN: usize = 32;

/// The group, for a provider's `kx_groups`.
pub static X25519_MLKEM768: &dyn SupportedKxGroup = &X25519MlKem768;

/// X25519MLKEM768 as rustls takes a key-exchange group, in both roles.
#[derive(Debug)]
struct X25519MlKem768;

impl SupportedKxGroup for X25519MlKem768 {
	fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
		let classical = X25519.start()?;
		let mut seed = Zeroizing::new(Seed::default());
		random(&mut seed)?;
		let decapsulation = DecapsulationKey::from_seed(*seed);
		let encapsulation = decapsulation.encapsulation_key().to_bytes();
		let share = [encapsulation.as_slice(), classical.pub_key()].concat();
		Ok(Box::new(Active { classical, decapsulation, share }))
	}

	fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
		let (encapsulation, classical) = split(client_share, ENCAPSULATION_KEY_LEN)?;
		let encapsulation =
			EncapsulationKey::new_from_slice(encapsulation).map_err(|_| invalid_share())?;
		let classical = X25519.start_and_complete(classical)?;
		let mut message = Zeroizing::new(B32::default());
		random(&mut message)?;
		let (ciphertext, post_quantum) = encapsulation.encapsulate_deterministic(&message);
		let post_quantum = Zeroizing::new(post_quantum);
		Ok(CompletedKeyExchange {
			group:   NamedGroup::X25519MLKEM768,
			pub_key: [ciphertext.as_slice(), classical.pub_key.as_slice()].concat(),
			secret:  combined(&post_quantum, &classical.secret),
		})
	}

	fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
		None
	}

	fn name(&self) -> NamedGroup {
		NamedGroup::X25519MLKEM768
	}

	fn usable_for_version(&self, version: ProtocolVersion) -> bool {
		version == ProtocolVersion::TLSv1_3
	}
}

/// A client's pending exchange.
struct Active {
	/// The X25519 half, also offered as a share of its own.
	classical:     Box<dyn ActiveKeyExchange>,
	/// The ML-KEM half.
	decapsulation: DecapsulationKey,
	/// The encapsulation key, then the X25519 public key.
	share:         Vec<u8>,
}

impl ActiveKeyExchange for Active {
	fn complete(self: Box<Self>, server_share: &[u8]) -> Result<SharedSecret, Error> {
		let Self { classical, decapsulation, .. } = *self;
		let (ciphertext, public) = split(server_share, CIPHERTEXT_LEN)?;
		let classical = classical.complete(public)?;
		let post_quantum = decapsulation
			.decapsulate_slice(ciphertext)
			.map(Zeroizing::new)
			.map_err(|_| invalid_share())?;
		Ok(combined(&post_quantum, &classical))
	}

	fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
		Some((self.classical.group(), self.classical.pub_key()))
	}

	fn complete_hybrid_component(
		self: Box<Self>,
		server_share: &[u8],
	) -> Result<SharedSecret, Error> {
		self.classical.complete(server_share)
	}

	fn pub_key(&self) -> &[u8] {
		&self.share
	}

	fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
		None
	}

	fn group(&self) -> NamedGroup {
		NamedGroup::X25519MLKEM768
	}
}

/// The exchange's secret: the ML-KEM shared key, then the X25519 one. The
/// buffer is made at its full length, so no copy of it is left behind.
fn combined(post_quantum: &[u8], classical: &SharedSecret) -> SharedSecret {
	SharedSecret::from([post_quantum, classical.secret_bytes()].concat())
}

/// `share` as its ML-KEM part, `post_quantum` bytes long, and its X25519
/// part.
const fn split(share: &[u8], post_quantum: usize) -> Result<(&[u8], &[u8]), Error> {
	if share.len() == post_quantum + X25519_LEN {
		Ok(share.split_at(post_quantum))
	} else {
		Err(invalid_share())
	}
}

/// What a share the exchange cannot take fails the handshake with.
const fn invalid_share() -> Error {
	Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare)
}

/// Fills `buffer` with the operating system's randomness.
fn random(buffer: &mut [u8]) -> Result<(), Error> {
	getrandom::fill(buffer).map_err(|_| Error::FailedToGetRandomBytes)
}

#[cfg(test)]
mod tests {
	use std::{
		io::{Read as _, Write as _},
		ops::DerefMut,
		sync::Arc,
	};

	use rustls::{
		ClientConfig, ClientConnection, ConnectionCommon, HandshakeKind, RootCertStore, ServerConfig,
		ServerConnection, crypto::CryptoProvider, pki_types::PrivateKeyDer, version::TLS13,
	};

	use super::*;
	use crate::provider;

	/// The provider of a peer from before the hybrid exchange.
	fn classical_only() -> Arc<CryptoProvider> {
		let mut provider = CryptoProvider::clone(&provider());
		provider
			.kx_groups
			.retain(|group| group.name() != NamedGroup::X25519MLKEM768);
		Arc::new(provider)
	}

	/// Moves every pending TLS record from `from` into `to`.
	fn deliver<Sender, SenderData, Receiver, ReceiverData>(from: &mut Sender, to: &mut Receiver)
	where
		Sender: DerefMut<Target = ConnectionCommon<SenderData>>,
		Receiver: DerefMut<Target = ConnectionCommon<ReceiverData>>,
	{
		let mut records = Vec::new();
		while from.wants_write() {
			from.write_tls(&mut records).expect("write");
		}
		let mut pending = records.as_slice();
		while !pending.is_empty() {
			to.read_tls(&mut pending).expect("read");
			to.process_new_packets().expect("valid records");
		}
	}

	/// A handshake between ends with these providers, then a message each
	/// way: the group they agreed on, and whether it took a retry.
	fn handshake(
		client: Arc<CryptoProvider>,
		server: Arc<CryptoProvider>,
	) -> (NamedGroup, HandshakeKind) {
		let minted =
			rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).expect("a certificate");
		let key = PrivateKeyDer::Pkcs8(minted.signing_key.serialize_der().into());
		let server = ServerConfig::builder_with_provider(server)
			.with_protocol_versions(&[&TLS13])
			.expect("TLS 1.3")
			.with_no_client_auth()
			.with_single_cert(vec![minted.cert.der().clone()], key)
			.expect("a server config");
		let mut roots = RootCertStore::empty();
		roots.add(minted.cert.der().clone()).expect("a root");
		let client = ClientConfig::builder_with_provider(client)
			.with_protocol_versions(&[&TLS13])
			.expect("TLS 1.3")
			.with_root_certificates(roots)
			.with_no_client_auth();
		let name = "localhost".try_into().expect("a name");
		let mut client = ClientConnection::new(Arc::new(client), name).expect("a client");
		let mut server = ServerConnection::new(Arc::new(server)).expect("a server");
		for _ in 0..4 {
			deliver(&mut client, &mut server);
			deliver(&mut server, &mut client);
		}
		assert!(!client.is_handshaking() && !server.is_handshaking());

		let mut received = [0; 4];
		client.writer().write_all(b"ping").expect("write");
		deliver(&mut client, &mut server);
		server.reader().read_exact(&mut received).expect("read");
		assert_eq!(&received, b"ping");
		server.writer().write_all(b"pong").expect("write");
		deliver(&mut server, &mut client);
		client.reader().read_exact(&mut received).expect("read");
		assert_eq!(&received, b"pong");

		let group = client
			.negotiated_key_exchange_group()
			.expect("a group")
			.name();
		(group, client.handshake_kind().expect("a finished handshake"))
	}

	#[test]
	fn two_current_ends_agree_on_the_hybrid_exchange() {
		assert_eq!(
			handshake(provider(), provider()),
			(NamedGroup::X25519MLKEM768, HandshakeKind::Full)
		);
	}

	/// Neither way does an end from before the hybrid exchange ask for a
	/// second hello: the first carries the X25519 share it takes.
	#[test]
	fn an_end_without_the_hybrid_exchange_answers_the_first_hello_in_either_role() {
		let classical = (NamedGroup::X25519, HandshakeKind::Full);
		assert_eq!(handshake(provider(), classical_only()), classical);
		assert_eq!(handshake(classical_only(), provider()), classical);
	}

	/// The layout other implementations expect, checked against the two
	/// halves run on their own.
	#[test]
	fn shares_and_the_secret_put_the_ml_kem_part_first() {
		let decapsulation = DecapsulationKey::from_seed(Seed::default());
		let encapsulation = decapsulation.encapsulation_key().to_bytes();
		let classical = X25519.start().expect("X25519");
		let share = [encapsulation.as_slice(), classical.pub_key()].concat();
		let server = X25519_MLKEM768
			.start_and_complete(&share)
			.expect("a server share");
		let (ciphertext, public) = server.pub_key.split_at(CIPHERTEXT_LEN);
		let post_quantum = decapsulation
			.decapsulate_slice(ciphertext)
			.expect("a ciphertext's length");
		let classical = classical.complete(public).expect("an X25519 share");
		assert_eq!(
			server.secret.secret_bytes(),
			[post_quantum.as_slice(), classical.secret_bytes()].concat()
		);
	}

	/// Whether `result` failed as a malformed share of the peer's does.
	fn refused<T>(result: Result<T, Error>) -> bool {
		matches!(result, Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare)))
	}

	#[test]
	fn a_server_refuses_malformed_client_shares() {
		let client = X25519_MLKEM768.start().expect("a client share");
		let share = client.pub_key();
		let serve = |share: &[u8]| refused(X25519_MLKEM768.start_and_complete(share));
		assert!(!serve(share));
		assert!(serve(&[]));
		assert!(serve(&share[..share.len() - 1]), "a byte short");
		assert!(serve(&[share, &[0]].concat()), "a byte long");

		// The first coefficient, 12 bits: 3329 is the modulus, the first
		// value out of range, and 3328 the last one in it.
		let mut coefficient = share.to_vec();
		coefficient[0] = 0x01;
		coefficient[1] = (coefficient[1] & 0xf0) | 0x0d;
		assert!(serve(&coefficient), "a coefficient of the modulus");
		coefficient[0] = 0x00;
		assert!(!serve(&coefficient), "the largest coefficient");

		let mut small_order = share.to_vec();
		small_order[ENCAPSULATION_KEY_LEN..].fill(0);
		assert!(serve(&small_order), "an all-zero X25519 secret");
	}

	#[test]
	fn a_client_refuses_malformed_server_shares() {
		let complete = |change: fn(&mut Vec<u8>)| {
			let client = X25519_MLKEM768.start().expect("a client share");
			let server = X25519_MLKEM768
				.start_and_complete(client.pub_key())
				.expect("a server share");
			let mut share = server.pub_key;
			change(&mut share);
			client.complete(&share)
		};
		assert!(!refused(complete(|_| {})));
		assert!(refused(complete(Vec::clear)));
		assert!(refused(complete(|share| share.truncate(CIPHERTEXT_LEN))), "no X25519 part");
		assert!(refused(complete(|share| share.push(0))), "a byte long");
		assert!(
			refused(complete(|share| share[CIPHERTEXT_LEN..].fill(0))),
			"an all-zero X25519 secret"
		);
	}

	/// A tampered ciphertext is no error of its own, which would tell an
	/// attacker about the key: the ends just do not agree.
	#[test]
	fn a_tampered_ciphertext_yields_another_secret_and_no_error() {
		let client = X25519_MLKEM768.start().expect("a client share");
		let server = X25519_MLKEM768
			.start_and_complete(client.pub_key())
			.expect("a server share");
		let mut share = server.pub_key;
		share[0] ^= 1;
		let secret = client.complete(&share).expect("no error");
		let (ours, theirs) = (secret.secret_bytes(), server.secret.secret_bytes());
		assert_eq!(ours.len(), theirs.len());
		assert_ne!(ours[..32], theirs[..32], "the ML-KEM half");
		assert_eq!(ours[32..], theirs[32..], "the X25519 half");
	}
}
