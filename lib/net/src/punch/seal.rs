//! End-to-end encryption for punch offers carried by the relay.
//!
//! A knock is private to the host but does not authenticate the client. The
//! answer uses the host's static identity key as well as an ephemeral exchange,
//! so the relay cannot forge the host's offer.
//!
//! Two versions, chosen by the host's id, which the envelope's first byte
//! names; a client seals with its own id of the same kind (as the relay
//! names it to that host):
//! - v1, to an Ed25519 host (a node from before the hybrid keys, until the
//!   legacy cutoff): X25519 to the host's key turned into its Montgomery form,
//!   binding both nodes' 32-byte ids.
//! - v2, to a hybrid host: X448 to the X448 key of its `SubjectPublicKeyInfo`
//!   (which the relay's key lookup gives), binding both nodes' 33-byte wire
//!   ids.
//!
//! Both derive their AES-256-GCM key with SHA-256 over a domain label, the
//! public keys, the ids and the shared secrets, and refuse an all-zero
//! shared secret (a low-order public key).
//!
//! Neither is post-quantum, unlike the connections themselves
//! ([`crate::tls`]): the key an offer is sealed to is part of the host's
//! identity, whose id is its hash, so one for ML-KEM would be another
//! identity. Whoever records sealed offers and later has a quantum computer
//! reads what an [`Offer`](super::types::Offer) says: each end's addresses and
//! ports of that day (LAN, IPv6, public, mapped by the router), its NAT's
//! behaviour, and with the ids beside them who tried to reach whom. They hold
//! no key and nothing a connection carried, and an old offer opens no path.
//! On the wire the link's TLS hides them, itself post-quantum where the
//! relay's front end is; the relay sees them sealed.

use std::fmt;

use aes_gcm::{
	Aes256Gcm, KeyInit,
	aead::{AeadInOut, inout::InOutBuf},
};
use curve25519_dalek::{MontgomeryPoint, constants::X25519_BASEPOINT};
use ed25519_dalek::VerifyingKey;
use sha2::{Digest, Sha256};

use crate::{
	NodeId,
	hybrid::{self, X448_LEN},
	relay::{RelayIdentity, proto::MAX_SIGNAL},
};

/// The envelope version of an X25519 seal (Ed25519 ids).
const V1: u8 = 0x01;
/// The envelope version of an X448 seal (hybrid ids).
const V2: u8 = 0x02;
/// A nonce's length.
const NONCE_LEN: usize = 12;
/// An AES-GCM tag's length.
const TAG_LEN: usize = 16;
/// The domains of v1's knock and answer keys.
const KNOCK: &[u8] = b"stencil-punch-seal-v1\0knock\0";
const ANSWER: &[u8] = b"stencil-punch-seal-v1\0answer\0";
/// The domains of v2's knock and answer keys.
const KNOCK_V2: &[u8] = b"stencil-punch-seal-v2\0knock\0";
const ANSWER_V2: &[u8] = b"stencil-punch-seal-v2\0answer\0";

/// Bytes sealing adds at most: version, ephemeral public key (an X448
/// one, v2's), nonce and tag.
pub const OVERHEAD: usize = overhead(V2);

/// Bytes sealing adds in envelope `version`: version, ephemeral public
/// key, nonce and tag.
const fn overhead(version: u8) -> usize {
	1 + public_len(version) + NONCE_LEN + TAG_LEN
}

/// The ephemeral public key's length in envelope `version`.
const fn public_len(version: u8) -> usize {
	if version == V2 { X448_LEN } else { 32 }
}

/// Why a punch offer could not be sealed or opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SealError {
	/// The system could not supply random bytes.
	#[error("could not generate random bytes for a punch offer")]
	Random,
	/// The host's key is not one to seal to: an Ed25519 id that is no
	/// public key, a hybrid one without its X448 key, a node without the
	/// key of the client's kind, or ids of two kinds.
	#[error("invalid host key for a punch offer")]
	InvalidKey,
	/// A public key yielded an all-zero shared secret.
	#[error("low-order punch offer public key")]
	LowOrderPoint,
	/// The envelope lacked a complete header and tag.
	#[error("punch offer is shorter than its envelope")]
	TooShort,
	/// The envelope version is not supported (or not the one expected).
	#[error("unsupported punch offer version")]
	UnsupportedVersion,
	/// The envelope exceeds the relay's signal limit.
	#[error("punch offer exceeds the relay signal limit")]
	TooLong,
	/// The ciphertext did not authenticate under the expected key and context.
	#[error("punch offer authentication failed")]
	Decrypt,
}

