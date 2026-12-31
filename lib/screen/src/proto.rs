//! What a viewer and a host's [`crate::Server`] say to each other.
//!
//! [`Request`]s in, [`Event`]s out. Both encode to `stencil.screen` protobuf
//! bytes ([`Request::encode`], [`Event::encode`]; `proto/screen.proto` is the
//! schema) for the Tern daemon's wire, which carries them per session. The
//! enums here are the API; [`DecodeError`] tells a broken peer
//! ([`DecodeError::Malformed`]) from a newer one ([`DecodeError::Unknown`]).
//!
//! Coordinates in requests and in [`Event::CursorAt`] and [`Cursor`] are the
//! shared display's own pixels ([`crate::Display::width`] ×
//! [`crate::Display::height`]); only frame tiles speak the frame's pixels,
//! which [`Event::Started`] sizes (smaller when the frame fits a viewer).

use std::{collections::BTreeMap, num::NonZeroU32};

use prost::Message as _;
use stencil_color::Rgb8;

use crate::{
	Buttons, Display, Failure, FailureKind, Mods, Os, Rect,
	keys::Code,
	pb::{self, event, request, tile},
};

/// Most frames a server keeps in flight without an [`Request::Ack`].
pub const WINDOW: u64 = 2;

/// Sample rate of shared sound, in Hz.
pub const AUDIO_RATE: u32 = 48_000;
/// Channels of shared sound, interleaved stereo.
pub const AUDIO_CHANNELS: u16 = 2;
/// Frames of shared sound per Opus packet (20 ms).
pub const AUDIO_FRAME: usize = 960;

/// The variables that say which graphical session a Linux process is in:
/// where its compositor, X server and D-Bus session bus are, and what
/// desktop it is.
const SESSION_VARS: [&str; 7] = [
	"WAYLAND_DISPLAY",
	"DISPLAY",
	"XDG_SESSION_TYPE",
	"XDG_CURRENT_DESKTOP",
	"DBUS_SESSION_BUS_ADDRESS",
	"XDG_RUNTIME_DIR",
	"HYPRLAND_INSTANCE_SIGNATURE",
];

/// A graphical session on a Linux host, as a process in it names it.
///
/// The variables are `WAYLAND_DISPLAY`, `DISPLAY`, `XDG_SESSION_TYPE`,
/// `XDG_CURRENT_DESKTOP`, `DBUS_SESSION_BUS_ADDRESS`, `XDG_RUNTIME_DIR` and
/// `HYPRLAND_INSTANCE_SIGNATURE`.
///
/// A host shares the session its own process is in unless the viewer names
/// one ([`Open::session`]): a host started before the compositor (a daemon
/// at login) or outside it (over SSH) has none of these variables, or stale
/// ones, for as long as it runs, while a window on its machine has them
/// right.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionEnv(BTreeMap<String, String>);

impl SessionEnv {
	/// The session this process is in.
	pub fn current() -> Self {
		SESSION_VARS
			.iter()
			.filter_map(|&name| Some((name, std::env::var(name).ok()?)))
			.collect()
	}

	/// Variable `name`, when the session sets it.
	pub fn get(&self, name: &str) -> Option<&str> {
		self.0.get(name).map(String::as_str)
	}
}

/// The session the (name, value) pairs describe; an empty value is a
/// variable that is not set.
impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for SessionEnv {
	fn from_iter<I: IntoIterator<Item = (K, V)>>(vars: I) -> Self {
		Self(
			vars
				.into_iter()
				.filter_map(|(name, value)| {
					let value: String = value.into();
					(!value.is_empty()).then(|| (name.into(), value))
				})
				.collect(),
		)
	}
}

/// How a frame's photographic tiles travel; flat ones go as solid colors
/// or LZ4 whatever it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
	/// Every tile lossless (LZ4).
	Lossless,
	/// Photographic tiles as JPEG, where that is smaller than LZ4 by half.
	Jpeg,
}

impl Codec {
	/// Every codec this build encodes and decodes, as a host lists them
	/// ([`Event::Host::codecs`]).
	pub const ALL: [Self; 2] = [Self::Lossless, Self::Jpeg];
}

/// What a viewer asks frames to cost: how they encode, and how many bits a
/// second they may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Quality {
	/// How photographic tiles travel.
	pub codec:   Codec,
	/// JPEG quality, 1 to 100 (IJG scale), of JPEG tiles.
	pub jpeg:    u8,
	/// The cap in kilobits a second; `None`: no cap. The host subtracts
	/// sound's bitrate, if requested, while keeping a minimum for frames.
	pub bitrate: Option<NonZeroU32>,
}

impl Quality {
	/// JPEG quality where a viewer names none (an older one's lossy
	/// session).
	pub const JPEG_DEFAULT: u8 = 80;
	/// Every tile lossless, no cap.
	pub const LOSSLESS: Self =
		Self { codec: Codec::Lossless, jpeg: Self::JPEG_DEFAULT, bitrate: None };
	/// Photographic tiles as JPEG at the default quality, no cap.
	pub const LOSSY: Self =
		Self { codec: Codec::Jpeg, jpeg: Self::JPEG_DEFAULT, bitrate: None };

	/// Whether frames encoded under `self` look different under `other`
	/// (the codec or the JPEG quality changed; a cap alone changes when
	/// frames go, not what they show).
	pub fn looks_unlike(self, other: Self) -> bool {
		self.codec != other.codec || (self.codec == Codec::Jpeg && self.jpeg != other.jpeg)
	}
}

impl Default for Quality {
	fn default() -> Self {
		Self::LOSSLESS
	}
}

