//! The daemon's wire format: length-prefixed binary frames (see the
//! [module docs](super) for the conversation).
//!
//! A frame is a little-endian `u32` payload length, then the payload: a
//! protobuf `tern.daemon.Request` or `Reply` (`proto/daemon.proto`, the
//! schema between builds; `crate::pb` is its generated code). The enums
//! here are the API; each converts to and from its message, and
//! [`DecodeError`] tells a broken peer ([`DecodeError::Malformed`]) from a
//! newer one ([`DecodeError::Unknown`]). The daemon's state file
//! ([`State`]) is a magic and a `tern.daemon.State`.

use std::{
	collections::BTreeMap,
	io::{self, Read, Write},
	num::{NonZeroU16, NonZeroU32},
	sync::Arc,
	time::Duration,
};

use bytes::Bytes;
use prost::Message;
use serde::{Serialize, Serializer};
use stencil_color::Rgb8;
use stencil_hash::HashMap;
use stencil_term::{
	CaptureFormat, Key, Mods, MouseAction, MouseButton, PromptConfig, PromptStyle, SurfaceEnv,
	Theme, Values,
};

use super::{
	identity::{Actor, Hop, Identity, MAX_HOPS, Method},
	legacy,
};
use crate::{
	attention::{Approval, AttentionState},
	browse::Entry,
	limits::{Limits, Room, TabLimits},
	pb::{
		daemon as pb,
		daemon::{event, reply, request},
	},
	profile,
};

mod codec;
mod convert;
mod frame;
mod levels;
mod replies;
mod requests;
mod state;
#[cfg(test)]
mod tests;
mod types;

use convert::*;
pub use frame::*;
pub use levels::*;
pub use replies::*;
pub use requests::*;
pub use state::*;
pub use types::*;
