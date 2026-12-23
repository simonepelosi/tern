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
		ascii_prefix, ascii_segment, push_utf8, segment_len, styled_run_len, utf8_len,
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

/// Segment flag: every cell is plain text.
const SEG_PLAIN: u8 = 1;
/// Segment flag: the pen follows (else the previous segment's).
const SEG_PEN: u8 = 1 << 1;
/// Segment flag: a hyperlink id follows.
const SEG_LINK: u8 = 1 << 2;
/// Segment flag: a mark group follows.
const SEG_MARK: u8 = 1 << 3;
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

	/// A color: a kind byte and its value.
	fn color(&mut self, c: Color) {
		match c {
			Color::Default => self.u8(0),
			Color::Indexed(i) => {
				self.u8(1);
				self.u8(i);
			},
			Color::Rgb(Rgb8([r, g, b])) => {
				self.0.extend_from_slice(&[2, r, g, b]);
			},
		}
	}

	/// A pen.
	fn pen(&mut self, pen: &Pen) {
		self.u8(pen.attrs.bits());
		self.u8(pen.underline.code());
		self.color(pen.fg);
		self.color(pen.bg);
		self.color(pen.underline_color);
	}

	/// A line (see the module docs).
	fn line(&mut self, line: &Line) {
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
		self.u8(u8::from(line.wrapped) | (prompt << 1) | anchor | bar);
		if let Some(surface) = line.surface {
			self.uint(u64::from(surface.get()));
		}
		if let Some(bar) = &line.bar {
			self.str(bar.bar.json());
		}
		self.size(line.cells().len());
		let mut style = Style::DEFAULT;
		let mut rest = line.cells();
		while let Some(&first) = rest.first() {
			let ascii = ascii_segment(rest);
			let (segment, tail) = rest.split_at(ascii.unwrap_or_else(|| segment_len(rest)));
			rest = tail;
			let plain = first.is_plain();
			let mut flags = if plain { SEG_PLAIN } else { 0 };
			if first.style() != style {
				flags |= SEG_PEN;
			}
			if first.link() != 0 {
				flags |= SEG_LINK;
			}
			if first.mark() != 0 {
				flags |= SEG_MARK;
			}
			self.u8(flags);
			if first.style() != style {
				style = first.style();
				self.pen(&style.pen());
			}
			if first.link() != 0 {
				self.uint(u64::from(first.link()));
			}
			if first.mark() != 0 {
				self.u8(first.mark());
			}
			self.size(segment.len());
			if plain {
				let len = if ascii.is_some() {
					segment.len()
				} else {
					utf8_len(segment)
				};
				self.size(len);
				push_utf8(segment, len, &mut self.0);
				continue;
			}
			for &cell in segment {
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
	pub(crate) fn uint(&mut self) -> Result<u64, Corrupt> {
		let mut value = 0u64;
		for shift in (0..64).step_by(7) {
			let byte = self.u8()?;
			value |= u64::from(byte & 0x7f) << shift;
			if byte & 0x80 == 0 {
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

	/// A line.
	pub(crate) fn line(&mut self) -> Result<Line, Corrupt> {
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
		let mut line = Line::from_cells(Vec::with_capacity(count.min(self.buf.len())));
		let mut has_tabs = false;
		let mut style = Style::DEFAULT;
		while line.cells().len() < count {
			let seg = self.u8()?;
			if seg & SEG_PEN != 0 {
				style = Style::new(&self.pen()?);
			}
			let link = if seg & SEG_LINK != 0 { self.u32()? } else { 0 };
			let mark = if seg & SEG_MARK != 0 { self.u8()? } else { 0 };
			let len = self.size()?;
			if len == 0 || line.cells().len() + len > count {
				return Err(Corrupt);
			}
			let mut base = Cell::text('\0', style, link);
			base.set_mark(mark);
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
		line.wrapped = flags & 1 != 0;
		line.prompt = prompt;
		line.surface = surface;
		line.bar = bar;
		Ok(line)
	}
}

// --- Compact live scrollback encoding (process-local, never on snapshot wire)
// ---

/// Live line flag (unused bit 7): the entire line is one plain ASCII run with
/// the carried style, no link, and no mark; `[len: varint][len ASCII bytes]`
/// follows directly with no separate `cell_count` or `seg` header.
const LIVE_LINE_FAST_ASCII: u8 = 1 << 7;
/// Live segment flag (bit 7): inline short plain-ASCII segment (`link == 0 &&
/// mark == 0`, length `1..=31` in bits `0..5`, pen reset in bit 6, pen delta in
/// bit 5 — omits the separate `len` varint byte).
const LIVE_SEG_SHORT_ASCII: u8 = 1 << 7;
const LIVE_SHORT_PEN_RESET: u8 = 1 << 6;
const LIVE_SHORT_PEN_DELTA: u8 = 1 << 5;
const LIVE_SHORT_LEN_MASK: u8 = 0b1_1111;
/// Live segment kind (bits 0..2 of standard live segment header, bit 7 == 0).
const LIVE_SEG_MASK: u8 = 0b11;
/// Plain ASCII cells: `[len: varint][len ASCII bytes]`.
const LIVE_SEG_ASCII: u8 = 0;
/// UTF-8 text run (narrow + standard wide+spacer + inline extras):
/// `[byte_len: varint][stream]`.
const LIVE_SEG_TEXT: u8 = 1;
/// General per-cell fallback (multicells, output tabs, non-standard widths):
/// `[cell_count: varint][cells...]`.
const LIVE_SEG_CELLS: u8 = 2;
/// Live segment flag: reset active pen to `Style::DEFAULT` (0 extra bytes).
const LIVE_PEN_RESET: u8 = 1 << 2;
/// Live segment flag: delta-encoded pen follows (mutually exclusive with
/// `LIVE_PEN_RESET`).
const LIVE_PEN_DELTA: u8 = 1 << 3;
/// Live segment flag: hyperlink id follows (else 0).
const LIVE_LINK: u8 = 1 << 4;
/// Live segment flag: mark group follows (else 0).
const LIVE_MARK: u8 = 1 << 5;
/// Escape bytes inside `LIVE_SEG_TEXT` (never appear in valid UTF-8: RFC 3629
/// forbids `0xF5..=0xFF`).
///
/// `0xF5..=0xFE` encode short continuation strings of length `1..=10` in a
/// single prefix byte (`len = byte - 0xF4`), followed by `len` UTF-8 bytes;
/// `0xFF` introduces longer extras as `[0xFF][extra_len: varint][extra_utf8]`.
const LIVE_EXTRA_SHORT_MIN: u8 = 0xf5;
const LIVE_EXTRA_SHORT_MAX: u8 = 0xfe;
const LIVE_EXTRA_LONG: u8 = 0xff;

/// Encodes one color field inside a pen delta: returns its 2-bit tag (`0..=3`)
/// and appends 0, 1, or 3 payload bytes to `out`.
fn encode_color_delta(prev: Color, next: Color, out: &mut Vec<u8>) -> u8 {
	if prev == next {
		return 0;
	}
	match next {
		Color::Default => 1,
		Color::Indexed(i) => {
			out.push(i);
			2
		},
		Color::Rgb(Rgb8([r, g, b])) => {
			out.extend_from_slice(&[r, g, b]);
			3
		},
	}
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

/// Encodes the difference `prev -> next` as 1 mask byte + only changed fields.
fn encode_pen_delta(prev: &Pen, next: &Pen, out: &mut Vec<u8>) {
	let mask_at = out.len();
	out.push(0);
	let mut mask = 0u8;
	mask |= encode_color_delta(prev.fg, next.fg, out);
	mask |= encode_color_delta(prev.bg, next.bg, out) << 2;
	if prev.attrs != next.attrs {
		mask |= 1 << 4;
		out.push(next.attrs.bits());
	}
	if prev.underline != next.underline {
		mask |= 1 << 5;
		out.push(next.underline.code());
	}
	mask |= encode_color_delta(prev.underline_color, next.underline_color, out) << 6;
	out[mask_at] = mask;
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

/// Whether `cell` (and `next` when wide) can be encoded in a `LIVE_SEG_TEXT`
/// run: returns `Some(step)` (`1` for narrow, `2` for standard wide+spacer),
/// or `None` when the cell requires `LIVE_SEG_CELLS`.
#[inline]
fn live_text_step(cells: &[Cell], i: usize) -> Option<usize> {
	let c = cells[i];
	if c.multicell().is_some() || c.output_tab().is_some() {
		return None;
	}
	match c.width() {
		Width::Narrow => (char_width(c.ch()) != 2).then_some(1),
		Width::Wide => {
			if char_width(c.ch()) != 2 {
				return None;
			}
			let next = *cells.get(i + 1)?;
			if next.width() == Width::Spacer
				&& next.ch() == '\0'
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

/// Packs `lines` in the compact live scrollback format (persisting pen across
/// lines with delta encoding, merging wide+spacer and inline extras into UTF-8
/// text segments, and omitting redundant lengths for ASCII segments).
pub(crate) fn encode_live_lines<'a>(w: &mut Writer, lines: impl IntoIterator<Item = &'a Line>) {
	let mut style = Style::DEFAULT;
	let mut pen = Pen::default();
	let mut last_link = 0u32;
	let mut text_scratch = Vec::<u8>::new();
	for line in lines {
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
		let base_flags = u8::from(line.wrapped) | (prompt << 1) | anchor | bar;
		let cells = line.cells();
		// Fast path: whole line is a single plain-ASCII run with carried style,
		// no hyperlink, and no mark — saves 2 bytes per line on ASCII/log/code.
		if let Some(&first) = cells.first()
			&& first.style() == style
			&& first.link() == 0
			&& first.mark() == 0
			&& styled_run_len(cells) == cells.len()
			&& ascii_prefix(cells) == cells.len()
		{
			w.u8(base_flags | LIVE_LINE_FAST_ASCII);
			if let Some(surface) = line.surface {
				w.uint(u64::from(surface.get()));
			}
			if let Some(bar) = &line.bar {
				w.str(bar.bar.json());
			}
			w.size(cells.len());
			push_utf8(cells, cells.len(), &mut w.0);
			continue;
		}
		w.u8(base_flags);
		if let Some(surface) = line.surface {
			w.uint(u64::from(surface.get()));
		}
		if let Some(bar) = &line.bar {
			w.str(bar.bar.json());
		}
		w.size(cells.len());
		let mut rest = cells;
		while let Some(&first) = rest.first() {
			let run_len = styled_run_len(rest);
			let (run, tail) = rest.split_at(run_len);
			rest = tail;

			// Emit sub-segments within this uniform-(style, link, mark) run.
			let mut pos = 0;
			while pos < run.len() {
				let sub = &run[pos..];
				let asc = ascii_prefix(sub);
				let (kind, consumed) = if asc == sub.len() || asc >= 4 {
					(LIVE_SEG_ASCII, asc)
				} else if let Some(first_step) = live_text_step(sub, 0) {
					let mut j = first_step;
					while j < sub.len() {
						if let Some(step) = live_text_step(sub, j) {
							j += step;
						} else {
							break;
						}
					}
					(LIVE_SEG_TEXT, j)
				} else {
					let mut j = 1;
					while j < sub.len() && live_text_step(sub, j).is_none() {
						j += 1;
					}
					(LIVE_SEG_CELLS, j)
				};

				let seg = &sub[..consumed];
				let new_style = first.style();
				// Short ASCII segment fast header: packs length 1..=31 into the
				// header byte when link == 0 && mark == 0, saving 1 byte/segment.
				if kind == LIVE_SEG_ASCII
					&& first.link() == 0
					&& first.mark() == 0
					&& seg.len() <= usize::from(LIVE_SHORT_LEN_MASK)
				{
					let mut h = LIVE_SEG_SHORT_ASCII | (seg.len() as u8);
					if new_style == style {
						w.u8(h);
					} else if new_style == Style::DEFAULT {
						h |= LIVE_SHORT_PEN_RESET;
						w.u8(h);
						style = Style::DEFAULT;
						pen = Pen::default();
					} else {
						h |= LIVE_SHORT_PEN_DELTA;
						w.u8(h);
						let next_pen = new_style.pen();
						encode_pen_delta(&pen, &next_pen, &mut w.0);
						style = new_style;
						pen = next_pen;
					}
					push_utf8(seg, seg.len(), &mut w.0);
					pos += consumed;
					continue;
				}

				let mut flags = kind;
				if new_style != style {
					if new_style == Style::DEFAULT {
						flags |= LIVE_PEN_RESET;
					} else {
						flags |= LIVE_PEN_DELTA;
					}
				}
				if first.link() != 0 {
					flags |= LIVE_LINK;
				}
				if first.mark() != 0 {
					flags |= LIVE_MARK;
				}
				w.u8(flags);
				if new_style != style {
					if new_style == Style::DEFAULT {
						style = Style::DEFAULT;
						pen = Pen::default();
					} else {
						let next_pen = new_style.pen();
						encode_pen_delta(&pen, &next_pen, &mut w.0);
						style = new_style;
						pen = next_pen;
					}
				}
				let seg_link = first.link();
				if seg_link != 0 {
					let d = i64::from(seg_link) - i64::from(last_link);
					let zz = ((d << 1) ^ (d >> 63)) as u64;
					w.uint(zz);
					last_link = seg_link;
				}
				if first.mark() != 0 {
					w.u8(first.mark());
				}

				match kind {
					LIVE_SEG_ASCII => {
						w.size(seg.len());
						push_utf8(seg, seg.len(), &mut w.0);
					},
					LIVE_SEG_TEXT => {
						text_scratch.clear();
						let mut buf = [0u8; char::MAX_LEN_UTF8];
						let mut k = 0;
						while k < seg.len() {
							let cell = seg[k];
							let step = if cell.width() == Width::Wide { 2 } else { 1 };
							let ch = cell.ch();
							text_scratch.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
							if let Some(extra) = line.extra_of(cell) {
								let elen = extra.len();
								if (1..=10).contains(&elen) {
									text_scratch.push(LIVE_EXTRA_SHORT_MIN + (elen as u8 - 1));
								} else {
									text_scratch.push(LIVE_EXTRA_LONG);
									let mut v = elen as u64;
									loop {
										let low = (v & 0x7f) as u8;
										v >>= 7;
										if v == 0 {
											text_scratch.push(low);
											break;
										}
										text_scratch.push(low | 0x80);
									}
								}
								text_scratch.extend_from_slice(extra.as_bytes());
							}
							k += step;
						}
						w.bytes(&text_scratch);
					},
					_ => {
						w.size(seg.len());
						for &cell in seg {
							if let Some(tab) = cell.output_tab() {
								w.u8(3);
								w.uint(u64::from(tab.code()));
								continue;
							}
							let width = match cell.width() {
								Width::Narrow => 0,
								Width::Wide => 1,
								Width::Spacer => 2,
							};
							let extra = line.extra_of(cell);
							let block = cell.multicell();
							w.u8(
								width | (u8::from(extra.is_some()) << 2) | (u8::from(block.is_some()) << 3),
							);
							w.uint(u64::from(u32::from(cell.ch())));
							if let Some(extra) = extra {
								w.str(extra);
							}
							if let Some(block) = block {
								w.uint(u64::from(block.bits()));
							}
						}
					},
				}
				pos += consumed;
			}
		}
	}
}

/// Decodes lines encoded with [`encode_live_lines`].
pub(crate) fn decode_live_lines(raw: &[u8]) -> Result<Vec<Line>, Corrupt> {
	let mut r = Reader::new(raw);
	let mut lines = Vec::new();
	let mut style = Style::DEFAULT;
	let mut pen = Pen::default();
	let mut last_link = 0u32;
	while !r.done() {
		let flags = r.u8()?;
		let prompt = match (flags >> 1) & 0b11 {
			0 => Prompt::None,
			1 => Prompt::Start,
			2 => Prompt::Secondary,
			_ => Prompt::Output,
		};
		let surface = if flags & LINE_SURFACE == 0 {
			None
		} else {
			Some(SurfaceId::new(r.u32()?).ok_or(Corrupt)?)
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
			Some(RowBar::new(Arc::new(PromptBar::restore(r.str()?).ok_or(Corrupt)?), state))
		};
		let count = r.size()?;
		if flags & LIVE_LINE_FAST_ASCII != 0 {
			let bytes = r.take(count)?;
			let base = Cell::text('\0', style, 0);
			let mut cells = Vec::with_capacity(count);
			cells.extend(bytes.iter().map(|&b| {
				let mut cell = base;
				cell.set_ch(char::from(b));
				cell
			}));
			let mut line = Line::from_cells(cells);
			line.wrapped = flags & 1 != 0;
			line.prompt = prompt;
			line.surface = surface;
			line.bar = bar;
			lines.push(line);
			continue;
		}
		let mut line = Line::from_cells(Vec::with_capacity(count.min(r.buf.len() * 2)));
		let mut has_tabs = false;
		while line.cells().len() < count {
			let seg = r.u8()?;
			if seg & LIVE_SEG_SHORT_ASCII != 0 {
				let len = usize::from(seg & LIVE_SHORT_LEN_MASK);
				if len == 0 || line.cells().len() + len > count {
					return Err(Corrupt);
				}
				if seg & LIVE_SHORT_PEN_RESET != 0 {
					style = Style::DEFAULT;
					pen = Pen::default();
				} else if seg & LIVE_SHORT_PEN_DELTA != 0 {
					pen = decode_pen_delta(&pen, &mut r)?;
					style = Style::new(&pen);
				}
				let bytes = r.take(len)?;
				let base = Cell::text('\0', style, 0);
				line.cells_mut().extend(bytes.iter().map(|&b| {
					let mut cell = base;
					cell.set_ch(char::from(b));
					cell
				}));
				continue;
			}
			if seg & LIVE_PEN_RESET != 0 {
				style = Style::DEFAULT;
				pen = Pen::default();
			} else if seg & LIVE_PEN_DELTA != 0 {
				pen = decode_pen_delta(&pen, &mut r)?;
				style = Style::new(&pen);
			}
			let link = if seg & LIVE_LINK != 0 {
				let zz = r.uint()?;
				let d = ((zz >> 1) as i64) ^ -((zz & 1) as i64);
				let next = i64::from(last_link)
					.checked_add(d)
					.and_then(|v| u32::try_from(v).ok())
					.ok_or(Corrupt)?;
				last_link = next;
				next
			} else {
				0
			};
			let mark = if seg & LIVE_MARK != 0 { r.u8()? } else { 0 };
			let mut base = Cell::text('\0', style, link);
			base.set_mark(mark);
			match seg & LIVE_SEG_MASK {
				LIVE_SEG_ASCII => {
					let len = r.size()?;
					if len == 0 || line.cells().len() + len > count {
						return Err(Corrupt);
					}
					let bytes = r.take(len)?;
					let cells = line.cells_mut();
					cells.extend(bytes.iter().map(|&b| {
						let mut cell = base;
						cell.set_ch(char::from(b));
						cell
					}));
				},
				LIVE_SEG_TEXT => {
					let stream = r.bytes()?;
					let mut s = Reader::new(stream);
					let mut spacer = base;
					spacer.set_width(Width::Spacer);
					let mut last_cell_col: Option<usize> = None;
					while !s.done() {
						let rest = &s.buf[s.at..];
						let b0 = rest[0];
						if b0 >= LIVE_EXTRA_SHORT_MIN {
							s.at += 1;
							let extra = if b0 <= LIVE_EXTRA_SHORT_MAX {
								let elen = usize::from(b0 - LIVE_EXTRA_SHORT_MIN) + 1;
								std::str::from_utf8(s.take(elen)?).map_err(|_| Corrupt)?
							} else {
								s.str()?
							};
							let col = last_cell_col.ok_or(Corrupt)?;
							line.set_extra(col, Some(extra));
							continue;
						}
						// Scan up to the next escape byte (>= 0xF5) or end of stream.
						let chunk_len = rest
							.iter()
							.position(|&b| b >= LIVE_EXTRA_SHORT_MIN)
							.unwrap_or(rest.len());
						let text = std::str::from_utf8(s.take(chunk_len)?).map_err(|_| Corrupt)?;
						let cells = line.cells_mut();
						for ch in text.chars() {
							let col = cells.len();
							if char_width(ch) == 2 {
								if col + 2 > count {
									return Err(Corrupt);
								}
								let mut wide = base;
								wide.set_ch(ch);
								wide.set_width(Width::Wide);
								cells.push(wide);
								cells.push(spacer);
							} else {
								if col + 1 > count {
									return Err(Corrupt);
								}
								let mut narrow = base;
								narrow.set_ch(ch);
								cells.push(narrow);
							}
							last_cell_col = Some(col);
						}
					}
				},
				LIVE_SEG_CELLS => {
					let len = r.size()?;
					if len == 0 || line.cells().len() + len > count {
						return Err(Corrupt);
					}
					for _ in 0..len {
						let tag = r.u8()?;
						if tag == 3 {
							let mut cell = base;
							cell.set_output_tab(OutputTab::decode(r.u32()?).ok_or(Corrupt)?);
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
						cell.set_ch(char::from_u32(r.u32()?).ok_or(Corrupt)?);
						cell.set_width(width);
						let extra = if tag & 0b100 != 0 {
							Some(r.str()?)
						} else {
							None
						};
						if tag & 0b1000 != 0 {
							cell.set_multicell(Multicell::from_bits(r.u32()?));
						}
						line.cells_mut().push(cell);
						if extra.is_some() {
							line.set_extra(line.cells().len() - 1, extra);
						}
					}
				},
				_ => return Err(Corrupt),
			}
		}
		if has_tabs {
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
		line.wrapped = flags & 1 != 0;
		line.prompt = prompt;
		line.surface = surface;
		line.bar = bar;
		lines.push(line);
	}
	Ok(lines)
}

/// How a page's packed lines are encoded and compressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Codec {
	/// Compact live encoding compressed with LZ4 (or stored uncompressed if
	/// LZ4 does not shrink it: high bit of raw-size prefix is 0 for LZ4, 1
	/// for stored raw bytes).
	Live,
	/// Snapshot encoding (`encode_lines`) compressed with LZ4.
	#[cfg(test)]
	Lz4,
	/// Snapshot encoding (`encode_lines`) compressed with zlib deflate:
	/// snapshots, and the pages restored from them.
	Deflate,
}

/// Mode bits in the top 3 bits of [`Codec::Live`]'s 4-byte raw-length header
/// (raw page length is always well under 512 MiB):
/// - `000`: LZ4 block (`lz4_flex`)
/// - `001`: Canonical 11-bit Huffman (`raw -> huff`)
/// - `010`: UTF-8 codepoint bitpack (`raw -> utf8bp`)
/// - `011`: Stored raw bytes (when nothing shrinks)
/// - `100`: LZ4 block followed by canonical 11-bit Huffman (`raw -> lz4 ->
///   huff`)
pub(super) const LIVE_MODE_MASK: u32 = 0b111 << 29;
pub(super) const LIVE_MODE_LZ4: u32 = 0b000 << 29;
pub(super) const LIVE_MODE_HUFF: u32 = 0b001 << 29;
pub(super) const LIVE_MODE_UTF8BP: u32 = 0b010 << 29;
pub(super) const LIVE_MODE_RAW: u32 = 0b011 << 29;
pub(super) const LIVE_MODE_LZ4_HUFF: u32 = 0b100 << 29;

/// Maximum Huffman code length (bits); guarantees an O(1) 2048-entry decode
/// table (`4 KiB`, fits in L1 cache) and fast length-limited canonical trees.
const HUFF_MAX_BITS: usize = 11;
const HUFF_TABLE_SIZE: usize = 1 << HUFF_MAX_BITS;

/// Bit writer packing MSB-first bits into a byte vector.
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

/// Computes length-limited (≤ [`HUFF_MAX_BITS`]) canonical Huffman code lengths
/// for `counts`. Returns `None` if input is empty or degenerate (single
/// symbol).
fn huff_build_lengths(counts: &[u32; 256]) -> Option<[u8; 256]> {
	let mut syms: [(u32, u8); 256] = [(0, 0); 256];
	let mut n = 0usize;
	for (sym, &c) in counts.iter().enumerate() {
		if c > 0 {
			syms[n] = (c, sym as u8);
			n += 1;
		}
	}
	if n < 2 {
		return None;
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

	let mut lengths = [0u8; 256];
	for i in 0..n {
		lengths[usize::from(syms[i].1)] = len_by_rank[i];
	}
	Some(lengths)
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

/// Precomputed canonical 11-bit Huffman plan (exact encoded byte size known
/// before touching `src` again).
struct HuffPlan {
	lengths:     [u8; 256],
	min_sym:     usize,
	max_sym:     usize,
	total_bytes: usize,
}

impl HuffPlan {
	fn build(counts: &[u32; 256]) -> Option<Self> {
		let lengths = huff_build_lengths(counts)?;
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
		Some(Self { lengths, min_sym, max_sym, total_bytes })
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

/// Decodes `orig_len` bytes from a canonical 11-bit Huffman payload.
fn huff_decode(src: &[u8], orig_len: usize) -> Result<Vec<u8>, Corrupt> {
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
	let mut out = Vec::with_capacity(orig_len);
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
	Ok(out)
}

/// Bit-packs UTF-8 sequences in `src` by stripping continuation-byte `10`
/// framing prefixes.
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

/// Decodes `orig_len` bytes packed with [`utf8bp_encode_if_smaller`].
fn utf8bp_decode(src: &[u8], orig_len: usize) -> Result<Vec<u8>, Corrupt> {
	let mut br = BitReader::new(src);
	let mut out = Vec::with_capacity(orig_len);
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
	Ok(out)
}

/// Counts byte frequencies in `src`.
fn count_bytes(src: &[u8]) -> [u32; 256] {
	let mut counts = [0u32; 256];
	for &b in src {
		counts[usize::from(b)] += 1;
	}
	counts
}

/// Exact lower bound (bytes) on [`utf8bp_encode_if_smaller`] output from byte
/// counts alone (each valid 2/3/4-byte UTF-8 leader saves 3/5/7 bits at most).
fn utf8bp_min_bytes(raw_len: usize, counts: &[u32; 256]) -> usize {
	let c2: usize = counts[0xc2..=0xdf].iter().map(|&c| c as usize).sum();
	let c3: usize = counts[0xe0..=0xef].iter().map(|&c| c as usize).sum();
	let c4: usize = counts[0xf0..=0xf4].iter().map(|&c| c as usize).sum();
	let max_saved_bytes = (c2 * 3 + c3 * 5 + c4 * 7) / 8;
	raw_len.saturating_sub(max_saved_bytes)
}

/// Compresses `raw` for [`Codec::Live`] into `dst` (reusing `scratch` so zero
/// temporary heap allocations occur per page), picking the smallest among LZ4,
/// LZ4+Huffman, UTF-8 codepoint bitpack, Huffman, or raw.
pub(super) fn compress_live_into(raw: &[u8], dst: &mut Vec<u8>, scratch: &mut Vec<u8>) {
	let max_lz4 = lz4_flex::block::get_maximum_output_size(raw.len());
	dst.resize(4 + max_lz4, 0);
	let lz4_len = lz4_flex::block::compress_into(raw, &mut dst[4..]).ok();
	let lz4_best = lz4_len.filter(|&n| n < raw.len());

	// Fast path: LZ4 compressed strongly (<= 75% of raw, e.g.
	// gitlog/logseq/repeat). Check exact Huffman byte size on the LZ4 stream
	// before encoding; only adopt LZ4+Huffman when it trims at least 6% off bare
	// LZ4.
	if let Some(n) = lz4_best
		&& n * 4 <= raw.len() * 3
	{
		if n > 512 {
			let lz4_counts = count_bytes(&dst[4..4 + n]);
			let budget = n.saturating_sub(n / 16).saturating_sub(4);
			if let Some(plan) = HuffPlan::build(&lz4_counts)
				&& plan.total_bytes < budget
			{
				scratch.clear();
				scratch.reserve(8 + plan.total_bytes);
				scratch.extend_from_slice(&((raw.len() as u32) | LIVE_MODE_LZ4_HUFF).to_le_bytes());
				scratch.extend_from_slice(&(n as u32).to_le_bytes());
				plan.encode(&dst[4..4 + n], scratch);
				std::mem::swap(dst, scratch);
				return;
			}
		}
		dst[..4].copy_from_slice(&((raw.len() as u32) | LIVE_MODE_LZ4).to_le_bytes());
		dst.truncate(4 + n);
		return;
	}

	let counts = count_bytes(raw);
	let lz4_or_raw = lz4_best.unwrap_or(raw.len());

	// Exact Huffman size is known in ~2 µs without scanning `raw` again!
	let huff_plan = HuffPlan::build(&counts).filter(|p| p.total_bytes < lz4_or_raw);
	let best_without_utf8bp = huff_plan.as_ref().map_or(lz4_or_raw, |p| p.total_bytes);

	// Only run UTF-8 bitpack when its exact lower bound from byte frequencies
	// can beat both LZ4 and Huffman — so at most ONE entropy encoder ever runs
	// per page.
	if utf8bp_min_bytes(raw.len(), &counts) < best_without_utf8bp {
		scratch.clear();
		scratch.extend_from_slice(&((raw.len() as u32) | LIVE_MODE_UTF8BP).to_le_bytes());
		if utf8bp_encode_if_smaller(raw, best_without_utf8bp, scratch) {
			std::mem::swap(dst, scratch);
			return;
		}
	}

	if let Some(plan) = huff_plan {
		dst.clear();
		dst.reserve(4 + plan.total_bytes);
		dst.extend_from_slice(&((raw.len() as u32) | LIVE_MODE_HUFF).to_le_bytes());
		plan.encode(raw, dst);
		return;
	}

	if let Some(n) = lz4_best {
		dst[..4].copy_from_slice(&((raw.len() as u32) | LIVE_MODE_LZ4).to_le_bytes());
		dst.truncate(4 + n);
		return;
	}

	dst[..4].copy_from_slice(&((raw.len() as u32) | LIVE_MODE_RAW).to_le_bytes());
	dst[4..4 + raw.len()].copy_from_slice(raw);
	dst.truncate(4 + raw.len());
}

impl Codec {
	/// `raw` compressed.
	pub(crate) fn compress(self, raw: &[u8]) -> Box<[u8]> {
		match self {
			Self::Live => {
				let mut out = Vec::new();
				let mut scratch = Vec::new();
				compress_live_into(raw, &mut out, &mut scratch);
				out.into_boxed_slice()
			},
			#[cfg(test)]
			Self::Lz4 => lz4_flex::compress_prepend_size(raw).into_boxed_slice(),
			Self::Deflate => miniz_oxide::deflate::compress_to_vec(raw, 1).into_boxed_slice(),
		}
	}

	/// The raw bytes [`Codec::compress`] compressed.
	pub(crate) fn decompress(self, packed: &[u8]) -> Result<Vec<u8>, Corrupt> {
		match self {
			Self::Live => {
				let header = packed.first_chunk::<4>().ok_or(Corrupt)?;
				let word = u32::from_le_bytes(*header);
				let mode = word & LIVE_MODE_MASK;
				let len = (word & !LIVE_MODE_MASK) as usize;
				match mode {
					LIVE_MODE_LZ4 => lz4_flex::block::decompress(&packed[4..], len).map_err(|_| Corrupt),
					LIVE_MODE_HUFF => huff_decode(&packed[4..], len),
					LIVE_MODE_UTF8BP => utf8bp_decode(&packed[4..], len),
					LIVE_MODE_LZ4_HUFF => {
						let lz4_len_bytes = packed.get(4..8).ok_or(Corrupt)?;
						let lz4_len =
							u32::from_le_bytes(lz4_len_bytes.try_into().map_err(|_| Corrupt)?) as usize;
						let lz4 = huff_decode(&packed[8..], lz4_len)?;
						lz4_flex::block::decompress(&lz4, len).map_err(|_| Corrupt)
					},
					LIVE_MODE_RAW => {
						if packed.len() != len + 4 {
							return Err(Corrupt);
						}
						Ok(packed[4..].to_vec())
					},
					_ => Err(Corrupt),
				}
			},
			#[cfg(test)]
			Self::Lz4 => lz4_flex::decompress_size_prepended(packed).map_err(|_| Corrupt),
			Self::Deflate => miniz_oxide::inflate::decompress_to_vec(packed).map_err(|_| Corrupt),
		}
	}

	/// Decompresses and decodes `packed` directly into lines.
	pub(crate) fn decode_lines(self, packed: &[u8]) -> Result<Vec<Line>, Corrupt> {
		match self {
			Self::Live => {
				let header = packed.first_chunk::<4>().ok_or(Corrupt)?;
				let word = u32::from_le_bytes(*header);
				if word & LIVE_MODE_MASK == LIVE_MODE_RAW {
					let len = (word & !LIVE_MODE_MASK) as usize;
					if packed.len() != len + 4 {
						return Err(Corrupt);
					}
					return decode_live_lines(&packed[4..]);
				}
				decode_live_lines(&self.decompress(packed)?)
			},
			#[cfg(test)]
			Self::Lz4 => decode_lines(&self.decompress(packed)?),
			Self::Deflate => decode_lines(&self.decompress(packed)?),
		}
	}
}

/// Packs `lines` into `w` (raw, uncompressed).
pub(crate) fn encode_lines<'a>(w: &mut Writer, lines: impl IntoIterator<Item = &'a Line>) {
	for line in lines {
		w.line(line);
	}
}

/// The lines [`encode_lines`] packed.
pub(crate) fn decode_lines(raw: &[u8]) -> Result<Vec<Line>, Corrupt> {
	let mut r = Reader::new(raw);
	let mut lines = Vec::new();
	while !r.done() {
		lines.push(r.line()?);
	}
	Ok(lines)
}

/// Packs `lines` and deflates them (a snapshot page).
pub(crate) fn pack_lines<'a>(lines: impl IntoIterator<Item = &'a Line>) -> Box<[u8]> {
	let mut w = Writer::default();
	encode_lines(&mut w, lines);
	Codec::Deflate.compress(&w.0)
}

/// The lines [`pack_lines`] packed.
pub(crate) fn unpack_lines(packed: &[u8]) -> Result<Vec<Line>, Corrupt> {
	decode_lines(&Codec::Deflate.decompress(packed)?)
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
	use super::*;
	use crate::Screen;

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
		encode_lines(&mut w, &lines);
		let lz4 = Codec::Lz4.compress(&w.0);
		assert_eq!(decode_lines(&Codec::Lz4.decompress(&lz4).expect("lz4")), Ok(lines.clone()));
		let mut live_w = Writer::default();
		encode_live_lines(&mut live_w, &lines);
		let live = Codec::Live.compress(&live_w.0);
		assert_eq!(Codec::Live.decode_lines(&live), Ok(lines));
	}

	#[test]
	fn live_codec_round_trips_pack7_raw_wide_extras_and_multicells() {
		// High-entropy ASCII page exercises 7-bit packing fallback.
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
		encode_live_lines(&mut w, &ascii_lines);
		let packed = Codec::Live.compress(&w.0);
		assert_eq!(
			u32::from_le_bytes(*packed.first_chunk::<4>().expect("header")) & LIVE_MODE_MASK,
			LIVE_MODE_HUFF
		);
		assert_eq!(Codec::Live.decode_lines(&packed), Ok(ascii_lines));

		// High-entropy multi-byte Unicode exercises UTF-8 codepoint bitpack.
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
		encode_live_lines(&mut w2, &utf8_lines);
		let packed2 = Codec::Live.compress(&w2.0);
		assert_eq!(
			u32::from_le_bytes(*packed2.first_chunk::<4>().expect("header")) & LIVE_MODE_MASK,
			LIVE_MODE_UTF8BP
		);
		assert_eq!(Codec::Live.decode_lines(&packed2), Ok(utf8_lines));

		// Wide emoji + combining marks (>10 bytes for long escape) + VS16 widened
		// narrow base + RGB/indexed pen deltas + marks + hyperlinks + multicell.
		let mut s = Screen::new(40, 4);
		s.feed(
			"\x1b[38;2;10;20;30;48;5;196;1;4:3;58;2;1;2;3mA\u{301}\u{302}\u{303}\u{304}\u{305}\\
			 u{306}\x1b[22;39m\u{1f600}\u{200d}\u{1f600}\u{2764}\u{fe0f}漢字\x1b[m\x1b]66;s=2;X\x1b\\\
			 \r\n"
				.as_bytes(),
		);
		let mut lines: Vec<Line> = s.grid.iter().cloned().collect();
		lines[0].cells_mut()[0].set_mark(2);
		lines[0].cells_mut()[0].set_link(42);
		let mut w = Writer::default();
		encode_live_lines(&mut w, &lines);
		let packed = Codec::Live.compress(&w.0);
		assert_eq!(Codec::Live.decode_lines(&packed), Ok(lines));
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
}
