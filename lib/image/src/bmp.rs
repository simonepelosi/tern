//! BMP (Windows bitmap) and the device-independent bitmaps (DIBs) inside
//! ICO files: the core (OS/2 1.x), info, V4 and V5 headers; 1-, 2-, 4- and
//! 8-bit palettes, 16-, 24- and 32-bit pixels with default or stated
//! channel masks (`BI_BITFIELDS`, `BI_ALPHABITFIELDS`), RLE4 and RLE8
//! (pixels a run skips stay transparent), bottom-up or top-down rows, and
//! the PNG or JPEG a header can wrap (`BI_PNG`, `BI_JPEG`). A 32-bit
//! `BI_RGB` bitmap's fourth byte is alpha when any pixel sets it (as
//! browsers read it); an icon's is always, its AND mask applying when it
//! has none. Rows missing from a truncated file stay transparent.

use stencil_color::Rgba8;

use crate::{
	Bitmap, ColorType, Error, Format, Info, Limits, decode::admit, info::still, malformed,
};

/// Uncompressed.
const RGB: u32 = 0;
/// 8-bit run lengths.
const RLE8: u32 = 1;
/// 4-bit run lengths.
const RLE4: u32 = 2;
/// Uncompressed with red, green and blue masks.
const BITFIELDS: u32 = 3;
/// A wrapped JPEG.
const JPEG: u32 = 4;
/// A wrapped PNG.
const PNG: u32 = 5;
/// Uncompressed with red, green, blue and alpha masks.
const ALPHA_BITFIELDS: u32 = 6;

/// The largest palette a DIB may state.
const MAX_PALETTE: usize = 256;

/// A DIB's header, read up to its pixels.
#[derive(Debug)]
pub struct Dib {
	/// Width in px.
	pub width:    u32,
	/// Height in px (an icon's without its AND mask).
	pub height:   u32,
	/// Rows run top to bottom (the header's height is negative).
	top_down:     bool,
	/// Bits per pixel.
	pub bpp:      u16,
	/// The compression (`BI_*`).
	compression:  u32,
	/// Red, green, blue and alpha masks of 16- and 32-bit pixels (alpha 0:
	/// none).
	masks:        [u32; 4],
	/// The palette of 1- to 8-bit pixels.
	palette:      Vec<Rgba8>,
	/// Where the header, masks and palette end: the pixels when nothing
	/// says otherwise.
	end:          usize,
	/// Horizontal density in pixels per meter (0: unstated).
	pixels_per_m: i32,
}

impl Dib {
	/// Bytes per row of uncompressed pixels (rows pad to 4 bytes).
	fn stride(&self) -> Option<usize> {
		let bits = (self.width as usize).checked_mul(usize::from(self.bpp))?;
		Some(bits.div_ceil(32) * 4)
	}

	/// Whether the pixels carry alpha by their format (stated masks).
	const fn masked_alpha(&self) -> bool {
		matches!(self.compression, BITFIELDS | ALPHA_BITFIELDS) && self.masks[3] != 0
	}