/// The client's one-use key, retained from sealing a knock until its
/// answer arrives: X25519 for an Ed25519 host, X448 for a hybrid one (with
/// that host's static X448 key, which authenticates the answer).
pub struct EphemeralKey(Ephemeral);

/// An [`EphemeralKey`] of either version.
enum Ephemeral {
	/// X25519.
	V1 {
		/// The secret.
		secret: [u8; 32],
		/// Its public key.
		public: [u8; 32],
	},
	/// X448.
	V2 {
		/// The secret.
		secret: [u8; X448_LEN],
		/// Its public key.
		public: [u8; X448_LEN],
		/// The host's static X448 key.
		host:   [u8; X448_LEN],
	},
}

impl EphemeralKey {
	/// A fresh X25519 key.
	fn v1() -> Result<Self, SealError> {
		let mut secret = [0; 32];
		getrandom::fill(&mut secret).map_err(|_| SealError::Random)?;
		let public = X25519_BASEPOINT.mul_clamped(secret).to_bytes();
		Ok(Self(Ephemeral::V1 { secret, public }))
	}

	/// A fresh X448 key, for a knock to the host whose static X448 key is
	/// `host`.
	fn v2(host: [u8; X448_LEN]) -> Result<Self, SealError> {
		let mut secret = [0; X448_LEN];
		getrandom::fill(&mut secret).map_err(|_| SealError::Random)?;
		let public = hybrid::x448_public(secret);
		Ok(Self(Ephemeral::V2 { secret, public, host }))
	}
}

impl Drop for EphemeralKey {
	fn drop(&mut self) {
		let secret: &mut [u8] = match &mut self.0 {
			Ephemeral::V1 { secret, .. } => secret,
			Ephemeral::V2 { secret, .. } => secret,
		};
		for byte in secret {
			// SAFETY: Each byte is exclusively borrowed from this live array.
			unsafe { std::ptr::write_volatile(byte, 0) };
		}
	}
}

impl fmt::Debug for EphemeralKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("EphemeralKey").finish_non_exhaustive()
	}
}

/// The client's ephemeral public key from its knock: what the host seals
/// its answer to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KnockKey {
	/// An X25519 key (a v1 knock).
	V1([u8; 32]),
	/// An X448 key (a v2 knock).
	V2([u8; X448_LEN]),
}

/// Seals a knock to `host` from `client`, ids of one kind, and returns the
/// ephemeral key needed to open its answer.
///
/// v1 to an Ed25519 host, v2 to a hybrid one, whose X448 key (from its
/// `SubjectPublicKeyInfo`) is `host_x448`.
///
/// # Errors
/// [`SealError::InvalidKey`] for ids of two kinds, an Ed25519 host id that
/// is no key, or a hybrid host without `host_x448`;
/// [`SealError::LowOrderPoint`] for a low-order host key;
/// [`SealError::TooLong`] past the relay's signal limit.
pub fn seal_knock(
	host: &NodeId,
	host_x448: Option<&[u8; X448_LEN]>,
	client: &NodeId,
	plaintext: &[u8],
) -> Result<(Vec<u8>, EphemeralKey), SealError> {
	if host.kind() != client.kind() {
		return Err(SealError::InvalidKey);
	}
	match host {
		NodeId::Ed25519(_) => {
			check_plaintext_len(V1, plaintext)?;
			let host_x = host_point(host)?;
			let eph = EphemeralKey::v1()?;
			let Ephemeral::V1 { secret, public } = &eph.0 else {
				unreachable!("a v1 key");
			};
			let shared = agree(&host_x, *secret)?;
			let (key, aad) = material(
				KNOCK,
				&[public, host_x.as_bytes(), client.as_bytes(), host.as_bytes(), &shared],
				&[client.as_bytes(), host.as_bytes(), public],
			);
			Ok((encrypt(&key, &aad, V1, public, plaintext)?, eph))
		},
		NodeId::Hybrid(_) => {
			check_plaintext_len(V2, plaintext)?;
			let host_x = *host_x448.ok_or(SealError::InvalidKey)?;
			let eph = EphemeralKey::v2(host_x)?;
			let Ephemeral::V2 { secret, public, .. } = &eph.0 else {
				unreachable!("a v2 key");
			};
			let shared = agree_x448(*secret, host_x)?;
			let (host_wire, client_wire) = (host.to_wire(), client.to_wire());
			let (key, aad) =
				material(KNOCK_V2, &[public, &host_x, &client_wire, &host_wire, &shared], &[
					&client_wire,
					&host_wire,
					public,
				]);
			Ok((encrypt(&key, &aad, V2, public, plaintext)?, eph))
		},
	}
}

