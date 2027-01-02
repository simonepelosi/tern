//! A compact binary form of grid lines and pens, shared by the scrollback's
//! cold pages ([`super::scrollback`]) and screen snapshots
//! ([`super::snapshot`]).
//!
//! A line is a flag byte (soft wrap, prompt mark, surface anchor, prompt
//! bar, live bar, collapsed bar), the anchored surface's handle and the
//! prompt bar's JSON when there are any, its cell count and then segments
//! of cells sharing a pen, hyperlink and mark. A plain segment (narrow
//! characters without combining marks or text sizing) stores its characters
//! as one UTF-8 string, so ordinary text costs about a byte a cell against a
//! [`Cell`]'s 24 in memory; other cells are stored one by one. Integers are
//! LEB128 varints.
//!
//! Live scrollback pages compress these bytes with LZ4 (fast enough to keep
//! up with the screen); snapshots store them deflated ([`Codec`]), the
//! format they always had.
//!
//! The exit status a prompt bar keeps once its command finished
//! ([`RowBar::status`]) is not in the packed lines, so every build reads
//! another's lines: it goes on the side, as [`bar_statuses`] lists it and
//! [`set_bar_statuses`] puts it back (snapshots carry it in fields of
//! their own, which builds that predate it skip).

use std::sync::Arc;

use stencil_color::Rgb8;

use crate::{
	cell::{
		Attrs, Cell, Color, Line, Multicell, OutputTab, Pen, Prompt, Style, Underline, Width,
		is_wide_pair, push_plain_segment, push_wide_segment, segment_len,
	},
	pb::term as pb,
	prompt_bar::{BarState, PromptBar, RowBar},
	surface::SurfaceId,
	width::char_width,
};

/// A snapshot ([`crate::Screen::restore`]) whose bytes do not decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Corrupt;

impl std::fmt::Display for Corrupt {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&stencil_i18n::tr!("screen_pack.corrupt_screen_snapshot"))
	}
}

impl std::error::Error for Corrupt {}

/// Most wire bytes a snapshot's page, tail or grid may hold: they come from
/// outside, and a few can inflate to any size.
const MAX_UNPACKED: usize = 32 << 20;

/// Most lines a snapshot's page, tail or grid may hold (a grid has at most
/// `u16::MAX` rows).
const MAX_UNPACKED_LINES: usize = 1 << 16;

/// Segment flag: every cell is plain text.
const SEG_PLAIN: u8 = 1;
/// Segment flag: the pen follows (else the previous segment's).
const SEG_PEN: u8 = 1 << 1;
/// Segment flag: a hyperlink id follows.
const SEG_LINK: u8 = 1 << 2;
/// Segment flag: a mark group follows.
const SEG_MARK: u8 = 1 << 3;
/// Live-only segment flag: a run of default blank cells (`Cell::BLANK`).
const SEG_BLANK: u8 = 1 << 4;
/// Live-only segment flag: a run of plain `(Wide, Spacer)` pairs as UTF-8.
const SEG_WIDE_UTF8: u8 = 1 << 5;
/// Live-only combined flag (`SEG_PLAIN | SEG_WIDE_UTF8`): merged UTF-8 text
/// run mixing narrow cells, standard `(Wide, Spacer)` pairs (`char_width ==
/// 2`), and inline continuation strings (`0xF5..=0xFE` = 1..=10 B extra, `0xFF`
/// + varint + bytes for longer extras).
const SEG_MIXED_TEXT: u8 = SEG_PLAIN | SEG_WIDE_UTF8;
/// Inline continuation escapes inside [`SEG_MIXED_TEXT`] (invalid UTF-8 bytes
/// per RFC 3629: `0xF5..=0xFF`).
const EXTRA_SHORT_MIN: u8 = 0xf5;
const EXTRA_SHORT_MAX: u8 = 0xfe;
const EXTRA_LONG: u8 = 0xff;
/// Live-only segment flag: delta-encoded pen follows (1 mask byte + changed
/// fields only, relative to the previous segment's pen in the line).
const SEG_PEN_DELTA: u8 = 1 << 6;
/// Live-only segment flag: reset active pen to `Style::DEFAULT` (0 payload
/// bytes, replacing 5 zero bytes on SGR 0).
const SEG_PEN_RESET: u8 = 1 << 7;
/// The segment flags snapshot wire bytes may hold: every one not live-only.
const SEG_WIRE: u8 = SEG_PLAIN | SEG_PEN | SEG_LINK | SEG_MARK;

/// Whether `cells[i]` (and `cells[i + 1]` when wide) can be encoded inside a
/// [`SEG_MIXED_TEXT`] run with `(style, link, mark)`, returning `Some(step)`
/// (`1` for narrow, `2` for a standard wide+spacer pair).
#[inline]
fn mixed_text_step(cells: &[Cell], i: usize, style: Style, link: u32, mark: u8) -> Option<usize> {
	let c = cells[i];
	if c.style() != style
		|| c.link() != link
		|| c.mark() != mark
		|| c.multicell().is_some()
		|| c.output_tab().is_some()
	{
		return None;
	}
	match c.width() {
		Width::Narrow => (u32::from(c.ch()) < 0x1100 || char_width(c.ch()) != 2).then_some(1),
		Width::Wide => {
			if u32::from(c.ch()) < 0x1100 || char_width(c.ch()) != 2 {
				return None;
			}
			let next = *cells.get(i + 1)?;
			if next.width() == Width::Spacer
				&& next.ch() == '\0'
				&& next.style() == style
				&& next.link() == link
				&& next.mark() == mark
				&& !next.has_extra()
				&& next.multicell().is_none()
				&& next.output_tab().is_none()
			{
				Some(2)
			} else {
				None
			}
		},
		Width::Spacer => None,
	}
}
/// Line flag: the line anchors a surface, whose handle follows.
const LINE_SURFACE: u8 = 1 << 3;
/// Line flag: a prompt bar is drawn above the line, whose JSON follows.
const LINE_BAR: u8 = 1 << 4;
/// Line flag: that prompt bar is the live one.
const LINE_LIVE: u8 = 1 << 5;
/// Line flag: that prompt bar is collapsed (neither flag: past).
const LINE_COLLAPSED: u8 = 1 << 6;

/// Lines being packed ([`encode_lines`]).
#[derive(Default)]
pub(crate) struct Writer(pub(crate) Vec<u8>);

impl Writer {
	/// One byte.
	fn u8(&mut self, v: u8) {
		self.0.push(v);
	}

	/// An unsigned LEB128 varint.
	fn uint(&mut self, mut v: u64) {
		loop {
			let low = u8::try_from(v & 0x7f).unwrap_or_default();
			v >>= 7;
			if v == 0 {
				self.0.push(low);
				return;
			}
			self.0.push(low | 0x80);
		}
	}

	/// A `usize` as a varint.
	fn size(&mut self, v: usize) {
		self.uint(u64::try_from(v).unwrap_or(u64::MAX));
	}

	/// A length-prefixed byte string.
	fn bytes(&mut self, v: &[u8]) {
		self.size(v.len());
		self.0.extend_from_slice(v);
	}

	/// A length-prefixed UTF-8 string.
	fn str(&mut self, v: &str) {
		self.bytes(v.as_bytes());
	}

	/// Encodes a packed [`Style`] directly into `buf`, returning its byte length
	/// (`5..=14`).
	#[inline(always)]
	fn encode_style_bytes(style: Style, buf: &mut [u8; 14]) -> usize {
		style.encode_wire(buf)
	}

	/// Encodes a packed [`Style`] as a pen in one contiguous slice write.
	fn pen_style(&mut self, style: Style) {
		let mut buf = [0u8; 14];
		let n = Self::encode_style_bytes(style, &mut buf);
		self.0.extend_from_slice(&buf[..n]);
	}

	/// Patches the two-byte placeholder varint header at `header` for a segment
	/// of `seg_cells` cells and `utf8_bytes` UTF-8 bytes.
	#[inline(always)]
	fn patch_pair_header(&mut self, header: usize, seg_cells: usize, utf8_bytes: usize) {
		if seg_cells < 128 && utf8_bytes < 128 {
			self.0[header] = seg_cells as u8;
			self.0[header + 1] = utf8_bytes as u8;
			return;
		}
		self.patch_pair_header_slow(header, seg_cells, utf8_bytes);
	}

	/// Cold fallback for [`Self::patch_pair_header`] when either varint needs
	/// more than one byte.
	#[cold]
	fn patch_pair_header_slow(&mut self, header: usize, seg_cells: usize, utf8_bytes: usize) {
		let mut hdr = [0u8; 20];
		let mut hlen = write_varint(seg_cells as u64, &mut hdr);
		hlen += write_varint(utf8_bytes as u64, &mut hdr[hlen..]);
		let extra = hlen - 2;
		let old_end = self.0.len();
		self.0.resize(old_end + extra, 0);
		self.0.copy_within(header + 2..old_end, header + hlen);
		self.0[header..header + hlen].copy_from_slice(&hdr[..hlen]);
	}

	/// A line (see the module docs). With `live`, encodes leading/trailing
	/// default blanks as `SEG_BLANK` (avoiding stale-cell `memset` and zero
	/// runs) and plain `(Wide, Spacer)` pairs as `SEG_WIDE_UTF8`, returning
	/// whether any live-only segment was emitted.
	fn line(&mut self, line: &Line, live: bool) -> bool {
		let mut used_live = false;
		let prompt = match line.prompt {
			Prompt::None => 0,
			Prompt::Start => 1,
			Prompt::Secondary => 2,
			Prompt::Output => 3,
		};
		let anchor = if line.surface.is_some() {
			LINE_SURFACE
		} else {
			0
		};
		let bar = match line.bar.as_ref().map(|bar| bar.state) {
			None => 0,
			Some(BarState::Live) => LINE_BAR | LINE_LIVE,
			Some(BarState::Past) => LINE_BAR,
			Some(BarState::Collapsed) => LINE_BAR | LINE_COLLAPSED,
		};
		let (leading, mut rest, trailing) = if live {
			line.packed_parts()
		} else {
			(0, line.cells(), 0)
		};
		let total = leading + rest.len() + trailing;
		let line_flags = u8::from(line.wrapped) | (prompt << 1) | anchor | bar;
		if anchor == 0 && bar == 0 && total < 128 {
			self.0.extend_from_slice(&[line_flags, total as u8]);
		} else {
			self.u8(line_flags);
			if let Some(surface) = line.surface {
				self.uint(u64::from(surface.get()));
			}
			if let Some(bar) = &line.bar {
				self.str(bar.bar.json());
			}
			self.size(total);
		}
		if leading > 0 {
			used_live = true;
			if leading < 128 {
				self.0.extend_from_slice(&[SEG_BLANK, leading as u8]);
			} else {
				self.u8(SEG_BLANK);
				self.size(leading);
			}
		}
		let mut style = Style::DEFAULT;
		let mut pen = Pen::default();
		while let Some(&first) = rest.first() {
			let new_style = first.style();
			let style_changed = new_style != style;
			let link = first.link();
			let mark = first.mark();
			let plain = first.is_plain();
			// Keep the fast `push_plain_segment` path (NEON SIMD for ASCII,
			// tight pointer UTF-8 loop for narrow non-ASCII) whenever the run
			// has at least two plain narrow cells or ends the styled run, or
			// when encoding snapshot wire bytes (`!live`).
			let use_plain_fast = plain
				&& (!live
					|| rest.get(1).is_none_or(|next| {
						next.is_plain()
							|| next.style() != new_style
							|| next.link() != link
							|| next.mark() != mark
					}));
			// For non-ASCII, wide, or combining-mark runs in live mode, merge
			// consecutive narrow + standard wide+spacer + inline-extra cells of
			// the same `(style, link, mark)` into one `SEG_MIXED_TEXT` segment,
			// eliminating 3-byte segment switches on interleaved UTF-8/CJK/emoji.
			// Text that goes on wide keeps the faster wide segment.
			let wide_run =
				live && !plain && is_wide_pair(rest) && rest.get(2..).is_some_and(is_wide_pair);
			let mixed = live
				&& !use_plain_fast
				&& !wide_run
				&& mixed_text_step(rest, 0, new_style, link, mark).is_some();
			let wide = wide_run || (!mixed && !plain && live && is_wide_pair(rest));
			let mut flags = if mixed {
				used_live = true;
				SEG_MIXED_TEXT
			} else if plain {
				SEG_PLAIN
			} else if wide {
				used_live = true;
				SEG_WIDE_UTF8
			} else {
				0
			};
			// Fast path for the overwhelmingly common plain segment with no
			// link and no mark: write header + pen + 2-byte length placeholder
			// in one contiguous slice append.
			if use_plain_fast && link == 0 && mark == 0 {
				let header = if style_changed {
					if live && new_style == Style::DEFAULT {
						used_live = true;
						style = Style::DEFAULT;
						pen = Pen::default();
						let header = self.0.len() + 1;
						self.0.extend_from_slice(&[SEG_PLAIN | SEG_PEN_RESET, 0, 0]);
						header
					} else if live {
						used_live = true;
						let next_pen = new_style.pen();
						let mut hdr = [0u8; 16];
						hdr[0] = SEG_PLAIN | SEG_PEN_DELTA;
						let plen = encode_pen_delta_buf(&pen, &next_pen, &mut hdr[1..14]);
						let header = self.0.len() + 1 + plen;
						self.0.extend_from_slice(&hdr[..1 + plen + 2]);
						style = new_style;
						pen = next_pen;
						header
					} else {
						style = new_style;
						let mut hdr = [0u8; 17];
						hdr[0] = SEG_PLAIN | SEG_PEN;
						let plen = Self::encode_style_bytes(style, (&mut hdr[1..15]).try_into().unwrap());
						let header = self.0.len() + 1 + plen;
						self.0.extend_from_slice(&hdr[..1 + plen + 2]);
						header
					}
				} else {
					let header = self.0.len() + 1;
					self.0.extend_from_slice(&[SEG_PLAIN, 0, 0]);
					header
				};
				let (seg_cells, utf8_bytes) = push_plain_segment(rest, &mut self.0);
				self.patch_pair_header(header, seg_cells, utf8_bytes);
				rest = &rest[seg_cells..];
				continue;
			}
			let mut delta_buf = [0u8; 13];
			let mut delta_len = 0usize;
			if style_changed {
				if live && new_style == Style::DEFAULT {
					used_live = true;
					flags |= SEG_PEN_RESET;
					style = Style::DEFAULT;
					pen = Pen::default();
				} else if live {
					used_live = true;
					flags |= SEG_PEN_DELTA;
					let next_pen = new_style.pen();
					delta_len = encode_pen_delta_buf(&pen, &next_pen, &mut delta_buf);
					style = new_style;
					pen = next_pen;
				} else {
					flags |= SEG_PEN;
					style = new_style;
				}
			}
			if link != 0 {
				flags |= SEG_LINK;
			}
			if mark != 0 {
				flags |= SEG_MARK;
			}
			self.u8(flags);
			if style_changed {
				if delta_len > 0 {
					self.0.extend_from_slice(&delta_buf[..delta_len]);
				} else if !live {
					self.pen_style(style);
				}
			}
			if link != 0 {
				self.uint(u64::from(link));
			}
			if mark != 0 {
				self.u8(mark);
			}
			if mixed {
				let header = self.0.len();
				self.0.extend_from_slice(&[0, 0]);
				let start = self.0.len();
				let mut buf = [0u8; char::MAX_LEN_UTF8];
				let mut k = 0usize;
				while k < rest.len() {
					let Some(step) = mixed_text_step(rest, k, new_style, link, mark) else {
						break;
					};
					let cell = rest[k];
					self
						.0
						.extend_from_slice(cell.ch().encode_utf8(&mut buf).as_bytes());
					if cell.has_extra()
						&& let Some(extra) = line.extra_of(cell)
					{
						let elen = extra.len();
						if (1..=10).contains(&elen) {
							self.u8(EXTRA_SHORT_MIN + (elen as u8 - 1));
							self.0.extend_from_slice(extra.as_bytes());
						} else {
							self.u8(EXTRA_LONG);
							self.str(extra);
						}
					}
					k += step;
				}
				let utf8_bytes = self.0.len() - start;
				self.patch_pair_header(header, k, utf8_bytes);
				rest = &rest[k..];
				continue;
			}
			if plain {
				// Reserve two bytes for the common `< 128` cell/byte length
				// varints so text encodes in one pass without a pre-scan.
				let header = self.0.len();
				self.0.extend_from_slice(&[0, 0]);
				let (seg_cells, utf8_bytes) = push_plain_segment(rest, &mut self.0);
				self.patch_pair_header(header, seg_cells, utf8_bytes);
				rest = &rest[seg_cells..];
				continue;
			}
			if wide {
				let header = self.0.len();
				self.0.extend_from_slice(&[0, 0]);
				let (seg_cells, utf8_bytes) = push_wide_segment(rest, &mut self.0);
				self.patch_pair_header(header, seg_cells, utf8_bytes);
				rest = &rest[seg_cells..];
				continue;
			}
			let (segment, tail) = rest.split_at(segment_len(rest));
			rest = tail;
			self.size(segment.len());
			self.0.reserve(segment.len() * 4);
			for &cell in segment {
				if !cell.has_extra() && cell.multicell().is_none() && cell.output_tab().is_none() {
					let width = match cell.width() {
						Width::Narrow => 0,
						Width::Wide => 1,
						Width::Spacer => 2,
					};
					let cp = u32::from(cell.ch());
					if cp < 0x80 {
						self.0.extend_from_slice(&[width, cp as u8]);
					} else if cp < 0x4000 {
						self
							.0
							.extend_from_slice(&[width, (cp as u8 & 0x7f) | 0x80, (cp >> 7) as u8]);
					} else {
						self.0.extend_from_slice(&[
							width,
							(cp as u8 & 0x7f) | 0x80,
							((cp >> 7) as u8 & 0x7f) | 0x80,
							(cp >> 14) as u8,
						]);
					}
					continue;
				}
				if let Some(tab) = cell.output_tab() {
					self.u8(3);
					self.uint(u64::from(tab.code()));
					continue;
				}
				let width = match cell.width() {
					Width::Narrow => 0,
					Width::Wide => 1,
					Width::Spacer => 2,
				};
				let extra = line.extra_of(cell);
				let block = cell.multicell();
				self.u8(width | (u8::from(extra.is_some()) << 2) | (u8::from(block.is_some()) << 3));
				self.uint(u64::from(u32::from(cell.ch())));
				if let Some(extra) = extra {
					self.str(extra);
				}
				if let Some(block) = block {
					self.uint(u64::from(block.bits()));
				}
			}
		}
		if trailing > 0 {
			used_live = true;
			self.u8(SEG_BLANK);
			self.size(trailing);
		}
		used_live
	}
}

