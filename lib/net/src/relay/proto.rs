//! What a node and the relay say over their link.
//!
//! The link is a
//! WebSocket at [`PATH`], over TLS in production. A node offers every
//! subprotocol ([`OFFER`]); the relay's `101` names the one the link speaks,
//! the highest it knows: [`PROTOCOL_V4`], else [`PROTOCOL_V3`], else
//! [`PROTOCOL_V2`], else [`PROTOCOL`] (a relay deployed before v2). v2 is v1
//! plus [`Frame::SendTo`]; v3 is v2 plus signaling ([`Frame::Signal`],
//! [`Frame::SignalFrom`], [`Frame::NoSignal`]); v4 is v3 with 33-byte ids
//! (a kind tag, then 32 bytes: [`NodeId::to_wire`]), hybrid registrations
//! ([`Frame::AuthV4`]) and key lookups ([`Frame::Key`], [`Frame::PeerKey`]).
//! Every frame's layout is the same on every version but for its ids (and
//! v4's auth), so reading and writing take the link's version.
//!
//! On either, the relay opens with [`Frame::Challenge`] and the node answers
//! with its auth. The node need not wait for [`Frame::Welcome`]: the
//! relay handles the messages the node sends behind its auth, in order, once
//! the auth checks out (a failed auth is answered with [`Frame::Closing`]),
//! so a dialing node sends its [`Frame::Connect`] right away. Frames in the
//! auth's own message, after it, are ignored.
//!
//! A route's datagrams go as [`Frame::Send`] on the route's id, which
//! [`Frame::Route`] tells the node. On a v2 link a node that has sent
//! [`Frame::Connect`] for a peer may send datagrams to it before that
//! answer arrives, as [`Frame::SendTo`]: the relay forwards them over the
//! route the connect made, and drops them when there is none
//! ([`Frame::NoPeer`] answered the connect). A dial's QUIC `Initial`s (its
//! hello takes two) then leave with its connect, a relay round trip sooner
//! than over v1, where the node holds a peer's first datagrams until the
//! route's answer.
//!
//! On a v3 link a node may send a peer an opaque payload of at most
//! [`MAX_SIGNAL`] bytes ([`Frame::Signal`]) without a route: the relay
//! hands it to the peer with the sender's id and the address it sees the
//! sender at ([`Frame::SignalFrom`]) when the peer's link speaks v3, and
//! answers [`Frame::NoPeer`] when the peer has no link, [`Frame::NoSignal`]
//! when its link speaks an older version. What two nodes trade this way to
//! find a direct path is theirs.
//!
//! Each binary message carries one or more frames back to back: a type byte,
//! the body's length as a little-endian `u16`, the body. A reader skips frame
//! types it does not know, so later versions can add frames; a body too short
//! for its type, or a length that runs past the message, ends the link.
//!
//! A node proves its id by signing the relay's [`Frame::Challenge`]: on a
//! v4 link with its hybrid key, and with its legacy Ed25519 key beside it
//! (its alias) while it has one and legacy ids are accepted
//! ([`challenge_proof_v4`]); on a v1–v3 link with its Ed25519 key alone
//! ([`challenge_proof`]), so a node with only a hybrid key cannot register
//! there. The relay sits behind a TLS terminator, so nothing of the TLS
//! session can bind the proof.
//!
//! Two nodes talk in one generation: the relay names a node to its peer by
//! its id of the kind the peer addressed (its alias for an Ed25519 id, its
//! hybrid id for a hybrid one), and answers [`Frame::NoPeer`] when the
//! asking node has no id of that kind. A v1–v3 link only ever names
//! Ed25519 ids.
//!
//! The relay is the Go service in the platform repo's `apps/relay`
//! (`GET /node`). Both sides check themselves against the same vectors,
//! `tests/fixtures/node-frames.txt` and `node-proofs.txt` here, byte-identical
//! copies of the relay's `testdata/`: a format change updates both.

use std::{
	net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
	time::Duration,
};

use bytes::{BufMut, BytesMut};
use stencil_i18n::tr;

use super::RelayIdentity;
use crate::{NodeId, NodeIdKind};

/// The WebSocket subprotocol of v1, which every relay speaks.
pub const PROTOCOL: &str = "stencil-relay.v1";
/// The WebSocket subprotocol of v2: v1 and [`Frame::SendTo`].
pub const PROTOCOL_V2: &str = "stencil-relay.v2";
/// The WebSocket subprotocol of v3: v2 and signaling ([`Frame::Signal`]).
pub const PROTOCOL_V3: &str = "stencil-relay.v3";
/// The WebSocket subprotocol of v4: v3 with 33-byte ids, hybrid
/// registrations ([`Frame::AuthV4`]) and key lookups ([`Frame::Key`]).
pub const PROTOCOL_V4: &str = "stencil-relay.v4";
/// What a node offers in its upgrade, the protocol it prefers first.
pub const OFFER: &str = "stencil-relay.v4, stencil-relay.v3, stencil-relay.v2, stencil-relay.v1";
/// The path a node upgrades at.
pub const PATH: &str = "/node";
/// The largest datagram a link carries: noq's largest UDP payload.
pub const MAX_DATAGRAM: usize = 65_527;
/// The largest payload a [`Frame::Signal`] carries.
pub const MAX_SIGNAL: usize = 4096;
/// The largest WebSocket message either side accepts.
pub const MAX_MESSAGE: usize = 1 << 20;
/// An alias's length in [`Frame::AuthV4`]: the Ed25519 key and its
/// signature over the v1 challenge.
pub const ALIAS_LEN: usize = 32 + 64;

/// What the v1 challenge proof (and a v4 alias) signs, ahead of the nonce.
const CHALLENGE_DOMAIN: &[u8] = b"stencil-relay v1 challenge";
/// What the v4 challenge proof signs, ahead of the nonce.
const CHALLENGE_DOMAIN_V4: &[u8] = b"stencil-relay v4 challenge";
/// A frame's type byte and body length.
const HEADER: usize = 3;

