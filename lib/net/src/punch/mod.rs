//! NAT traversal and hole punching.
//!
//! [`bind`] makes a node's endpoint on one UDP socket that QUIC, STUN and
//! punch probes share (RFC 7983, [`mux`]), with its relay link, direct
//! paths and [`Puncher`]. The puncher discovers the host's public address
//! ([`discover`], [`stun`]), keeps a router mapping when serving
//! ([`portmap`]), and dials peers by trading sealed offers over the relay
//! ([`seal`]: X448 to a hybrid peer's key, which the relay looks up, or
//! X25519 to a legacy Ed25519 one; [`types::WireSignal`]): direct dials and
//! UDP punching first
//! ([`probe`]), port guessing between a hard and an easy NAT next, the
//! relay last.

mod connect;
pub mod discover;
pub mod mux;
pub mod portmap;
pub mod probe;
pub mod seal;
pub mod stun;
pub mod types;

pub use connect::{Bound, Punched, Puncher, bind};
pub use types::{
	HostInfo, InvalidStunServer, Method, MethodOutcome, Nat, Offer, ProbeReport, PunchConfig,
	PunchError, RouterMapping, StunServer, WireSignal,
};