/// Writes `v` as unsigned LEB128 into `out`, returning how many bytes were
/// written.
const fn write_varint(mut v: u64, out: &mut [u8]) -> usize {
	let mut n = 0;
	loop {
		let low = (v & 0x7f) as u8;
		v >>= 7;
		if v == 0 {
			out[n] = low;
			return n + 1;
		}
		out[n] = low | 0x80;
		n += 1;
	}
}

/// Packed lines being read ([`decode_lines`]), and the previous build's
/// snapshots ([`super::snapshot_legacy`]).
pub(crate) struct Reader<'a> {
	/// The input.
	buf: &'a [u8],
	/// Read position.
	at:  usize,
}

impl<'a> Reader<'a> {
	/// A reader over `buf`.
	pub(crate) const fn new(buf: &'a [u8]) -> Self {
		Self { buf, at: 0 }
	}

	/// Whether everything was read.
	pub(crate) const fn done(&self) -> bool {
		self.at == self.buf.len()
	}

	/// The next `n` bytes.
	pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], Corrupt> {
		let end = self
			.at
			.checked_add(n)
			.filter(|&e| e <= self.buf.len())
			.ok_or(Corrupt)?;
		let out = &self.buf[self.at..end];
		self.at = end;
		Ok(out)
	}

	/// The next `N` bytes.
	pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N], Corrupt> {
		let out = self
			.buf
			.get(self.at..)
			.and_then(<[u8]>::first_chunk)
			.ok_or(Corrupt)?;
		self.at += N;
		Ok(*out)
	}

	/// One byte.
	pub(crate) fn u8(&mut self) -> Result<u8, Corrupt> {
		Ok(self.take(1)?[0])
	}

	/// A boolean byte.
	pub(crate) fn bool(&mut self) -> Result<bool, Corrupt> {
		Ok(self.u8()? != 0)
	}

	/// An unsigned LEB128 varint.
	#[inline]
	pub(crate) fn uint(&mut self) -> Result<u64, Corrupt> {
		let first = *self.buf.get(self.at).ok_or(Corrupt)?;
		self.at += 1;
		if first < 0x80 {
			return Ok(u64::from(first));
		}
		let mut value = u64::from(first & 0x7f);
		for shift in (7..64).step_by(7) {
			let byte = *self.buf.get(self.at).ok_or(Corrupt)?;
			self.at += 1;
			if shift == 63 && byte > 1 {
				return Err(Corrupt);
			}
			value |= u64::from(byte & 0x7f) << shift;
			if byte < 0x80 {
				return Ok(value);
			}
		}
		Err(Corrupt)
	}

	/// A varint that fits a `usize`.
	pub(crate) fn size(&mut self) -> Result<usize, Corrupt> {
		usize::try_from(self.uint()?).map_err(|_| Corrupt)
	}

	/// A zigzag-encoded signed value.
	pub(crate) fn int(&mut self) -> Result<i64, Corrupt> {
		let v = self.uint()?;
		Ok((v >> 1).cast_signed() ^ -(v & 1).cast_signed())
	}

	/// A varint that fits a `u32`.
	pub(crate) fn u32(&mut self) -> Result<u32, Corrupt> {
		u32::try_from(self.uint()?).map_err(|_| Corrupt)
	}

	/// A length-prefixed byte string.
	pub(crate) fn bytes(&mut self) -> Result<&'a [u8], Corrupt> {
		let len = self.size()?;
		self.take(len)
	}

	/// A length-prefixed UTF-8 string.
	pub(crate) fn str(&mut self) -> Result<&'a str, Corrupt> {
		std::str::from_utf8(self.bytes()?).map_err(|_| Corrupt)
	}

	/// A color.
	fn color(&mut self) -> Result<Color, Corrupt> {
		Ok(match self.u8()? {
			0 => Color::Default,
			1 => Color::Indexed(self.u8()?),
			2 => Color::Rgb(Rgb8(self.array()?)),
			_ => return Err(Corrupt),
		})
	}

	/// A pen.
	pub(crate) fn pen(&mut self) -> Result<Pen, Corrupt> {
		let attrs = Attrs::from_bits(self.u8()?);
		let underline = Underline::from_code(self.u8()?).ok_or(Corrupt)?;
		Ok(Pen {
			fg: self.color()?,
			bg: self.color()?,
			underline_color: self.color()?,
			attrs,
			underline,
		})
	}

	/// A segment's flags. Snapshot bytes come from outside, so the live-only
	/// flags are corrupt there: every parser must read a page the same way.
	fn segment(&mut self, live: bool) -> Result<u8, Corrupt> {
		let seg = self.u8()?;
		(live || seg & !SEG_WIRE == 0).then_some(seg).ok_or(Corrupt)
	}

	/// A line (snapshot wire format).
	pub(crate) fn line(&mut self) -> Result<Line, Corrupt> {
		self.line_with(false)
	}

	/// A line, allowing live-only `SEG_BLANK` and `SEG_WIDE_UTF8` segments when
	/// `live` is set.
	fn line_with(&mut self, live: bool) -> Result<Line, Corrupt> {
		let flags = self.u8()?;
		let prompt = match (flags >> 1) & 0b11 {
			0 => Prompt::None,
			1 => Prompt::Start,
			2 => Prompt::Secondary,
			_ => Prompt::Output,
		};
		let surface = if flags & LINE_SURFACE == 0 {
			None
		} else {
			Some(SurfaceId::new(self.u32()?).ok_or(Corrupt)?)
		};
		let bar = if flags & LINE_BAR == 0 {
			None
		} else {
			let state = if flags & LINE_LIVE != 0 {
				BarState::Live
			} else if flags & LINE_COLLAPSED != 0 {
				BarState::Collapsed
			} else {
				BarState::Past
			};
			Some(RowBar::new(Arc::new(PromptBar::restore(self.str()?).ok_or(Corrupt)?), state))
		};
		let count = self.size()?;
		let mut line =
			Line::from_cells(Vec::with_capacity(count.min(self.buf.len().saturating_mul(2))));
		let mut has_tabs = false;
		let mut has_links = false;
		let mut style = Style::DEFAULT;
		let mut pen = Pen::default();
		while line.cells().len() < count {
			let seg = self.segment(live)?;
			if live && seg == SEG_BLANK {
				let len = self.size()?;
				if len == 0 || len > count - line.cells().len() {
					return Err(Corrupt);
				}
				let cells = line.cells_mut();
				let new_len = cells.len() + len;
				cells.resize(new_len, Cell::BLANK);
				continue;
			}
			if live && seg & SEG_PEN_RESET != 0 {
				pen = Pen::default();
				style = Style::DEFAULT;
			} else if live && seg & SEG_PEN_DELTA != 0 {
				pen = decode_pen_delta(&pen, self)?;
				style = Style::new(&pen);
			} else if seg & SEG_PEN != 0 {
				pen = self.pen()?;
				style = Style::new(&pen);
			}
			let link = if seg & SEG_LINK != 0 { self.u32()? } else { 0 };
			has_links |= link != 0;
			let mark = if seg & SEG_MARK != 0 { self.u8()? } else { 0 };
			let len = self.size()?;
			if len == 0 || len > count - line.cells().len() {
				return Err(Corrupt);
			}
			let mut base = Cell::text('\0', style, link);
			base.set_mark(mark);
			if live && (seg & SEG_MIXED_TEXT) == SEG_MIXED_TEXT {
				let stream = self.bytes()?;
				let before = line.cells().len();
				let mut s = Reader::new(stream);
				let mut spacer = base;
				spacer.set_width(Width::Spacer);
				let mut last_cell_col: Option<usize> = None;
				while !s.done() {
					let rest = &s.buf[s.at..];
					let b0 = rest[0];
					if b0 >= EXTRA_SHORT_MIN {
						s.at += 1;
						let extra = if b0 <= EXTRA_SHORT_MAX {
							let elen = usize::from(b0 - EXTRA_SHORT_MIN) + 1;
							std::str::from_utf8(s.take(elen)?).map_err(|_| Corrupt)?
						} else {
							s.str()?
						};
						let col = last_cell_col.ok_or(Corrupt)?;
						line.set_extra(col, Some(extra));
						continue;
					}
					let chunk_len = rest
						.iter()
						.position(|&b| b >= EXTRA_SHORT_MIN)
						.unwrap_or(rest.len());
					let text = std::str::from_utf8(s.take(chunk_len)?).map_err(|_| Corrupt)?;
					let cells = line.cells_mut();
					for ch in text.chars() {
						let col = cells.len();
						if u32::from(ch) >= 0x1100 && char_width(ch) == 2 {
							if 2 > count - col {
								return Err(Corrupt);
							}
							let mut wide = base;
							wide.set_ch(ch);
							wide.set_width(Width::Wide);
							cells.push(wide);
							cells.push(spacer);
						} else {
							if col >= count {
								return Err(Corrupt);
							}
							let mut narrow = base;
							narrow.set_ch(ch);
							cells.push(narrow);
						}
						last_cell_col = Some(col);
					}
				}
				if line.cells().len() - before != len {
					return Err(Corrupt);
				}
				continue;
			}
			if seg & SEG_PLAIN != 0 {
				let bytes = self.bytes()?;
				let cells = line.cells_mut();
				let before = cells.len();
				let cell = |ch: char| {
					let mut cell = base;
					cell.set_ch(ch);
					cell
				};
				// One byte per cell is ASCII text (most of a scrollback): no
				// UTF-8 to decode.
				if bytes.len() == len && bytes.is_ascii() {
					cells.extend(bytes.iter().map(|&b| cell(char::from(b))));
				} else {
					let text = std::str::from_utf8(bytes).map_err(|_| Corrupt)?;
					cells.extend(text.chars().map(cell));
				}
				if cells.len() - before != len {
					return Err(Corrupt);
				}
				continue;
			}
			if live && seg & SEG_WIDE_UTF8 != 0 {
				let bytes = self.bytes()?;
				let text = std::str::from_utf8(bytes).map_err(|_| Corrupt)?;
				let cells = line.cells_mut();
				let before = cells.len();
				let mut wide = base;
				wide.set_width(Width::Wide);
				let mut spacer = base;
				spacer.set_width(Width::Spacer);
				for ch in text.chars() {
					let mut cell = wide;
					cell.set_ch(ch);
					cells.push(cell);
					cells.push(spacer);
				}
				if cells.len() - before != len {
					return Err(Corrupt);
				}
				continue;
			}
			for _ in 0..len {
				let tag = self.u8()?;
				if tag == 3 {
					let mut cell = base;
					cell.set_output_tab(OutputTab::decode(self.u32()?).ok_or(Corrupt)?);
					line.cells_mut().push(cell);
					has_tabs = true;
					continue;
				}
				let width = match tag & 0b11 {
					0 => Width::Narrow,
					1 => Width::Wide,
					2 => Width::Spacer,
					_ => return Err(Corrupt),
				};
				let mut cell = base;
				cell.set_ch(char::from_u32(self.u32()?).ok_or(Corrupt)?);
				cell.set_width(width);
				let extra = if tag & 0b100 != 0 {
					Some(self.str()?)
				} else {
					None
				};
				if tag & 0b1000 != 0 {
					cell.set_multicell(Multicell::from_bits(self.u32()?));
				}
				line.cells_mut().push(cell);
				if extra.is_some() {
					line.set_extra(line.cells().len() - 1, extra);
				}
			}
		}
		if has_tabs {
			// A restored tail must point to a complete head in this row.
			let mut cells = line.cells();
			while let Some((cell, rest)) = cells.split_first() {
				match cell.output_tab() {
					None => cells = rest,
					Some(OutputTab::Tail(_)) => return Err(Corrupt),
					Some(OutputTab::Head(len)) => {
						let (tails, next) = rest.split_at_checked(usize::from(len) - 1).ok_or(Corrupt)?;
						if !tails
							.iter()
							.enumerate()
							.all(|(i, cell)| cell.output_tab() == Some(OutputTab::Tail((i + 1) as u16)))
						{
							return Err(Corrupt);
						}
						cells = next;
					},
				}
			}
		}
		line.set_has_links(has_links);
		line.wrapped = flags & 1 != 0;
		line.prompt = prompt;
		line.surface = surface;
		line.bar = bar;
		Ok(line)
	}
}

/// Default pen wire bytes: empty attrs, no underline, three `Color::Default`
/// tags.
const DEFAULT_PEN_BYTES: [u8; 5] = [0; 5];

/// Encodes one color field inside a pen delta into `buf` at `pos`, returning
/// its 2-bit tag (`0` = unchanged, `1` = Default, `2` = Indexed +1B, `3` = Rgb
/// +3B).
#[inline(always)]
fn encode_color_delta(prev: Color, next: Color, buf: &mut [u8], pos: &mut usize) -> u8 {
	if prev == next {
		return 0;
	}
	match next {
		Color::Default => 1,
		Color::Indexed(i) => {
			buf[*pos] = i;
			*pos += 1;
			2
		},
		Color::Rgb(Rgb8([r, g, b])) => {
			buf[*pos] = r;
			buf[*pos + 1] = g;
			buf[*pos + 2] = b;
			*pos += 3;
			3
		},
	}
}

/// Encodes `prev -> next` into `buf` (1 mask byte + changed fields, `1..=13`
/// bytes).
#[inline]
fn encode_pen_delta_buf(prev: &Pen, next: &Pen, buf: &mut [u8]) -> usize {
	let mut pos = 1usize;
	let mut mask = 0u8;
	mask |= encode_color_delta(prev.fg, next.fg, buf, &mut pos);
	mask |= encode_color_delta(prev.bg, next.bg, buf, &mut pos) << 2;
	if prev.attrs != next.attrs {
		mask |= 1 << 4;
		buf[pos] = next.attrs.bits();
		pos += 1;
	}
	if prev.underline != next.underline {
		mask |= 1 << 5;
		buf[pos] = next.underline.code();
		pos += 1;
	}
	mask |= encode_color_delta(prev.underline_color, next.underline_color, buf, &mut pos) << 6;
	buf[0] = mask;
	pos
}

/// Decodes one color field from a 2-bit delta tag.
fn decode_color_delta(prev: Color, tag: u8, r: &mut Reader<'_>) -> Result<Color, Corrupt> {
	Ok(match tag & 0b11 {
		0 => prev,
		1 => Color::Default,
		2 => Color::Indexed(r.u8()?),
		_ => Color::Rgb(Rgb8(r.array()?)),
	})
}