/// The frame types.
mod kind {
	/// Node → relay: [`super::Frame::Auth`], [`super::Frame::AuthV4`].
	pub const AUTH: u8 = 0x01;
	/// Node → relay: [`super::Frame::Connect`].
	pub const CONNECT: u8 = 0x02;
	/// Node → relay: [`super::Frame::Send`].
	pub const SEND: u8 = 0x03;
	/// Node → relay: [`super::Frame::Ping`].
	pub const PING: u8 = 0x04;
	/// Node → relay: [`super::Frame::Release`].
	pub const RELEASE: u8 = 0x05;
	/// Node → relay, v2 links only: [`super::Frame::SendTo`].
	pub const SEND_TO: u8 = 0x06;
	/// Node → relay, v3 links only: [`super::Frame::Signal`].
	pub const SIGNAL: u8 = 0x07;
	/// Node → relay, v4 links only: [`super::Frame::Key`].
	pub const KEY: u8 = 0x08;
	/// Relay → node: [`super::Frame::Challenge`].
	pub const CHALLENGE: u8 = 0x81;
	/// Relay → node: [`super::Frame::Welcome`].
	pub const WELCOME: u8 = 0x82;
	/// Relay → node: [`super::Frame::Route`].
	pub const ROUTE: u8 = 0x83;
	/// Relay → node: [`super::Frame::NoPeer`].
	pub const NO_PEER: u8 = 0x84;
	/// Relay → node: [`super::Frame::Recv`].
	pub const RECV: u8 = 0x85;
	/// Relay → node: [`super::Frame::Pong`].
	pub const PONG: u8 = 0x86;
	/// Relay → node: [`super::Frame::Gone`].
	pub const GONE: u8 = 0x87;
	/// Relay → node: [`super::Frame::Closing`].
	pub const CLOSING: u8 = 0x88;
	/// Relay → node, v3 links only: [`super::Frame::SignalFrom`].
	pub const SIGNAL_FROM: u8 = 0x89;
	/// Relay → node: [`super::Frame::NoSignal`].
	pub const NO_SIGNAL: u8 = 0x8a;
	/// Relay → node, v4 links only: [`super::Frame::PeerKey`].
	pub const PEER_KEY: u8 = 0x8b;
}

/// How many bytes an id takes on a link speaking `version`: 33 on v4 (its
/// kind's tag, then 32 bytes), 32 before (an Ed25519 key).
pub const fn id_len(version: u8) -> usize {
	if version >= 4 { 33 } else { 32 }
}

/// The largest datagram a [`Frame::SendTo`] carries on a link speaking
/// `version`: its body holds the peer too, within a frame's `u16` length.
pub const fn max_send_to(version: u8) -> usize {
	65_535 - id_len(version)
}

/// Why the relay ends a link ([`Frame::Closing`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "kebab-case")]
pub enum Reason {
	/// A newer link registered the same node.
	Replaced,
	/// The relay is restarting.
	Restarting,
	/// Too many registrations or links from the node's network.
	Limited,
	/// The node broke the protocol (or failed to prove its id).
	Protocol,
	/// The relay's admission refused the node (or, past the legacy cutoff,
	/// its registration on a v1–v3 link).
	Refused,
	/// A reason a later version added.
	Unknown(u8),
}

impl Reason {
	/// Its code on the wire.
	const fn code(self) -> u8 {
		match self {
			Self::Replaced => 1,
			Self::Restarting => 2,
			Self::Limited => 3,
			Self::Protocol => 4,
			Self::Refused => 5,
			Self::Unknown(code) => code,
		}
	}

	/// The reason `code` names.
	const fn from_code(code: u8) -> Self {
		match code {
			1 => Self::Replaced,
			2 => Self::Restarting,
			3 => Self::Limited,
			4 => Self::Protocol,
			5 => Self::Refused,
			code => Self::Unknown(code),
		}
	}
}

/// One frame, borrowing its datagram from the message it came in or goes
/// out with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame<'a> {
	/// Node → relay, on a v1–v3 link: the answer to [`Frame::Challenge`]
	/// ([`challenge_proof`]).
	Auth {
		/// The Ed25519 node claimed.
		node: NodeId,
		/// Its signature over the challenge.
		sig:  [u8; 64],
	},
	/// Node → relay, on a v4 link: the answer to [`Frame::Challenge`]
	/// ([`challenge_proof_v4`]).
	AuthV4 {
		/// The hybrid key's `SubjectPublicKeyInfo` (the node is its
		/// SHA-256).
		spki:  &'a [u8],
		/// Its hybrid signature over the v4 challenge.
		sig:   &'a [u8],
		/// The node's legacy Ed25519 key and its signature over the v1
		/// challenge, registering that id too.
		alias: Option<&'a [u8; ALIAS_LEN]>,
	},
	/// Node → relay: a route to `peer`, please ([`Frame::Route`] or
	/// [`Frame::NoPeer`] answers).
	Connect {
		/// The node to reach.
		peer: NodeId,
	},
	/// Node → relay: a datagram for the route's peer.
	Send {
		/// The route, as this link knows it.
		route:    u32,
		/// The QUIC datagram.
		datagram: &'a [u8],
	},
	/// Node → relay: is the link alive? ([`Frame::Pong`] answers.)
	Ping(u64),
	/// Node → relay: the node no longer needs the route.
	Release {
		/// The route.
		route: u32,
	},
	/// Node → relay, on a v2 link: a datagram for `peer`, over the route
	/// the node's [`Frame::Connect`] for it made (sent before its
	/// [`Frame::Route`] arrives; dropped by the relay without a route).
	SendTo {
		/// The peer asked for.
		peer:     NodeId,
		/// The QUIC datagram (at most [`max_send_to`] bytes).
		datagram: &'a [u8],
	},
	/// Node → relay, on a v3 link: an opaque payload for `peer`, routed or
	/// not ([`Frame::SignalFrom`] delivers it; [`Frame::NoPeer`] or
	/// [`Frame::NoSignal`] answers when it cannot).
	Signal {
		/// The node it is for.
		peer:    NodeId,
		/// What it says (at most [`MAX_SIGNAL`] bytes).
		payload: &'a [u8],
	},
	/// Node → relay, on a v4 link: the `SubjectPublicKeyInfo` hybrid `peer`
	/// proved, please ([`Frame::PeerKey`] or [`Frame::NoPeer`] answers).
	Key {
		/// The hybrid node.
		peer: NodeId,
	},
	/// Relay → node: prove your id over this nonce ([`Frame::Auth`]).
	Challenge {
		/// Fresh for this link.
		nonce: [u8; 32],
	},
	/// Relay → node: registered.
	Welcome {
		/// The node's address as the relay sees it.
		observed: SocketAddr,
	},
	/// Relay → node: a route to `peer`, on the node's request or because
	/// `peer` asked for one to the node.
	Route {
		/// The other end.
		peer:     NodeId,
		/// The route's id on this link.
		route:    u32,
		/// `peer`'s address as the relay sees it (for a later direct path).
		observed: SocketAddr,
	},
	/// Relay → node: `peer` has no link to this relay (or, on v4, the node
	/// has no id of `peer`'s kind to be named by).
	NoPeer {
		/// The node asked for.
		peer: NodeId,
	},
	/// Relay → node: a datagram from the route's peer.
	Recv {
		/// The route, as this link knows it.
		route:    u32,
		/// The QUIC datagram.
		datagram: &'a [u8],
	},
	/// Relay → node: the answer to [`Frame::Ping`], with its number.
	Pong(u64),
	/// Relay → node: the route ended (its peer's link went, or it idled).
	Gone {
		/// The route.
		route: u32,
	},
	/// Relay → node: the relay ends this link.
	Closing {
		/// Why.
		reason:      Reason,
		/// How long the node should wait before it registers again.
		retry_after: Duration,
	},
	/// Relay → node, on a v3 link: `peer`'s [`Frame::Signal`] to the node.
	SignalFrom {
		/// The node that sent it.
		peer:     NodeId,
		/// `peer`'s address as the relay sees it.
		observed: SocketAddr,
		/// What it says.
		payload:  &'a [u8],
	},
	/// Relay → node: `peer` has a link, but one that does not speak v3, so
	/// the node's [`Frame::Signal`] to it went nowhere.
	NoSignal {
		/// The node signaled.
		peer: NodeId,
	},
	/// Relay → node, on a v4 link: the `SubjectPublicKeyInfo` `peer`
	/// proved, the answer to [`Frame::Key`]. Its SHA-256 is `peer`, which
	/// the node checks.
	PeerKey {
		/// The hybrid node.
		peer: NodeId,
		/// Its key (the rest of the body).
		spki: &'a [u8],
	},
}