/// Opens a knock `client` sealed to `host` and returns its plaintext and
/// the client's ephemeral public key needed to seal the answer.
///
/// A v1 knock opens with `host`'s legacy Ed25519 key (the client named by
/// its Ed25519 id), a v2 one with its hybrid key's X448 secret (the client
/// named by its hybrid id).
///
/// # Errors
/// [`SealError::InvalidKey`] when `host` has no key of `client`'s kind (or
/// the envelope's version is another kind's); else what the envelope or
/// its authentication fails with.
pub fn open_knock(
	host: &RelayIdentity,
	client: &NodeId,
	sealed: &[u8],
) -> Result<(Vec<u8>, KnockKey), SealError> {
	let envelope = Envelope::parse(sealed)?;
	match (envelope.version, client) {
		(V1, NodeId::Ed25519(_)) => {
			let host_key = host.legacy_key().ok_or(SealError::InvalidKey)?;
			let host_id = host.legacy_id().ok_or(SealError::InvalidKey)?;
			let host_x = host_key.verifying_key().to_montgomery();
			let public: [u8; 32] = *envelope.public.as_array().ok_or(SealError::TooShort)?;
			let shared = agree(&MontgomeryPoint(public), host_key.to_scalar_bytes())?;
			let (key, aad) = material(
				KNOCK,
				&[&public, host_x.as_bytes(), client.as_bytes(), host_id.as_bytes(), &shared],
				&[client.as_bytes(), host_id.as_bytes(), &public],
			);
			Ok((envelope.decrypt(&key, &aad)?, KnockKey::V1(public)))
		},
		(V2, NodeId::Hybrid(_)) => {
			let hybrid = host.hybrid();
			let public: [u8; X448_LEN] = *envelope.public.as_array().ok_or(SealError::TooShort)?;
			let shared = agree_x448(*hybrid.x448_secret(), public)?;
			let (host_wire, client_wire) = (hybrid.id().to_wire(), client.to_wire());
			let (key, aad) = material(
				KNOCK_V2,
				&[&public, hybrid.x448_public(), &client_wire, &host_wire, &shared],
				&[&client_wire, &host_wire, &public],
			);
			Ok((envelope.decrypt(&key, &aad)?, KnockKey::V2(public)))
		},
		_ => Err(SealError::InvalidKey),
	}
}