/// What a session shares and how.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Open {
	/// The display ([`Display::id`]); `None`, or one the host no longer has:
	/// its main display.
	pub display: Option<String>,
	/// Frames fit within this many pixels, aspect kept (scaled down, never
	/// up); `None`: the display's own size.
	pub fit:     Option<[u32; 2]>,
	/// How frames encode and how fast they may go. A host that lists no
	/// codecs (an older one) reads only whether it is lossy.
	pub quality: Quality,
	/// The graphical session to share, named by a viewer on the host itself;
	/// `None`: the one the host's own process is in. Only a Linux host
	/// reads it.
	pub session: Option<SessionEnv>,
	/// Share the host's sound at this bitrate in kilobits a second.
	/// `None` (also from older viewers): no sound. Older hosts ignore it.
	pub audio:   Option<NonZeroU32>,
}

/// Viewer → host.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
	/// Starts sharing (the first request), or starts over: another display,
	/// a retry after [`Event::Failed`]. Answered by [`Event::Host`], then
	/// [`Event::Started`] and frames, or [`Event::Failed`].
	Open(Open),
	/// Frames now fit within this size (`None`: the display's own); answered
	/// by [`Event::Started`] and a full frame.
	Fit(Option<[u32; 2]>),
	/// Frame `seq` and every one before it are shown: credit for more.
	Ack(u64),
	/// The pointer is at (`x`, `y`) with `buttons` held: the host moves its
	/// pointer there and presses or releases what changed.
	Pointer {
		/// Display px from the left.
		x:       f32,
		/// Display px from the top.
		y:       f32,
		/// Buttons held now.
		buttons: Buttons,
		/// Modifiers held now.
		mods:    Mods,
	},
	/// A scroll at (`x`, `y`): positive `dy` scrolls down (content moves
	/// up), positive `dx` right, as DOM wheel events.
	Wheel {
		/// Display px from the left.
		x:     f32,
		/// Display px from the top.
		y:     f32,
		/// Horizontal amount.
		dx:    f32,
		/// Vertical amount.
		dy:    f32,
		/// The amounts are lines (a notched wheel), else pixels.
		lines: bool,
		/// Modifiers held now.
		mods:  Mods,
	},
	/// Key `code` went down (again while held: a repeat) or up.
	Key {
		/// The physical key.
		code: Code,
		/// Pressed, else released.
		down: bool,
		/// Modifiers held now (after this event).
		mods: Mods,
	},
	/// Text typed as is, whatever the host's keyboard layout (an input
	/// method's commit, characters the host's layout lacks).
	Text(String),
	/// Puts text on the host's clipboard (before a paste chord).
	Clipboard(String),
	/// Frames from now on encode as this says, without starting over; a
	/// change of codec or JPEG quality resends the whole frame. Only for a
	/// host that listed codecs ([`Event::Host::codecs`]): an older one
	/// ignores it.
	Quality(Quality),
	/// Turn sound on at this bitrate (kilobits a second), change its rate,
	/// or turn it off (`None`). Only for hosts with [`Event::Host::audio`];
	/// older hosts ignore it.
	Audio(Option<NonZeroU32>),
	/// The viewer let go (lost focus): release every key and button held.
	Release,
	/// Ends the session (capture stops, everything held is released).
	Close,
}

/// How a tile's pixels travel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TileData {
	/// Every pixel this color.
	Solid(Rgb8),
	/// Lossless: the tile's pixels, LZ4-compressed.
	Lz4(Vec<u8>),
	/// Lossy: a JPEG of the tile.
	Jpeg(Vec<u8>),
}

/// One changed region of a frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tile {
	/// Where, in frame px.
	pub rect: Rect,
	/// Its pixels.
	pub data: TileData,
}

/// The pointer's shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
	/// Width in display px.
	pub width:   u32,
	/// Height in display px.
	pub height:  u32,
	/// The point of the image at the pointer's position.
	pub hotspot: [u32; 2],
	/// Straight-alpha RGBA rows, `width × height × 4` bytes.
	pub rgba:    Vec<u8>,
}

/// Host → viewer.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
	/// The host and its displays: first answer to every [`Request::Open`],
	/// again when displays come, go or change mode.
	Host {
		/// Its operating system.
		os:       Os,
		/// What it can share.
		displays: Vec<Display>,
		/// The codecs it encodes ([`Quality::codec`]); empty: an older host,
		/// which takes no [`Request::Quality`] and reads only whether
		/// [`Open::quality`] is lossy.
		codecs:   Vec<Codec>,
		/// Whether it can share its sound; false from older hosts.
		audio:    bool,
	},
	/// Sharing `display` as frames of `width` × `height`: the next frame
	/// covers all of it. Again after [`Request::Fit`] or a mode change.
	Started {
		/// The display shared.
		display: Display,
		/// Frame width.
		width:   u32,
		/// Frame height.
		height:  u32,
	},
	/// What changed; acknowledge with [`Request::Ack`].
	Frame {
		/// Its number (from 1, per session).
		seq:   u64,
		/// The changed tiles.
		tiles: Vec<Tile>,
	},
	/// The pointer's new shape; `None`: frames draw the pointer themselves
	/// (or it is hidden), so viewers draw none.
	Cursor(Option<Cursor>),
	/// The host's pointer moved (display px).
	CursorAt {
		/// From the left.
		x: f32,
		/// From the top.
		y: f32,
	},
	/// The host's clipboard now holds this text.
	Clipboard(String),
	/// `Some`: the host refuses injected input (the session is view only
	/// until it accepts again); `None`: input works again.
	Input(Option<Failure>),
	/// Sharing stopped; [`Request::Open`] tries again.
	Failed(Failure),
	/// One 20 ms Opus packet (48 kHz stereo), independent of frame credit.
	/// Only for viewers that ask for sound; older viewers ignore it.
	Audio {
		/// From 1 per session, including across sound off/on; a jump is a gap.
		seq:  u64,
		/// The encoded packet.
		data: Vec<u8>,
	},
	/// `Some`: the host's sound cannot be shared; `None`: sound flows again.
	/// Older viewers ignore it.
	AudioStatus(Option<Failure>),
}