impl Frame<'_> {
	/// Its type byte.
	const fn kind(&self) -> u8 {
		match self {
			Self::Auth { .. } | Self::AuthV4 { .. } => kind::AUTH,
			Self::Connect { .. } => kind::CONNECT,
			Self::Send { .. } => kind::SEND,
			Self::Ping(_) => kind::PING,
			Self::Release { .. } => kind::RELEASE,
			Self::SendTo { .. } => kind::SEND_TO,
			Self::Signal { .. } => kind::SIGNAL,
			Self::Key { .. } => kind::KEY,
			Self::Challenge { .. } => kind::CHALLENGE,
			Self::Welcome { .. } => kind::WELCOME,
			Self::Route { .. } => kind::ROUTE,
			Self::NoPeer { .. } => kind::NO_PEER,
			Self::Recv { .. } => kind::RECV,
			Self::Pong(_) => kind::PONG,
			Self::Gone { .. } => kind::GONE,
			Self::Closing { .. } => kind::CLOSING,
			Self::SignalFrom { .. } => kind::SIGNAL_FROM,
			Self::NoSignal { .. } => kind::NO_SIGNAL,
			Self::PeerKey { .. } => kind::PEER_KEY,
		}
	}

	/// The id the frame carries, if any.
	const fn id(&self) -> Option<NodeId> {
		match *self {
			Self::Auth { node: id, .. }
			| Self::Connect { peer: id }
			| Self::SendTo { peer: id, .. }
			| Self::Signal { peer: id, .. }
			| Self::Key { peer: id }
			| Self::Route { peer: id, .. }
			| Self::NoPeer { peer: id }
			| Self::SignalFrom { peer: id, .. }
			| Self::NoSignal { peer: id }
			| Self::PeerKey { peer: id, .. } => Some(id),
			_ => None,
		}
	}

	/// Whether the frame can go on a link speaking `version`: v4's frames
	/// only on v4 and v1's auth only before it, and on a v1–v3 link only
	/// Ed25519 ids (it cannot name a hybrid node).
	pub const fn fits(&self, version: u8) -> bool {
		let v4 = version >= 4;
		match self {
			Self::AuthV4 { .. } | Self::Key { .. } | Self::PeerKey { .. } => v4,
			Self::Auth { .. } => !v4,
			_ => v4 || !matches!(self.id(), Some(id) if matches!(id.kind(), NodeIdKind::Hybrid)),
		}
	}

	/// How many bytes [`Frame::encode`] appends on a link speaking
	/// `version`.
	pub const fn encoded_len(&self, version: u8) -> usize {
		let id = id_len(version);
		HEADER
			+ match self {
				Self::Auth { .. } => 32 + 64,
				Self::AuthV4 { spki, sig, alias } => {
					2 + spki.len() + 2 + sig.len() + if alias.is_some() { ALIAS_LEN } else { 0 }
				},
				Self::Connect { .. }
				| Self::NoPeer { .. }
				| Self::NoSignal { .. }
				| Self::Key { .. } => id,
				Self::Challenge { .. } => 32,
				Self::Send { datagram, .. } | Self::Recv { datagram, .. } => 4 + datagram.len(),
				Self::SendTo { datagram, .. } => id + datagram.len(),
				Self::Signal { payload, .. } => id + payload.len(),
				Self::PeerKey { spki, .. } => id + spki.len(),
				Self::SignalFrom { observed, payload, .. } => id + addr_len(*observed) + payload.len(),
				Self::Ping(_) | Self::Pong(_) => 8,
				Self::Release { .. } | Self::Gone { .. } => 4,
				Self::Welcome { observed } => addr_len(*observed),
				Self::Route { observed, .. } => id + 4 + addr_len(*observed),
				Self::Closing { .. } => 1 + 4,
			}
	}

	/// Appends the frame to `out`, laid out for a link speaking `version`.
	///
	/// # Panics
	/// When a frame's body exceeds a `u16`: a datagram longer than
	/// [`MAX_DATAGRAM`] ([`max_send_to`] for [`Frame::SendTo`]; callers keep
	/// those, and signals past [`MAX_SIGNAL`], from getting here), or a v4
	/// auth's key or signature longer than a `u16`. A frame that does not
	/// [`fit`](Frame::fits) the version is the caller's error too.
	pub fn encode(&self, version: u8, out: &mut BytesMut) {
		debug_assert!(self.fits(version), "{self:?} on a v{version} link");
		let len = self.encoded_len(version);
		let body = u16::try_from(len - HEADER).expect("a frame body within MAX_DATAGRAM fits a u16");
		out.reserve(len);
		out.put_u8(self.kind());
		out.put_u16_le(body);
		let id = |out: &mut BytesMut, id: NodeId| put_id(out, id, version);
		match *self {
			Self::Auth { node, sig } => {
				out.put_slice(node.as_bytes());
				out.put_slice(&sig);
			},
			Self::AuthV4 { spki, sig, alias } => {
				for part in [spki, sig] {
					out.put_u16_le(u16::try_from(part.len()).expect("a v4 auth's parts fit a u16"));
					out.put_slice(part);
				}
				if let Some(alias) = alias {
					out.put_slice(alias);
				}
			},
			Self::Connect { peer }
			| Self::NoPeer { peer }
			| Self::NoSignal { peer }
			| Self::Key { peer } => {
				id(out, peer);
			},
			Self::Send { route, datagram } | Self::Recv { route, datagram } => {
				out.put_u32_le(route);
				out.put_slice(datagram);
			},
			Self::SendTo { peer, datagram: payload }
			| Self::Signal { peer, payload }
			| Self::PeerKey { peer, spki: payload } => {
				id(out, peer);
				out.put_slice(payload);
			},
			Self::SignalFrom { peer, observed, payload } => {
				id(out, peer);
				put_addr(out, observed);
				out.put_slice(payload);
			},
			Self::Ping(n) | Self::Pong(n) => out.put_u64_le(n),
			Self::Release { route } | Self::Gone { route } => out.put_u32_le(route),
			Self::Challenge { nonce } => out.put_slice(&nonce),
			Self::Welcome { observed } => put_addr(out, observed),
			Self::Route { peer, route, observed } => {
				id(out, peer);
				out.put_u32_le(route);
				put_addr(out, observed);
			},
			Self::Closing { reason, retry_after } => {
				out.put_u8(reason.code());
				out.put_u32_le(u32::try_from(retry_after.as_millis()).unwrap_or(u32::MAX));
			},
		}
	}
}