/// Decodes a delta-encoded pen onto `prev`.
fn decode_pen_delta(prev: &Pen, r: &mut Reader<'_>) -> Result<Pen, Corrupt> {
	let mask = r.u8()?;
	let fg = decode_color_delta(prev.fg, mask, r)?;
	let bg = decode_color_delta(prev.bg, mask >> 2, r)?;
	let attrs = if mask & (1 << 4) != 0 {
		Attrs::from_bits(r.u8()?)
	} else {
		prev.attrs
	};
	let underline = if mask & (1 << 5) != 0 {
		Underline::from_code(r.u8()?).ok_or(Corrupt)?
	} else {
		prev.underline
	};
	let underline_color = decode_color_delta(prev.underline_color, mask >> 6, r)?;
	Ok(Pen { fg, bg, underline_color, attrs, underline })
}

/// Advances `r` past a delta-encoded pen without constructing a [`Pen`].
fn skip_pen_delta(r: &mut Reader<'_>) -> Result<(), Corrupt> {
	let mask = r.u8()?;
	let skip_color = |tag: u8, r: &mut Reader<'_>| -> Result<(), Corrupt> {
		match tag & 0b11 {
			0 | 1 => Ok(()),
			2 => {
				let _ = r.u8()?;
				Ok(())
			},
			_ => {
				let _ = r.take(3)?;
				Ok(())
			},
		}
	};
	skip_color(mask, r)?;
	skip_color(mask >> 2, r)?;
	if mask & (1 << 4) != 0 {
		let _ = r.u8()?;
	}
	if mask & (1 << 5) != 0 {
		let _ = r.u8()?;
	}
	skip_color(mask >> 6, r)
}

/// Maximum canonical Huffman code length (bits); yields a 2048-entry (4 KiB)
/// L1-resident decode table.
const HUFF_MAX_BITS: usize = 11;
const HUFF_TABLE_SIZE: usize = 1 << HUFF_MAX_BITS;

/// MSB-first bit writer into a byte vector.
struct BitWriter<'a> {
	out:  &'a mut Vec<u8>,
	acc:  u64,
	bits: u32,
}

impl<'a> BitWriter<'a> {
	const fn new(out: &'a mut Vec<u8>) -> Self {
		Self { out, acc: 0, bits: 0 }
	}

	#[inline]
	fn put(&mut self, val: u64, n: u32) {
		self.acc = (self.acc << n) | val;
		self.bits += n;
		if self.bits >= 32 {
			self.bits -= 32;
			let word = (self.acc >> self.bits) as u32;
			self.out.extend_from_slice(&word.to_be_bytes());
		}
	}

	fn finish(mut self) {
		while self.bits >= 8 {
			self.bits -= 8;
			self.out.push((self.acc >> self.bits) as u8);
		}
		if self.bits > 0 {
			self.out.push((self.acc << (8 - self.bits)) as u8);
		}
	}
}

/// MSB-first bit reader over a byte slice.
struct BitReader<'a> {
	src:  &'a [u8],
	pos:  usize,
	acc:  u64,
	bits: u32,
}

impl<'a> BitReader<'a> {
	const fn new(src: &'a [u8]) -> Self {
		Self { src, pos: 0, acc: 0, bits: 0 }
	}

	#[inline]
	fn refill(&mut self) {
		if self.bits <= 32 && self.pos + 4 <= self.src.len() {
			let word = u32::from_be_bytes([
				self.src[self.pos],
				self.src[self.pos + 1],
				self.src[self.pos + 2],
				self.src[self.pos + 3],
			]);
			self.pos += 4;
			self.acc = (self.acc << 32) | u64::from(word);
			self.bits += 32;
		} else {
			while self.bits <= 56 && self.pos < self.src.len() {
				self.acc = (self.acc << 8) | u64::from(self.src[self.pos]);
				self.pos += 1;
				self.bits += 8;
			}
		}
	}

	#[inline]
	fn peek(&mut self, n: u32) -> u32 {
		if self.bits < n {
			self.refill();
		}
		if self.bits >= n {
			((self.acc >> (self.bits - n)) & ((1u64 << n) - 1)) as u32
		} else {
			((self.acc << (n - self.bits)) & ((1u64 << n) - 1)) as u32
		}
	}

	#[inline]
	fn consume(&mut self, n: u32) -> Result<(), Corrupt> {
		if self.bits < n {
			self.refill();
			if self.bits < n {
				return Err(Corrupt);
			}
		}
		self.bits -= n;
		Ok(())
	}

	#[inline]
	fn get(&mut self, n: u32) -> Result<u32, Corrupt> {
		if self.bits < n {
			self.refill();
			if self.bits < n {
				return Err(Corrupt);
			}
		}
		self.bits -= n;
		Ok(((self.acc >> self.bits) & ((1u64 << n) - 1)) as u32)
	}
}

/// Computes length-limited (≤ [`HUFF_MAX_BITS`]) canonical Huffman code
/// lengths. A lone symbol takes one bit: the decoder reads a length of 0 as
/// a symbol the block does not have.
fn huff_build_lengths(counts: &[u32; 256]) -> [u8; 256] {
	let mut syms: [(u32, u8); 256] = [(0, 0); 256];
	let mut n = 0usize;
	for (sym, &c) in counts.iter().enumerate() {
		if c > 0 {
			syms[n] = (c, sym as u8);
			n += 1;
		}
	}
	let mut lengths = [0u8; 256];
	if n < 2 {
		if n == 1 {
			lengths[usize::from(syms[0].1)] = 1;
		}
		return lengths;
	}
	syms[..n].sort_unstable();

	let mut weight = [0u64; 512];
	let mut parent = [0u16; 512];
	for i in 0..n {
		weight[i] = u64::from(syms[i].0);
	}
	let mut leaf = 0usize;
	let mut internal = n;
	let mut next_node = n;
	for _ in 0..n - 1 {
		let pick = |leaf: &mut usize, internal: &mut usize| -> usize {
			let use_leaf = *leaf < n && (*internal >= next_node || weight[*leaf] <= weight[*internal]);
			if use_leaf {
				let idx = *leaf;
				*leaf += 1;
				idx
			} else {
				let idx = *internal;
				*internal += 1;
				idx
			}
		};
		let a = pick(&mut leaf, &mut internal);
		let b = pick(&mut leaf, &mut internal);
		weight[next_node] = weight[a] + weight[b];
		parent[a] = next_node as u16;
		parent[b] = next_node as u16;
		next_node += 1;
	}

	let mut depth = [0u8; 512];
	for i in (0..next_node - 1).rev() {
		depth[i] = depth[usize::from(parent[i])] + 1;
	}

	let mut len_by_rank = [0u8; 256];
	let mut overflow = false;
	for i in 0..n {
		let d = depth[i];
		if d > HUFF_MAX_BITS as u8 {
			len_by_rank[i] = HUFF_MAX_BITS as u8;
			overflow = true;
		} else {
			len_by_rank[i] = d;
		}
	}
	if overflow {
		let limit = 1i32 << HUFF_MAX_BITS;
		let mut kraft: i32 = len_by_rank[..n]
			.iter()
			.map(|&l| 1i32 << (HUFF_MAX_BITS - usize::from(l)))
			.sum();
		while kraft > limit {
			for l in &mut len_by_rank[..n] {
				if *l < HUFF_MAX_BITS as u8 {
					let prev = 1i32 << (HUFF_MAX_BITS - usize::from(*l));
					*l += 1;
					kraft -= prev >> 1;
					if kraft <= limit {
						break;
					}
				}
			}
		}
		for l in len_by_rank[..n].iter_mut().rev() {
			while *l > 1 {
				let gain = 1i32 << (HUFF_MAX_BITS - usize::from(*l));
				if kraft + gain <= limit {
					*l -= 1;
					kraft += gain;
				} else {
					break;
				}
			}
		}
	}

	for i in 0..n {
		lengths[usize::from(syms[i].1)] = len_by_rank[i];
	}
	lengths
}

/// Assigns canonical MSB-first codes from `lengths`.
fn huff_canonical_codes(lengths: &[u8; 256]) -> [u16; 256] {
	let mut bl_count = [0u16; HUFF_MAX_BITS + 1];
	for &l in lengths {
		if l > 0 {
			bl_count[usize::from(l)] += 1;
		}
	}
	let mut next_code = [0u16; HUFF_MAX_BITS + 1];
	let mut code = 0u16;
	for bits in 1..=HUFF_MAX_BITS {
		code = (code + bl_count[bits - 1]) << 1;
		next_code[bits] = code;
	}
	let mut codes = [0u16; 256];
	for (sym, &l) in lengths.iter().enumerate() {
		if l > 0 {
			let b = usize::from(l);
			codes[sym] = next_code[b];
			next_code[b] += 1;
		}
	}
	codes
}

struct HuffPlan {
	lengths:     [u8; 256],
	min_sym:     usize,
	max_sym:     usize,
	total_bytes: usize,
}

impl HuffPlan {
	fn build(counts: &[u32; 256]) -> Self {
		let lengths = huff_build_lengths(counts);
		let min_sym = lengths.iter().position(|&l| l > 0).unwrap_or(0);
		let max_sym = lengths.iter().rposition(|&l| l > 0).unwrap_or(0);
		let span = max_sym - min_sym + 1;
		let header_bytes = 2 + span.div_ceil(2);
		let total_bits: usize = counts
			.iter()
			.zip(lengths.iter())
			.map(|(&c, &l)| (c as usize) * usize::from(l))
			.sum();
		let total_bytes = header_bytes + total_bits.div_ceil(8);
		Self { lengths, min_sym, max_sym, total_bytes }
	}

	fn encode(&self, src: &[u8], out: &mut Vec<u8>) {
		let codes = huff_canonical_codes(&self.lengths);
		let span = self.max_sym - self.min_sym + 1;
		out.push(self.min_sym as u8);
		out.push((span - 1) as u8);
		for pair in self.lengths[self.min_sym..=self.max_sym].chunks(2) {
			let lo = pair[0];
			let hi = pair.get(1).copied().unwrap_or(0);
			out.push(lo | (hi << 4));
		}
		let mut bw = BitWriter::new(out);
		for &b in src {
			let idx = usize::from(b);
			bw.put(u64::from(codes[idx]), u32::from(self.lengths[idx]));
		}
		bw.finish();
	}
}

/// Decodes a canonical 11-bit Huffman block (`[orig_len: u32 LE][payload]`)
/// into `out`.
pub(crate) fn decompress_huff_into(packed: &[u8], out: &mut Vec<u8>) -> Result<(), Corrupt> {
	let header: [u8; 4] = packed
		.get(..4)
		.and_then(|s| s.try_into().ok())
		.ok_or(Corrupt)?;
	let orig_len = u32::from_le_bytes(header) as usize;
	let src = &packed[4..];
	if src.len() < 2 {
		return Err(Corrupt);
	}
	let min_sym = usize::from(src[0]);
	let span = usize::from(src[1]) + 1;
	if min_sym + span > 256 {
		return Err(Corrupt);
	}
	let nibble_bytes = span.div_ceil(2);
	if src.len() < 2 + nibble_bytes {
		return Err(Corrupt);
	}
	let mut lengths = [0u8; 256];
	for i in 0..span {
		let byte = src[2 + i / 2];
		let l = if i & 1 == 0 { byte & 0x0f } else { byte >> 4 };
		if usize::from(l) > HUFF_MAX_BITS {
			return Err(Corrupt);
		}
		lengths[min_sym + i] = l;
	}
	let codes = huff_canonical_codes(&lengths);
	let mut table = [0u16; HUFF_TABLE_SIZE];
	for (sym, &l) in lengths.iter().enumerate() {
		if l == 0 {
			continue;
		}
		let shift = HUFF_MAX_BITS - usize::from(l);
		let start = usize::from(codes[sym]) << shift;
		let count = 1usize << shift;
		if start + count > HUFF_TABLE_SIZE {
			return Err(Corrupt);
		}
		let entry = ((sym as u16) << 4) | u16::from(l);
		table[start..start + count].fill(entry);
	}

	let mut br = BitReader::new(&src[2 + nibble_bytes..]);
	out.clear();
	out.reserve(orig_len);
	for _ in 0..orig_len {
		let idx = br.peek(HUFF_MAX_BITS as u32) as usize;
		let entry = table[idx];
		let len = u32::from(entry & 0x0f);
		if len == 0 {
			return Err(Corrupt);
		}
		br.consume(len)?;
		out.push((entry >> 4) as u8);
	}
	Ok(())
}

/// Bit-packs UTF-8 sequences in `src` by stripping continuation-byte `10`
/// framing prefixes, returning `true` iff output stays strictly under `budget`.
fn utf8bp_encode_if_smaller(src: &[u8], budget: usize, out: &mut Vec<u8>) -> bool {
	let start = out.len();
	let mut bw = BitWriter::new(out);
	let mut i = 0;
	let n = src.len();
	while i < n {
		let b0 = src[i];
		if b0 < 0x80 {
			bw.put(u64::from(b0), 8);
			i += 1;
		} else if (0xc2..=0xdf).contains(&b0) && i + 1 < n && (src[i + 1] & 0xc0) == 0x80 {
			let cp = (u64::from(b0 & 0x1f) << 6) | u64::from(src[i + 1] & 0x3f);
			bw.put((0b10 << 11) | cp, 13);
			i += 2;
		} else if (0xe0..=0xef).contains(&b0)
			&& i + 2 < n
			&& (src[i + 1] & 0xc0) == 0x80
			&& (src[i + 2] & 0xc0) == 0x80
		{
			let cp = (u64::from(b0 & 0x0f) << 12)
				| (u64::from(src[i + 1] & 0x3f) << 6)
				| u64::from(src[i + 2] & 0x3f);
			bw.put((0b110 << 16) | cp, 19);
			i += 3;
		} else if (0xf0..=0xf4).contains(&b0)
			&& i + 3 < n
			&& (src[i + 1] & 0xc0) == 0x80
			&& (src[i + 2] & 0xc0) == 0x80
			&& (src[i + 3] & 0xc0) == 0x80
		{
			let cp = (u64::from(b0 & 0x07) << 18)
				| (u64::from(src[i + 1] & 0x3f) << 12)
				| (u64::from(src[i + 2] & 0x3f) << 6)
				| u64::from(src[i + 3] & 0x3f);
			bw.put((0b1110 << 21) | cp, 25);
			i += 4;
		} else {
			bw.put((0b1111 << 8) | u64::from(b0), 12);
			i += 1;
		}
		if bw.out.len() - start >= budget {
			bw.out.truncate(start);
			return false;
		}
	}
	bw.finish();
	if out.len() - start >= budget {
		out.truncate(start);
		return false;
	}
	true
}

/// Decodes a UTF-8 codepoint bitpack block (`[orig_len: u32 LE][payload]`) into
/// `out`.
pub(crate) fn decompress_utf8bp_into(packed: &[u8], out: &mut Vec<u8>) -> Result<(), Corrupt> {
	let header: [u8; 4] = packed
		.get(..4)
		.and_then(|s| s.try_into().ok())
		.ok_or(Corrupt)?;
	let orig_len = u32::from_le_bytes(header) as usize;
	let mut br = BitReader::new(&packed[4..]);
	out.clear();
	out.reserve(orig_len);
	while out.len() < orig_len {
		let lead = br.peek(4);
		if lead < 8 {
			let b = br.get(8)? as u8;
			out.push(b);
		} else if lead < 12 {
			br.consume(2)?;
			let cp = br.get(11)?;
			out.push(0xc0 | ((cp >> 6) as u8));
			out.push(0x80 | ((cp & 0x3f) as u8));
		} else if lead < 14 {
			br.consume(3)?;
			let cp = br.get(16)?;
			out.push(0xe0 | ((cp >> 12) as u8));
			out.push(0x80 | (((cp >> 6) & 0x3f) as u8));
			out.push(0x80 | ((cp & 0x3f) as u8));
		} else if lead == 14 {
			br.consume(4)?;
			let cp = br.get(21)?;
			out.push(0xf0 | ((cp >> 18) as u8));
			out.push(0x80 | (((cp >> 12) & 0x3f) as u8));
			out.push(0x80 | (((cp >> 6) & 0x3f) as u8));
			out.push(0x80 | ((cp & 0x3f) as u8));
		} else {
			br.consume(4)?;
			let b = br.get(8)? as u8;
			out.push(b);
		}
	}
	if out.len() != orig_len {
		return Err(Corrupt);
	}
	Ok(())
}