/// Why bytes did not decode to a message this build handles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
	/// Not a message of this schema (bad protobuf, a value out of range, a
	/// required part missing): the sender is broken.
	Malformed,
	/// A kind or value this build does not know: a newer peer's; ignore it.
	Unknown,
}

impl std::fmt::Display for DecodeError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&match self {
			Self::Malformed => stencil_i18n::tr!("protocol.malformed"),
			Self::Unknown => stencil_i18n::tr!("protocol.newer"),
		})
	}
}

impl std::error::Error for DecodeError {}

impl Request {
	/// Appends the encoded request to `out`.
	pub fn encode(&self, out: &mut Vec<u8>) {
		pb::Request::from(self)
			.encode(out)
			.expect("a Vec has room for any message");
	}

	/// The request `bytes` encode.
	///
	/// # Errors
	///
	/// [`DecodeError::Malformed`] for bytes that are not a request,
	/// [`DecodeError::Unknown`] for a kind or value this build does not know.
	pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
		pb::Request::decode(bytes)
			.map_err(|_| DecodeError::Malformed)?
			.try_into()
	}
}

impl Event {
	/// Appends the encoded event to `out`.
	pub fn encode(&self, out: &mut Vec<u8>) {
		pb::Event::from(self)
			.encode(out)
			.expect("a Vec has room for any message");
	}

	/// The event `bytes` encode.
	///
	/// # Errors
	///
	/// [`DecodeError::Malformed`] for bytes that are not an event,
	/// [`DecodeError::Unknown`] for a kind or value this build does not know.
	pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
		pb::Event::decode(bytes)
			.map_err(|_| DecodeError::Malformed)?
			.try_into()
	}
}

/// The enum value `v` names; `Unknown` past this build's schema,
/// `Malformed` for `unspecified`, which no sender means.
fn enum_of<E: TryFrom<i32> + PartialEq>(v: i32, unspecified: E) -> Result<E, DecodeError> {
	let value = E::try_from(v).map_err(|_| DecodeError::Unknown)?;
	if value == unspecified {
		return Err(DecodeError::Malformed);
	}
	Ok(value)
}

/// A `u32` the schema carries for a domain `u16`.
fn u16_of(v: u32) -> Result<u16, DecodeError> {
	u16::try_from(v).map_err(|_| DecodeError::Malformed)
}

/// Modifiers: no bits beyond the four [`Mods`] knows.
const fn mods_of(v: u32) -> Result<Mods, DecodeError> {
	match v {
		bits @ 0..=0x0f => Ok(Mods(bits as u8)),
		_ => Err(DecodeError::Malformed),
	}
}

/// Buttons: no bits beyond [`crate::Button::ALL`].
const fn buttons_of(v: u32) -> Result<Buttons, DecodeError> {
	match v {
		bits @ 0..=0x1f => Ok(Buttons(bits as u8)),
		_ => Err(DecodeError::Malformed),
	}
}

impl From<Codec> for pb::Codec {
	fn from(codec: Codec) -> Self {
		match codec {
			Codec::Lossless => Self::Lossless,
			Codec::Jpeg => Self::Jpeg,
		}
	}
}

/// The codec `v` names; `None` for unspecified and values past this
/// build's schema.
fn codec_of(v: i32) -> Option<Codec> {
	match pb::Codec::try_from(v).ok()? {
		pb::Codec::Unspecified => None,
		pb::Codec::Lossless => Some(Codec::Lossless),
		pb::Codec::Jpeg => Some(Codec::Jpeg),
	}
}

impl From<Quality> for pb::Quality {
	fn from(q: Quality) -> Self {
		Self {
			codec:        pb::Codec::from(q.codec) as i32,
			jpeg_quality: u32::from(q.jpeg),
			bitrate:      q.bitrate.map_or(0, NonZeroU32::get),
		}
	}
}

impl TryFrom<pb::Quality> for Quality {
	type Error = DecodeError;

	/// A codec past this build's schema is unknown, a JPEG quality over 100
	/// malformed; 0 is the default.
	fn try_from(pb: pb::Quality) -> Result<Self, DecodeError> {
		let codec = match enum_of(pb.codec, pb::Codec::Unspecified)? {
			pb::Codec::Unspecified => unreachable!("enum_of rejects it"),
			pb::Codec::Lossless => Codec::Lossless,
			pb::Codec::Jpeg => Codec::Jpeg,
		};
		let jpeg = match pb.jpeg_quality {
			0 => Self::JPEG_DEFAULT,
			q @ 1..=100 => q as u8,
			_ => return Err(DecodeError::Malformed),
		};
		Ok(Self { codec, jpeg, bitrate: NonZeroU32::new(pb.bitrate) })
	}
}

impl From<[u32; 2]> for pb::Size {
	fn from([width, height]: [u32; 2]) -> Self {
		Self { width, height }
	}
}

impl From<pb::Size> for [u32; 2] {
	fn from(size: pb::Size) -> Self {
		[size.width, size.height]
	}
}

