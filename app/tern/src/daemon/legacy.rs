//! Readers for the files the pre-protobuf encoding wrote: the daemon's
//! `TDS7` state file ([`state_v7`]) and the file hub's `TFJ1` journal
//! headers ([`journal_meta_v1`]), so a daemon of this build restores what
//! the last one saved. Delete once every daemon has rewritten its state
//! file and journals.
//!
//! That encoding: little-endian integers; byte strings and UTF-8 strings as
//! a `u32` length and the bytes; an optional value as a `0`/`1` byte, then
//! the value when present; a list as a `u32` count and the items.

use std::{collections::BTreeMap, num::NonZeroU32};

use bytes::Bytes;
use stencil_color::Rgb8;
use stencil_hash::HashMap;
use stencil_term::{PromptStyle, SurfaceEnv, Theme};
#[cfg(native)]
use stencil_textbuf::encoding::{Encoding, Eol, Meta as TextMeta};

use super::{
	identity::{Hop, Identity, MAX_HOPS, Method},
	wire::{DecodeError, PaneState, State},
};
#[cfg(native)]
use crate::files::wire::{Disk, Meta};

/// The first bytes of the previous state file format.
pub const STATE_MAGIC_V7: &[u8; 4] = b"TDS7";

/// A `TDS7` state file (its magic included): the next id block, each
/// window key's structure, the theme (empty: the default), the surface
/// settings and every pane with its screen and scrollback as the previous
/// `Snapshot` and `History` payloads, each length-prefixed.
///
/// # Errors
/// [`DecodeError::Malformed`] when the bytes are not such a file.
pub fn state_v7(bytes: &[u8]) -> Result<State, DecodeError> {
	let mut d = Reader { buf: bytes, at: 0 };
	if d.take(4)? != STATE_MAGIC_V7 {
		return Err(DecodeError::Malformed);
	}
	let next_block = d.u64()?;
	let count = d.u32()?;
	let layouts = (0..count)
		.map(|_| Ok((d.string()?, d.string()?)))
		.collect::<Result<BTreeMap<_, _>, _>>()?;
	let theme = match d.blob()? {
		[] => Theme::default(),
		bytes => theme_of(bytes)?,
	};
	let surfaces = d.opt(Reader::surfaces)?;
	let count = d.u32()?;
	let panes = (0..count)
		.map(|_| {
			let program = d.string()?;
			let cwd = d.string()?;
			let width = d.u16()?;
			let height = d.u16()?;
			let identity = d.identity()?;
			let prompt = d.opt(|d| Ok(PromptStyle::parse(&d.string()?).unwrap_or_default()))?;
			let args = d.strings()?;
			let omp_session_file = d.opt(Reader::string)?;
			let mut s = Reader { buf: d.blob()?, at: 0 };
			if s.u8()? != 2 {
				return Err(DecodeError::Malformed);
			}
			let pane = s.u64()?;
			let cols = s.u16()?;
			let rows = s.u16()?;
			let exited = s.opt(Reader::i32)?;
			let keep_open = s.u8()? != 0;
			let screen = Bytes::copy_from_slice(s.blob()?);
			s.end()?;
			let mut h = Reader { buf: d.blob()?, at: 0 };
			if h.u8()? != 3 || h.u64()? != pane {
				return Err(DecodeError::Malformed);
			}
			h.u16()?;
			let history = Bytes::copy_from_slice(h.blob()?);
			h.end()?;
			Ok(PaneState {
				pane,
				program,
				args,
				omp_session_file,
				acp_session: None,
				command: None,
				cut_off: false,
				resume: Vec::new(),
				saved_at_ms: None,
				cwd,
				width,
				height,
				identity,
				cols,
				rows,
				exited,
				keep_open,
				prompt,
				screen,
				history,
				plugin: None,
				limits: None,
				hibernated: false,
				keep_awake: false,
				hibernate_snapshot: None,
				hibernate_draft: None,
			})
		})
		.collect::<Result<_, _>>()?;
	d.end()?;
	Ok(State { next_block, layouts, theme, surfaces, panes, showing: HashMap::default() })
}

/// The header of a `TFJ1` hot-exit journal: the file's path, the text
/// encoding by name, BOM, line endings and final newline, then the flags
/// (lossy, read-only, clean, restored) and the optional disk.
///
/// # Errors
/// [`DecodeError::Malformed`] when the bytes are not such a header, or name
/// an encoding `encoding_rs` does not know.
#[cfg(native)]
pub fn journal_meta_v1(header: &[u8]) -> Result<Meta, DecodeError> {
	let mut d = Reader { buf: header, at: 0 };
	let path = d.string()?;
	let encoding = Encoding::for_label(d.string()?.as_bytes()).ok_or(DecodeError::Malformed)?;
	let bom = d.u8()? != 0;
	let eol = eol_of(d.u8()?)?;
	let newline = eol_of(d.u8()?)?;
	let final_newline = d.u8()? != 0;
	let flags = d.u8()?;
	Ok(Meta {
		path,
		text: TextMeta { encoding, bom, eol, newline, final_newline },
		lossy: flags & 1 != 0,
		read_only: flags & 2 != 0,
		clean: flags & 4 != 0,
		restored: flags & 8 != 0,
		disk: d.opt(|d| {
			Ok(Disk {
				mtime: d.u64()?.cast_signed(),
				size:  d.u64()?,
				inode: d.u64()?,
				hash:  d.u64()?,
			})
		})?,
	})
}