/// Exact lower bound (bytes) on UTF-8 codepoint bitpack output from byte
/// counts.
fn utf8bp_min_bytes(raw_len: usize, counts: &[u32; 256]) -> usize {
	let c2: usize = counts[0xc2..=0xdf].iter().map(|&c| c as usize).sum();
	let c3: usize = counts[0xe0..=0xef].iter().map(|&c| c as usize).sum();
	let c4: usize = counts[0xf0..=0xf4].iter().map(|&c| c as usize).sum();
	let max_saved_bytes = (c2 * 3 + c3 * 5 + c4 * 7) / 8;
	raw_len.saturating_sub(max_saved_bytes)
}

/// Entropy compression winner from [`compress_entropy_into`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntropyKind {
	Huff,
	Utf8Bp,
}

/// Compresses high-entropy `raw` bytes into `dst` (prefixed with 4-byte LE raw
/// length) using whichever of UTF-8 codepoint bitpacking or canonical 11-bit
/// Huffman beats `budget` (total bytes including the 4-byte prefix). Uses byte
/// frequencies to run at most one entropy encoder per page.
pub(crate) fn compress_entropy_into(
	raw: &[u8],
	budget: usize,
	dst: &mut Vec<u8>,
) -> Option<EntropyKind> {
	let raw_len = u32::try_from(raw.len()).ok()?;
	if budget <= 8 || raw.len() < 64 {
		return None;
	}
	let mut counts = [0u32; 256];
	for &b in raw {
		counts[usize::from(b)] += 1;
	}
	let payload_budget = budget - 4;
	let huff_plan = Some(HuffPlan::build(&counts)).filter(|p| p.total_bytes < payload_budget);
	let best_without_utf8bp = huff_plan.as_ref().map_or(payload_budget, |p| p.total_bytes);

	if utf8bp_min_bytes(raw.len(), &counts) < best_without_utf8bp {
		dst.clear();
		dst.extend_from_slice(&raw_len.to_le_bytes());
		if utf8bp_encode_if_smaller(raw, best_without_utf8bp, dst) {
			return Some(EntropyKind::Utf8Bp);
		}
	}

	if let Some(plan) = huff_plan {
		dst.clear();
		dst.reserve(4 + plan.total_bytes);
		dst.extend_from_slice(&raw_len.to_le_bytes());
		plan.encode(raw, dst);
		return Some(EntropyKind::Huff);
	}
	None
}

/// How a page's packed lines are stored in memory or snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Codec {
	/// Standard snapshot wire bytes ([`encode_lines`]), uncompressed.
	Wire,
	/// LZ4-compressed standard wire bytes (4-byte LE uncompressed length
	/// followed by an LZ4 block).
	WireLz4,
	/// Canonical 11-bit Huffman over standard wire bytes (4-byte LE raw length
	/// followed by Huffman block).
	WireHuff,
	/// UTF-8 codepoint bitpack over standard wire bytes (4-byte LE raw length
	/// followed by bitpacked stream).
	WireUtf8Bp,
	/// Live-extended in-memory format ([`encode_live`]) containing live-only
	/// segments (`SEG_BLANK`, `SEG_WIDE_UTF8`, `SEG_PEN_DELTA`,
	/// `SEG_PEN_RESET`), uncompressed.
	Live,
	/// LZ4-compressed [`Codec::Live`] bytes.
	LiveLz4,
	/// Canonical 11-bit Huffman over [`Codec::Live`] bytes.
	LiveHuff,
	/// UTF-8 codepoint bitpack over [`Codec::Live`] bytes.
	LiveUtf8Bp,
	/// zlib deflate over standard wire bytes: snapshots and restored pages.
	Deflate,
}

impl Codec {
	/// `raw` compressed.
	pub(crate) fn compress(self, raw: &[u8]) -> Box<[u8]> {
		match self {
			Self::Wire | Self::Live => Box::from(raw),
			Self::WireLz4 | Self::LiveLz4 => {
				lz4_flex::block::compress_prepend_size(raw).into_boxed_slice()
			},
			Self::WireHuff | Self::LiveHuff => {
				let mut counts = [0u32; 256];
				for &b in raw {
					counts[usize::from(b)] += 1;
				}
				let mut out = Vec::new();
				out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
				HuffPlan::build(&counts).encode(raw, &mut out);
				out.into_boxed_slice()
			},
			Self::WireUtf8Bp | Self::LiveUtf8Bp => {
				let mut out = Vec::new();
				out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
				let _ = utf8bp_encode_if_smaller(raw, usize::MAX, &mut out);
				out.into_boxed_slice()
			},
			Self::Deflate => miniz_oxide::deflate::compress_to_vec(raw, 1).into_boxed_slice(),
		}
	}

	/// The raw bytes [`Codec::compress`] compressed.
	pub(crate) fn decompress(self, packed: &[u8]) -> Result<Vec<u8>, Corrupt> {
		match self {
			Self::Wire | Self::Live => Ok(packed.to_vec()),
			Self::WireLz4 | Self::LiveLz4 => {
				lz4_flex::block::decompress_size_prepended(packed).map_err(|_| Corrupt)
			},
			Self::WireHuff | Self::LiveHuff => {
				let mut out = Vec::new();
				decompress_huff_into(packed, &mut out)?;
				Ok(out)
			},
			Self::WireUtf8Bp | Self::LiveUtf8Bp => {
				let mut out = Vec::new();
				decompress_utf8bp_into(packed, &mut out)?;
				Ok(out)
			},
			Self::Deflate => miniz_oxide::inflate::decompress_to_vec_with_limit(packed, MAX_UNPACKED)
				.map_err(|_| Corrupt),
		}
	}

	/// Decompresses a live/wire compressed codec into reusable `out`.
	pub(crate) fn decompress_into(self, packed: &[u8], out: &mut Vec<u8>) -> Result<(), Corrupt> {
		match self {
			Self::WireLz4 | Self::LiveLz4 => decompress_live_lz4_into(packed, out),
			Self::WireHuff | Self::LiveHuff => decompress_huff_into(packed, out),
			Self::WireUtf8Bp | Self::LiveUtf8Bp => decompress_utf8bp_into(packed, out),
			Self::Wire | Self::Live => {
				out.clear();
				out.extend_from_slice(packed);
				Ok(())
			},
			Self::Deflate => {
				*out = self.decompress(packed)?;
				Ok(())
			},
		}
	}

	/// Whether this codec wraps its bytes in an LZ4 block.
	pub(crate) const fn is_lz4(self) -> bool {
		matches!(self, Self::WireLz4 | Self::LiveLz4)
	}

	/// Whether this codec stores compressed bytes (LZ4, Huffman, or UTF-8
	/// bitpack).
	pub(crate) const fn is_compressed_live(self) -> bool {
		matches!(
			self,
			Self::WireLz4
				| Self::LiveLz4
				| Self::WireHuff
				| Self::LiveHuff
				| Self::WireUtf8Bp
				| Self::LiveUtf8Bp
		)
	}

	/// Whether this codec already holds standard snapshot wire bytes (no
	/// live-only segments).
	pub(crate) const fn is_wire(self) -> bool {
		matches!(self, Self::Wire | Self::WireLz4 | Self::WireHuff | Self::WireUtf8Bp | Self::Deflate)
	}

	/// Returns the LZ4-compressed counterpart for a live/wire codec.
	pub(crate) const fn as_lz4(self) -> Self {
		match self {
			Self::Wire | Self::WireLz4 | Self::WireHuff | Self::WireUtf8Bp => Self::WireLz4,
			Self::Live | Self::LiveLz4 | Self::LiveHuff | Self::LiveUtf8Bp => Self::LiveLz4,
			Self::Deflate => Self::Deflate,
		}
	}

	/// Returns the entropy-compressed counterpart for a live/wire codec.
	pub(crate) const fn as_entropy(self, kind: EntropyKind) -> Self {
		match (self.is_wire(), kind) {
			(true, EntropyKind::Huff) => Self::WireHuff,
			(true, EntropyKind::Utf8Bp) => Self::WireUtf8Bp,
			(false, EntropyKind::Huff) => Self::LiveHuff,
			(false, EntropyKind::Utf8Bp) => Self::LiveUtf8Bp,
		}
	}

	/// Returns the uncompressed counterpart for a live/wire codec.
	pub(crate) const fn as_raw(self) -> Self {
		match self {
			Self::Wire | Self::WireLz4 | Self::WireHuff | Self::WireUtf8Bp => Self::Wire,
			Self::Live | Self::LiveLz4 | Self::LiveHuff | Self::LiveUtf8Bp => Self::Live,
			Self::Deflate => Self::Deflate,
		}
	}
}

/// Fast O(1) compressibility probe over [`Codec::Live`] / [`Codec::Wire`]
/// bytes: samples 4-byte windows from two short strips of the page into a
/// 64-entry register-resident table and returns `true` when repeat density
/// indicates LZ4 will shrink the page materially.
#[cfg(native)]
pub(crate) fn looks_compressible(data: &[u8]) -> bool {
	if data.len() < 256 {
		return false;
	}
	// Large pages (> 32 KiB, e.g. dense multi-byte Unicode / combining marks)
	// straddle macOS xzone allocator buckets (32 KiB -> 48 KiB), so even modest
	// 15-20% LZ4 savings cut RSS dramatically; probe every byte for them.
	if data.len() > 32 * 1024 {
		let mut occ = [0u64; 4];
		let mut tags = [0u32; 256];
		let mut hits = 0usize;
		let ptr = data.as_ptr();
		let mut probe = |start: usize, end: usize| -> bool {
			let mut pos = start;
			while pos <= end {
				// SAFETY: `pos <= end <= data.len() - 4`.
				let word = unsafe { ptr.add(pos).cast::<u32>().read_unaligned() };
				let h = (word.wrapping_mul(2_654_435_761) >> 24) as usize;
				let mask = 1u64 << (h & 63);
				if occ[h >> 6] & mask != 0 && tags[h] == word {
					hits += 1;
					if hits >= 8 {
						return true;
					}
				} else {
					occ[h >> 6] |= mask;
					tags[h] = word;
				}
				pos += 1;
			}
			false
		};
		let last = data.len() - 4;
		return probe(0, last.min(160)) || probe(data.len() / 2, (data.len() / 2 + 160).min(last));
	}
	let mut occ = 0u64;
	let mut tags = [0u32; 64];
	let mut hits = 0usize;
	let ptr = data.as_ptr();
	let mut probe = |start: usize, end: usize| -> bool {
		let mut pos = start;
		while pos <= end {
			// SAFETY: `pos <= end <= data.len() - 4`.
			let word = unsafe { ptr.add(pos).cast::<u32>().read_unaligned() };
			let h = (word.wrapping_mul(2_654_435_761) >> 26) as usize;
			let mask = 1u64 << h;
			if occ & mask != 0 && tags[h] == word {
				hits += 1;
				if hits >= 10 {
					return true;
				}
			} else {
				occ |= mask;
				tags[h] = word;
			}
			pos += 4;
		}
		false
	};
	let last = data.len() - 4;
	if probe(0, last.min(192)) {
		return true;
	}
	if last > 512 {
		let mid = data.len() / 2;
		if probe(mid, (mid + 192).min(last)) {
			return true;
		}
	}
	false
}

/// Compresses `raw` as standard LZ4 block format with a 4-byte LE uncompressed
/// length prefix using an accelerated hash-table encoder that skips
/// incompressible regions rapidly (identical wire format to `lz4_flex`,
/// decoded by `lz4_flex::block::decompress_into`).
///
/// Uses a fixed 4096-entry `u16` hash table (8 KiB, fits in L1 cache) when
/// `raw.len() <= u16::MAX`, falling back to `lz4_flex` for larger pages.
#[cfg(native)]
pub(crate) fn compress_fast_lz4_into<'a>(
	raw: &[u8],
	out: &'a mut Vec<u8>,
	table: &mut [u16; 4096],
	large: &mut Option<lz4_flex::block::CompressTable>,
) -> Option<&'a [u8]> {
	const MIN_MATCH: usize = 4;
	const MFLIMIT: usize = 12;
	const LAST_LITERALS: usize = 5;

	let len = raw.len();
	let raw_len = u32::try_from(len).ok()?;
	let max = 4 + lz4_flex::block::get_maximum_output_size(len);
	if out.len() < max {
		out.resize(max, 0);
	}
	out[..4].copy_from_slice(&raw_len.to_le_bytes());

	if len < MFLIMIT + 1 || len > usize::from(u16::MAX) {
		let tbl = large.get_or_insert_with(lz4_flex::block::CompressTable::large);
		let n = lz4_flex::block::compress_into_with_table(raw, &mut out[4..], tbl).ok()?;
		return Some(&out[..4 + n]);
	}

	// Zero the 8 KiB L1-resident hash table (single vectorized memset).
	table.fill(0);

	// For > 32 KiB pages (e.g. dense Unicode/grapheme pages that cross 32 KiB
	// allocator size classes), use step=1 / shift=5 to keep compression tight;
	// for <= 32 KiB pages, start at step=3 / shift=3 for ~2x faster CPU on
	// gitlog/logseq/repeat while preserving high compression ratios.
	let (init_step, skip_trigger, shift) = if len > 32 * 1024 {
		(1usize, 32usize, 5u32)
	} else {
		(3usize, 24usize, 3u32)
	};

	// SAFETY: `out` has length `>= 4 + get_maximum_output_size(len)`, so every
	// valid LZ4 emission stays strictly inside `out[4..]`; `src` reads stay
	// strictly within `0..len` (4-byte probes stop at `mflimit = len - 12`,
	// 8-byte match extensions stop before `match_limit = len - 5`).
	unsafe {
		let src = raw.as_ptr();
		let dst_base = out.as_mut_ptr().add(4);
		let mut dst = dst_base;
		let mflimit = len - MFLIMIT;
		let match_limit = len - LAST_LITERALS;

		let mut anchor = 0usize;

		#[inline(always)]
		const fn hash4(v: u32) -> usize {
			(v.wrapping_mul(2_654_435_761) >> 20) as usize
		}

		#[inline(always)]
		const unsafe fn read_u32(p: *const u8) -> u32 {
			// SAFETY: caller guarantees 4 readable bytes at `p`.
			unsafe { p.cast::<u32>().read_unaligned() }
		}

		#[inline(always)]
		const unsafe fn read_u64(p: *const u8) -> u64 {
			// SAFETY: caller guarantees 8 readable bytes at `p`.
			unsafe { p.cast::<u64>().read_unaligned() }
		}

		#[inline(always)]
		unsafe fn wild_copy(mut src: *const u8, mut dst: *mut u8, n: usize) -> *mut u8 {
			// SAFETY: caller guarantees `src` and `dst` have at least `n`
			// valid bytes plus 8-byte slop, or falls back to exact copy.
			unsafe {
				let end = dst.add(n);
				while dst < end {
					std::ptr::copy_nonoverlapping(src, dst, 8);
					src = src.add(8);
					dst = dst.add(8);
				}
				end
			}
		}

		// Prime slot 0 and start searching at byte 1.
		table[hash4(read_u32(src))] = 0;
		let mut ip = 1usize;

		// Early bailout: after compressing the first quarter of a >= 8 KiB
		// page, if output is already >= 92% of input consumed, the page is
		// unlikely to clear the 7/8 live-storage threshold.
		let bail_ip = if len >= 8192 { len / 4 } else { usize::MAX };
		let mut checked_bail = false;

		'main: loop {
			if !checked_bail && anchor >= bail_ip {
				checked_bail = true;
				let produced = dst.offset_from(dst_base) as usize;
				if produced * 25 > anchor * 23 {
					return None;
				}
			}
			let mut forward_ip = ip;
			let mut step = init_step;
			let mut search_match_nb = skip_trigger;
			let mut ref_pos: usize;

			// Find a 4-byte match.
			loop {
				ip = forward_ip;
				forward_ip += step;
				step = search_match_nb >> shift;
				search_match_nb += 1;
				if forward_ip > mflimit {
					break 'main;
				}
				let v = read_u32(src.add(ip));
				let h = hash4(v);
				ref_pos = usize::from(*table.get_unchecked(h));
				*table.get_unchecked_mut(h) = ip as u16;
				if ref_pos < ip && read_u32(src.add(ref_pos)) == v {
					break;
				}
			}

			// Catch up backwards while bytes before match agree.
			while ip > anchor && ref_pos > 0 && *src.add(ip - 1) == *src.add(ref_pos - 1) {
				ip -= 1;
				ref_pos -= 1;
			}

			// Emit literal length + literals.
			let lit_len = ip - anchor;
			let mut token_ptr = dst;
			dst = dst.add(1);
			if lit_len >= 15 {
				*token_ptr = 15 << 4;
				let mut rem = lit_len - 15;
				while rem >= 255 {
					*dst = 255;
					dst = dst.add(1);
					rem -= 255;
				}
				*dst = rem as u8;
				dst = dst.add(1);
			} else {
				*token_ptr = (lit_len as u8) << 4;
			}
			if lit_len > 0 {
				let dst_end = dst_base.add(max - 4);
				if anchor + lit_len + 8 <= len && dst.add(lit_len + 8) <= dst_end {
					dst = wild_copy(src.add(anchor), dst, lit_len);
				} else {
					std::ptr::copy_nonoverlapping(src.add(anchor), dst, lit_len);
					dst = dst.add(lit_len);
				}
			}

			// Emit match offset and match length; loop cleanly for consecutive
			// matches.
			loop {
				let offset = (ip - ref_pos) as u16;
				dst.cast::<u16>().write_unaligned(offset.to_le());
				dst = dst.add(2);

				ip += MIN_MATCH;
				ref_pos += MIN_MATCH;
				let match_start = ip;
				let mut matched_to_end = true;
				while ip + 8 <= match_limit {
					let diff = read_u64(src.add(ip)) ^ read_u64(src.add(ref_pos));
					if diff == 0 {
						ip += 8;
						ref_pos += 8;
					} else {
						ip += (diff.to_le().trailing_zeros() >> 3) as usize;
						matched_to_end = false;
						break;
					}
				}
				if matched_to_end {
					while ip < match_limit && *src.add(ip) == *src.add(ref_pos) {
						ip += 1;
						ref_pos += 1;
					}
				}
				let match_len = ip - match_start;
				if match_len >= 15 {
					*token_ptr |= 15;
					let mut rem = match_len - 15;
					while rem >= 255 {
						*dst = 255;
						dst = dst.add(1);
						rem -= 255;
					}
					*dst = rem as u8;
					dst = dst.add(1);
				} else {
					*token_ptr |= match_len as u8;
				}

				anchor = ip;
				if ip >= mflimit {
					break 'main;
				}
				// Insert position just before end of match for chaining.
				*table.get_unchecked_mut(hash4(read_u32(src.add(ip - 2)))) = (ip - 2) as u16;
				let v = read_u32(src.add(ip));
				let h = hash4(v);
				ref_pos = usize::from(*table.get_unchecked(h));
				*table.get_unchecked_mut(h) = ip as u16;
				if ref_pos < ip && read_u32(src.add(ref_pos)) == v {
					token_ptr = dst;
					dst = dst.add(1);
					*token_ptr = 0;
					continue;
				}
				ip += 1;
				break;
			}
		}

		// Emit final literals (at least LAST_LITERALS bytes).
		let last_lit = len - anchor;
		let token_ptr = dst;
		dst = dst.add(1);
		if last_lit >= 15 {
			*token_ptr = 15 << 4;
			let mut rem = last_lit - 15;
			while rem >= 255 {
				*dst = 255;
				dst = dst.add(1);
				rem -= 255;
			}
			*dst = rem as u8;
			dst = dst.add(1);
		} else {
			*token_ptr = (last_lit as u8) << 4;
		}
		if last_lit > 0 {
			std::ptr::copy_nonoverlapping(src.add(anchor), dst, last_lit);
			dst = dst.add(last_lit);
		}
		let written = dst.offset_from(dst_base) as usize;
		Some(&out[..4 + written])
	}
}