impl From<&Display> for pb::Display {
	fn from(d: &Display) -> Self {
		Self {
			id:      d.id.clone(),
			name:    d.name.clone(),
			width:   d.width,
			height:  d.height,
			scale:   d.scale,
			primary: d.primary,
		}
	}
}

impl From<pb::Display> for Display {
	fn from(pb: pb::Display) -> Self {
		Self {
			id:      pb.id,
			name:    pb.name,
			width:   pb.width,
			height:  pb.height,
			scale:   pb.scale,
			primary: pb.primary,
		}
	}
}

impl From<&Failure> for pb::Failure {
	fn from(f: &Failure) -> Self {
		let kind = match f.kind {
			FailureKind::CapturePermission => pb::FailureKind::CapturePermission,
			FailureKind::InputPermission => pb::FailureKind::InputPermission,
			FailureKind::Unsupported => pb::FailureKind::Unsupported,
			FailureKind::DisplayGone => pb::FailureKind::DisplayGone,
			FailureKind::Other => pb::FailureKind::Other,
		};
		Self { kind: kind as i32, message: f.message.clone() }
	}
}

impl TryFrom<pb::Failure> for Failure {
	type Error = DecodeError;

	fn try_from(pb: pb::Failure) -> Result<Self, DecodeError> {
		let kind = match enum_of(pb.kind, pb::FailureKind::Unspecified)? {
			pb::FailureKind::Unspecified => unreachable!("enum_of rejects it"),
			pb::FailureKind::CapturePermission => FailureKind::CapturePermission,
			pb::FailureKind::InputPermission => FailureKind::InputPermission,
			pb::FailureKind::Unsupported => FailureKind::Unsupported,
			pb::FailureKind::DisplayGone => FailureKind::DisplayGone,
			pb::FailureKind::Other => FailureKind::Other,
		};
		Ok(Self { kind, message: pb.message })
	}
}

/// The failure a message requires; `Malformed` when it is missing.
fn failure_of(failure: Option<pb::Failure>) -> Result<Failure, DecodeError> {
	failure.ok_or(DecodeError::Malformed)?.try_into()
}

impl From<Rect> for pb::Rect {
	fn from(r: Rect) -> Self {
		Self { x: r.x, y: r.y, width: r.width, height: r.height }
	}
}

impl From<pb::Rect> for Rect {
	fn from(pb: pb::Rect) -> Self {
		Self { x: pb.x, y: pb.y, width: pb.width, height: pb.height }
	}
}

impl From<&Tile> for pb::Tile {
	fn from(t: &Tile) -> Self {
		let data = match &t.data {
			TileData::Solid(Rgb8([r, g, b])) => tile::Data::Solid(u32::from_be_bytes([0, *r, *g, *b])),
			TileData::Lz4(bytes) => tile::Data::Lz4(bytes.clone()),
			TileData::Jpeg(bytes) => tile::Data::Jpeg(bytes.clone()),
		};
		Self { rect: Some(t.rect.into()), data: Some(data) }
	}
}

impl TryFrom<pb::Tile> for Tile {
	type Error = DecodeError;

	fn try_from(pb: pb::Tile) -> Result<Self, DecodeError> {
		let data = match pb.data.ok_or(DecodeError::Malformed)? {
			tile::Data::Solid(packed) => {
				let [_, r, g, b] = packed.to_be_bytes();
				TileData::Solid(Rgb8([r, g, b]))
			},
			tile::Data::Lz4(bytes) => TileData::Lz4(bytes),
			tile::Data::Jpeg(bytes) => TileData::Jpeg(bytes),
		};
		Ok(Self { rect: pb.rect.ok_or(DecodeError::Malformed)?.into(), data })
	}
}

impl From<&Cursor> for pb::Cursor {
	fn from(c: &Cursor) -> Self {
		Self {
			width:     c.width,
			height:    c.height,
			hotspot_x: c.hotspot[0],
			hotspot_y: c.hotspot[1],
			rgba:      c.rgba.clone(),
		}
	}
}

impl TryFrom<pb::Cursor> for Cursor {
	type Error = DecodeError;

	/// Pixels that do not fill `width × height` are malformed.
	fn try_from(pb: pb::Cursor) -> Result<Self, DecodeError> {
		let pixels = u64::from(pb.width) * u64::from(pb.height);
		if pixels.checked_mul(4) != Some(pb.rgba.len() as u64) {
			return Err(DecodeError::Malformed);
		}
		Ok(Self {
			width:   pb.width,
			height:  pb.height,
			hotspot: [pb.hotspot_x, pb.hotspot_y],
			rgba:    pb.rgba,
		})
	}
}