/// Appends `id` as a link speaking `version` names it: its wire form on v4,
/// its 32 bytes before.
fn put_id(out: &mut BytesMut, id: NodeId, version: u8) {
	if version >= 4 {
		out.put_slice(&id.to_wire());
	} else {
		out.put_slice(id.as_bytes());
	}
}

/// Why a message could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProtoError {
	/// A frame's header or body runs past the message.
	#[error("{}", tr!("relay_frame.truncated"))]
	Truncated,
	/// A frame's body is too short for its type, or malformed.
	#[error("{}", tr!("relay_frame.bad_body", kind = format!("{:#04x}", .kind)))]
	Body {
		/// The frame's type byte.
		kind: u8,
	},
}

/// The frames in `message`, as a link speaking `version` lays them out, in
/// order; frame types this version does not know are skipped. After an
/// error the iterator ends.
pub const fn frames(message: &[u8], version: u8) -> Frames<'_> {
	Frames { rest: message, version }
}

/// The frames of one message ([`frames`]).
#[derive(Debug)]
pub struct Frames<'a> {
	/// What is left to read.
	rest:    &'a [u8],
	/// The version the link speaks.
	version: u8,
}

impl<'a> Iterator for Frames<'a> {
	type Item = Result<Frame<'a>, ProtoError>;

	fn next(&mut self) -> Option<Self::Item> {
		loop {
			let (&kind, rest) = self.rest.split_first()?;
			let parsed = rest
				.split_first_chunk::<2>()
				.and_then(|(len, rest)| rest.split_at_checked(usize::from(u16::from_le_bytes(*len))));
			let Some((body, rest)) = parsed else {
				self.rest = &[];
				return Some(Err(ProtoError::Truncated));
			};
			self.rest = rest;
			match decode(kind, body, self.version) {
				Ok(Some(frame)) => return Some(Ok(frame)),
				Ok(None) => {},
				Err(error) => {
					self.rest = &[];
					return Some(Err(error));
				},
			}
		}
	}
}

/// The frame of type `kind` with `body` on a link speaking `version`;
/// `None` for a type this version does not know. Bodies may be longer than
/// their type needs (a later version's additions), never shorter; a v4
/// auth is exact.
fn decode(kind: u8, body: &[u8], version: u8) -> Result<Option<Frame<'_>>, ProtoError> {
	let bad = ProtoError::Body { kind };
	let v4 = version >= 4;
	let at = id_len(version);
	let node = |bytes: &[u8]| {
		if v4 {
			bytes
				.first_chunk::<33>()
				.and_then(NodeId::from_wire)
				.ok_or(bad)
		} else {
			bytes
				.first_chunk::<32>()
				.map(|id| NodeId::Ed25519(*id))
				.ok_or(bad)
		}
	};
	let word = |bytes: &[u8]| {
		bytes
			.first_chunk::<4>()
			.map(|w| u32::from_le_bytes(*w))
			.ok_or(bad)
	};
	let long = |bytes: &[u8]| {
		bytes
			.first_chunk::<8>()
			.map(|w| u64::from_le_bytes(*w))
			.ok_or(bad)
	};
	let frame = match kind {
		kind::AUTH if v4 => {
			/// A part of `bytes` behind its u16 length, and the rest.
			fn part(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
				let (len, rest) = bytes.split_first_chunk::<2>()?;
				rest.split_at_checked(usize::from(u16::from_le_bytes(*len)))
			}
			let (spki, rest) = part(body).ok_or(bad)?;
			let (sig, rest) = part(rest).ok_or(bad)?;
			let alias = match rest.len() {
				0 => None,
				ALIAS_LEN => rest.as_array(),
				_ => return Err(bad),
			};
			Frame::AuthV4 { spki, sig, alias }
		},
		kind::AUTH => {
			let node = node(body)?;
			let sig = body
				.get(32..96)
				.and_then(|sig| sig.first_chunk::<64>())
				.ok_or(bad)?;
			Frame::Auth { node, sig: *sig }
		},
		kind::CONNECT => Frame::Connect { peer: node(body)? },
		kind::NO_PEER => Frame::NoPeer { peer: node(body)? },
		kind::SEND | kind::RECV => {
			let route = word(body)?;
			let datagram = &body[4..];
			if kind == kind::SEND {
				Frame::Send { route, datagram }
			} else {
				Frame::Recv { route, datagram }
			}
		},
		kind::SEND_TO => Frame::SendTo { peer: node(body)?, datagram: &body[at..] },
		kind::SIGNAL => Frame::Signal { peer: node(body)?, payload: &body[at..] },
		kind::SIGNAL_FROM => {
			let peer = node(body)?;
			let observed = get_addr(&body[at..]).ok_or(bad)?;
			let payload = &body[at + addr_len(observed)..];
			Frame::SignalFrom { peer, observed, payload }
		},
		kind::NO_SIGNAL => Frame::NoSignal { peer: node(body)? },
		kind::KEY if v4 => Frame::Key { peer: node(body)? },
		kind::PEER_KEY if v4 => Frame::PeerKey { peer: node(body)?, spki: &body[at..] },
		kind::PING => Frame::Ping(long(body)?),
		kind::PONG => Frame::Pong(long(body)?),
		kind::RELEASE => Frame::Release { route: word(body)? },
		kind::GONE => Frame::Gone { route: word(body)? },
		kind::CHALLENGE => Frame::Challenge { nonce: *body.first_chunk::<32>().ok_or(bad)? },
		kind::WELCOME => Frame::Welcome { observed: get_addr(body).ok_or(bad)? },
		kind::ROUTE => {
			let peer = node(body)?;
			let route = word(&body[at..])?;
			let observed = get_addr(&body[at + 4..]).ok_or(bad)?;
			Frame::Route { peer, route, observed }
		},
		kind::CLOSING => {
			let (&code, rest) = body.split_first().ok_or(bad)?;
			let millis = word(rest)?;
			Frame::Closing {
				reason:      Reason::from_code(code),
				retry_after: Duration::from_millis(u64::from(millis)),
			}
		},
		_ => return Ok(None),
	};
	Ok(Some(frame))
}

/// The bytes `addr` takes on the wire: its family, address and port.
pub const fn addr_len(addr: SocketAddr) -> usize {
	match addr {
		SocketAddr::V4(_) => 1 + 4 + 2,
		SocketAddr::V6(_) => 1 + 16 + 2,
	}
}