/// Compresses `raw` as [`Codec::LiveLz4`] (4-byte LE uncompressed length +
/// LZ4 block) into `out` reusing `small`/`large` hash tables to avoid per-page
/// heap allocations (full-effort LZ4 for bounded overflow stores).
#[cfg(native)]
pub(crate) fn compress_live_lz4_into<'a>(
	raw: &[u8],
	out: &'a mut Vec<u8>,
	small: &mut lz4_flex::block::CompressTable,
	large: &mut Option<lz4_flex::block::CompressTable>,
) -> Option<&'a [u8]> {
	let raw_len = u32::try_from(raw.len()).ok()?;
	let max = 4 + lz4_flex::block::get_maximum_output_size(raw.len());
	if out.len() < max {
		out.resize(max, 0);
	}
	out[..4].copy_from_slice(&raw_len.to_le_bytes());
	let table = if raw.len() < usize::from(u16::MAX) {
		small
	} else {
		large.get_or_insert_with(lz4_flex::block::CompressTable::large)
	};
	let n = lz4_flex::block::compress_into_with_table(raw, &mut out[4..], table).ok()?;
	Some(&out[..4 + n])
}

/// Decompresses [`Codec::LiveLz4`] `packed` bytes into `out`, reusing its
/// capacity across pages.
pub(crate) fn decompress_live_lz4_into(packed: &[u8], out: &mut Vec<u8>) -> Result<(), Corrupt> {
	let header: [u8; 4] = packed
		.get(..4)
		.and_then(|s| s.try_into().ok())
		.ok_or(Corrupt)?;
	let len = u32::from_le_bytes(header) as usize;
	if out.len() < len {
		out.resize(len, 0);
	}
	let n = lz4_flex::block::decompress_into(&packed[4..], &mut out[..len]).map_err(|_| Corrupt)?;
	if n != len {
		return Err(Corrupt);
	}
	out.truncate(len);
	Ok(())
}

/// Decodes `packed` bytes stored with `codec` without copying when
/// uncompressed.
pub(crate) fn decode_packed(codec: Codec, packed: &[u8]) -> Result<Vec<Line>, Corrupt> {
	match codec {
		Codec::Wire => decode_lines(packed),
		Codec::WireLz4 | Codec::WireHuff | Codec::WireUtf8Bp => {
			decode_lines(&codec.decompress(packed)?)
		},
		Codec::Deflate => unpack_lines(packed),
		Codec::Live => decode_live(packed),
		Codec::LiveLz4 | Codec::LiveHuff | Codec::LiveUtf8Bp => {
			decode_live(&codec.decompress(packed)?)
		},
	}
}

/// Transcodes the decompressed bytes of a `codec` page directly into standard
/// snapshot wire bytes ([`encode_lines`]) without materializing [`Line`] or
/// `Vec<Cell>` allocations. When `strip_links` is `true`, clears `SEG_LINK` and
/// drops link id varints on the fly.
///
/// # Errors
/// When the bytes do not parse, or hold live-only segments though `codec`
/// stores wire bytes; `out` then holds a partial page.
pub(crate) fn live_to_wire_ex(
	live: &[u8],
	codec: Codec,
	out: &mut Vec<u8>,
	strip_links: bool,
) -> Result<(), Corrupt> {
	let mut r = Reader::new(live);
	let mut copied_up_to = 0usize;

	let flush = |out: &mut Vec<u8>, copied_up_to: &mut usize, to: usize| {
		if *copied_up_to < to {
			out.extend_from_slice(&live[*copied_up_to..to]);
			*copied_up_to = to;
		}
	};

	while !r.done() {
		let flags = r.u8()?;
		if flags & LINE_SURFACE != 0 {
			let _ = r.u32()?;
		}
		if flags & LINE_BAR != 0 {
			let _ = r.bytes()?;
		}
		let count = r.size()?;
		let mut cells = 0usize;
		let mut live_pen_state = Pen::default();
		let mut live_pen_buf = [0u8; 14];
		live_pen_buf[..5].copy_from_slice(&DEFAULT_PEN_BYTES);
		let mut live_pen_len = 5usize;
		let mut wire_pen_is_default = true;
		let mut wire_matches_live = true;

		while cells < count {
			let seg_pos = r.at;
			let seg = r.segment(!codec.is_wire())?;
			if seg == SEG_BLANK {
				let len = r.size()?;
				if len == 0 || len > count - cells {
					return Err(Corrupt);
				}
				cells += len;
				flush(out, &mut copied_up_to, seg_pos);
				if wire_pen_is_default {
					out.push(SEG_PLAIN);
				} else {
					out.push(SEG_PLAIN | SEG_PEN);
					out.extend_from_slice(&DEFAULT_PEN_BYTES);
				}
				let mut hdr = [0u8; 20];
				let n1 = write_varint(len as u64, &mut hdr);
				let n2 = write_varint(len as u64, &mut hdr[n1..]);
				out.extend_from_slice(&hdr[..n1 + n2]);
				out.resize(out.len() + len, 0);
				copied_up_to = r.at;
				wire_pen_is_default = true;
				wire_matches_live = live_pen_buf[..live_pen_len] == DEFAULT_PEN_BYTES[..];
				continue;
			}

			let after_seg = r.at;
			let mut has_live_pen = false;
			if seg & SEG_PEN_RESET != 0 {
				has_live_pen = true;
				live_pen_state = Pen::default();
				live_pen_buf[..5].copy_from_slice(&DEFAULT_PEN_BYTES);
				live_pen_len = 5;
			} else if seg & SEG_PEN_DELTA != 0 {
				has_live_pen = true;
				live_pen_state = decode_pen_delta(&live_pen_state, &mut r)?;
				live_pen_len = Style::new(&live_pen_state).encode_wire(&mut live_pen_buf);
			} else if seg & SEG_PEN != 0 {
				let pen_start = r.at;
				live_pen_state = r.pen()?;
				live_pen_len = r.at - pen_start;
				live_pen_buf[..live_pen_len].copy_from_slice(&live[pen_start..r.at]);
			}
			let pen_end = r.at;
			let need_pen = has_live_pen || seg & SEG_PEN != 0 || !wire_matches_live;
			let dropping_link = strip_links && seg & SEG_LINK != 0;
			let link_mark_start = r.at;
			if seg & SEG_LINK != 0 {
				let _ = r.u32()?;
			}
			let after_link = r.at;
			if seg & SEG_MARK != 0 {
				let _ = r.u8()?;
			}
			let link_mark_end = r.at;
			let len = r.size()?;
			if len == 0 || len > count - cells {
				return Err(Corrupt);
			}
			cells += len;

			if (seg & SEG_MIXED_TEXT) == SEG_MIXED_TEXT {
				let stream = r.bytes()?;
				flush(out, &mut copied_up_to, seg_pos);
				// Transcode mixed text directly into a standard non-plain wire
				// segment (zero `Line`/`Vec<Cell>` allocations).
				let mut wire_flags = (seg
					& !(SEG_PLAIN | SEG_WIDE_UTF8 | SEG_PEN | SEG_PEN_DELTA | SEG_PEN_RESET))
					| if need_pen { SEG_PEN } else { 0 };
				if dropping_link {
					wire_flags &= !SEG_LINK;
				}
				out.push(wire_flags);
				if need_pen {
					out.extend_from_slice(&live_pen_buf[..live_pen_len]);
				}
				let lm_start = if dropping_link {
					after_link
				} else {
					link_mark_start
				};
				out.extend_from_slice(&live[lm_start..link_mark_end]);
				let mut len_buf = [0u8; 10];
				let n = write_varint(len as u64, &mut len_buf);
				out.extend_from_slice(&len_buf[..n]);

				let mut s = Reader::new(stream);
				let mut emitted = 0usize;
				let mut last_tag_pos: Option<(usize, bool)> = None;
				let mut var_buf = [0u8; 10];
				while !s.done() {
					let rest_s = &s.buf[s.at..];
					let b0 = rest_s[0];
					if b0 >= EXTRA_SHORT_MIN {
						s.at += 1;
						let extra = if b0 <= EXTRA_SHORT_MAX {
							let elen = usize::from(b0 - EXTRA_SHORT_MIN) + 1;
							s.take(elen)?
						} else {
							s.bytes()?
						};
						let (tag_pos, had_spacer) = last_tag_pos.ok_or(Corrupt)?;
						// If the previous cell was wide, we already appended the
						// 2-byte spacer `[2, 0]`; pop it, attach `extra` to the
						// wide cell, and re-append `[2, 0]`.
						if had_spacer {
							out.truncate(out.len() - 2);
						}
						out[tag_pos] |= 0b100;
						let elen_n = write_varint(extra.len() as u64, &mut var_buf);
						out.extend_from_slice(&var_buf[..elen_n]);
						out.extend_from_slice(extra);
						if had_spacer {
							out.extend_from_slice(&[2, 0]);
						}
						last_tag_pos = None;
						continue;
					}
					let chunk_len = rest_s
						.iter()
						.position(|&b| b >= EXTRA_SHORT_MIN)
						.unwrap_or(rest_s.len());
					let text = std::str::from_utf8(s.take(chunk_len)?).map_err(|_| Corrupt)?;
					for ch in text.chars() {
						let cp = u32::from(ch);
						let tag_pos = out.len();
						if char_width(ch) == 2 {
							if 2 > len - emitted {
								return Err(Corrupt);
							}
							emitted += 2;
							out.push(1);
							let n = write_varint(u64::from(cp), &mut var_buf);
							out.extend_from_slice(&var_buf[..n]);
							out.extend_from_slice(&[2, 0]);
							last_tag_pos = Some((tag_pos, true));
						} else {
							if emitted >= len {
								return Err(Corrupt);
							}
							emitted += 1;
							out.push(0);
							let n = write_varint(u64::from(cp), &mut var_buf);
							out.extend_from_slice(&var_buf[..n]);
							last_tag_pos = Some((tag_pos, false));
						}
					}
				}
				if emitted != len {
					return Err(Corrupt);
				}
				copied_up_to = r.at;
				wire_matches_live = true;
				wire_pen_is_default = live_pen_buf[..live_pen_len] == DEFAULT_PEN_BYTES[..];
				continue;
			}
			if seg & SEG_WIDE_UTF8 != 0 {
				let utf8 = r.bytes()?;
				let text = std::str::from_utf8(utf8).map_err(|_| Corrupt)?;
				if text.chars().count() * 2 != len {
					return Err(Corrupt);
				}
				flush(out, &mut copied_up_to, seg_pos);
				let mut wire_flags = (seg & !(SEG_WIDE_UTF8 | SEG_PEN | SEG_PEN_DELTA | SEG_PEN_RESET))
					| if need_pen { SEG_PEN } else { 0 };
				if dropping_link {
					wire_flags &= !SEG_LINK;
				}
				out.push(wire_flags);
				if need_pen {
					out.extend_from_slice(&live_pen_buf[..live_pen_len]);
				}
				let lm_start = if dropping_link {
					after_link
				} else {
					link_mark_start
				};
				out.extend_from_slice(&live[lm_start..link_mark_end]);
				if len < 128 {
					out.push(len as u8);
				} else {
					let mut len_buf = [0u8; 10];
					let n = write_varint(len as u64, &mut len_buf);
					out.extend_from_slice(&len_buf[..n]);
				}
				// At most 6 bytes per wide pair (`[1, 3-byte varint, 2, 0]`),
				// i.e. 3 bytes per cell (`len` cells = `len / 2` pairs).
				out.reserve(len.checked_mul(3).ok_or(Corrupt)?);
				let mut cur = out.len();
				let dst = out.as_mut_ptr();
				// SAFETY: `text` has exactly `len / 2` characters (checked
				// above), each writing at most 6 bytes, and `out` has reserved
				// `len * 3` bytes (without wrapping) past `cur`.
				unsafe {
					for ch in text.chars() {
						let cp = u32::from(ch);
						*dst.add(cur) = 1;
						if cp >= 0x4000 {
							*dst.add(cur + 1) = (cp as u8 & 0x7f) | 0x80;
							*dst.add(cur + 2) = ((cp >> 7) as u8 & 0x7f) | 0x80;
							*dst.add(cur + 3) = (cp >> 14) as u8;
							*dst.add(cur + 4) = 2;
							*dst.add(cur + 5) = 0;
							cur += 6;
						} else if cp >= 0x80 {
							*dst.add(cur + 1) = (cp as u8 & 0x7f) | 0x80;
							*dst.add(cur + 2) = (cp >> 7) as u8;
							*dst.add(cur + 3) = 2;
							*dst.add(cur + 4) = 0;
							cur += 5;
						} else {
							*dst.add(cur + 1) = cp as u8;
							*dst.add(cur + 2) = 2;
							*dst.add(cur + 3) = 0;
							cur += 4;
						}
					}
					out.set_len(cur);
				}
				copied_up_to = r.at;
				wire_matches_live = true;
				wire_pen_is_default = live_pen_buf[..live_pen_len] == DEFAULT_PEN_BYTES[..];
				continue;
			}

			if seg & SEG_PLAIN != 0 {
				let _ = r.bytes()?;
			} else {
				for _ in 0..len {
					let tag = r.u8()?;
					let _ = r.u32()?;
					if tag != 3 {
						if tag & 0b100 != 0 {
							let _ = r.bytes()?;
						}
						if tag & 0b1000 != 0 {
							let _ = r.u32()?;
						}
					}
				}
			}

			if dropping_link || has_live_pen || (need_pen && seg & SEG_PEN == 0) {
				flush(out, &mut copied_up_to, seg_pos);
				let mut wire_flags = seg & !(SEG_PEN_DELTA | SEG_PEN_RESET);
				if need_pen {
					wire_flags |= SEG_PEN;
				}
				if dropping_link {
					wire_flags &= !SEG_LINK;
				}
				out.push(wire_flags);
				if need_pen {
					out.extend_from_slice(&live_pen_buf[..live_pen_len]);
				} else {
					out.extend_from_slice(&live[after_seg..pen_end]);
				}
				copied_up_to = if dropping_link { after_link } else { pen_end };
			}
			wire_matches_live = true;
			wire_pen_is_default = live_pen_buf[..live_pen_len] == DEFAULT_PEN_BYTES[..];
		}
	}
	flush(out, &mut copied_up_to, live.len());
	Ok(())
}