/// Seals an answer to `client`'s knock (whose ephemeral key is
/// `client_key`), authenticating it with `host`'s identity key of that
/// knock's version.
///
/// # Errors
/// [`SealError::InvalidKey`] when `host` has no key of `client`'s kind (or
/// `client_key` is another kind's); [`SealError::LowOrderPoint`] for a
/// low-order `client_key`; [`SealError::TooLong`] past the relay's signal
/// limit.
pub fn seal_answer(
	host: &RelayIdentity,
	client: &NodeId,
	client_key: &KnockKey,
	plaintext: &[u8],
) -> Result<Vec<u8>, SealError> {
	match (client_key, client) {
		(KnockKey::V1(client_pk), NodeId::Ed25519(_)) => {
			check_plaintext_len(V1, plaintext)?;
			let host_key = host.legacy_key().ok_or(SealError::InvalidKey)?;
			let host_id = host.legacy_id().ok_or(SealError::InvalidKey)?;
			let eph = EphemeralKey::v1()?;
			let Ephemeral::V1 { secret, public } = &eph.0 else {
				unreachable!("a v1 key");
			};
			let client_pt = MontgomeryPoint(*client_pk);
			let shared_eph = agree(&client_pt, *secret)?;
			let shared_auth = agree(&client_pt, host_key.to_scalar_bytes())?;
			let (key, aad) = material(
				ANSWER,
				&[public, client_pk, host_id.as_bytes(), client.as_bytes(), &shared_eph, &shared_auth],
				&[host_id.as_bytes(), client.as_bytes(), client_pk, public],
			);
			encrypt(&key, &aad, V1, public, plaintext)
		},
		(KnockKey::V2(client_pk), NodeId::Hybrid(_)) => {
			check_plaintext_len(V2, plaintext)?;
			let hybrid = host.hybrid();
			let eph = EphemeralKey::v2(*hybrid.x448_public())?;
			let Ephemeral::V2 { secret, public, .. } = &eph.0 else {
				unreachable!("a v2 key");
			};
			let shared_eph = agree_x448(*secret, *client_pk)?;
			let shared_auth = agree_x448(*hybrid.x448_secret(), *client_pk)?;
			let (host_wire, client_wire) = (hybrid.id().to_wire(), client.to_wire());
			let (key, aad) = material(
				ANSWER_V2,
				&[public, client_pk, &host_wire, &client_wire, &shared_eph, &shared_auth],
				&[&host_wire, &client_wire, client_pk, public],
			);
			encrypt(&key, &aad, V2, public, plaintext)
		},
		_ => Err(SealError::InvalidKey),
	}
}

/// Opens the answer to a knock sealed with `client_eph` from `client` to
/// `host`, and verifies its authenticity.
///
/// # Errors
/// [`SealError::UnsupportedVersion`] for an answer of another version than
/// the knock; else what the envelope or its authentication fails with.
pub fn open_answer(
	client_eph: &EphemeralKey,
	host: &NodeId,
	client: &NodeId,
	sealed: &[u8],
) -> Result<Vec<u8>, SealError> {
	let envelope = Envelope::parse(sealed)?;
	match &client_eph.0 {
		Ephemeral::V1 { secret, public } if envelope.version == V1 => {
			let host_eph: [u8; 32] = *envelope.public.as_array().ok_or(SealError::TooShort)?;
			let shared_eph = agree(&MontgomeryPoint(host_eph), *secret)?;
			let shared_auth = agree(&host_point(host)?, *secret)?;
			let (key, aad) = material(
				ANSWER,
				&[&host_eph, public, host.as_bytes(), client.as_bytes(), &shared_eph, &shared_auth],
				&[host.as_bytes(), client.as_bytes(), public, &host_eph],
			);
			envelope.decrypt(&key, &aad)
		},
		Ephemeral::V2 { secret, public, host: host_x } if envelope.version == V2 => {
			let host_eph: [u8; X448_LEN] = *envelope.public.as_array().ok_or(SealError::TooShort)?;
			let shared_eph = agree_x448(*secret, host_eph)?;
			let shared_auth = agree_x448(*secret, *host_x)?;
			let (host_wire, client_wire) = (host.to_wire(), client.to_wire());
			let (key, aad) = material(
				ANSWER_V2,
				&[&host_eph, public, &host_wire, &client_wire, &shared_eph, &shared_auth],
				&[&host_wire, &client_wire, public, &host_eph],
			);
			envelope.decrypt(&key, &aad)
		},
		_ => Err(SealError::UnsupportedVersion),
	}
}

/// Whether `plaintext` fits a signal once sealed in envelope `version`.
const fn check_plaintext_len(version: u8, plaintext: &[u8]) -> Result<(), SealError> {
	if plaintext.len() > MAX_SIGNAL - overhead(version) {
		return Err(SealError::TooLong);
	}
	Ok(())
}