/// Appends `addr`: family (4 or 6), address, little-endian port.
pub fn put_addr(out: &mut BytesMut, addr: SocketAddr) {
	match addr.ip() {
		IpAddr::V4(ip) => {
			out.put_u8(4);
			out.put_slice(&ip.octets());
		},
		IpAddr::V6(ip) => {
			out.put_u8(6);
			out.put_slice(&ip.octets());
		},
	}
	out.put_u16_le(addr.port());
}

/// The address at the start of `bytes` ([`put_addr`]).
pub fn get_addr(bytes: &[u8]) -> Option<SocketAddr> {
	let (&family, rest) = bytes.split_first()?;
	let (ip, rest) = match family {
		4 => {
			let (ip, rest) = rest.split_first_chunk::<4>()?;
			(IpAddr::V4(Ipv4Addr::from(*ip)), rest)
		},
		6 => {
			let (ip, rest) = rest.split_first_chunk::<16>()?;
			(IpAddr::V6(Ipv6Addr::from(*ip)), rest)
		},
		_ => return None,
	};
	let port = u16::from_le_bytes(*rest.first_chunk::<2>()?);
	Some(SocketAddr::new(ip, port))
}

/// What a challenge proof signs: `domain` and the nonce.
fn challenge_message(domain: &[u8], nonce: &[u8; 32]) -> Vec<u8> {
	let mut message = Vec::with_capacity(domain.len() + 32);
	message.extend_from_slice(domain);
	message.extend_from_slice(nonce);
	message
}

/// `key`'s v1 answer to the relay's challenge `nonce` ([`Frame::Auth`]),
/// signed by its legacy Ed25519 key; `None` without one (or past the
/// legacy cutoff).
pub fn challenge_proof(key: &RelayIdentity, nonce: &[u8; 32]) -> Option<[u8; 64]> {
	key.legacy_sign(&challenge_message(CHALLENGE_DOMAIN, nonce))
}

/// `key`'s v4 answer to the relay's challenge `nonce` ([`Frame::AuthV4`],
/// with `key`'s hybrid `SubjectPublicKeyInfo`): its hybrid signature over
/// the v4 challenge, and its alias (its Ed25519 key and that key's v1
/// proof) while it has one and legacy ids are accepted.
pub fn challenge_proof_v4(
	key: &RelayIdentity,
	nonce: &[u8; 32],
) -> (Vec<u8>, Option<[u8; ALIAS_LEN]>) {
	let sig = key
		.hybrid()
		.sign(&challenge_message(CHALLENGE_DOMAIN_V4, nonce));
	let alias = key.legacy_key().map(|legacy| {
		use ed25519_dalek::Signer as _;
		let mut alias = [0; ALIAS_LEN];
		alias[..32].copy_from_slice(legacy.verifying_key().as_bytes());
		let proof = legacy.sign(&challenge_message(CHALLENGE_DOMAIN, nonce));
		alias[32..].copy_from_slice(&proof.to_bytes());
		alias
	});
	(sig, alias)
}

/// Whether `sig` proves `node` over the v1 challenge `nonce`: what the
/// relay checks (and `testing::relay`'s stand-in for it).
#[cfg(any(test, feature = "testing"))]
pub fn check_challenge_proof(node: &NodeId, nonce: &[u8; 32], sig: &[u8; 64]) -> bool {
	node.verifies(&challenge_message(CHALLENGE_DOMAIN, nonce), sig)
}