#[cfg(test)]
pub(crate) fn live_to_wire(live: &[u8], out: &mut Vec<u8>) -> Result<(), Corrupt> {
	live_to_wire_ex(live, Codec::Live, out, false)
}

/// Packs `lines` into `w` in the standard snapshot wire format (uncompressed).
pub(crate) fn encode_lines<'a>(w: &mut Writer, lines: impl IntoIterator<Item = &'a Line>) {
	for line in lines {
		let _ = w.line(line, false);
	}
}

/// Packs `lines` into `w` in the compact in-memory live format, returning
/// `true` when any line emitted live-only `SEG_BLANK` or `SEG_WIDE_UTF8`
/// segments (`false` means the bytes are already standard snapshot wire bytes).
pub(crate) fn encode_live<'a>(w: &mut Writer, lines: impl IntoIterator<Item = &'a Line>) -> bool {
	let mut used_live = false;
	for line in lines {
		used_live |= w.line(line, true);
	}
	used_live
}

/// The lines [`encode_lines`] packed.
pub(crate) fn decode_lines(raw: &[u8]) -> Result<Vec<Line>, Corrupt> {
	let mut r = Reader::new(raw);
	let mut lines = Vec::new();
	while !r.done() {
		lines.push(r.line_with(false)?);
	}
	Ok(lines)
}

/// [`decode_lines`] for bytes from outside (a snapshot's page, tail or grid),
/// refusing more than any real one holds.
pub(crate) fn decode_untrusted(raw: &[u8]) -> Result<Vec<Line>, Corrupt> {
	if raw.len() > MAX_UNPACKED {
		return Err(Corrupt);
	}
	let mut r = Reader::new(raw);
	let mut lines = Vec::new();
	while !r.done() {
		if lines.len() == MAX_UNPACKED_LINES {
			return Err(Corrupt);
		}
		lines.push(r.line()?);
	}
	Ok(lines)
}

/// The lines [`encode_live`] packed.
pub(crate) fn decode_live(raw: &[u8]) -> Result<Vec<Line>, Corrupt> {
	let mut r = Reader::new(raw);
	let mut lines = Vec::new();
	while !r.done() {
		lines.push(r.line_with(true)?);
	}
	Ok(lines)
}

/// Outcome of [`remap_live_links_into`].
pub(crate) struct RemappedLinks {
	/// Whether any link id changed (if `true`, `out` holds the rewritten bytes).
	pub(crate) changed:   bool,
	/// Whether any segment in the page still carries a non-zero link id.
	pub(crate) has_links: bool,
}

/// Remaps OSC 8 hyperlink ids inside a [`Codec::Live`] or [`Codec::Wire`]
/// packed page without decoding its lines into `Vec<Cell>`, writing rewritten
/// bytes into `out` (reusing its allocation across pages) only when at least
/// one link id changes.
///
/// Calls `remap(old_id)` for each non-zero segment hyperlink id in visit order
/// (oldest line first, left to right).
pub(crate) fn remap_live_links_into(
	packed: &[u8],
	out: &mut Vec<u8>,
	remap: &mut impl FnMut(u32) -> u32,
) -> Result<RemappedLinks, Corrupt> {
	let mut r = Reader::new(packed);
	let mut changed = false;
	let mut copied_up_to = 0usize;
	let mut any_link = false;

	while !r.done() {
		let flags = r.u8()?;
		if flags & LINE_SURFACE != 0 {
			let _ = r.u32()?;
		}
		if flags & LINE_BAR != 0 {
			let _ = r.bytes()?;
		}
		let count = r.size()?;
		let mut cells = 0usize;
		while cells < count {
			let seg_pos = r.at;
			let seg = r.u8()?;
			if seg == SEG_BLANK {
				let len = r.size()?;
				if len == 0 || len > count - cells {
					return Err(Corrupt);
				}
				cells += len;
				continue;
			}
			let pen_start = r.at;
			if seg & SEG_PEN_RESET != 0 {
				// Zero payload bytes.
			} else if seg & SEG_PEN_DELTA != 0 {
				skip_pen_delta(&mut r)?;
			} else if seg & SEG_PEN != 0 {
				let _ = r.take(2)?;
				for _ in 0..3 {
					match r.u8()? {
						0 => {},
						1 => {
							let _ = r.u8()?;
						},
						2 => {
							let _ = r.take(3)?;
						},
						_ => return Err(Corrupt),
					}
				}
			}
			let pen_end = r.at;
			if seg & SEG_LINK != 0 {
				let old = r.u32()?;
				let link_end = r.at;
				let new = if old != 0 { remap(old) } else { 0 };
				any_link |= new != 0;
				if new != old {
					if !changed {
						out.clear();
						if out.capacity() < packed.len() {
							out.reserve(packed.len() - out.capacity());
						}
						changed = true;
					}
					out.extend_from_slice(&packed[copied_up_to..seg_pos]);
					let new_seg = if new == 0 { seg & !SEG_LINK } else { seg };
					out.push(new_seg);
					out.extend_from_slice(&packed[pen_start..pen_end]);
					if new != 0 {
						let mut tmp = [0u8; 10];
						let n = write_varint(u64::from(new), &mut tmp);
						out.extend_from_slice(&tmp[..n]);
					}
					copied_up_to = link_end;
				}
			}
			if seg & SEG_MARK != 0 {
				let _ = r.u8()?;
			}
			let len = r.size()?;
			if len == 0 || len > count - cells {
				return Err(Corrupt);
			}
			cells += len;
			if seg & (SEG_PLAIN | SEG_WIDE_UTF8) != 0 {
				let _ = r.bytes()?;
			} else {
				for _ in 0..len {
					let tag = r.u8()?;
					let _ = r.u32()?;
					if tag != 3 {
						if tag & 0b100 != 0 {
							let _ = r.bytes()?;
						}
						if tag & 0b1000 != 0 {
							let _ = r.u32()?;
						}
					}
				}
			}
		}
	}

	if changed {
		out.extend_from_slice(&packed[copied_up_to..]);
	}
	Ok(RemappedLinks { changed, has_links: any_link })
}

#[cfg(test)]
struct TestRemappedLinks {
	bytes:     Option<Box<[u8]>>,
	has_links: bool,
}

#[cfg(test)]
fn remap_live_links(
	packed: &[u8],
	remap: &mut impl FnMut(u32) -> u32,
) -> Result<TestRemappedLinks, Corrupt> {
	let mut out = Vec::new();
	let res = remap_live_links_into(packed, &mut out, remap)?;
	Ok(TestRemappedLinks {
		bytes:     res.changed.then(|| out.into_boxed_slice()),
		has_links: res.has_links,
	})
}

/// Packs `lines` and deflates them (a snapshot page).
pub(crate) fn pack_lines<'a>(lines: impl IntoIterator<Item = &'a Line>) -> Box<[u8]> {
	let mut w = Writer::default();
	encode_lines(&mut w, lines);
	Codec::Deflate.compress(&w.0)
}

/// The lines [`pack_lines`] packed.
pub(crate) fn unpack_lines(packed: &[u8]) -> Result<Vec<Line>, Corrupt> {
	decode_untrusted(&Codec::Deflate.decompress(packed)?)
}

/// The exit statuses `lines`' prompt bars keep, each with its line's index:
/// what packing the lines leaves out (see the module docs).
pub(crate) fn bar_statuses<'a>(lines: impl IntoIterator<Item = &'a Line>) -> Vec<pb::BarStatus> {
	(0u32..)
		.zip(lines)
		.filter_map(|(line, l)| Some(pb::BarStatus { line, status: l.bar.as_ref()?.status()? }))
		.collect()
}

/// Gives `lines`' prompt bars back the exit statuses [`bar_statuses`] took.
///
/// # Errors
/// When a status names a line past `lines` or one without a prompt bar.
pub(crate) fn set_bar_statuses(
	lines: &mut [Line],
	statuses: impl IntoIterator<Item = (usize, i32)>,
) -> Result<(), Corrupt> {
	for (at, status) in statuses {
		let bar = lines
			.get_mut(at)
			.and_then(|l| l.bar.as_mut())
			.ok_or(Corrupt)?;
		bar.set_status(status);
	}
	Ok(())
}

/// The `(line, status)` pairs of `statuses` (a snapshot's), for
/// [`set_bar_statuses`].
pub(crate) fn status_pairs(statuses: &[pb::BarStatus]) -> impl Iterator<Item = (usize, i32)> {
	statuses
		.iter()
		.map(|s| (usize::try_from(s.line).unwrap_or(usize::MAX), s.status))
}

#[cfg(test)]
mod tests {
	use std::{fmt::Write as _, num::NonZeroU8};

	use super::*;
	use crate::{
		Config, Screen,
		screen::{
			packer::{Packed, PageSlab},
			scrollback::{PAGE, Scrollback},
		},
	};

	#[test]
	fn lines_round_trip_with_styles_links_and_wide_text() {
		let mut s = Screen::new(30, 3);
		s.feed(
			"\x1b[1;4:3;38;2;1;2;3;48;5;200mhot\x1b[m \x1b]8;;https://x.io\x1b\\link\x1b]8;;\x1b\\ \
			 漢字 e\u{301}\r\n"
				.as_bytes(),
		);
		s.feed(b"\x1b[44m\x1b[K\x1b[m");
		let lines = s.grid.iter().cloned().collect::<Vec<Line>>();
		let packed = pack_lines(&lines);
		assert_eq!(unpack_lines(&packed), Ok(lines.clone()));
		let mut w = Writer::default();
		encode_live(&mut w, &lines);
		assert_eq!(decode_live(&w.0), Ok(lines));
	}

	#[test]
	fn snapshot_lines_that_inflate_without_bound_are_corrupt() {
		// Two zero bytes are one empty line.
		let tail = |bytes: usize| unpack_lines(&Codec::Deflate.compress(&vec![0; bytes]));
		assert_eq!(tail(2 * MAX_UNPACKED_LINES).map(|lines| lines.len()), Ok(MAX_UNPACKED_LINES));
		assert_eq!(tail(2 * (MAX_UNPACKED_LINES + 1)), Err(Corrupt));
		let bomb = Codec::Deflate.compress(&vec![0; MAX_UNPACKED + 1]);
		assert_eq!(Codec::Deflate.decompress(&bomb), Err(Corrupt));
	}

	#[test]
	fn an_overflowing_segment_varint_is_corrupt() {
		// A length of 2^64 + 1 must not truncate to one cell.
		let raw = [0, 1, SEG_PLAIN, 0x81, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 2, 1, b'a'];
		assert_eq!(decode_lines(&raw), Err(Corrupt));
	}

	#[test]
	fn a_segment_past_the_end_of_its_line_is_corrupt() {
		for seg in [SEG_BLANK, SEG_PLAIN] {
			// One cell too many, and a length that wraps the cells read so far.
			for len in [2, usize::MAX] {
				let mut w = Writer::default();
				w.u8(0);
				w.size(2);
				w.u8(SEG_PLAIN);
				w.size(1);
				w.str("a");
				w.u8(seg);
				w.size(len);
				if seg == SEG_PLAIN {
					w.str("bc");
				}
				// A wrapped cell count could otherwise accept this complete suffix.
				w.u8(SEG_PLAIN);
				w.size(2);
				w.str("cd");
				assert_eq!(decode_live(&w.0), Err(Corrupt), "segment {seg:#x} of {len}");
				assert_eq!(live_to_wire(&w.0, &mut Vec::new()), Err(Corrupt));
				assert!(remap_live_links(&w.0, &mut |id| id).is_err());
				if seg == SEG_PLAIN {
					assert_eq!(decode_lines(&w.0), Err(Corrupt));
				}
			}
		}
	}

	#[cfg(native)]
	#[test]
	fn compress_fast_lz4_round_trips_edge_sizes_and_repetitive_data() {
		let mut out = Vec::new();
		let mut table = [0u16; 4096];
		let mut large = None;
		let mut decoded = Vec::new();

		let cases: Vec<Vec<u8>> = vec![
			Vec::new(),
			vec![b'a'],
			b"short input!".to_vec(),
			vec![b'x'; 256],
			b"2026-12-23T08:00:00Z INFO worker::pipeline status=ok\n".repeat(300),
			b"prefix-pattern-repeat-0123456789\n".repeat(2500),
		];
		for raw in cases {
			let compressed = compress_fast_lz4_into(&raw, &mut out, &mut table, &mut large)
				.expect("fast lz4 compresses");
			decompress_live_lz4_into(compressed, &mut decoded).expect("lz4_flex decodes");
			assert_eq!(decoded, raw);
		}
		// Regression: a match whose first 8-byte diff lands within 8 bytes of
		// `match_limit` (where `ip + 8 > match_limit` after advancing `ip` but
		// not `ref_pos`) must NOT fall through to the byte-tail loop.
		let mut tail_match = b"0123456789abcdef_match_prefix_".to_vec();
		tail_match.extend_from_slice(b"UNIQUE_DIFF_XXXX");
		tail_match.extend_from_slice(b"0123456789abcdef_match_prefix_");
		tail_match.extend_from_slice(b"YYYYZZZZ!"); // mismatch within 8 B of match_limit
		let compressed = compress_fast_lz4_into(&tail_match, &mut out, &mut table, &mut large)
			.expect("tail_match compresses");
		decompress_live_lz4_into(compressed, &mut decoded).expect("tail_match decodes");
		assert_eq!(decoded, tail_match);

		// Deterministic pseudo-random fuzz across sizes/patterns (including
		// near-tail matches at every alignment mod 8) verifying exact round-trip.
		let mut seed = 0x9e37_79b9_7f4a_7c15u64;
		let mut next = || {
			seed ^= seed << 13;
			seed ^= seed >> 7;
			seed ^= seed << 17;
			seed
		};
		for case in 0..200 {
			let n = (next() as usize) % 5000 + 16;
			let mut raw = Vec::with_capacity(n);
			let motif_len = (next() as usize % 24) + 4;
			let motif: Vec<u8> = (0..motif_len).map(|_| (next() & 0xff) as u8).collect();
			while raw.len() < n {
				if (next() & 3) == 0 {
					let take = motif_len.min(n - raw.len());
					raw.extend_from_slice(&motif[..take]);
				} else {
					raw.push((next() & 0xff) as u8);
				}
			}
			// Mutate a byte near the end to exercise tail match mismatches at
			// every offset relative to `match_limit`.
			let tail_off = n.saturating_sub(6 + (case % 16));
			raw[tail_off] ^= 0x55;
			if let Some(compressed) = compress_fast_lz4_into(&raw, &mut out, &mut table, &mut large) {
				decompress_live_lz4_into(compressed, &mut decoded).expect("fuzz block decodes");
				assert_eq!(decoded, raw);
			}
		}

		// High-entropy >= 8 KiB input may either bail out early (`None`) or
		// produce a valid decodable LZ4 block.
		let noisy: Vec<u8> = (0..=u16::MAX)
			.map(|i| (i.wrapping_mul(31) ^ (i >> 5)) as u8)
			.collect();
		if let Some(compressed) = compress_fast_lz4_into(&noisy, &mut out, &mut table, &mut large) {
			decompress_live_lz4_into(compressed, &mut decoded).expect("lz4_flex decodes");
			assert_eq!(decoded, noisy);
		}
	}