/// The X25519 form of Ed25519 `host`'s key.
fn host_point(host: &NodeId) -> Result<MontgomeryPoint, SealError> {
	let NodeId::Ed25519(host) = host else {
		return Err(SealError::InvalidKey);
	};
	Ok(VerifyingKey::from_bytes(host)
		.map_err(|_| SealError::InvalidKey)?
		.to_montgomery())
}

/// The X25519 shared secret of `secret` and `point`, refused when all
/// zero.
fn agree(point: &MontgomeryPoint, secret: [u8; 32]) -> Result<[u8; 32], SealError> {
	let shared = point.mul_clamped(secret).to_bytes();
	if shared.iter().fold(0, |acc, &byte| acc | byte) == 0 {
		return Err(SealError::LowOrderPoint);
	}
	Ok(shared)
}

/// The X448 shared secret of `secret` and `public`, refused for a
/// low-order `public` (an all-zero secret).
fn agree_x448(secret: [u8; X448_LEN], public: [u8; X448_LEN]) -> Result<[u8; X448_LEN], SealError> {
	hybrid::x448_agree(secret, public).ok_or(SealError::LowOrderPoint)
}

/// The AES key (SHA-256 of `domain` and `key_fields`) and associated data
/// (`domain` and `aad_fields`) of one seal.
fn material(domain: &[u8], key_fields: &[&[u8]], aad_fields: &[&[u8]]) -> ([u8; 32], Vec<u8>) {
	let mut digest = Sha256::new().chain_update(domain);
	for field in key_fields {
		digest.update(field);
	}
	let mut aad =
		Vec::with_capacity(domain.len() + aad_fields.iter().map(|f| f.len()).sum::<usize>());
	aad.extend_from_slice(domain);
	for field in aad_fields {
		aad.extend_from_slice(field);
	}
	(digest.finalize().into(), aad)
}

/// `plaintext` sealed under `key` and `aad` in envelope `version`, behind
/// the sender's ephemeral `public` key and a fresh nonce.
fn encrypt(
	key: &[u8; 32],
	aad: &[u8],
	version: u8,
	public: &[u8],
	plaintext: &[u8],
) -> Result<Vec<u8>, SealError> {
	let mut nonce = [0; NONCE_LEN];
	getrandom::fill(&mut nonce).map_err(|_| SealError::Random)?;
	let header = 1 + public.len() + NONCE_LEN;
	let mut sealed = Vec::with_capacity(plaintext.len() + overhead(version));
	sealed.push(version);
	sealed.extend_from_slice(public);
	sealed.extend_from_slice(&nonce);
	sealed.extend_from_slice(plaintext);
	let tag = Aes256Gcm::new(&(*key).into())
		.encrypt_inout_detached(&nonce.into(), aad, (&mut sealed[header..]).into())
		.map_err(|_| SealError::TooLong)?;
	sealed.extend_from_slice(&tag);
	Ok(sealed)
}

/// A sealed offer, parsed.
struct Envelope<'a> {
	/// Its version.
	version: u8,
	/// The sender's ephemeral public key.
	public:  &'a [u8],
	/// The nonce.
	nonce:   &'a [u8; NONCE_LEN],
	/// The ciphertext.
	body:    &'a [u8],
	/// The tag.
	tag:     &'a [u8; TAG_LEN],
}

impl<'a> Envelope<'a> {
	/// The envelope `sealed` is.
	fn parse(sealed: &'a [u8]) -> Result<Self, SealError> {
		if sealed.len() > MAX_SIGNAL {
			return Err(SealError::TooLong);
		}
		let (&version, rest) = sealed.split_first().ok_or(SealError::TooShort)?;
		if version != V1 && version != V2 {
			return Err(SealError::UnsupportedVersion);
		}
		let (public, rest) = rest
			.split_at_checked(public_len(version))
			.ok_or(SealError::TooShort)?;
		let (nonce, rest) = rest
			.split_first_chunk::<NONCE_LEN>()
			.ok_or(SealError::TooShort)?;
		let (body, tag) = rest
			.split_last_chunk::<TAG_LEN>()
			.ok_or(SealError::TooShort)?;
		Ok(Self { version, public, nonce, body, tag })
	}