	/// How the header describes its color, for [`Info`].
	const fn color(&self) -> (u8, ColorType) {
		match self.bpp {
			1 | 2 | 4 | 8 => (self.bpp as u8, ColorType::Indexed),
			16 if self.masked_alpha() => (5, ColorType::Rgba),
			16 => (5, ColorType::Rgb),
			32 if self.masked_alpha() || self.compression == RGB => (8, ColorType::Rgba),
			_ => (8, ColorType::Rgb),
		}
	}
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
	Some(u16::from_le_bytes(*b.get(at..)?.first_chunk()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
	Some(u32::from_le_bytes(*b.get(at..)?.first_chunk()?))
}

fn i32_at(b: &[u8], at: usize) -> Option<i32> {
	u32_at(b, at).map(u32::cast_signed)
}

/// Reads the DIB header at the start of `bytes`; `icon`: an ICO entry,
/// whose stated height covers its AND mask too.
pub fn dib(bytes: &[u8], icon: bool) -> Result<Dib, Error> {
	let short = || malformed(stencil_i18n::tr!("error.truncated_bmp_header"));
	let size = u32_at(bytes, 0).ok_or_else(short)? as usize;
	let (width, height, top_down, bpp, compression, colors, pixels_per_m);
	if size == 12 {
		width = u32::from(u16_at(bytes, 4).ok_or_else(short)?);
		height = u32::from(u16_at(bytes, 6).ok_or_else(short)?);
		top_down = false;
		bpp = u16_at(bytes, 10).ok_or_else(short)?;
		(compression, colors, pixels_per_m) = (RGB, 0, 0);
	} else if size >= 16 {
		let w = i32_at(bytes, 4).ok_or_else(short)?;
		let h = i32_at(bytes, 8).ok_or_else(short)?;
		if w <= 0 || h == 0 || h == i32::MIN {
			return Err(malformed(stencil_i18n::tr!("error.the_bmp_has_no_pixels")));
		}
		width = w.unsigned_abs();
		(height, top_down) = (h.unsigned_abs(), h < 0);
		bpp = u16_at(bytes, 14).ok_or_else(short)?;
		// OS/2 2.x's 16-byte header stops before the compression.
		compression = if size >= 20 {
			u32_at(bytes, 16).ok_or_else(short)?
		} else {
			RGB
		};
		colors = if size >= 36 {
			u32_at(bytes, 32).unwrap_or(0)
		} else {
			0
		};
		pixels_per_m = if size >= 28 {
			i32_at(bytes, 24).unwrap_or(0)
		} else {
			0
		};
	} else {
		return Err(malformed(stencil_i18n::tr!("error.unknown_bmp_header")));
	}
	let height = if icon { height / 2 } else { height };
	let mut masks = match bpp {
		16 => [0x7c00, 0x03e0, 0x001f, 0],
		24 | 32 => [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0],
		_ => [0; 4],
	};
	let mut end = size;
	if matches!(compression, BITFIELDS | ALPHA_BITFIELDS) {
		let stated = if compression == ALPHA_BITFIELDS { 4 } else { 3 };
		if size >= 52 {
			// V2+ headers hold the masks (V3+: alpha too).
			let n = if size >= 56 { 4 } else { 3 };
			for (i, mask) in masks.iter_mut().enumerate().take(n) {
				*mask = u32_at(bytes, 40 + 4 * i).ok_or_else(short)?;
			}
		} else {
			// They follow a BITMAPINFOHEADER.
			for (i, mask) in masks.iter_mut().enumerate().take(stated) {
				*mask = u32_at(bytes, size + 4 * i).ok_or_else(short)?;
			}
			end += 4 * stated;
		}
	}
	let mut palette = Vec::new();
	if bpp <= 8 {
		let entry = if size == 12 { 3 } else { 4 };
		let count = match colors as usize {
			0 => 1 << bpp,
			n => n.min(MAX_PALETTE),
		};
		for i in 0..count {
			let Some(bgr) = bytes.get(end + i * entry..end + i * entry + 3) else {
				break;
			};
			palette.push(Rgba8::new(bgr[2], bgr[1], bgr[0], 255));
		}
		end += count * entry;
	}
	Ok(Dib { width, height, top_down, bpp, compression, masks, palette, end, pixels_per_m })
}

/// A BMP file's header and its pixels.
fn file(bytes: &[u8]) -> Result<(Dib, &[u8]), Error> {
	if !bytes.starts_with(b"BM") {
		return Err(malformed(stencil_i18n::tr!("error.not_a_bmp_image")));
	}
	let dib_bytes = bytes
		.get(14..)
		.ok_or_else(|| malformed(stencil_i18n::tr!("error.truncated_bmp_header")))?;
	let header = dib(dib_bytes, false)?;
	// The file header's pixel offset, unless it points into the headers or
	// past the end.
	let offset = u32_at(bytes, 10)
		.map(|o| o as usize)
		.filter(|&o| o >= 26 && o < bytes.len())
		.unwrap_or(14 + header.end);
	Ok((header, bytes.get(offset..).unwrap_or_default()))
}

/// A BMP's metadata.
pub fn info(bytes: &[u8]) -> Result<Info, Error> {
	let (header, data) = file(bytes)?;
	match header.compression {
		PNG => return Ok(Info { format: Format::Bmp, ..crate::info::read(Format::Png, data)? }),
		JPEG => return Ok(Info { format: Format::Bmp, ..crate::info::read(Format::Jpeg, data)? }),
		_ => {},
	}
	let (depth, color) = header.color();
	let mut info = still(Format::Bmp, header.width, header.height, depth, color);
	if header.pixels_per_m > 0 {
		info.density = Some(header.pixels_per_m as f32 * 0.0254);
	}
	Ok(info)
}

/// Decodes a BMP file.
pub fn decode(bytes: &[u8], limits: Limits) -> Result<Bitmap, Error> {
	let (header, data) = file(bytes)?;
	match header.compression {
		PNG => crate::decode(Format::Png, data, limits),
		JPEG => crate::decode(Format::Jpeg, data, limits),
		_ => pixels(&header, data, limits, Source::File),
	}
}

/// Decodes a packed Windows clipboard DIB (`CF_DIB` or `CF_DIBV5`) starting
/// with a `BITMAPINFOHEADER` or later. Unlike a BMP file, a packed DIB has
/// no file header or pixel offset, and the spare byte of 32-bit `BI_RGB`
/// is always padding. Explicit alpha masks are honored.
///
/// Fails on an invalid header, missing raster data or dimensions over `limits`.
pub fn decode_dib(bytes: &[u8], limits: Limits) -> Result<Bitmap, Error> {
	let short = || malformed(stencil_i18n::tr!("error.truncated_bmp_header"));
	let size = u32_at(bytes, 0).ok_or_else(short)? as usize;
	if !(40..=bytes.len()).contains(&size) {
		return Err(short());
	}
	let header = dib(bytes, false)?;
	// A high-color DIB can also carry a color table for palette devices.
	// Its pixels don't index the table, but it precedes them all the same.
	let mut offset = header.end;
	if header.bpp > 8 {
		let colors = u32_at(bytes, 32).ok_or_else(short)? as usize;
		offset = colors
			.checked_mul(4)
			.and_then(|n| offset.checked_add(n))
			.ok_or(Error::TooLarge)?;
	}
	let data = bytes
		.get(offset..)
		.filter(|data| !data.is_empty())
		.ok_or_else(short)?;
	pixels(&header, data, limits, Source::Clipboard)
}

/// Decodes an icon's DIB (header, pixels, then the AND mask).
pub fn decode_icon(bytes: &[u8], limits: Limits) -> Result<Bitmap, Error> {
	let header = dib(bytes, true)?;
	let data = bytes.get(header.end..).unwrap_or_default();
	let mut bitmap = pixels(&header, data, limits, Source::Icon)?;
	if header.bpp == 32 && bitmap.pixels.iter().any(|p| p.a() != 0) {
		return Ok(bitmap);
	}
	// No alpha: opaque, but where the AND mask is set.
	for px in &mut bitmap.pixels {
		px.0[3] = 255;
	}
	let (w, h) = (bitmap.width as usize, bitmap.height as usize);
	let xor = header
		.stride()
		.and_then(|s| s.checked_mul(h))
		.unwrap_or(usize::MAX);
	let stride = w.div_ceil(32) * 4;
	if let Some(mask) = data.get(xor..) {
		for y in 0..h {
			let Some(row) = mask.get((h - 1 - y) * stride..(h - y) * stride) else {
				continue;
			};
			for x in 0..w {
				if row[x / 8] & (0x80 >> (x % 8)) != 0 {
					bitmap.pixels[y * w + x] = Rgba8::TRANSPARENT;
				}
			}
		}
	}
	Ok(bitmap)
}

/// One channel mask: where its bits sit and how to widen them to 8 bits.
#[derive(Clone, Copy)]
struct Channel {
	/// The mask.
	mask:  u32,
	/// Its lowest set bit.
	shift: u32,
	/// The largest value it holds (0: the channel is absent).
	max:   u32,
}

impl Channel {
	const fn new(mask: u32) -> Self {
		if mask == 0 {
			return Self { mask, shift: 0, max: 0 };
		}
		let shift = mask.trailing_zeros();
		Self { mask, shift, max: mask >> shift }
	}

	/// The channel of pixel `v` as 8 bits (`absent` without a mask).
	fn get(self, v: u32, absent: u8) -> u8 {
		if self.max == 0 {
			return absent;
		}
		let value = u64::from((v & self.mask) >> self.shift);
		((value * 255 + u64::from(self.max) / 2) / u64::from(self.max)).min(255) as u8
	}
}

/// The container determines how to interpret the fourth byte of `BI_RGB`.
#[derive(Clone, Copy)]
enum Source {
	File,
	Icon,
	Clipboard,
}

/// The pixels `data` hold under `dib`, rows top to bottom.
fn pixels(dib: &Dib, data: &[u8], limits: Limits, source: Source) -> Result<Bitmap, Error> {
	let (width, height) = admit(dib.width as usize, dib.height as usize, limits)?;
	let (w, h) = (width as usize, height as usize);
	match dib.compression {
		RLE8 if dib.bpp == 8 => return Ok(rle(dib, data, w, h, false)),
		RLE4 if dib.bpp == 4 => return Ok(rle(dib, data, w, h, true)),
		RGB | BITFIELDS | ALPHA_BITFIELDS => {},
		other => {
			return Err(malformed(stencil_i18n::tr!(
				"error.unsupported_bmp_compression",
				other = other.to_string()
			)));
		},
	}
	let bpp = usize::from(dib.bpp);
	if !matches!(bpp, 1 | 2 | 4 | 8 | 16 | 24 | 32) {
		return Err(malformed(stencil_i18n::tr!(
			"error.unsupported_bmp_depth",
			bpp = bpp.to_string()
		)));
	}
	let stride = dib.stride().ok_or(Error::TooLarge)?;
	if matches!(source, Source::Clipboard)
		&& stride.checked_mul(h).ok_or(Error::TooLarge)? > data.len()
	{
		return Err(malformed(stencil_i18n::tr!("error.decoded_pixels_do_not_match_the_image_size")));
	}
	let rows = |y: usize| {
		let at = (if dib.top_down { y } else { h - 1 - y }) * stride;
		data.get(at..).map_or_default(|r| &r[..r.len().min(stride)])
	};
	let channels = dib.masks.map(Channel::new);
	// A 32-bit BI_RGB BMP uses its fourth byte only when some pixel sets it.
	let rgb_alpha = bpp == 32
		&& dib.compression == RGB
		&& match source {
			Source::File => (0..h).any(|y| rows(y).as_chunks::<4>().0.iter().any(|p| p[3] != 0)),
			Source::Icon => true,
			Source::Clipboard => false,
		};
	let opaque = Rgba8::new(0, 0, 0, 255);
	let mut out = vec![Rgba8::TRANSPARENT; w * h];
	for (y, dst) in out.chunks_exact_mut(w).enumerate() {
		let row = rows(y);
		for (x, px) in dst.iter_mut().enumerate() {
			*px = match bpp {
				1 | 2 | 4 | 8 => {
					let bit = x * bpp;
					let Some(&byte) = row.get(bit / 8) else {
						break;
					};
					let index = (byte >> (8 - bpp - bit % 8)) & ((1u16 << bpp) - 1) as u8;
					dib.palette
						.get(usize::from(index))
						.copied()
						.unwrap_or(opaque)
				},
				24 => {
					let Some(p) = row.get(x * 3..x * 3 + 3) else {
						break;
					};
					Rgba8::new(p[2], p[1], p[0], 255)
				},
				16 => {
					let Some(v) = u16_at(row, x * 2) else {
						break;
					};
					let v = u32::from(v);
					let [r, g, b, a] = channels;
					Rgba8::new(r.get(v, 0), g.get(v, 0), b.get(v, 0), a.get(v, 255))
				},
				_ => {
					let Some(v) = u32_at(row, x * 4) else {
						break;
					};
					if dib.compression == RGB {
						let [b, g, r, a] = v.to_le_bytes();
						Rgba8::new(r, g, b, if rgb_alpha { a } else { 255 })
					} else {
						let [r, g, b, a] = channels;
						Rgba8::new(r.get(v, 0), g.get(v, 0), b.get(v, 0), a.get(v, 255))
					}
				},
			};
		}
	}
	Ok(Bitmap { width, height, pixels: out })
}

/// RLE8 or RLE4 (`four`) pixels: runs, literal spans, line ends and
/// deltas; what they skip stays transparent.
fn rle(dib: &Dib, data: &[u8], w: usize, h: usize, four: bool) -> Bitmap {
	let mut out = vec![Rgba8::TRANSPARENT; w * h];
	let color = |index: u8| {
		dib.palette
			.get(usize::from(index))
			.copied()
			.unwrap_or(Rgba8::new(0, 0, 0, 255))
	};
	// `y` counts rows in file order (from the bottom unless top-down).
	let (mut x, mut y, mut i) = (0usize, 0usize, 0usize);
	let mut put = |x: usize, y: usize, index: u8| {
		if x < w && y < h {
			let row = if dib.top_down { y } else { h - 1 - y };
			out[row * w + x] = color(index);
		}
	};
	let nibble = |byte: u8, k: usize| {
		if !four {
			byte
		} else if k.is_multiple_of(2) {
			byte >> 4
		} else {
			byte & 0x0f
		}
	};
	while i + 1 < data.len() && y < h {
		let (n, b) = (usize::from(data[i]), data[i + 1]);
		i += 2;
		if n > 0 {
			for k in 0..n {
				put(x, y, nibble(b, k));
				x += 1;
			}
			continue;
		}
		match b {
			0 => (x, y) = (0, y + 1),
			1 => break,
			2 => {
				let (Some(&dx), Some(&dy)) = (data.get(i), data.get(i + 1)) else {
					break;
				};
				i += 2;
				x += usize::from(dx);
				y += usize::from(dy);
			},
			n => {
				let n = usize::from(n);
				let len = if four { n.div_ceil(2) } else { n };
				for k in 0..n {
					let Some(&byte) = data.get(i + if four { k / 2 } else { k }) else {
						break;
					};
					put(x, y, nibble(byte, k));
					x += 1;
				}
				// Literal spans pad to a 16-bit boundary.
				i += len + len % 2;
			},
		}
	}
	Bitmap { width: w as u32, height: h as u32, pixels: out }
}

#[cfg(test)]
mod tests {
	use stencil_color::Rgba8;

	use crate::{Format, Limits, decode, encode_bmp, info};

	/// A BMP file of `width × height` with header fields `bpp`,
	/// `compression`, the bytes after the 40-byte header (masks, palette)
	/// and the pixel bytes; `height` negative for top-down rows.
	fn bmp(
		width: i32,
		height: i32,
		bpp: u16,
		compression: u32,
		extra: &[u8],
		pixels: &[u8],
	) -> Vec<u8> {
		let offset = 14 + 40 + extra.len() as u32;
		let mut out = Vec::new();
		out.extend_from_slice(b"BM");
		out.extend_from_slice(&(offset + pixels.len() as u32).to_le_bytes());
		out.extend_from_slice(&[0; 4]);
		out.extend_from_slice(&offset.to_le_bytes());
		out.extend_from_slice(&40u32.to_le_bytes());
		out.extend_from_slice(&width.to_le_bytes());
		out.extend_from_slice(&height.to_le_bytes());
		out.extend_from_slice(&1u16.to_le_bytes());
		out.extend_from_slice(&bpp.to_le_bytes());
		out.extend_from_slice(&compression.to_le_bytes());
		out.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
		out.extend_from_slice(&2835i32.to_le_bytes());
		out.extend_from_slice(&2835i32.to_le_bytes());
		out.extend_from_slice(&[0; 8]);
		out.extend_from_slice(extra);
		out.extend_from_slice(pixels);
		out
	}

	const RED: Rgba8 = Rgba8::new(255, 0, 0, 255);
	const BLUE: Rgba8 = Rgba8::new(0, 0, 255, 255);
	const WHITE: Rgba8 = Rgba8::new(255, 255, 255, 255);
	const BLACK: Rgba8 = Rgba8::new(0, 0, 0, 255);

	fn pixels(bytes: &[u8]) -> Vec<Rgba8> {
		assert_eq!(Format::sniff(bytes), Some(Format::Bmp));
		decode(Format::Bmp, bytes, Limits::NONE).unwrap().pixels
	}

	#[test]
	fn the_encoders_bmps_read_back() {
		let px = [RED, BLUE, WHITE, Rgba8::new(10, 20, 30, 128)];
		for opaque in [true, false] {
			let px: Vec<_> = px
				.iter()
				.map(|&p| {
					if opaque {
						Rgba8::new(p.0[0], p.0[1], p.0[2], 255)
					} else {
						p
					}
				})
				.collect();
			let mut file = Vec::new();
			encode_bmp(2, 2, &px, &mut file).unwrap();
			assert_eq!(pixels(&file), px, "opaque: {opaque}");
			let meta = info(&file).unwrap();
			assert_eq!((meta.format, meta.width, meta.height), (Format::Bmp, 2, 2));
		}
	}

	#[test]
	fn palettes_and_row_order() {
		// 1-bit, 3×2 bottom-up: the file's first row is the bottom one.
		let palette = [0, 0, 0, 0, 255, 255, 255, 0];
		let rows = [0b1010_0000, 0, 0, 0, 0b0100_0000, 0, 0, 0];
		let file = bmp(3, 2, 1, 0, &palette, &rows);
		assert_eq!(pixels(&file), [BLACK, WHITE, BLACK, WHITE, BLACK, WHITE]);
		// The same rows top-down.
		let file = bmp(3, -2, 1, 0, &palette, &rows);
		assert_eq!(pixels(&file), [WHITE, BLACK, WHITE, BLACK, WHITE, BLACK]);
		// 4-bit, two pixels in one byte, a two-color palette.
		let palette = [0, 0, 255, 0, 255, 0, 0, 0];
		let file = bmp(2, 1, 4, 0, &palette, &[0x01, 0, 0, 0]);
		assert_eq!(pixels(&file), [RED, BLUE]);
		let meta = info(&file).unwrap();
		assert_eq!((meta.depth, meta.color), (4, crate::ColorType::Indexed));
		assert_eq!(meta.density.map(f32::round), Some(72.0));
	}

	#[test]
	fn sixteen_and_thirty_two_bit_masks() {
		// 16-bit default 5-5-5: pure red, pure blue (two pixels, row padded).
		let file = bmp(2, 1, 16, 0, &[], &[0x00, 0x7c, 0x1f, 0x00]);
		assert_eq!(pixels(&file), [RED, BLUE]);
		// 16-bit 5-6-5 through BI_BITFIELDS.
		let masks = [0xf800u32, 0x07e0, 0x001f].map(u32::to_le_bytes).concat();
		let file = bmp(2, 1, 16, 3, &masks, &[0xe0, 0x07, 0x00, 0xf8]);
		assert_eq!(pixels(&file), [Rgba8::new(0, 255, 0, 255), RED]);
		// 32-bit BI_RGB: alpha only when some pixel has it.
		let file = bmp(2, 1, 32, 0, &[], &[255, 0, 0, 0, 0, 0, 255, 0]);
		assert_eq!(pixels(&file), [BLUE, RED]);
		let file = bmp(2, 1, 32, 0, &[], &[255, 0, 0, 128, 0, 0, 255, 0]);
		assert_eq!(pixels(&file), [Rgba8::new(0, 0, 255, 128), Rgba8::new(255, 0, 0, 0)]);
		let dib = &file[14..];
		assert_eq!(crate::decode_dib(dib, Limits::NONE).unwrap().pixels, [BLUE, RED]);
		assert!(crate::decode_dib(&dib[..dib.len() - 1], Limits::NONE).is_err());
	}

	#[test]
	fn run_lengths_fill_and_skip() {
		// RLE8 2×2, bottom-up: a run of two (index 1), end of line, runs of
		// one (index 0, then 1), end of bitmap. (An escape count of 2 is a
		// delta, not a literal: literals hold three or more.)
		let palette = [0, 0, 255, 0, 255, 0, 0, 0];
		let data = [2, 1, 0, 0, 1, 0, 1, 1, 0, 1];
		let file = bmp(2, 2, 8, 1, &palette, &data);
		assert_eq!(pixels(&file), [RED, BLUE, BLUE, BLUE]);
		// RLE4: three pixels alternating 0 and 1, then a delta past the rest.
		let file = bmp(4, 1, 4, 2, &palette, &[3, 0x01, 0, 2, 1, 0, 0, 1]);
		assert_eq!(pixels(&file), [RED, BLUE, RED, Rgba8::TRANSPARENT]);
	}

	#[test]
	fn broken_headers_fail_without_panicking() {
		let file = bmp(2, 1, 24, 0, &[], &[0; 8]);
		for cut in 0..file.len() {
			let _ = decode(Format::Bmp, &file[..cut], Limits::NONE);
			let _ = info(&file[..cut]);
		}
		assert!(decode(Format::Bmp, &bmp(0, 1, 24, 0, &[], &[]), Limits::NONE).is_err());
		assert!(decode(Format::Bmp, &bmp(2, 1, 7, 0, &[], &[0; 8]), Limits::NONE).is_err());
		assert_eq!(
			decode(Format::Bmp, &file, Limits { side: 1, ..Limits::NONE }),
			Err(crate::Error::TooLarge)
		);
	}
}