	#[test]
	fn live_to_wire_ex_strip_links_matches_unlinked_encode_lines() {
		let mut s = Screen::new(40, 4);
		s.feed(
			"\x1b]8;;https://a.test\x1b\\\x1b[31mred\x1b]8;;\x1b\\ plain \x1b]8;;https://b.test\x1b\\漢字\x1b]8;;\x1b\\\r\n"
				.as_bytes(),
		);
		let lines: Vec<Line> = s.grid.iter().cloned().collect();
		let mut live = Writer::default();
		encode_live(&mut live, &lines);

		let mut stripped = Vec::new();
		live_to_wire_ex(&live.0, Codec::Live, &mut stripped, true).expect("transcodes");
		let decoded = decode_lines(&stripped).expect("decodes");
		assert!(
			decoded
				.iter()
				.all(|l| !l.has_links() && l.cells().iter().all(|c| c.link() == 0))
		);
		for (got, orig) in decoded.iter().zip(&lines) {
			assert_eq!(got.cells().len(), orig.cells().len());
			for (g, o) in got.cells().iter().zip(orig.cells()) {
				assert_eq!(g.ch(), o.ch());
				assert_eq!(g.style(), o.style());
				assert_eq!(g.width(), o.width());
				assert_eq!(g.link(), 0);
			}
		}
	}

	#[test]
	fn live_encoding_round_trips_long_runs_blanks_wide_pairs_and_link_remaps() {
		let mut s = Screen::new(150, 4);
		// A >128-cell plain run exercises multi-byte segment header patching,
		// while bare `\n` produces leading blanks (`SEG_BLANK`) and CJK/emoji
		// produce `SEG_WIDE_UTF8`.
		let long_ascii = "a".repeat(140);
		s.feed(long_ascii.as_bytes());
		s.feed(b"\r\n");
		s.feed(
			"prefix\n\x1b]8;;https://one.test\x1b\\\x1b[32m漢字🦀\x1b]8;;https://two.test\x1b\\ok\x1b]8;;\x1b\\ e\u{301}"
				.as_bytes(),
		);
		let lines: Vec<Line> = s.grid.iter().cloned().collect();
		let mut w = Writer::default();
		encode_live(&mut w, &lines);
		assert_eq!(decode_live(&w.0), Ok(lines.clone()));

		// Identity remap returns None (no reallocation) and preserves has_links.
		let identity = remap_live_links(&w.0, &mut |id| id).expect("valid");
		assert!(identity.bytes.is_none());
		assert!(identity.has_links);

		// Remapping link 1 -> 5 and clearing link 2 -> 0 matches cell-level
		// edits.
		let changed = remap_live_links(&w.0, &mut |id| if id == 1 { 5 } else { 0 }).expect("valid");
		assert!(changed.has_links);
		let remapped = decode_live(&changed.bytes.expect("changed")).expect("valid");
		let mut expected = lines;
		for line in &mut expected {
			for cell in line.cells_mut() {
				let next = match cell.link() {
					1 => 5,
					_ => 0,
				};
				cell.set_link(next);
			}
		}
		assert_eq!(remapped, expected);

		// Clearing every link reports has_links == false.
		let cleared = remap_live_links(&w.0, &mut |_| 0).expect("valid");
		assert!(!cleared.has_links);
		let cleared_lines = decode_live(&cleared.bytes.expect("changed")).expect("valid");
		assert!(
			cleared_lines
				.iter()
				.all(|l| !l.has_links() && l.cells().iter().all(|c| c.link() == 0))
		);
	}

	#[test]
	fn live_to_wire_and_live_lz4_round_trip_without_materializing_lines() {
		let mut s = Screen::new(150, 5);
		let long_ascii = "x".repeat(135);
		s.feed(long_ascii.as_bytes());
		s.feed(b"\r\n");
		s.feed(
			"pre\n\x1b]8;;https://wide.test\x1b\\\x1b[1;38;2;9;8;7m漢字🦀\x1b[m plain e\u{301}\r\n"
				.as_bytes(),
		);
		s.feed(b"\x1b[44mstyled\x1b[m");
		let lines: Vec<Line> = s.grid.iter().cloned().collect();
		let mut w = Writer::default();
		encode_live(&mut w, &lines);

		let mut wire = Vec::new();
		live_to_wire(&w.0, &mut wire).expect("transcodes");
		assert_eq!(decode_lines(&wire), Ok(lines.clone()));

		// Also cover a synthetic mid-line `SEG_BLANK` between two styled
		// segments where the second inherits its pen from the first.
		let mut synthetic = Writer::default();
		synthetic.u8(0); // flags
		synthetic.size(4); // 4 cells
		// Cell 0: styled 'A'
		synthetic.u8(SEG_PLAIN | SEG_PEN);
		synthetic.pen_style(Style::new(&Pen { fg: Color::Indexed(1), ..Pen::default() }));
		synthetic.size(1);
		synthetic.bytes(b"A");
		// Cells 1..3: mid-line default blanks
		synthetic.u8(SEG_BLANK);
		synthetic.size(2);
		// Cell 3: inherits pen from cell 0
		synthetic.u8(SEG_PLAIN);
		synthetic.size(1);
		synthetic.bytes(b"B");
		let mut synthetic_wire = Vec::new();
		live_to_wire(&synthetic.0, &mut synthetic_wire).expect("mid-line blank transcodes");
		assert_eq!(decode_lines(&synthetic_wire), decode_live(&synthetic.0));

		// Codec::LiveLz4 round-trips via both `decode_packed` and scratch
		// decompression.
		let lz4 = Codec::LiveLz4.compress(&w.0);
		assert_eq!(decode_packed(Codec::LiveLz4, &lz4), Ok(lines.clone()));
		let mut scratch = Vec::new();
		decompress_live_lz4_into(&lz4, &mut scratch).expect("decompresses");
		assert_eq!(scratch, w.0);
	}

	#[test]
	fn live_only_segments_are_corrupt_in_wire_bytes() {
		let blank = [0, 1, SEG_BLANK, 1];
		let wide = [0, 2, SEG_WIDE_UTF8, 2, 1, b'A'];
		// The wide pair's bytes also parse as two cells stored one by one.
		let either = [0, 2, SEG_WIDE_UTF8, 2, 1, b'A', 2, 0];
		let mixed = [0, 1, SEG_MIXED_TEXT, 1, 1, b'A'];
		let reset = [0, 1, SEG_PLAIN | SEG_PEN_RESET, 1, 1, b'A'];
		let delta = [0, 1, SEG_PLAIN | SEG_PEN_DELTA, 0, 1, 1, b'A'];
		for raw in [&blank[..], &wide, &either, &mixed, &reset, &delta] {
			assert_eq!(decode_lines(raw), Err(Corrupt));
			for codec in
				[Codec::Wire, Codec::WireLz4, Codec::WireHuff, Codec::WireUtf8Bp, Codec::Deflate]
			{
				assert_eq!(live_to_wire_ex(raw, codec, &mut Vec::new(), true), Err(Corrupt));
			}
		}
		for raw in [&blank[..], &wide, &mixed, &reset] {
			let mut wire = Vec::new();
			live_to_wire(raw, &mut wire).expect("transcodes");
			assert_eq!(decode_lines(&wire), decode_live(raw));
		}
	}

	#[test]
	fn transcoding_refuses_wide_segments_whose_text_does_not_fill_them() {
		for seg in [SEG_WIDE_UTF8, SEG_MIXED_TEXT] {
			let segment = |len: usize, text: &str| {
				let mut w = Writer::default();
				w.u8(0);
				w.size(len);
				w.u8(seg);
				w.size(len);
				w.str(text);
				live_to_wire(&w.0, &mut Vec::new())
			};
			assert_eq!(segment(2, "漢"), Ok(()));
			// Three times the last length wraps to 2.
			for (len, text) in [(1, "漢"), (4, "漢"), (2, "漢字"), (usize::MAX / 3 + 1, "漢")] {
				assert_eq!(segment(len, text), Err(Corrupt), "{seg:#x}: {len} cells of {text}");
			}
		}
	}