	/// The plaintext, when it authenticates under `key` and `aad`.
	fn decrypt(&self, key: &[u8; 32], aad: &[u8]) -> Result<Vec<u8>, SealError> {
		let mut plaintext = vec![0; self.body.len()];
		let buffer =
			InOutBuf::new(self.body, &mut plaintext).expect("equal input and output lengths");
		Aes256Gcm::new(&(*key).into())
			.decrypt_inout_detached(&(*self.nonce).into(), aad, buffer, &(*self.tag).into())
			.map_err(|_| SealError::Decrypt)?;
		Ok(plaintext)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A host and a client, and the host's id, its X448 key and the
	/// client's id in one generation: Ed25519 (`legacy`) or hybrid.
	struct Pair {
		host:   RelayIdentity,
		host_x: Option<[u8; X448_LEN]>,
		id:     NodeId,
		client: NodeId,
	}

	fn pair(legacy: bool) -> Pair {
		let host = RelayIdentity::ephemeral_until(u64::MAX).unwrap();
		let client = RelayIdentity::ephemeral_until(u64::MAX).unwrap();
		if legacy {
			let id = host.legacy_id().unwrap();
			Pair { host, host_x: None, id, client: client.legacy_id().unwrap() }
		} else {
			let host_x = Some(*host.hybrid().x448_public());
			Pair { id: host.id(), host_x, host, client: client.id() }
		}
	}

	impl Pair {
		fn knock(&self, plaintext: &[u8]) -> (Vec<u8>, EphemeralKey) {
			seal_knock(&self.id, self.host_x.as_ref(), &self.client, plaintext).unwrap()
		}
	}

	#[test]
	fn knocks_and_answers_round_trip_in_both_versions() {
		for legacy in [true, false] {
			let p = pair(legacy);
			let (knock, eph) = p.knock(b"client offer\0");
			assert_eq!(knock[0], if legacy { V1 } else { V2 });
			assert_eq!(knock.len(), b"client offer\0".len() + overhead(knock[0]));
			let (opened, client_key) = open_knock(&p.host, &p.client, &knock).unwrap();
			assert_eq!(opened, b"client offer\0");
			let answer = seal_answer(&p.host, &p.client, &client_key, b"host offer\0").unwrap();
			assert_eq!(open_answer(&eph, &p.id, &p.client, &answer).unwrap(), b"host offer\0");
		}
	}

	#[test]
	fn tampered_ciphertext_fails() {
		for legacy in [true, false] {
			let p = pair(legacy);
			let (mut knock, eph) = p.knock(b"client offer");
			let (_, client_key) = open_knock(&p.host, &p.client, &knock).unwrap();
			let at = knock.len() - TAG_LEN - 1;
			knock[at] ^= 1;
			assert_eq!(open_knock(&p.host, &p.client, &knock), Err(SealError::Decrypt));
			let mut answer = seal_answer(&p.host, &p.client, &client_key, b"host offer").unwrap();
			let at = answer.len() - TAG_LEN - 1;
			answer[at] ^= 1;
			assert_eq!(open_answer(&eph, &p.id, &p.client, &answer), Err(SealError::Decrypt));
		}
	}

	#[test]
	fn wrong_host_cannot_open_knock_or_forge_answer() {
		for legacy in [true, false] {
			let p = pair(legacy);
			let wrong_host = RelayIdentity::ephemeral_until(u64::MAX).unwrap();
			let (knock, eph) = p.knock(b"client offer");
			assert_eq!(open_knock(&wrong_host, &p.client, &knock), Err(SealError::Decrypt));
			let (_, client_key) = open_knock(&p.host, &p.client, &knock).unwrap();
			let forged = seal_answer(&wrong_host, &p.client, &client_key, b"forged offer").unwrap();
			assert_eq!(open_answer(&eph, &p.id, &p.client, &forged), Err(SealError::Decrypt));
		}
	}

	#[test]
	fn offers_are_bound_to_the_client_node_id() {
		for legacy in [true, false] {
			let p = pair(legacy);
			let other = pair(legacy).client;
			let (knock, eph) = p.knock(b"client offer");
			assert_eq!(open_knock(&p.host, &other, &knock), Err(SealError::Decrypt));
			let (_, client_key) = open_knock(&p.host, &p.client, &knock).unwrap();
			let answer = seal_answer(&p.host, &p.client, &client_key, b"host offer").unwrap();
			assert_eq!(open_answer(&eph, &p.id, &other, &answer), Err(SealError::Decrypt));
		}
	}

	/// A client seals with its id of the host's kind; a v2 seal needs the
	/// host's X448 key, and a host answers a knock only with its key of
	/// the knock's kind (none of the legacy kind past the cutoff).
	#[test]
	fn generations_do_not_mix() {
		let p = pair(false);
		let legacy_client = pair(true).client;
		assert!(matches!(
			seal_knock(&p.id, p.host_x.as_ref(), &legacy_client, b""),
			Err(SealError::InvalidKey)
		));
		assert!(matches!(seal_knock(&p.id, None, &p.client, b""), Err(SealError::InvalidKey)));
		let (knock, _) = p.knock(b"");
		assert_eq!(open_knock(&p.host, &legacy_client, &knock), Err(SealError::InvalidKey));
		let legacy = pair(true);
		let (knock, _) = legacy.knock(b"");
		let past = legacy.host.clone().with_legacy_until(0);
		assert_eq!(open_knock(&past, &legacy.client, &knock), Err(SealError::InvalidKey));
	}

	#[test]
	fn enforces_signal_limit() {
		for legacy in [true, false] {
			let p = pair(legacy);
			let version = if legacy { V1 } else { V2 };
			let payload = vec![0xa5; MAX_SIGNAL - overhead(version) + 1];
			let (mut knock, eph) = p.knock(&payload[..payload.len() - 1]);
			assert_eq!(knock.len(), MAX_SIGNAL);
			assert!(matches!(
				seal_knock(&p.id, p.host_x.as_ref(), &p.client, &payload),
				Err(SealError::TooLong)
			));
			let (_, client_key) = open_knock(&p.host, &p.client, &knock).unwrap();
			assert_eq!(
				seal_answer(&p.host, &p.client, &client_key, &payload),
				Err(SealError::TooLong)
			);
			knock.push(0);
			assert_eq!(open_knock(&p.host, &p.client, &knock), Err(SealError::TooLong));
			drop(eph);
		}
	}

	#[test]
	fn rejects_bad_envelopes_and_low_order_keys() {
		let p = pair(true);
		let (mut knock, eph) = p.knock(b"");
		assert_eq!(
			open_knock(&p.host, &p.client, &knock[..overhead(V1) - 1]),
			Err(SealError::TooShort)
		);
		knock[0] = 3;
		assert_eq!(open_knock(&p.host, &p.client, &knock), Err(SealError::UnsupportedVersion));

		let mut low_order = [0; overhead(V1)];
		low_order[0] = V1;
		assert_eq!(open_knock(&p.host, &p.client, &low_order), Err(SealError::LowOrderPoint));
		assert_eq!(
			seal_answer(&p.host, &p.client, &KnockKey::V1([0; 32]), b""),
			Err(SealError::LowOrderPoint)
		);
		assert_eq!(open_answer(&eph, &p.id, &p.client, &low_order), Err(SealError::LowOrderPoint));

		let h = pair(false);
		let (_, eph) = h.knock(b"");
		let mut low_order = [0; overhead(V2)];
		low_order[0] = V2;
		assert_eq!(open_knock(&h.host, &h.client, &low_order), Err(SealError::LowOrderPoint));
		assert_eq!(
			seal_answer(&h.host, &h.client, &KnockKey::V2([0; X448_LEN]), b""),
			Err(SealError::LowOrderPoint)
		);
		assert_eq!(open_answer(&eph, &h.id, &h.client, &low_order), Err(SealError::LowOrderPoint));
		assert!(matches!(
			seal_knock(&h.id, Some(&[0; X448_LEN]), &h.client, b""),
			Err(SealError::LowOrderPoint)
		));
		assert_eq!(
			open_answer(&eph, &h.id, &h.client, &low_order[..overhead(V1)]),
			Err(SealError::TooShort),
			"a v2 answer needs a v2 envelope"
		);
	}
}