/// The ids a v4 auth proves over the challenge `nonce`, as the relay
/// checks it (and `testing::relay`'s stand-in): the hybrid node whose key
/// `spki` is (parsed strictly) when `sig` is its hybrid signature over the
/// v4 challenge, and the Ed25519 node of `alias` when its v1 proof checks
/// out (strictly: no small-order keys). `None` when either fails. Past the
/// cutoff under `legacy_until` the alias is neither checked nor proven.
#[cfg(any(test, feature = "testing"))]
pub fn check_challenge_proof_v4(
	nonce: &[u8; 32],
	spki: &[u8],
	sig: &[u8],
	alias: Option<&[u8; ALIAS_LEN]>,
	legacy_until: u64,
) -> Option<(NodeId, Option<NodeId>)> {
	let key = crate::hybrid::PublicKey::parse(spki)?;
	if !key.verify(&challenge_message(CHALLENGE_DOMAIN_V4, nonce), sig) {
		return None;
	}
	let node = crate::hybrid::id(spki);
	let Some(alias) = alias.filter(|_| crate::legacy_accepted(legacy_until)) else {
		return Some((node, None));
	};
	let (public, proof) = alias.split_first_chunk::<32>()?;
	let alias = NodeId::Ed25519(*public);
	check_challenge_proof(&alias, nonce, proof.as_array()?).then_some((node, Some(alias)))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Every frame a link speaking `version` carries, once.
	fn every_frame(datagram: &[u8], version: u8) -> Vec<Frame<'_>> {
		let id = if version >= 4 {
			NodeId::Hybrid([7; 32])
		} else {
			NodeId::Ed25519([7; 32])
		};
		let v4 = SocketAddr::from(([203, 0, 113, 9], 4433));
		let v6 = SocketAddr::from(([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1], 443));
		let mut frames = vec![
			Frame::Connect { peer: id },
			Frame::Send { route: 3, datagram },
			Frame::Ping(u64::MAX),
			Frame::Release { route: 4 },
			Frame::SendTo { peer: id, datagram: &datagram[..max_send_to(version)] },
			Frame::Signal { peer: id, payload: &datagram[..MAX_SIGNAL] },
			Frame::Signal { peer: id, payload: &[] },
			Frame::Challenge { nonce: [1; 32] },
			Frame::Welcome { observed: v4 },
			Frame::Route { peer: id, route: u32::MAX, observed: v6 },
			Frame::NoPeer { peer: id },
			Frame::Recv { route: 5, datagram },
			Frame::Pong(1),
			Frame::Gone { route: 6 },
			Frame::Closing { reason: Reason::Replaced, retry_after: Duration::from_secs(30) },
			Frame::Closing { reason: Reason::Unknown(200), retry_after: Duration::ZERO },
			Frame::SignalFrom { peer: id, observed: v4, payload: &datagram[..MAX_SIGNAL] },
			Frame::SignalFrom { peer: id, observed: v6, payload: &[] },
			Frame::NoSignal { peer: id },
		];
		if version >= 4 {
			frames.extend([
				Frame::AuthV4 { spki: &datagram[..1457], sig: &datagram[..2534], alias: None },
				Frame::AuthV4 { spki: &[], sig: &[1], alias: Some(&[9; ALIAS_LEN]) },
				Frame::Key { peer: id },
				Frame::PeerKey { peer: id, spki: &datagram[..1457] },
				Frame::NoPeer { peer: NodeId::Ed25519([7; 32]) },
			]);
		} else {
			frames.push(Frame::Auth { node: id, sig: [9; 64] });
		}
		frames
	}

	/// Every frame comes back as it went, several to a message, and its
	/// encoding is as long as [`Frame::encoded_len`] says, on every
	/// version's layout.
	#[test]
	fn every_frame_reads_back_as_written() {
		let datagram = vec![0xab; MAX_DATAGRAM];
		for version in [1, 4] {
			let sent = every_frame(&datagram, version);
			let mut message = BytesMut::new();
			for frame in &sent {
				let before = message.len();
				frame.encode(version, &mut message);
				assert_eq!(message.len() - before, frame.encoded_len(version), "{frame:?}");
			}
			let read: Vec<_> = frames(&message, version)
				.collect::<Result<_, _>>()
				.expect("frames");
			assert_eq!(read, sent, "v{version}");
		}
	}

	/// A v1–v3 link carries no hybrid id and none of v4's frames; a v4 link
	/// no v1 auth.
	#[test]
	fn frames_fit_their_version() {
		let hybrid = NodeId::Hybrid([7; 32]);
		let ed25519 = NodeId::Ed25519([7; 32]);
		assert!(!Frame::Connect { peer: hybrid }.fits(3));
		assert!(Frame::Connect { peer: ed25519 }.fits(3));
		assert!(Frame::Connect { peer: hybrid }.fits(4));
		assert!(!Frame::Key { peer: hybrid }.fits(3));
		assert!(!Frame::Auth { node: ed25519, sig: [0; 64] }.fits(4));
		assert!(!Frame::AuthV4 { spki: &[], sig: &[], alias: None }.fits(3));
		assert_eq!(max_send_to(3), 65_535 - 32);
		assert_eq!(max_send_to(4), 65_535 - 33);
	}

	/// A frame cut anywhere reads as truncated, and nothing after it is
	/// read.
	#[test]
	fn a_cut_message_reads_as_truncated() {
		let mut message = BytesMut::new();
		Frame::Ping(1).encode(1, &mut message);
		Frame::Route {
			peer:     NodeId::Ed25519([1; 32]),
			route:    1,
			observed: "[::1]:1".parse().expect("addr"),
		}
		.encode(1, &mut message);
		for cut in 12..message.len() {
			let read: Vec<_> = frames(&message[..cut], 1).collect();
			assert_eq!(read, [Ok(Frame::Ping(1)), Err(ProtoError::Truncated)], "cut at {cut}");
		}
	}

	/// A frame type this version does not know is skipped; a known type
	/// with too short a body is an error, a longer one is read.
	#[test]
	fn unknown_frames_are_skipped_and_short_bodies_refused() {
		let message = [0x7f, 2, 0, 0xaa, 0xbb, kind::PING, 9, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0xff];
		let read: Vec<_> = frames(&message, 3).collect();
		assert_eq!(read, [Ok(Frame::Ping(5))]);
		let short = [kind::CONNECT, 31, 0]
			.iter()
			.copied()
			.chain([0; 31])
			.collect::<Vec<_>>();
		let read: Vec<_> = frames(&short, 3).collect();
		assert_eq!(read, [Err(ProtoError::Body { kind: kind::CONNECT })]);
		let bad_family = [kind::WELCOME, 7, 0, 5, 1, 2, 3, 4, 0, 0];
		let read: Vec<_> = frames(&bad_family, 3).collect();
		assert_eq!(read, [Err(ProtoError::Body { kind: kind::WELCOME })]);
	}

	/// A v1 challenge proof checks out for its node over its nonce, not over
	/// another nonce, not for another node, and not as a bare signature of
	/// the nonce (the domain separates it from anything else the key
	/// signs).
	#[test]
	fn a_challenge_proof_binds_to_its_node_and_nonce() {
		let key = RelayIdentity::ephemeral_until(u64::MAX).expect("key");
		let nonce = [5u8; 32];
		let sig = challenge_proof(&key, &nonce).expect("a legacy key");
		let node = key.legacy_id().expect("a legacy id");
		assert!(check_challenge_proof(&node, &nonce, &sig));
		assert!(!check_challenge_proof(&node, &[6; 32], &sig), "another nonce");
		let stranger = RelayIdentity::ephemeral_until(u64::MAX).expect("key");
		let stranger = stranger.legacy_id().expect("a legacy id");
		assert!(!check_challenge_proof(&stranger, &nonce, &sig), "another node");
		assert!(!node.verifies(&nonce, &sig), "the domain is part of what is signed");
		let past = key.with_legacy_until(0);
		assert_eq!(challenge_proof(&past, &nonce), None, "no legacy proof past the cutoff");
	}

	/// A v4 proof proves the hybrid id and the alias over its nonce; past
	/// the cutoff the alias is neither made nor checked.
	#[test]
	fn a_v4_proof_proves_the_hybrid_id_and_its_alias() {
		let key = RelayIdentity::ephemeral_until(u64::MAX).expect("key");
		let nonce = [5u8; 32];
		let spki = key.hybrid().spki();
		let (sig, alias) = challenge_proof_v4(&key, &nonce);
		let alias = alias.expect("an alias");
		assert_eq!(
			check_challenge_proof_v4(&nonce, spki, &sig, Some(&alias), u64::MAX),
			Some((key.id(), key.legacy_id()))
		);
		assert_eq!(check_challenge_proof_v4(&[6; 32], spki, &sig, Some(&alias), u64::MAX), None);
		let mut forged = alias;
		forged[40] ^= 1;
		assert_eq!(
			check_challenge_proof_v4(&nonce, spki, &sig, Some(&forged), u64::MAX),
			None,
			"a bad alias fails the whole proof"
		);
		assert_eq!(
			check_challenge_proof_v4(&nonce, spki, &sig, Some(&forged), 0),
			Some((key.id(), None)),
			"past the cutoff the alias is not checked"
		);
		let (_, alias) = challenge_proof_v4(&key.with_legacy_until(0), &nonce);
		assert_eq!(alias, None, "no alias past the cutoff");
	}

	/// The wire vectors the relay (`apps/relay`, Go) checks too, from its copy.
	const VECTORS: &str = include_str!("../../tests/fixtures/node-frames.txt");
	/// The v4 registration proofs the relay checks too.
	const PROOFS: &str = include_str!("../../tests/fixtures/node-proofs.txt");

	/// `bytes` as the vectors write them: hex, `-` for none.
	fn hex(bytes: &[u8]) -> String {
		if bytes.is_empty() {
			String::from("-")
		} else {
			stencil_encoding::hex::encode(bytes)
		}
	}

	/// `id` as the vectors write it on a link speaking `version`.
	fn id_hex(id: NodeId, version: u8) -> String {
		if version >= 4 {
			hex(&id.to_wire())
		} else {
			hex(id.as_bytes())
		}
	}

	/// `frame` as the vectors write it, on a link speaking `version`.
	fn describe(frame: &Frame<'_>, version: u8) -> String {
		let id = |id: NodeId| id_hex(id, version);
		match *frame {
			Frame::Auth { node, sig } => format!("auth node={} sig={}", id(node), hex(&sig)),
			Frame::AuthV4 { spki, sig, alias } => format!(
				"auth spki={} sig={} alias={}",
				hex(spki),
				hex(sig),
				alias.map_or_else(|| String::from("-"), |alias| hex(alias))
			),
			Frame::Connect { peer } => format!("connect peer={}", id(peer)),
			Frame::Send { route, datagram } => {
				format!("send route={route} datagram={}", hex(datagram))
			},
			Frame::Ping(n) => format!("ping n={n}"),
			Frame::Release { route } => format!("release route={route}"),
			Frame::SendTo { peer, datagram } => {
				format!("send-to peer={} datagram={}", id(peer), hex(datagram))
			},
			Frame::Key { peer } => format!("key peer={}", id(peer)),
			Frame::Challenge { nonce } => format!("challenge nonce={}", hex(&nonce)),
			Frame::Welcome { observed } => format!("welcome observed={observed}"),
			Frame::Route { peer, route, observed } => {
				format!("route peer={} route={route} observed={observed}", id(peer))
			},
			Frame::NoPeer { peer } => format!("no-peer peer={}", id(peer)),
			Frame::Recv { route, datagram } => {
				format!("recv route={route} datagram={}", hex(datagram))
			},
			Frame::Pong(n) => format!("pong n={n}"),
			Frame::Gone { route } => format!("gone route={route}"),
			Frame::Closing { reason, retry_after } => {
				format!("closing reason={} retry_ms={}", reason.code(), retry_after.as_millis())
			},
			Frame::Signal { peer, payload } => {
				format!("signal peer={} payload={}", id(peer), hex(payload))
			},
			Frame::SignalFrom { peer, observed, payload } => {
				format!("signal-from peer={} observed={observed} payload={}", id(peer), hex(payload))
			},
			Frame::NoSignal { peer } => format!("no-signal peer={}", id(peer)),
			Frame::PeerKey { peer, spki } => format!("peer-key peer={} spki={}", id(peer), hex(spki)),
		}
	}

	/// What `message` reads as on a link speaking `version`, written as the
	/// vectors write it.
	fn read_back(message: &[u8], version: u8) -> String {
		let read: Vec<String> = frames(message, version)
			.map(|frame| match frame {
				Ok(frame) => describe(&frame, version),
				Err(ProtoError::Truncated) => String::from("!truncated"),
				Err(ProtoError::Body { kind }) => format!("!body={kind:02x}"),
			})
			.collect();
		read.join("; ").replace("; !", " !")
	}

	/// The message the frames described by `text` encode to on a link
	/// speaking `version`.
	fn encode_described(text: &str, version: u8) -> Vec<u8> {
		let mut out = BytesMut::new();
		for described in text.split("; ") {
			let (kind, fields) = described.split_once(' ').expect("a kind and its fields");
			let fields: std::collections::HashMap<&str, &str> = fields
				.split(' ')
				.map(|field| field.split_once('=').expect("name=value"))
				.collect();
			let field = |name: &str| {
				*fields
					.get(name)
					.unwrap_or_else(|| panic!("{name} in {text}"))
			};
			let bytes = |name: &str| match field(name) {
				"-" => Vec::new(),
				hex => stencil_encoding::hex::decode(hex.as_bytes()).expect("hex"),
			};
			let array = |name: &str| -> [u8; 32] { bytes(name).try_into().expect("32 bytes") };
			let id = |name: &str| {
				let bytes = bytes(name);
				match bytes.as_array::<33>() {
					Some(wire) => NodeId::from_wire(wire).expect("a known tag"),
					None => NodeId::Ed25519(bytes.try_into().expect("32 or 33 bytes")),
				}
			};
			let number = |name: &str| field(name).parse::<u64>().expect("a number");
			let word = |name: &str| u32::try_from(number(name)).expect("a u32");
			let addr = |name: &str| field(name).parse::<SocketAddr>().expect("an address");
			let optional = |name: &str| {
				if fields.contains_key(name) {
					bytes(name)
				} else {
					Vec::new()
				}
			};
			let (datagram, payload, spki, sig, alias) = (
				optional("datagram"),
				optional("payload"),
				optional("spki"),
				optional("sig"),
				optional("alias"),
			);
			let frame = match kind {
				"auth" if version >= 4 => Frame::AuthV4 {
					spki:  &spki,
					sig:   &sig,
					alias: (!alias.is_empty()).then(|| alias.as_array().expect("96 bytes")),
				},
				"auth" => {
					Frame::Auth { node: id("node"), sig: sig.as_slice().try_into().expect("64 bytes") }
				},
				"connect" => Frame::Connect { peer: id("peer") },
				"send" => Frame::Send { route: word("route"), datagram: &datagram },
				"ping" => Frame::Ping(number("n")),
				"release" => Frame::Release { route: word("route") },
				"send-to" => Frame::SendTo { peer: id("peer"), datagram: &datagram },
				"signal" => Frame::Signal { peer: id("peer"), payload: &payload },
				"key" => Frame::Key { peer: id("peer") },
				"signal-from" => Frame::SignalFrom {
					peer:     id("peer"),
					observed: addr("observed"),
					payload:  &payload,
				},
				"no-signal" => Frame::NoSignal { peer: id("peer") },
				"challenge" => Frame::Challenge { nonce: array("nonce") },
				"welcome" => Frame::Welcome { observed: addr("observed") },
				"route" => Frame::Route {
					peer:     id("peer"),
					route:    word("route"),
					observed: addr("observed"),
				},
				"no-peer" => Frame::NoPeer { peer: id("peer") },
				"peer-key" => Frame::PeerKey { peer: id("peer"), spki: &spki },
				"recv" => Frame::Recv { route: word("route"), datagram: &datagram },
				"pong" => Frame::Pong(number("n")),
				"gone" => Frame::Gone { route: word("route") },
				"closing" => Frame::Closing {
					reason:      Reason::from_code(u8::try_from(number("reason")).expect("a u8")),
					retry_after: Duration::from_millis(number("retry_ms")),
				},
				other => panic!("unknown frame kind {other}"),
			};
			frame.encode(version, &mut out);
		}
		out.to_vec()
	}

	/// The lines of a vector file, without comments and blank lines.
	fn vector_lines(file: &str) -> impl Iterator<Item = &str> {
		file
			.lines()
			.filter(|line| !line.starts_with('#') && !line.trim().is_empty())
	}

	/// Every vector holds here as it does in the relay: `both` vectors
	/// encode to their bytes and read back as their frames, `read` vectors
	/// read as written (skips, longer bodies, errors), each in its
	/// version's layout, and the `proof` vector's seed gives its node and
	/// signature, which checks out over its nonce and not with a bit
	/// flipped.
	#[test]
	fn the_shared_wire_vectors_hold() {
		let mut checked = 0;
		let mut v4 = 0;
		for line in vector_lines(VECTORS) {
			let fields: Vec<&str> = line.split(" | ").collect();
			let [name, use_, version, hex, reads, _description] = fields[..] else {
				panic!("six fields: {line}");
			};
			let version: u8 = version.parse().expect("a version");
			match use_ {
				"both" | "read" => {
					let message = stencil_encoding::hex::decode(hex.as_bytes()).expect("hex");
					assert_eq!(read_back(&message, version), reads, "{name} reads back");
					if use_ == "both" {
						assert_eq!(encode_described(reads, version), message, "{name} encodes");
					}
				},
				"proof" => {
					let fields: std::collections::HashMap<&str, &str> = reads
						.strip_prefix("proof ")
						.expect("a proof")
						.split(' ')
						.map(|field| field.split_once('=').expect("name=value"))
						.collect();
					let decode =
						|name: &str| stencil_encoding::hex::decode(fields[name].as_bytes()).expect("hex");
					let seed: [u8; 32] = decode("seed").try_into().expect("32 bytes");
					let node: [u8; 32] = decode("node").try_into().expect("32 bytes");
					let nonce: [u8; 32] = decode("nonce").try_into().expect("32 bytes");
					let sig: [u8; 64] = decode("sig").try_into().expect("64 bytes");
					let id = NodeId::legacy_from_seed(&seed);
					assert_eq!(id, NodeId::Ed25519(node), "{name}: the seed's node");
					let signed = ed25519_dalek::Signer::sign(
						&ed25519_dalek::SigningKey::from_bytes(&seed),
						&challenge_message(CHALLENGE_DOMAIN, &nonce),
					);
					assert_eq!(signed.to_bytes(), sig, "{name}: the signature");
					assert!(check_challenge_proof(&id, &nonce, &sig));
					let mut flipped = sig;
					flipped[0] ^= 1;
					assert!(!check_challenge_proof(&id, &nonce, &flipped));
				},
				other => panic!("{name}: unknown use {other}"),
			}
			checked += 1;
			v4 += usize::from(version >= 4);
		}
		assert!(checked >= 40 && v4 >= 20, "the vectors were read: {checked}, {v4} of v4");
	}

	/// The vectors' valid proofs were made by the relay's own derivation of
	/// fixed master seeds (and the legacy seed `0x2a…`): ours, from the same
	/// seeds, are the same bytes, so the two implementations derive the
	/// same keys and sign alike.
	#[test]
	fn our_v4_proofs_are_the_relay_vectors_byte_for_byte() {
		let body = |name: &str| {
			vector_lines(PROOFS)
				.find_map(|line| line.strip_prefix(&format!("{name} | ")))
				.and_then(|rest| rest.split(" | ").nth(1))
				.unwrap_or_else(|| panic!("vector {name}"))
				.to_owned()
		};
		let nonce = [5; 32];
		for (name, seed, legacy) in
			[("valid", [0x11; 32], None), ("valid-alias", [0x22; 32], Some([0x2a; 32]))]
		{
			let key = crate::NodeKey::from_seeds(&seed, legacy.as_ref()).expect("key");
			let identity = RelayIdentity::of(&key).with_legacy_until(u64::MAX);
			let (sig, alias) = challenge_proof_v4(&identity, &nonce);
			let spki = &identity.hybrid().spki()[..];
			let mut out = BytesMut::new();
			Frame::AuthV4 { spki, sig: &sig, alias: alias.as_ref() }.encode(4, &mut out);
			assert_eq!(hex(&out[HEADER..]), body(name), "{name}");
		}
	}

	/// The vectors' non-strict Ed448 keys are refused by the key check
	/// itself, before any signature: the identity, a non-canonical
	/// encoding, and a key with a small-order component (a point on the
	/// curve that encodes back to the same bytes).
	#[test]
	fn non_strict_ed448_keys_are_refused_by_the_key_check() {
		for name in ["ed448-identity-key", "ed448-noncanonical-key", "ed448-torsion-key"] {
			let body = vector_lines(PROOFS)
				.find_map(|line| line.strip_prefix(&format!("{name} | ")))
				.and_then(|rest| rest.split(" | ").nth(1))
				.unwrap_or_else(|| panic!("vector {name}"));
			let body = stencil_encoding::hex::decode(body.as_bytes()).expect("hex");
			let Ok(Some(Frame::AuthV4 { spki, .. })) = decode(kind::AUTH, &body, 4) else {
				panic!("{name}: a v4 auth");
			};
			assert!(crate::hybrid::is_spki(spki), "{name}: a hybrid key's shape");
			assert!(crate::hybrid::PublicKey::parse(spki).is_none(), "{name}: refused");
			if name == "ed448-torsion-key" {
				let key: [u8; 57] = spki[32..32 + 57].try_into().expect("57 bytes");
				let point = ed448_goldilocks::CompressedEdwardsY(key).decompress_unchecked();
				assert!(bool::from(point.is_some()), "{name}: a point on the curve");
			}
		}
	}

	/// Every v4 registration proof reads (as a v4 auth body) and checks out
	/// as the relay finds it: valid ones prove their node and alias (and
	/// past the cutoff the node alone), the rest nothing.
	#[test]
	fn the_shared_proof_vectors_hold() {
		let mut checked = 0;
		for line in vector_lines(PROOFS) {
			let fields: Vec<&str> = line.split(" | ").collect();
			let [name, nonce, body, result] = fields[..] else {
				panic!("four fields: {line}");
			};
			let nonce: [u8; 32] = stencil_encoding::hex::decode(nonce.as_bytes())
				.expect("hex")
				.try_into()
				.expect("32 bytes");
			let body = stencil_encoding::hex::decode(body.as_bytes()).expect("hex");
			let proven = |legacy_until| match decode(kind::AUTH, &body, 4) {
				Ok(Some(Frame::AuthV4 { spki, sig, alias })) => {
					check_challenge_proof_v4(&nonce, spki, sig, alias, legacy_until)
				},
				_ => None,
			};
			let shown = proven(u64::MAX).map_or_else(
				|| String::from("invalid"),
				|(node, alias)| {
					format!(
						"node={} alias={}",
						id_hex(node, 4),
						alias.map_or_else(|| String::from("-"), |alias| id_hex(alias, 4))
					)
				},
			);
			assert_eq!(shown, result, "{name}");
			if let Some((node, _)) = proven(u64::MAX) {
				assert_eq!(proven(0), Some((node, None)), "{name}: past the cutoff");
			}
			checked += 1;
		}
		assert!(checked >= 8, "the proofs were read: {checked}");
	}
}