impl From<&Request> for pb::Request {
	fn from(request: &Request) -> Self {
		use request::Kind;
		let kind = match request {
			Request::Open(open) => Kind::Open(request::Open {
				display: open.display.clone(),
				fit:     open.fit.map(Into::into),
				lossy:   open.quality.codec == Codec::Jpeg,
				session: open.session.as_ref().map(|session| pb::SessionEnv {
					vars: session
						.0
						.iter()
						.map(|(name, value)| (name.clone(), value.clone()))
						.collect(),
				}),
				quality: Some(open.quality.into()),
				audio:   open.audio.map_or(0, NonZeroU32::get),
			}),
			Request::Fit(fit) => Kind::Fit(request::Fit { size: fit.map(Into::into) }),
			Request::Ack(seq) => Kind::Ack(request::Ack { seq: *seq }),
			Request::Pointer { x, y, buttons, mods } => Kind::Pointer(request::Pointer {
				x:       *x,
				y:       *y,
				buttons: u32::from(buttons.0),
				mods:    u32::from(mods.0),
			}),
			Request::Wheel { x, y, dx, dy, lines, mods } => Kind::Wheel(request::Wheel {
				x:     *x,
				y:     *y,
				dx:    *dx,
				dy:    *dy,
				lines: *lines,
				mods:  u32::from(mods.0),
			}),
			Request::Key { code, down, mods } => Kind::Key(request::Key {
				code: u32::from(code.0),
				down: *down,
				mods: u32::from(mods.0),
			}),
			Request::Text(text) => Kind::Text(request::Text { text: text.clone() }),
			Request::Clipboard(text) => Kind::Clipboard(request::Clipboard { text: text.clone() }),
			Request::Release => Kind::Release(request::Release {}),
			Request::Close => Kind::Close(request::Close {}),
			Request::Quality(quality) => Kind::Quality((*quality).into()),
			Request::Audio(bitrate) => {
				Kind::Audio(request::Audio { bitrate: bitrate.map_or(0, NonZeroU32::get) })
			},
		};
		Self { kind: Some(kind) }
	}
}

impl TryFrom<pb::Request> for Request {
	type Error = DecodeError;

	fn try_from(pb: pb::Request) -> Result<Self, DecodeError> {
		use request::Kind;
		Ok(match pb.kind.ok_or(DecodeError::Unknown)? {
			Kind::Open(m) => Self::Open(Open {
				display: m.display,
				fit:     m.fit.map(Into::into),
				quality: match m.quality {
					Some(quality) => quality.try_into()?,
					None if m.lossy => Quality::LOSSY,
					None => Quality::LOSSLESS,
				},
				session: m.session.map(|session| session.vars.into_iter().collect()),
				audio:   NonZeroU32::new(m.audio),
			}),
			Kind::Fit(m) => Self::Fit(m.size.map(Into::into)),
			Kind::Ack(m) => Self::Ack(m.seq),
			Kind::Pointer(m) => Self::Pointer {
				x:       m.x,
				y:       m.y,
				buttons: buttons_of(m.buttons)?,
				mods:    mods_of(m.mods)?,
			},
			Kind::Wheel(m) => Self::Wheel {
				x:     m.x,
				y:     m.y,
				dx:    m.dx,
				dy:    m.dy,
				lines: m.lines,
				mods:  mods_of(m.mods)?,
			},
			Kind::Key(m) => {
				Self::Key { code: Code(u16_of(m.code)?), down: m.down, mods: mods_of(m.mods)? }
			},
			Kind::Text(m) => Self::Text(m.text),
			Kind::Clipboard(m) => Self::Clipboard(m.text),
			Kind::Release(request::Release {}) => Self::Release,
			Kind::Close(request::Close {}) => Self::Close,
			Kind::Quality(m) => Self::Quality(m.try_into()?),
			Kind::Audio(m) => Self::Audio(NonZeroU32::new(m.bitrate)),
		})
	}
}

impl From<&Event> for pb::Event {
	fn from(event: &Event) -> Self {
		use event::Kind;
		let kind = match event {
			Event::Host { os, displays, codecs, audio } => Kind::Host(event::Host {
				os:       match os {
					Os::Mac => pb::Os::Mac,
					Os::Windows => pb::Os::Windows,
					Os::Linux => pb::Os::Linux,
				} as i32,
				displays: displays.iter().map(pb::Display::from).collect(),
				codecs:   codecs.iter().map(|&c| pb::Codec::from(c) as i32).collect(),
				audio:    *audio,
			}),
			Event::Started { display, width, height } => Kind::Started(event::Started {
				display: Some(display.into()),
				width:   *width,
				height:  *height,
			}),
			Event::Frame { seq, tiles } => Kind::Frame(event::Frame {
				seq:   *seq,
				tiles: tiles.iter().map(pb::Tile::from).collect(),
			}),
			Event::Cursor(cursor) => {
				Kind::Cursor(event::CursorShape { cursor: cursor.as_ref().map(pb::Cursor::from) })
			},
			Event::CursorAt { x, y } => Kind::CursorAt(event::CursorAt { x: *x, y: *y }),
			Event::Clipboard(text) => Kind::Clipboard(event::Clipboard { text: text.clone() }),
			Event::Input(failure) => {
				Kind::Input(event::Input { failure: failure.as_ref().map(pb::Failure::from) })
			},
			Event::Failed(failure) => Kind::Failed(event::Failed { failure: Some(failure.into()) }),
			Event::Audio { seq, data } => Kind::Audio(event::Audio { seq: *seq, data: data.clone() }),
			Event::AudioStatus(failure) => Kind::AudioStatus(event::AudioStatus {
				failure: failure.as_ref().map(pb::Failure::from),
			}),
		};
		Self { kind: Some(kind) }
	}
}

impl TryFrom<pb::Event> for Event {
	type Error = DecodeError;