	#[test]
	fn a_bars_exit_status_goes_beside_the_packed_lines() {
		let bar = |status: Option<i32>| {
			let mut bar = RowBar::new(
				Arc::new(PromptBar::from_json(r#"{"v":1}"#).expect("a bar")),
				BarState::Past,
			);
			if let Some(status) = status {
				bar.set_status(status);
			}
			let mut line = Line::from_cells(Vec::new());
			line.bar = Some(bar);
			line
		};
		let finished = [bar(Some(-2)), bar(None), bar(Some(130))];
		let unfinished = [bar(None), bar(None), bar(None)];
		// The packed lines are those of a build that knows no statuses.
		assert_eq!(pack_lines(&finished), pack_lines(&unfinished));
		let statuses = bar_statuses(&finished);
		assert_eq!(statuses, [pb::BarStatus { line: 0, status: -2 }, pb::BarStatus {
			line:   2,
			status: 130,
		}]);
		let mut lines = unpack_lines(&pack_lines(&finished)).expect("unpacks");
		set_bar_statuses(&mut lines, status_pairs(&statuses)).expect("bars to set");
		assert_eq!(lines, finished);
		let stray = [pb::BarStatus { line: 3, status: 1 }];
		assert_eq!(set_bar_statuses(&mut lines, status_pairs(&stray)), Err(Corrupt));
		let mut plain = vec![Line::from_cells(Vec::new())];
		assert_eq!(set_bar_statuses(&mut plain, [(0, 1)]), Err(Corrupt));
	}

	#[test]
	fn varints_and_signed_values_round_trip() {
		let mut w = Writer::default();
		for v in [0, 1, 127, 128, u64::MAX] {
			w.uint(v);
		}
		let mut r = Reader::new(&w.0);
		for v in [0, 1, 127, 128, u64::MAX] {
			assert_eq!(r.uint(), Ok(v));
		}
		assert!(r.done());
		assert_eq!(Reader::new(&[0x80]).uint(), Err(Corrupt));
		// Zigzag: 0, -1, 1, -2 are 0, 1, 2, 3.
		let mut r = Reader::new(&[0, 1, 2, 3]);
		for v in [0, -1, 1, -2] {
			assert_eq!(r.int(), Ok(v));
		}
		assert!(r.done());
	}

	#[test]
	fn entropy_codecs_and_delta_pens_round_trip_and_transcode() {
		// 1. Canonical 11-bit Huffman on high-entropy printable ASCII.
		let mut state = 0x9e37_79b9_7f4a_7c15u64;
		let mut ascii_lines = Vec::new();
		for _ in 0..16 {
			let mut line = Line::blank(80, Color::Default);
			for cell in line.cells_mut() {
				state = state
					.wrapping_mul(6_364_136_223_846_793_005)
					.wrapping_add(1);
				let ch = char::from(b'!' + ((state >> 32) % 94) as u8);
				*cell = Cell::text(ch, Style::DEFAULT, 0);
			}
			ascii_lines.push(line);
		}
		let mut w = Writer::default();
		let used_live = encode_live(&mut w, &ascii_lines);
		let base = if used_live { Codec::Live } else { Codec::Wire };
		let mut dst = Vec::new();
		let kind = compress_entropy_into(&w.0, w.0.len(), &mut dst).expect("huff shrinks ascii");
		assert_eq!(kind, EntropyKind::Huff);
		assert_eq!(decode_packed(base.as_entropy(kind), &dst), Ok(ascii_lines));

		// 2. UTF-8 codepoint bitpack on high-entropy CJK wide pairs.
		let mut utf8_lines = Vec::new();
		for _ in 0..8 {
			let mut line = Line::blank(80, Color::Default);
			let cells = line.cells_mut();
			let mut col = 0;
			while col + 2 <= cells.len() {
				state = state
					.wrapping_mul(6_364_136_223_846_793_005)
					.wrapping_add(1);
				let cp = 0x4e00 + ((state >> 32) as u32 % 0x5000);
				let ch = char::from_u32(cp).expect("cjk");
				let mut wide = Cell::text(ch, Style::DEFAULT, 0);
				wide.set_width(Width::Wide);
				let mut spacer = Cell::text('\0', Style::DEFAULT, 0);
				spacer.set_width(Width::Spacer);
				cells[col] = wide;
				cells[col + 1] = spacer;
				col += 2;
			}
			utf8_lines.push(line);
		}
		let mut w2 = Writer::default();
		let used_live2 = encode_live(&mut w2, &utf8_lines);
		let base2 = if used_live2 { Codec::Live } else { Codec::Wire };
		let kind2 = compress_entropy_into(&w2.0, w2.0.len(), &mut dst).expect("utf8bp shrinks cjk");
		assert_eq!(kind2, EntropyKind::Utf8Bp);
		assert_eq!(decode_packed(base2.as_entropy(kind2), &dst), Ok(utf8_lines));

		// 3. Delta + reset pens + SEG_MIXED_TEXT (narrow + wide+spacer + short
		// and long >10B continuation marks) + hyperlinks round-trip through
		// decode_live, remap_live_links_into, and live_to_wire_ex.
		let mut s = Screen::new(50, 3);
		s.feed(
			concat!(
				"\x1b[38;2;10;20;30;48;5;196;1;4:3;58;2;1;2;3m",
				"A\u{301}\u{302}\u{303}\u{304}\u{305}\u{306}",
				"\x1b[22;39m\x1b]8;;https://d.test\x1b\\a漢\u{1f600}\u{200d}\u{1f600}b\x1b]8;;\x1b\\",
				"\x1b[mplain\x1b[31mred\x1b[m\r\n",
			)
			.as_bytes(),
		);
		let lines: Vec<Line> = s.grid.iter().cloned().collect();
		assert!(
			lines[0]
				.extra_of(lines[0].cells()[0])
				.is_some_and(|e| e.len() > 10),
			"cell 0 must exercise EXTRA_LONG (>10 bytes)"
		);
		let mut live_w = Writer::default();
		assert!(encode_live(&mut live_w, &lines));
		assert!(live_w.0.contains(&EXTRA_LONG), "encoded live bytes must emit EXTRA_LONG");
		assert_eq!(decode_live(&live_w.0), Ok(lines.clone()));
		let mut wire = Vec::new();
		live_to_wire(&live_w.0, &mut wire).expect("transcodes");
		assert_eq!(decode_lines(&wire), Ok(lines));
		let remapped = remap_live_links(&live_w.0, &mut |id| id + 7).expect("remaps");
		assert!(remapped.has_links);
		let decoded_remapped = decode_live(&remapped.bytes.expect("changed")).expect("decodes");
		assert!(decoded_remapped[0].cells().iter().any(|c| c.link() == 8));
	}

	#[test]
	fn every_codec_reads_back_bytes_with_fewer_than_two_symbols() {
		for raw in [&[0u8; 0][..], &[0], &[7; 200]] {
			for codec in [
				Codec::Wire,
				Codec::WireLz4,
				Codec::WireHuff,
				Codec::WireUtf8Bp,
				Codec::Live,
				Codec::LiveLz4,
				Codec::LiveHuff,
				Codec::LiveUtf8Bp,
				Codec::Deflate,
			] {
				let packed = codec.compress(raw);
				assert_eq!(codec.decompress(&packed).as_deref(), Ok(raw), "{codec:?}");
			}
		}
	}

	/// The random numbers of one fuzz case (xorshift).
	struct Rng(u64);

	impl Rng {
		fn new(seed: u64) -> Self {
			// An odd multiplier: only 0, which xorshift never leaves, maps to 0.
			Self((seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15))
		}

		/// A number in `0..n`.
		fn below(&mut self, n: usize) -> usize {
			self.0 ^= self.0 << 13;
			self.0 ^= self.0 >> 7;
			self.0 ^= self.0 << 17;
			(self.0 >> 16) as usize % n
		}

		fn one_in(&mut self, n: usize) -> bool {
			self.below(n) == 0
		}

		fn pick<T: Copy>(&mut self, from: &[T]) -> T {
			from[self.below(from.len())]
		}

		/// `count` characters among the `span` code points from `first` on.
		fn text(&mut self, first: u32, span: usize, count: usize) -> String {
			(0..count)
				.filter_map(|_| char::from_u32(first + self.below(span) as u32))
				.collect()
		}
	}

	/// Appends what a program may print next on a screen of `cols` columns:
	/// text of some kind, or a sequence changing how or where it prints.
	fn print_something(rng: &mut Rng, cols: usize, out: &mut String) {
		let count = rng.below(cols) + 1;
		match rng.below(20) {
			0..=2 => out.push_str(&rng.text(0x20, 95, count)),
			3 => {
				let ch = rng.pick(&['=', ' ', '─', 'é', '漢']);
				out.extend(std::iter::repeat_n(ch, 2 * count));
			},
			4 => {
				// A row filled to its last column.
				out.push('\r');
				out.push_str(&rng.text(0x21, 94, cols));
			},
			5 => out.push_str(&rng.text(0x4e00, 0x5000, count)),
			6 => {
				let (first, span) =
					rng.pick(&[(0xac00, 11_172), (0x3041, 86), (0xc0, 0x100), (0x10300, 0x20)]);
				out.push_str(&rng.text(first, span, count));
			},
			7 => {
				out.push(rng.pick(&['e', '漢', '🦀', ' ']));
				let marks = rng.below(12) + 1;
				out.push_str(&rng.text(0x300, 0x70, marks));
			},
			8 => out.push_str(rng.pick(&[
				"👨\u{200d}👩\u{200d}👧\u{200d}👦",
				"🏳\u{fe0f}\u{200d}🌈",
				"👍🏽",
				"🇫🇷",
				"क्\u{200d}षि",
				"\u{1112}\u{1161}\u{11ab}",
			])),
			9 => out.push_str(rng.pick(&[
				"☺\u{fe0f}",
				"❤\u{fe0f}",
				"#\u{fe0f}\u{20e3}",
				"😀\u{fe0e}",
				"⌚\u{fe0e}",
				"☺\u{fe0e}",
			])),
			10 => {
				let (scale, width) = (rng.below(3) + 1, rng.below(4));
				let (n, d) = (rng.below(3), rng.below(4));
				let text = rng.pick(&["Hi", "漢", "e\u{301}", "some more text"]);
				let _ = write!(out, "\x1b]66;s={scale}:w={width}:n={n}:d={d};{text}\x07");
			},
			11 | 12 => {
				if rng.one_in(3) {
					out.push_str("\x1b]8;;\x1b\\");
				} else {
					let (id, url) = (rng.below(3), rng.below(200));
					let _ = write!(out, "\x1b]8;id={id};https://x.test/{url}\x1b\\");
				}
			},
			13 | 14 => {
				let (r, g, b) = (rng.below(256), rng.below(256), rng.below(256));
				let _ = match rng.below(7) {
					0 => write!(out, "\x1b[m"),
					1 => write!(out, "\x1b[3{}m", r % 8),
					2 => write!(out, "\x1b[48;5;{g}m"),
					3 => write!(out, "\x1b[38;2;{r};{g};{b}m"),
					4 => write!(out, "\x1b[4:{};58;2;{r};{g};{b}m", b % 6),
					5 => write!(out, "\x1b[{}m", rng.pick(&[1, 2, 3, 5, 7, 8, 9])),
					_ => write!(out, "\x1b[{}m", rng.pick(&[22, 23, 24, 27, 29, 39, 49, 59])),
				};
			},
			15 => {
				let tabs = rng.below(3) + 1;
				out.extend(std::iter::repeat_n('\t', tabs));
			},
			16 => {
				let _ = match rng.below(7) {
					0 => write!(out, "\x1b[{};{count}H", rng.below(24) + 1),
					1 => write!(out, "\x1b[{count}X"),
					2 => write!(out, "\x1b[{count}P"),
					3 => write!(out, "\x1b[{count}@"),
					4 => write!(out, "\x1b[K"),
					5 => write!(out, "\x1b[1K"),
					// Down without going back to the first column.
					_ => writeln!(out),
				};
			},
			_ => out.push_str("\r\n"),
		}
	}

	/// The rows of a `cols`×`rows` screen a program printed `output` on, with
	/// what shell integration, surfaces and markers add to some.
	fn screen_rows(rng: &mut Rng, cols: usize, rows: usize, output: &str) -> Vec<Line> {
		let config = Config {
			output_tab_width: NonZeroU8::new(8).filter(|_| rng.one_in(2)),
			..Config::default()
		};
		let mut screen = Screen::with_config(cols as u16, rows as u16, config);
		screen.feed(output.as_bytes());
		let mut lines: Vec<Line> = screen.grid.iter().cloned().collect();
		for line in &mut lines {
			if rng.one_in(2) {
				// As the scrollback takes it.
				line.truncate(line.content_len());
			}
			if rng.one_in(4) {
				line.prompt = rng.pick(&[Prompt::Start, Prompt::Secondary, Prompt::Output]);
			}
			if rng.one_in(8) {
				line.surface = SurfaceId::new(rng.below(100_000) as u32 + 1);
			}
			if rng.one_in(8) {
				let bar = PromptBar::from_json(r#"{"v":1}"#).expect("a bar");
				let state = rng.pick(&[BarState::Live, BarState::Past, BarState::Collapsed]);
				line.bar = Some(RowBar::new(Arc::new(bar), state));
			}
			if rng.one_in(4) {
				let mark = rng.below(4) as u8;
				let cells = line.cells_mut();
				let from = rng.below(cells.len() + 1);
				let count = rng.below(cells.len() - from + 1);
				for cell in &mut cells[from..from + count] {
					cell.set_mark(mark);
				}
			}
		}
		lines
	}

	/// A row in the buffer of another whose cells are still in it, as rows
	/// scrolling in are: what it reads as is known from its blank bounds only.
	fn recycled_row(rng: &mut Rng, cols: usize) -> Line {
		let (cells, dirty) = Line::blank(cols, Color::Indexed(3)).into_buffer();
		let mut line = Line::from_buffer(cells, dirty);
		if !rng.one_in(4) {
			let from = rng.below(cols);
			let count = rng.below(cols - from) + 1;
			line.write_ascii(from, rng.text(0x21, 94, count).as_bytes(), Style::DEFAULT, 0);
		}
		line
	}

	/// The rows of case `seed`: a few of any width and content, or now and then
	/// a full page of text that hardly compresses, or several pages.
	fn fuzz_rows(rng: &mut Rng, seed: u64) -> Vec<Line> {
		if seed.is_multiple_of(64) {
			// Four-byte characters take the page past the 64 KiB up to which the
			// packer's own LZ4 encoder goes.
			let kinds = [(0x10300, 0x20), (0x21, 94), (0x4e00, 0x5000), (0x1f300, 0x200)];
			let (first, span) = kinds[(seed / 64) as usize % kinds.len()];
			let output = rng.text(first, span, 150 * PAGE);
			return screen_rows(rng, 150, PAGE, &output);
		}
		let several_pages = seed % 64 == 1;
		let (cols, rows) = if several_pages {
			(rng.below(30) + 2, 3 * PAGE)
		} else {
			let widths = [1, 2, 3, 8, 20, 40, 80, 127, 128, 129, 200, 300];
			(rng.pick(&widths), rng.below(10) + 1)
		};
		let mut output = String::new();
		for _ in 0..4 * rows {
			print_something(rng, cols, &mut output);
		}
		let mut lines = screen_rows(rng, cols, rows, &output);
		for _ in 0..rng.below(3) {
			lines.push(recycled_row(rng, cols));
		}
		if rng.one_in(4) {
			lines.push(Line::from_cells(Vec::new()));
		}
		lines
	}

	/// Another id for link `old`, or 0 to drop it; `salt` picks the mapping.
	/// New ids take up to three varint bytes.
	const fn new_link(old: u32, salt: u32) -> u32 {
		match (old + salt) % 4 {
			0 => 0,
			1 => old,
			2 => old % 100 + 1,
			_ => 40_000 + old % 1000,
		}
	}

	/// `rows` with every link changed to what `new` gives for it, cell by cell.
	fn relinked(rows: &[Line], new: impl Fn(u32) -> u32) -> Vec<Line> {
		let mut rows = rows.to_vec();
		for cell in rows
			.iter_mut()
			.flat_map(|row| row.cells_mut().iter_mut())
			.filter(|cell| cell.link() != 0)
		{
			cell.set_link(new(cell.link()));
		}
		rows
	}

	fn any_link(rows: &[Line]) -> bool {
		rows
			.iter()
			.flat_map(Line::cells)
			.any(|cell| cell.link() != 0)
	}

	/// Checks that `got` are the rows `want`, naming the first that is not.
	#[track_caller]
	fn assert_rows(got: Result<Vec<Line>, Corrupt>, want: &[Line], what: &str) {
		let Ok(got) = got else {
			panic!("{what}: corrupt")
		};
		assert_eq!(got.len(), want.len(), "{what}: number of rows");
		for (at, (got, want)) in got.iter().zip(want).enumerate() {
			assert!(got == want, "{what}: row {at} is {got:?}, not {want:?}");
			assert!(
				got.has_links() || !any_link(std::slice::from_ref(want)),
				"{what}: row {at} denies its links"
			);
		}
	}

	/// Stores `raw`, `rows` in the uncompressed format `base`, with every codec
	/// for that format, whatever the packer would choose, and reads it back.
	fn check_codecs(raw: &[u8], base: Codec, rows: &[Line]) {
		let mut slab = PageSlab::default();
		// Not empty: the packer reuses its buffers.
		let mut out = vec![0xaa; 64];
		for codec in [
			base,
			base.as_lz4(),
			base.as_entropy(EntropyKind::Huff),
			base.as_entropy(EntropyKind::Utf8Bp),
		] {
			let packed = codec.compress(raw);
			assert_eq!(codec.decompress_into(&packed, &mut out), Ok(()), "{codec:?}");
			assert!(out == raw, "{codec:?} changed the bytes");
			assert_rows(decode_packed(codec, &packed), rows, &format!("{codec:?}"));

			let (packed, stored) = Packed::repack_live_in(raw, codec, &mut slab).shared();
			assert_eq!(stored.is_wire(), base.is_wire(), "{codec:?} repacked as {stored:?}");
			assert_eq!(stored.decompress_into(&packed, &mut out), Ok(()), "{codec:?} repacked");
			assert!(out == raw, "{codec:?} repacked as {stored:?} changed the bytes");
		}
		#[cfg(native)]
		if let Some(packed) = compress_fast_lz4_into(raw, &mut out, &mut [0; 4096], &mut None) {
			assert_rows(decode_packed(base.as_lz4(), packed), rows, "the packer's LZ4");
		}
		if let Some(kind) = compress_entropy_into(raw, usize::MAX, &mut out) {
			assert_rows(
				decode_packed(base.as_entropy(kind), &out),
				rows,
				"the packer's entropy coder",
			);
		}
	}

	/// Takes `raw`, `rows` in the uncompressed format `base`, through all that
	/// is done to a packed page without unpacking it.
	fn check_format(mut raw: Vec<u8>, base: Codec, rows: &[Line], salt: u32) {
		check_codecs(&raw, base, rows);
		let mut out = Vec::new();
		assert_eq!(live_to_wire_ex(&raw, base, &mut out, true), Ok(()), "{base:?} stripped");
		assert_rows(
			decode_lines(&out),
			&relinked(rows, |_| 0),
			&format!("{base:?} stripped of its links"),
		);
		let mut rows = rows.to_vec();
		// Twice, for the ids the first pass gave out.
		for salt in [salt, salt + 1] {
			let want = relinked(&rows, |old| new_link(old, salt));
			let done = remap_live_links_into(&raw, &mut out, &mut |old| new_link(old, salt))
				.expect("a valid page");
			assert_eq!(done.changed, want != rows, "{base:?}: links changed");
			assert_eq!(done.has_links, any_link(&want), "{base:?}: links left");
			if done.changed {
				std::mem::swap(&mut raw, &mut out);
			}
			rows = want;
			assert_rows(decode_packed(base, &raw), &rows, &format!("{base:?} with new links"));
			out.clear();
			assert_eq!(live_to_wire_ex(&raw, base, &mut out, false), Ok(()), "{base:?} transcoded");
			assert_rows(decode_lines(&out), &rows, &format!("{base:?} with new links, transcoded"));
		}
	}

	/// Takes `rows` through every form a page has in memory and in snapshots.
	fn check_rows(rows: &[Line], salt: u32) {
		let (mut live, mut wire) = (Writer::default(), Writer::default());
		// The live encoding first: anything else reading a recycled row blanks
		// the cells another row left in it.
		let used_live = encode_live(&mut live, rows);
		encode_lines(&mut wire, rows);
		if !used_live {
			assert_rows(decode_lines(&live.0), rows, "live bytes said to be wire bytes");
		}
		let mut transcoded = Vec::new();
		assert_eq!(live_to_wire(&live.0, &mut transcoded), Ok(()));
		assert_rows(decode_lines(&transcoded), rows, "transcoded");
		transcoded.clear();
		assert_eq!(live_to_wire_ex(&wire.0, Codec::Wire, &mut transcoded, false), Ok(()));
		assert!(transcoded == wire.0, "transcoding changed wire bytes");

		check_format(live.0, Codec::Live, rows, salt);
		check_format(wire.0, Codec::Wire, rows, salt);

		assert_rows(unpack_lines(&pack_lines(rows)), rows, "a snapshot page");
		let page = Packed::here(rows.to_vec());
		assert_rows(page.decode_lines(), rows, "the packer's page");
		let saved = |strip| page.deflated(strip).expect("a valid page");
		assert_rows(unpack_lines(&saved(false)), rows, "the packer's page, saved");
		assert_rows(
			unpack_lines(&saved(true)),
			&relinked(rows, |_| 0),
			"the packer's page, saved without links",
		);
	}

	/// Takes `rows` through a scrollback: cut into pages, saved, restored and
	/// given new links.
	fn check_scrollback(rows: &[Line], salt: u32) {
		let mut history = Scrollback::new();
		for row in rows {
			history.push_back(row.clone());
		}
		let restored = Scrollback::restore(history.save()).expect("a valid snapshot");
		assert_rows(Ok(restored.into_lines().collect()), rows, "a restored scrollback");
		history.remap_links(|old| new_link(old, salt));
		assert_rows(
			Ok(history.into_lines().collect()),
			&relinked(rows, |old| new_link(old, salt)),
			"a scrollback with new links",
		);
	}

	/// Whatever a screen can hold comes back the same from every codec,
	/// transcoder and link rewriter. A failing case names its seed.
	#[test]
	fn random_rows_come_back_from_every_format_and_codec() {
		for seed in 0..256 {
			let case = std::panic::catch_unwind(|| {
				let mut rng = Rng::new(seed);
				let rows = fuzz_rows(&mut rng, seed);
				let salt = rng.below(4) as u32;
				check_rows(&rows, salt);
				if rows.len() > 2 * PAGE {
					check_scrollback(&rows, salt);
				}
			});
			assert!(case.is_ok(), "the rows of seed {seed} did not come back (see the panic above)");
		}
	}

	#[test]
	fn narrow_plain_utf8_runs_use_seg_plain_and_round_trip() {
		// Verify the `< 0x1100` narrow invariant against xutf.
		for cp in 0..0x1100u32 {
			if let Some(ch) = char::from_u32(cp) {
				assert_ne!(char_width(ch), 2, "U+{cp:04X} must not have width 2");
			}
		}

		// Narrow non-ASCII UTF-8 runs (2-byte Latin/Greek/Cyrillic, 3-byte
		// arrows/box drawing, 4-byte narrow SMP) should encode as `SEG_PLAIN`
		// rather than falling into `SEG_MIXED_TEXT`.
		let mut s = Screen::new(40, 2);
		s.feed("café привет αβγδε →←↑↓ ─│┌┐ 𐌀𐌁\r\n".as_bytes());
		let mut row = s.grid[0].clone();
		row.truncate(row.content_len());
		let mut w = Writer::default();
		let used_live = encode_live(&mut w, std::slice::from_ref(&row));
		assert!(
			!used_live,
			"plain narrow UTF-8 run with default style stays wire-compatible SEG_PLAIN"
		);
		assert_eq!(decode_live(&w.0), Ok(vec![row.clone()]));
		assert_eq!(decode_lines(&w.0), Ok(vec![row]));

		// Interleaved narrow UTF-8, combining marks, emoji ZWJ, regional
		// indicator flags, variation selectors and CJK wide chars round-trip
		// through every codec, transcoder and link rewriter.
		let mut mixed_screen = Screen::new(80, 2);
		mixed_screen.feed(
			concat!(
				"\x1b[32mé\x1b[33mж\x1b[m ",
				"e\u{301} 👩\u{200d}👧 🇩🇪 ❤\u{fe0f} 🙂\u{fe0e} 中文가나다🦀",
			)
			.as_bytes(),
		);
		let mixed_rows: Vec<Line> = mixed_screen.grid.iter().cloned().collect();
		check_rows(&mixed_rows, 3);
	}
}