/// The line endings of code `code`.
#[cfg(native)]
const fn eol_of(code: u8) -> Result<Eol, DecodeError> {
	Ok(match code {
		0 => Eol::Lf,
		1 => Eol::CrLf,
		2 => Eol::Cr,
		3 => Eol::Mixed,
		_ => return Err(DecodeError::Malformed),
	})
}

/// The colors a theme block carried, over the default theme's other
/// settings: the 256-color palette, foreground, background, then the
/// optional cursor, cursor text and selection colors.
fn theme_of(bytes: &[u8]) -> Result<Theme, DecodeError> {
	let mut d = Reader { buf: bytes, at: 0 };
	let mut theme = Theme::default();
	for c in &mut theme.palette {
		*c = d.rgb()?;
	}
	theme.foreground = d.rgb()?;
	theme.background = d.rgb()?;
	theme.cursor = d.opt(Reader::rgb)?;
	theme.cursor_text = d.opt(Reader::rgb)?;
	theme.selection_foreground = d.opt(Reader::rgb)?;
	theme.selection_background = d.opt(Reader::rgb)?;
	d.end()?;
	Ok(theme)
}

/// A payload being read.
struct Reader<'a> {
	/// The payload.
	buf: &'a [u8],
	/// Read position.
	at:  usize,
}

impl<'a> Reader<'a> {
	/// The next `n` bytes.
	fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
		let end = self
			.at
			.checked_add(n)
			.filter(|&e| e <= self.buf.len())
			.ok_or(DecodeError::Malformed)?;
		let out = &self.buf[self.at..end];
		self.at = end;
		Ok(out)
	}

	/// The next `N` bytes as an array.
	fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
		let out = self
			.buf
			.get(self.at..)
			.and_then(<[u8]>::first_chunk)
			.ok_or(DecodeError::Malformed)?;
		self.at += N;
		Ok(*out)
	}

	/// One byte.
	fn u8(&mut self) -> Result<u8, DecodeError> {
		Ok(self.array::<1>()?[0])
	}

	/// A little-endian `u16`.
	fn u16(&mut self) -> Result<u16, DecodeError> {
		Ok(u16::from_le_bytes(self.array()?))
	}

	/// A little-endian `u32`.
	fn u32(&mut self) -> Result<u32, DecodeError> {
		Ok(u32::from_le_bytes(self.array()?))
	}

	/// A little-endian `i32`.
	fn i32(&mut self) -> Result<i32, DecodeError> {
		Ok(i32::from_le_bytes(self.array()?))
	}

	/// A little-endian `u64`.
	fn u64(&mut self) -> Result<u64, DecodeError> {
		Ok(u64::from_le_bytes(self.array()?))
	}

	/// Three bytes of color.
	fn rgb(&mut self) -> Result<Rgb8, DecodeError> {
		self.array().map(Rgb8)
	}

	/// A length-prefixed byte string.
	fn blob(&mut self) -> Result<&'a [u8], DecodeError> {
		let len = usize::try_from(self.u32()?).map_err(|_| DecodeError::Malformed)?;
		self.take(len)
	}

	/// A length-prefixed UTF-8 string.
	fn string(&mut self) -> Result<String, DecodeError> {
		std::str::from_utf8(self.blob()?)
			.map(str::to_owned)
			.map_err(|_| DecodeError::Malformed)
	}

	/// A string list.
	fn strings(&mut self) -> Result<Vec<String>, DecodeError> {
		let count = self.u32()?;
		(0..count).map(|_| self.string()).collect()
	}

	/// A presence byte, then the value `get` reads when present.
	fn opt<T>(
		&mut self,
		get: impl FnOnce(&mut Self) -> Result<T, DecodeError>,
	) -> Result<Option<T>, DecodeError> {
		match self.u8()? {
			0 => Ok(None),
			_ => get(self).map(Some),
		}
	}

	/// A [`SurfaceEnv`] as one byte of flags.
	fn surfaces(&mut self) -> Result<SurfaceEnv, DecodeError> {
		let bits = self.u8()?;
		Ok(SurfaceEnv {
			enabled:       bits & 1 != 0,
			dark:          bits & 2 != 0,
			reduce_motion: bits & 4 != 0,
			hour12:        false,
			lenses:        bits & 8 != 0,
			complete:      bits & 16 != 0,
			fold_lines:    NonZeroU32::new(crate::profile::FOLD_OUTPUT_LINES),
			no_tray:       false,
			keep_commands: false,
		})
	}

	/// An identity chain: the hop count, then each hop's principal, method,
	/// origin, host and user; a chain of 0 or more than [`MAX_HOPS`] hops is
	/// malformed.
	fn identity(&mut self) -> Result<Identity, DecodeError> {
		let count = self.u32()?;
		if count == 0 || count as usize > MAX_HOPS {
			return Err(DecodeError::Malformed);
		}
		let hops = (0..count)
			.map(|_| {
				let principal = self.string()?;
				let method = match self.u8()? {
					0 => Method::Local,
					1 => Method::SshKey,
					2 => Method::Tailscale,
					_ => return Err(DecodeError::Malformed),
				};
				Ok(Hop {
					principal,
					method,
					from: self.string()?,
					host: self.string()?,
					user: self.string()?,
				})
			})
			.collect::<Result<_, _>>()?;
		Ok(Identity { hops })
	}

	/// Fails on trailing bytes.
	const fn end(&self) -> Result<(), DecodeError> {
		if self.at == self.buf.len() {
			Ok(())
		} else {
			Err(DecodeError::Malformed)
		}
	}
}