	fn try_from(pb: pb::Event) -> Result<Self, DecodeError> {
		use event::Kind;
		Ok(match pb.kind.ok_or(DecodeError::Unknown)? {
			Kind::Host(m) => Self::Host {
				os:       match enum_of(m.os, pb::Os::Unspecified)? {
					pb::Os::Unspecified => unreachable!("enum_of rejects it"),
					pb::Os::Mac => Os::Mac,
					pb::Os::Windows => Os::Windows,
					pb::Os::Linux => Os::Linux,
				},
				displays: m.displays.into_iter().map(Display::from).collect(),
				// A newer host's codecs are skipped, not its displays.
				codecs:   m.codecs.into_iter().filter_map(codec_of).collect(),
				audio:    m.audio,
			},
			Kind::Started(m) => Self::Started {
				display: m.display.ok_or(DecodeError::Malformed)?.into(),
				width:   m.width,
				height:  m.height,
			},
			Kind::Frame(m) => Self::Frame {
				seq:   m.seq,
				tiles: m
					.tiles
					.into_iter()
					.map(Tile::try_from)
					.collect::<Result<_, _>>()?,
			},
			Kind::Cursor(m) => Self::Cursor(m.cursor.map(Cursor::try_from).transpose()?),
			Kind::CursorAt(m) => Self::CursorAt { x: m.x, y: m.y },
			Kind::Clipboard(m) => Self::Clipboard(m.text),
			Kind::Input(m) => Self::Input(m.failure.map(Failure::try_from).transpose()?),
			Kind::Failed(m) => Self::Failed(failure_of(m.failure)?),
			Kind::Audio(m) if m.seq != 0 && !m.data.is_empty() => {
				Self::Audio { seq: m.seq, data: m.data }
			},
			Kind::Audio(_) => return Err(DecodeError::Malformed),
			Kind::AudioStatus(m) => Self::AudioStatus(m.failure.map(Failure::try_from).transpose()?),
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{Button, keys::Code};

	fn display() -> Display {
		Display {
			id:      "DP-1".into(),
			name:    "DELL U2720Q".into(),
			width:   3840,
			height:  2160,
			scale:   1.5,
			primary: true,
		}
	}

	fn requests() -> Vec<Request> {
		vec![
			Request::Open(Open::default()),
			Request::Open(Open {
				display: Some("é 1".into()),
				fit:     Some([1280, 720]),
				quality: Quality::LOSSY,
				session: None,
				audio:   NonZeroU32::new(96),
			}),
			Request::Open(Open {
				quality: Quality { codec: Codec::Jpeg, jpeg: 35, bitrate: NonZeroU32::new(2_500) },
				..Open::default()
			}),
			Request::Open(Open {
				session: Some(
					[("WAYLAND_DISPLAY", "wayland-1"), ("XDG_RUNTIME_DIR", "/run/user/1000")]
						.into_iter()
						.collect(),
				),
				..Open::default()
			}),
			Request::Open(Open { session: Some(SessionEnv::default()), ..Open::default() }),
			Request::Fit(None),
			Request::Fit(Some([640, 400])),
			Request::Ack(u64::MAX - 3),
			Request::Pointer {
				x:       12.5,
				y:       -0.25,
				buttons: Buttons(Button::Left.bit().0 | Button::Forward.bit().0),
				mods:    Mods::SHIFT | Mods::META,
			},
			Request::Wheel {
				x:     1.0,
				y:     2.0,
				dx:    -3.5,
				dy:    120.0,
				lines: true,
				mods:  Mods::CONTROL,
			},
			Request::Key { code: Code::RIGHT_ALT, down: true, mods: Mods::ALT },
			Request::Key { code: Code(0x04), down: false, mods: Mods::NONE },
			Request::Text("héllo 🌍".into()),
			Request::Text(String::new()),
			Request::Clipboard("line\nline".into()),
			Request::Release,
			Request::Close,
			Request::Quality(Quality::LOSSLESS),
			Request::Audio(Some(NonZeroU32::MIN)),
			Request::Audio(None),
			Request::Quality(Quality {
				codec:   Codec::Jpeg,
				jpeg:    100,
				bitrate: NonZeroU32::new(1),
			}),
		]
	}

	fn events() -> Vec<Event> {
		vec![
			Event::Host {
				os:       Os::Linux,
				displays: vec![display(), Display::default()],
				codecs:   Codec::ALL.to_vec(),
				audio:    true,
			},
			Event::Host {
				os:       Os::Windows,
				displays: vec![],
				codecs:   vec![Codec::Jpeg],
				audio:    true,
			},
			Event::Host { os: Os::Mac, displays: vec![], codecs: vec![], audio: false },
			Event::Started { display: display(), width: 1920, height: 1080 },
			Event::Started { display: Display::default(), width: 0, height: 0 },
			Event::Frame { seq: 7, tiles: vec![] },
			Event::Frame {
				seq:   8,
				tiles: vec![
					Tile {
						rect: Rect { x: 0, y: 64, width: 64, height: 16 },
						data: TileData::Solid(Rgb8([1, 2, 3])),
					},
					Tile {
						rect: Rect { x: 0, y: 0, width: 0, height: 0 },
						data: TileData::Solid(Rgb8([0, 0, 0])),
					},
					Tile {
						rect: Rect { x: 64, y: 0, width: 64, height: 64 },
						data: TileData::Lz4(vec![9; 40]),
					},
					Tile {
						rect: Rect { x: 128, y: 0, width: 3, height: 5 },
						data: TileData::Jpeg(vec![0xff, 0xd8, 0, 0xff, 0xd9]),
					},
					Tile {
						rect: Rect { x: 128, y: 0, width: 3, height: 5 },
						data: TileData::Jpeg(vec![]),
					},
				],
			},
			Event::Cursor(None),
			Event::Cursor(Some(Cursor {
				width:   2,
				height:  1,
				hotspot: [1, 0],
				rgba:    vec![0, 0, 0, 255, 255, 255, 255, 128],
			})),
			Event::Cursor(Some(Cursor { width: 0, height: 0, hotspot: [0, 0], rgba: vec![] })),
			Event::CursorAt { x: 100.5, y: 3.0 },
			Event::Clipboard("copied ✂".into()),
			Event::Input(None),
			Event::Input(Some(Failure::new(FailureKind::InputPermission, "Allow Accessibility"))),
			Event::Failed(Failure::new(FailureKind::DisplayGone, "unplugged")),
			Event::Failed(Failure::new(FailureKind::CapturePermission, "")),
			Event::Failed(Failure::new(FailureKind::Unsupported, "no session")),
			Event::Failed(Failure::new(FailureKind::Other, "?")),
			Event::Audio { seq: u64::MAX - 3, data: vec![0xf8, 0xff, 0xfe] },
			Event::AudioStatus(Some(Failure::new(FailureKind::Unsupported, "no sound device"))),
			Event::AudioStatus(None),
		]
	}

	fn encoded<T>(value: &T, encode: impl Fn(&T, &mut Vec<u8>)) -> Vec<u8> {
		let mut out = vec![];
		encode(value, &mut out);
		out
	}

	#[test]
	fn requests_round_trip() {
		for request in requests() {
			let bytes = encoded(&request, Request::encode);
			assert_eq!(Request::decode(&bytes), Ok(request));
		}
	}

	#[test]
	fn events_round_trip() {
		for event in events() {
			let bytes = encoded(&event, Event::encode);
			assert_eq!(Event::decode(&bytes), Ok(event));
		}
	}

	#[test]
	fn cursor_byte_size_must_not_overflow() {
		for (width, height) in [(1 << 31, 1 << 31), (u32::MAX, u32::MAX)] {
			let event = Event::Cursor(Some(Cursor { width, height, hotspot: [0, 0], rgba: vec![] }));
			assert_eq!(Event::decode(&encoded(&event, Event::encode)), Err(DecodeError::Malformed));
		}
	}

	#[test]
	fn a_session_env_holds_the_variables_that_are_set() {
		let session: SessionEnv = [("WAYLAND_DISPLAY", "wayland-1"), ("DISPLAY", "")]
			.into_iter()
			.collect();
		assert_eq!(session.get("WAYLAND_DISPLAY"), Some("wayland-1"));
		assert_eq!(session.get("DISPLAY"), None, "an empty variable is not set");
		assert_eq!(session.get("XDG_SESSION_TYPE"), None);
		// An older viewer names no session; a newer one's survives the wire.
		let old = pb::Request {
			kind: Some(request::Kind::Open(request::Open {
				display: None,
				fit:     None,
				lossy:   false,
				session: None,
				quality: None,
				audio:   0,
			})),
		};
		assert_eq!(Request::decode(&old.encode_to_vec()), Ok(Request::Open(Open::default())));
		let open = Request::Open(Open { session: Some(session), ..Open::default() });
		assert_eq!(Request::decode(&encoded(&open, Request::encode)), Ok(open));
	}

	#[test]
	fn quality_crosses_builds() {
		// An older viewer says only whether it is lossy.
		let older = |lossy| {
			let pb = pb::Request {
				kind: Some(request::Kind::Open(request::Open { lossy, ..Default::default() })),
			};
			match Request::decode(&pb.encode_to_vec()) {
				Ok(Request::Open(open)) => open.quality,
				other => panic!("{other:?}"),
			}
		};
		assert_eq!(older(true), Quality::LOSSY);
		assert_eq!(older(false), Quality::LOSSLESS);
		// …and an older host reads a newer viewer's codec as `lossy`.
		let open = Open { quality: Quality { jpeg: 40, ..Quality::LOSSY }, ..Open::default() };
		let pb = pb::Request::decode(&encoded(&Request::Open(open), Request::encode)[..])
			.expect("protobuf");
		let Some(request::Kind::Open(m)) = pb.kind else {
			panic!("an open")
		};
		assert!(m.lossy);
		// A JPEG quality of 0 is the default; past 100 is broken.
		let quality = |jpeg_quality| {
			let pb = pb::Request {
				kind: Some(request::Kind::Quality(pb::Quality {
					codec: pb::Codec::Jpeg as i32,
					jpeg_quality,
					bitrate: 0,
				})),
			};
			Request::decode(&pb.encode_to_vec())
		};
		assert_eq!(quality(0), Ok(Request::Quality(Quality::LOSSY)));
		assert_eq!(quality(101), Err(DecodeError::Malformed));
		// A newer host's codec is skipped; its displays still arrive.
		let host = pb::Event {
			kind: Some(event::Kind::Host(event::Host {
				os:       pb::Os::Linux as i32,
				displays: vec![pb::Display::from(&display())],
				codecs:   vec![9, pb::Codec::Jpeg as i32, 0],
				audio:    false,
			})),
		};
		assert_eq!(
			Event::decode(&host.encode_to_vec()),
			Ok(Event::Host {
				os:       Os::Linux,
				displays: vec![display()],
				codecs:   vec![Codec::Jpeg],
				audio:    false,
			})
		);
	}

	#[test]
	fn a_cap_alone_does_not_change_the_picture() {
		let capped = Quality { bitrate: NonZeroU32::new(500), ..Quality::LOSSY };
		assert!(!Quality::LOSSY.looks_unlike(capped));
		assert!(Quality::LOSSY.looks_unlike(Quality { jpeg: 50, ..Quality::LOSSY }));
		assert!(Quality::LOSSY.looks_unlike(Quality::LOSSLESS));
		// A lossless picture ignores the JPEG quality.
		assert!(!Quality::LOSSLESS.looks_unlike(Quality { jpeg: 10, ..Quality::LOSSLESS }));
	}

	#[test]
	fn this_process_names_its_own_session() {
		let own = SessionEnv::current();
		for name in SESSION_VARS {
			let set = std::env::var(name).ok().filter(|value| !value.is_empty());
			assert_eq!(own.get(name), set.as_deref(), "{name}");
		}
	}

	#[test]
	fn encode_appends() {
		let mut out = vec![0xaa];
		Request::Ack(1).encode(&mut out);
		assert_eq!(out[0], 0xaa);
		assert_eq!(Request::decode(&out[1..]), Ok(Request::Ack(1)));
	}

	#[test]
	fn garbage_is_malformed() {
		for bytes in [&[0xff, 0xff, 0xff, 0xff][..], &[0x0a, 0x7f], &[0x08]] {
			assert_eq!(Request::decode(bytes), Err(DecodeError::Malformed), "{bytes:?}");
			assert_eq!(Event::decode(bytes), Err(DecodeError::Malformed), "{bytes:?}");
		}
	}

	#[test]
	fn newer_kinds_and_values_are_unknown() {
		let none = pb::Request { kind: None };
		assert_eq!(Request::decode(&none.encode_to_vec()), Err(DecodeError::Unknown));
		let none = pb::Event { kind: None };
		assert_eq!(Event::decode(&none.encode_to_vec()), Err(DecodeError::Unknown));
		// A `oneof` number this build has no variant for: prost keeps it
		// out of `kind`.
		let mut newer = vec![];
		prost::encoding::encode_key(99, prost::encoding::WireType::LengthDelimited, &mut newer);
		prost::encoding::encode_varint(0, &mut newer);
		assert_eq!(Request::decode(&newer), Err(DecodeError::Unknown));
		assert_eq!(Event::decode(&newer), Err(DecodeError::Unknown));
		// Enum values past the schema.
		let os = pb::Event {
			kind: Some(event::Kind::Host(event::Host {
				os:       77,
				displays: vec![],
				codecs:   vec![],
				audio:    false,
			})),
		};
		assert_eq!(Event::decode(&os.encode_to_vec()), Err(DecodeError::Unknown));
		let failed = pb::Event {
			kind: Some(event::Kind::Failed(event::Failed {
				failure: Some(pb::Failure { kind: 77, message: String::new() }),
			})),
		};
		assert_eq!(Event::decode(&failed.encode_to_vec()), Err(DecodeError::Unknown));
	}

	#[test]
	fn broken_values_are_malformed() {
		// Unspecified where a value is required.
		let os = pb::Event {
			kind: Some(event::Kind::Host(event::Host {
				os:       0,
				displays: vec![],
				codecs:   vec![],
				audio:    false,
			})),
		};
		assert_eq!(Event::decode(&os.encode_to_vec()), Err(DecodeError::Malformed));
		let input = pb::Event {
			kind: Some(event::Kind::Input(event::Input {
				failure: Some(pb::Failure { kind: 0, message: "x".into() }),
			})),
		};
		assert_eq!(Event::decode(&input.encode_to_vec()), Err(DecodeError::Malformed));
		// Required parts missing.
		let started = pb::Event {
			kind: Some(event::Kind::Started(event::Started { display: None, width: 1, height: 1 })),
		};
		assert_eq!(Event::decode(&started.encode_to_vec()), Err(DecodeError::Malformed));
		let failed = pb::Event { kind: Some(event::Kind::Failed(event::Failed { failure: None })) };
		assert_eq!(Event::decode(&failed.encode_to_vec()), Err(DecodeError::Malformed));
		for (seq, data) in [(0, vec![0xf8]), (1, vec![])] {
			let audio = pb::Event { kind: Some(event::Kind::Audio(event::Audio { seq, data })) };
			assert_eq!(Event::decode(&audio.encode_to_vec()), Err(DecodeError::Malformed));
		}
		let frame = |tile: pb::Tile| pb::Event {
			kind: Some(event::Kind::Frame(event::Frame { seq: 1, tiles: vec![tile] })),
		};
		let no_rect = frame(pb::Tile { rect: None, data: Some(tile::Data::Solid(0)) });
		assert_eq!(Event::decode(&no_rect.encode_to_vec()), Err(DecodeError::Malformed));
		let no_data = frame(pb::Tile { rect: Some(pb::Rect::default()), data: None });
		assert_eq!(Event::decode(&no_data.encode_to_vec()), Err(DecodeError::Malformed));
		// Modifier and button bits nobody defined, a key code past `u16`.
		let pointer = |buttons: u32, mods: u32| {
			let pb = pb::Request {
				kind: Some(request::Kind::Pointer(request::Pointer { x: 0.0, y: 0.0, buttons, mods })),
			};
			Request::decode(&pb.encode_to_vec())
		};
		assert!(pointer(0x1f, 0x0f).is_ok());
		assert_eq!(pointer(0x20, 0), Err(DecodeError::Malformed));
		assert_eq!(pointer(0, 0x10), Err(DecodeError::Malformed));
		let key = pb::Request {
			kind: Some(request::Kind::Key(request::Key { code: 0x1_0000, down: true, mods: 0 })),
		};
		assert_eq!(Request::decode(&key.encode_to_vec()), Err(DecodeError::Malformed));
		// A cursor whose pixels do not fill it.
		let cursor = pb::Event {
			kind: Some(event::Kind::Cursor(event::CursorShape {
				cursor: Some(pb::Cursor {
					width:     2,
					height:    2,
					hotspot_x: 0,
					hotspot_y: 0,
					rgba:      vec![0; 4],
				}),
			})),
		};
		assert_eq!(Event::decode(&cursor.encode_to_vec()), Err(DecodeError::Malformed));
	}
}
