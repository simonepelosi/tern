//! PSD and PSB (Photoshop): the flattened composite image that follows the
//! layers, which Photoshop writes for every document saved with "Maximize
//! Compatibility" (its default). Layers themselves are not composited.
//!
//! The composite may be raw, `PackBits` run-length encoded or zlib
//! compressed (with or without Photoshop's row prediction), in bitmap,
//! grayscale, duotone (shown as its gray image), indexed, RGB, CMYK,
//! multichannel or Lab mode at 1, 8, 16 or 32 bits. 32-bit documents hold
//! linear light and are tone-mapped. When the document has transparency
//! (its layer count is negative), the first extra channel is the
//! composite's alpha and the color, which Photoshop mattes against white,
//! is un-matted. CMYK converts naïvely (no ICC profile is applied).

use stencil_color::{Rgba, Rgba8, linear_to_srgb, mul8};

use crate::{
	Bitmap, ColorType, Error, Format, Info, Limits, decode::admit, info::still, malformed, texture,
};

fn be16(b: &[u8], at: usize) -> Option<u16> {
	Some(u16::from_be_bytes(*b.get(at..)?.first_chunk()?))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
	Some(u32::from_be_bytes(*b.get(at..)?.first_chunk()?))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
	Some(u64::from_be_bytes(*b.get(at..)?.first_chunk()?))
}

/// Whether `bytes` start with a PSD (version 1) or PSB (version 2) header.
pub fn sniff(bytes: &[u8]) -> bool {
	bytes.starts_with(b"8BPS") && matches!(be16(bytes, 4), Some(1 | 2)) && bytes.len() >= 26
}

/// The document's color mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
	Bitmap,
	Gray,
	Indexed,
	Rgb,
	Cmyk,
	Multichannel,
	Duotone,
	Lab,
}

impl Mode {
	/// The channels the composite's color needs.
	const fn colors(self, channels: usize) -> usize {
		match self {
			Self::Bitmap | Self::Gray | Self::Indexed | Self::Duotone => 1,
			Self::Rgb | Self::Lab => 3,
			Self::Cmyk => 4,
			Self::Multichannel => {
				if channels >= 3 {
					3
				} else {
					1
				}
			},
		}
	}
}

/// What the file says about its composite.
#[derive(Clone, Debug)]
struct Document<'a> {
	/// PSB (large document format): wider length fields.
	big:          bool,
	channels:     usize,
	width:        usize,
	height:       usize,
	depth:        u16,
	mode:         Mode,
	/// The indexed palette: 256 reds, 256 greens, 256 blues.
	palette:      &'a [u8],
	/// The indexed palette entry that is transparent.
	transparent:  Option<u8>,
	/// Whether the first extra channel is the composite's transparency.
	merged_alpha: bool,
	/// Where the composite (compression method first) starts.
	image:        usize,
}

impl<'a> Document<'a> {
	fn read(bytes: &'a [u8]) -> Result<Self, Error> {
		let truncated = || malformed(stencil_i18n::tr!("error.truncated_psd"));
		if !sniff(bytes) {
			return Err(malformed(stencil_i18n::tr!("error.not_a_psd_image")));
		}
		let big = be16(bytes, 4) == Some(2);
		let channels = usize::from(be16(bytes, 12).ok_or_else(truncated)?);
		let height = be32(bytes, 14).ok_or_else(truncated)? as usize;
		let width = be32(bytes, 18).ok_or_else(truncated)? as usize;
		let depth = be16(bytes, 22).ok_or_else(truncated)?;
		let mode = match be16(bytes, 24).ok_or_else(truncated)? {
			0 => Mode::Bitmap,
			1 => Mode::Gray,
			2 => Mode::Indexed,
			3 => Mode::Rgb,
			4 => Mode::Cmyk,
			7 => Mode::Multichannel,
			8 => Mode::Duotone,
			9 => Mode::Lab,
			other => {
				return Err(malformed(stencil_i18n::tr!(
					"error.unsupported_psd_color_mode",
					other = other.to_string()
				)));
			},
		};
		if !matches!(depth, 1 | 8 | 16 | 32) || (depth == 1) != (mode == Mode::Bitmap) {
			return Err(malformed(stencil_i18n::tr!(
				"error.unsupported_psd_depth",
				depth = depth.to_string()
			)));
		}
		if channels == 0 || channels < mode.colors(channels) {
			return Err(malformed(stencil_i18n::tr!("error.the_psd_lacks_color_channels")));
		}
		// Color mode data.
		let length = be32(bytes, 26).ok_or_else(truncated)? as usize;
		let palette = bytes
			.get(30..30usize.saturating_add(length))
			.ok_or_else(truncated)?;
		if mode == Mode::Indexed && palette.len() < 768 {
			return Err(malformed(stencil_i18n::tr!("error.psd_without_its_palette")));
		}
		// Image resources.
		let at = 30 + length;
		let length = be32(bytes, at).ok_or_else(truncated)? as usize;
		let resources = bytes
			.get(at + 4..(at + 4).saturating_add(length))
			.ok_or_else(truncated)?;
		let transparent = transparency_index(resources);
		// Layer and mask information.
		let at = at + 4 + length;
		let (length, size) = if big {
			(be64(bytes, at).ok_or_else(truncated)?, 8)
		} else {
			(u64::from(be32(bytes, at).ok_or_else(truncated)?), 4)
		};
		let length = usize::try_from(length).map_err(|_| truncated())?;
		let layers = bytes
			.get(at + size..at.saturating_add(size).saturating_add(length))
			.ok_or_else(truncated)?;
		let merged_alpha = layer_count(layers, big).is_some_and(|count| count < 0);
		Ok(Self {
			big,
			channels,
			width,
			height,
			depth,
			mode,
			palette,
			transparent,
			merged_alpha,
			image: at + size + length,
		})
	}

	/// The channel holding the composite's alpha, when it has one.
	fn alpha(&self) -> Option<usize> {
		let colors = self.mode.colors(self.channels);
		(self.merged_alpha && self.channels > colors).then_some(colors)
	}

	/// Bytes per row of one channel.
	fn row(&self) -> Option<usize> {
		self
			.width
			.checked_mul(usize::from(self.depth))
			.map(|bits| bits.div_ceil(8))
	}
}

/// The indexed palette's transparent entry (image resource 1047).
fn transparency_index(resources: &[u8]) -> Option<u8> {
	let mut at = 0;
	while at + 12 <= resources.len() {
		if !matches!(resources.get(at..at + 4)?, b"8BIM" | b"MeSa" | b"PHUT" | b"AgHg" | b"DCSR") {
			return None;
		}
		let id = be16(resources, at + 4)?;
		// The Pascal-string name, padded to an even size with its length byte.
		let name = usize::from(*resources.get(at + 6)?);
		let after_name = at + 6 + (name + 1).next_multiple_of(2);
		let size = be32(resources, after_name)? as usize;
		let data = after_name + 4;
		if id == 1047 {
			return be16(resources, data).and_then(|i| u8::try_from(i).ok());
		}
		at = data.checked_add(size.next_multiple_of(2))?;
	}
	None
}

/// The layer count, from the layer info or (16- and 32-bit documents) the
/// `Lr16`/`Lr32`/`Layr` tagged blocks after the global layer mask. A
/// negative count says the composite's first extra channel is its alpha.
fn layer_count(section: &[u8], big: bool) -> Option<i16> {
	let (length, size) = if big {
		(usize::try_from(be64(section, 0)?).ok()?, 8)
	} else {
		(be32(section, 0)? as usize, 4)
	};
	if length >= 2 {
		return be16(section, size).map(u16::cast_signed);
	}
	// Global layer mask info, then tagged blocks.
	let mut at = size.checked_add(length)?;
	let mask = be32(section, at)? as usize;
	at = at.checked_add(4 + mask)?;
	while at + 12 <= section.len() {
		let signature = section.get(at..at + 4)?;
		if signature != b"8BIM" && signature != b"8B64" {
			return None;
		}
		let key = section.get(at + 4..at + 8)?;
		let long = big
			&& matches!(
				key,
				b"LMsk"
					| b"Lr16"
					| b"Lr32"
					| b"Layr"
					| b"Mt16"
					| b"Mt32"
					| b"Mtrn"
					| b"Alph"
					| b"FMsk"
					| b"lnk2"
					| b"FEid"
					| b"FXid"
					| b"PxSD"
			);
		let (length, header) = if long {
			(usize::try_from(be64(section, at + 8)?).ok()?, 16)
		} else {
			(be32(section, at + 8)? as usize, 12)
		};
		let data = at + header;
		if matches!(key, b"Lr16" | b"Lr32" | b"Layr") {
			return be16(section, data).map(u16::cast_signed);
		}
		at = data.checked_add(length.next_multiple_of(4))?;
	}
	None
}

/// The header's metadata.
pub fn info(bytes: &[u8]) -> Result<Info, Error> {
	let document = Document::read(bytes)?;
	let alpha = document.alpha().is_some();
	let color = match document.mode {
		Mode::Bitmap | Mode::Gray | Mode::Duotone if alpha => ColorType::GrayAlpha,
		Mode::Bitmap | Mode::Gray | Mode::Duotone => ColorType::Gray,
		Mode::Indexed => ColorType::Indexed,
		Mode::Cmyk => ColorType::Cmyk,
		Mode::Rgb | Mode::Lab | Mode::Multichannel if alpha => ColorType::Rgba,
		Mode::Rgb | Mode::Lab | Mode::Multichannel => ColorType::Rgb,
	};
	let (Ok(width), Ok(height)) = (u32::try_from(document.width), u32::try_from(document.height))
	else {
		return Err(Error::TooLarge);
	};
	let depth = u8::try_from(document.depth).unwrap_or(u8::MAX);
	Ok(still(Format::Psd, width, height, depth, color))
}

/// Decodes the composite image.
pub fn decode(bytes: &[u8], limits: Limits) -> Result<Bitmap, Error> {
	let document = Document::read(bytes)?;
	let (width, height) = admit(document.width, document.height, limits)?;
	let alpha = document.alpha();
	let needed = alpha.map_or_else(|| document.mode.colors(document.channels), |a| a + 1);
	let planes = planes(bytes, &document, needed)?;
	let (w, h) = (document.width, document.height);
	let row = document.row().ok_or(Error::TooLarge)?;
	let len = w * h;
	let pixels =
		if document.depth == 32 && matches!(document.mode, Mode::Gray | Mode::Duotone | Mode::Rgb) {
			let float = |plane: &[u8], i: usize| -> f32 {
				let y = i / w;
				let at = y * row + (i % w) * 4;
				plane
					.get(at..)
					.and_then(<[u8]>::first_chunk)
					.map_or_default(|&b| f32::from_be_bytes(b))
			};
			let color = &planes[..document.mode.colors(document.channels)];
			let linear: Vec<Rgba> = (0..len)
				.map(|i| {
					let a = alpha.map_or(1.0, |a| float(&planes[a], i).clamp(0.0, 1.0));
					let mut rgb = match color {
						[r, g, b] => [float(r, i), float(g, i), float(b, i)],
						[v, ..] => [float(v, i); 3],
						[] => [0.0; 3],
					};
					if alpha.is_some() {
						rgb = rgb.map(|c| if a > 0.0 { (c - (1.0 - a)) / a } else { 0.0 });
					}
					Rgba([rgb[0], rgb[1], rgb[2], a])
				})
				.collect();
			texture::tonemap(&linear)
		} else {
			let sample = |plane: &[u8], i: usize| -> u8 { sample8(plane, document.depth, row, w, i) };
			let mut pixels = Vec::with_capacity(len);
			for i in 0..len {
				let px = match document.mode {
					Mode::Bitmap | Mode::Gray | Mode::Duotone => {
						let v = sample(&planes[0], i);
						[v, v, v]
					},
					Mode::Indexed => {
						let index = usize::from(sample(&planes[0], i));
						let p = document.palette;
						[p[index], p[256 + index], p[512 + index]]
					},
					Mode::Rgb => [sample(&planes[0], i), sample(&planes[1], i), sample(&planes[2], i)],
					Mode::Cmyk => {
						let k = sample(&planes[3], i);
						[0, 1, 2].map(|c| mul8(sample(&planes[c], i), k))
					},
					Mode::Multichannel => match planes.len().min(3) {
						3 => [sample(&planes[0], i), sample(&planes[1], i), sample(&planes[2], i)],
						_ => [sample(&planes[0], i); 3],
					},
					Mode::Lab => lab_to_srgb(
						lab_sample(&planes[0], document.depth, row, w, i, false),
						lab_sample(&planes[1], document.depth, row, w, i, true),
						lab_sample(&planes[2], document.depth, row, w, i, true),
					),
				};
				let a = match (alpha, document.mode) {
					(Some(a), _) => sample(&planes[a], i),
					(None, Mode::Indexed) if document.transparent == Some(sample(&planes[0], i)) => 0,
					_ => 255,
				};
				let px = if alpha.is_some() { unmatte(px, a) } else { px };
				pixels.push(Rgba8([px[0], px[1], px[2], a]));
			}
			pixels
		};
	Ok(Bitmap { width, height, pixels })
}

/// Color matted against white at alpha `a`, restored: `(c − (1 − a)) / a`.
fn unmatte(px: [u8; 3], a: u8) -> [u8; 3] {
	if a == 0 {
		return [0; 3];
	}
	let a = u32::from(a);
	px.map(|c| {
		let c = u32::from(c);
		let matte = 255 - a;
		((c.saturating_sub(matte) * 255 + a / 2) / a).min(255) as u8
	})
}

/// Pixel `i`'s sample in an 8-bit rendering of `plane` (rows `row` bytes
/// apart, `width` samples each); 1-bit bitmaps read 1 as black, 32-bit
/// samples are linear and encoded to sRGB.
fn sample8(plane: &[u8], depth: u16, row: usize, width: usize, i: usize) -> u8 {
	let (x, y) = (i % width, i / width);
	let line = y * row;
	match depth {
		1 => {
			let byte = plane.get(line + x / 8).copied().unwrap_or(0);
			if byte & (0x80 >> (x % 8) as u8) == 0 {
				255
			} else {
				0
			}
		},
		8 => plane.get(line + x).copied().unwrap_or(0),
		16 => be16(plane, line + x * 2).map_or_default(texture::unorm16),
		_ => {
			let value = plane
				.get(line + x * 4..)
				.and_then(<[u8]>::first_chunk)
				.map_or_default(|&b| f32::from_be_bytes(b));
			texture::unit8(linear_to_srgb(value.clamp(0.0, 1.0)))
		},
	}
}

/// A Lab sample as `L` in `0..=100` or (`chroma`) `a`/`b` in `-128..=127`.
fn lab_sample(plane: &[u8], depth: u16, row: usize, width: usize, i: usize, chroma: bool) -> f32 {
	let (x, y) = (i % width, i / width);
	let line = y * row;
	let unit = match depth {
		8 => f32::from(plane.get(line + x).copied().unwrap_or(0)) / 255.0,
		16 => f32::from(be16(plane, line + x * 2).unwrap_or(0)) / 65535.0,
		_ => plane
			.get(line + x * 4..)
			.and_then(<[u8]>::first_chunk)
			.map_or_default(|&b| f32::from_be_bytes(b)),
	};
	if chroma {
		unit.mul_add(255.0, -128.0)
	} else {
		unit * 100.0
	}
}

/// CIE L*a*b* (D50, as Photoshop stores it) → sRGB, through XYZ and the
/// Bradford-adapted D50 → sRGB matrix.
fn lab_to_srgb(l: f32, a: f32, b: f32) -> [u8; 3] {
	const DELTA: f32 = 6.0 / 29.0;
	let finv = |t: f32| {
		if t > DELTA {
			t * t * t
		} else {
			3.0 * DELTA * DELTA * (t - 4.0 / 29.0)
		}
	};
	let fy = (l + 16.0) / 116.0;
	let x = 0.964_22 * finv(fy + a / 500.0);
	let y = finv(fy);
	let z = 0.825_21 * finv(fy - b / 200.0);
	let linear = [
		3.133_856f32.mul_add(x, (-1.616_866_7f32).mul_add(y, -0.490_614_6 * z)),
		(-0.978_768_4f32).mul_add(x, 1.916_141_5f32.mul_add(y, 0.033_454 * z)),
		0.071_945_3f32.mul_add(x, (-0.228_991_4f32).mul_add(y, 1.405_242_7 * z)),
	];
	linear.map(|c| texture::unit8(linear_to_srgb(c.clamp(0.0, 1.0))))
}

/// The composite's first `needed` channel planes, each `height` rows of
/// [`Document::row`] bytes.
fn planes(bytes: &[u8], document: &Document<'_>, needed: usize) -> Result<Vec<Vec<u8>>, Error> {
	let truncated = || malformed(stencil_i18n::tr!("error.truncated_psd_image_data"));
	let row = document.row().ok_or(Error::TooLarge)?;
	let h = document.height;
	let plane = row.checked_mul(h).ok_or(Error::TooLarge)?;
	let at = document.image;
	let compression = be16(bytes, at).ok_or_else(truncated)?;
	let data = bytes.get(at + 2..).ok_or_else(truncated)?;
	match compression {
		0 => (0..needed)
			.map(|c| {
				let start = c * plane;
				data
					.get(start..start + plane)
					.map(<[u8]>::to_vec)
					.ok_or_else(truncated)
			})
			.collect(),
		1 => {
			let count = if document.big { 4 } else { 2 };
			let rows = document.channels.checked_mul(h).ok_or(Error::TooLarge)?;
			let table = data.get(..rows * count).ok_or_else(truncated)?;
			let mut at = rows * count;
			let mut planes = Vec::with_capacity(needed);
			let mut lengths = table.chunks_exact(count).map(|c| match *c {
				[a, b] => usize::from(u16::from_be_bytes([a, b])),
				[a, b, c, d] => u32::from_be_bytes([a, b, c, d]) as usize,
				_ => 0,
			});
			for _ in 0..needed {
				let mut out = vec![0; plane];
				for line in out.chunks_exact_mut(row.max(1)).take(h) {
					let length = lengths.next().ok_or_else(truncated)?;
					let packed = data.get(at..at + length).ok_or_else(truncated)?;
					at += length;
					unpack_bits(packed, line)?;
				}
				planes.push(out);
			}
			Ok(planes)
		},
		2 | 3 => {
			let total = plane.checked_mul(needed).ok_or(Error::TooLarge)?;
			let mut inflated = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, total)
				.or_else(|e| match e.status {
					// Only the needed channels' worth may be read before the
					// limit stops it; anything else is broken data.
					miniz_oxide::inflate::TINFLStatus::HasMoreOutput => Ok(e.output),
					_ => Err(malformed(stencil_i18n::tr!(
						"error.bad_psd_zlib_data",
						detail = format!("{:?}", e.status)
					))),
				})?;
			if inflated.len() < total {
				return Err(truncated());
			}
			if compression == 3 {
				for line in inflated.chunks_exact_mut(row.max(1)) {
					unpredict(line, document.depth, document.width);
				}
			}
			Ok(inflated
				.chunks_exact(plane.max(1))
				.map(<[u8]>::to_vec)
				.collect())
		},
		other => Err(malformed(stencil_i18n::tr!(
			"error.unsupported_psd_compression",
			other = other.to_string()
		))),
	}
}

/// Expands one `PackBits` row into `out` (extra output is dropped, as
/// Photoshop's reader does; missing output is an error).
#[expect(clippy::cast_possible_wrap, reason = "PackBits headers are signed bytes")]
fn unpack_bits(packed: &[u8], out: &mut [u8]) -> Result<(), Error> {
	let (mut at, mut x) = (0, 0);
	while x < out.len() {
		let Some(&header) = packed.get(at) else {
			return Err(malformed(stencil_i18n::tr!("error.truncated_psd_run_length_row")));
		};
		at += 1;
		let n = header as i8;
		if n >= 0 {
			let count = usize::from(header) + 1;
			let literal = packed
				.get(at..at + count)
				.ok_or_else(|| malformed(stencil_i18n::tr!("error.truncated_psd_run_length_row")))?;
			at += count;
			let take = count.min(out.len() - x);
			out[x..x + take].copy_from_slice(&literal[..take]);
			x += take;
		} else if n != -128 {
			let count = usize::from(n.unsigned_abs()) + 1;
			let &value = packed
				.get(at)
				.ok_or_else(|| malformed(stencil_i18n::tr!("error.truncated_psd_run_length_row")))?;
			at += 1;
			let take = count.min(out.len() - x);
			out[x..x + take].fill(value);
			x += take;
		}
	}
	Ok(())
}

/// Undoes Photoshop's zlib row prediction: byte deltas at 8 bits,
/// big-endian 16-bit deltas at 16, and at 32 byte deltas over the row's
/// four byte planes (all high bytes first), reassembled into samples.
fn unpredict(line: &mut [u8], depth: u16, width: usize) {
	match depth {
		16 => {
			let mut previous = 0u16;
			for pair in line.as_chunks_mut::<2>().0 {
				previous = previous.wrapping_add(u16::from_be_bytes(*pair));
				*pair = previous.to_be_bytes();
			}
		},
		32 => {
			for i in 1..line.len() {
				line[i] = line[i].wrapping_add(line[i - 1]);
			}
			let planes = line.to_vec();
			for (x, sample) in line
				.as_chunks_mut::<4>()
				.0
				.iter_mut()
				.enumerate()
				.take(width)
			{
				for (b, byte) in sample.iter_mut().enumerate() {
					*byte = planes[b * width + x];
				}
			}
		},
		_ => {
			for i in 1..line.len() {
				line[i] = line[i].wrapping_add(line[i - 1]);
			}
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::decode;

	/// A PSD file: header, color mode data, no resources unless given, a
	/// layer section with `layers` (none when `None`), then the composite.
	fn psd(
		(channels, width, height, depth, mode): (u16, u32, u32, u16, u16),
		mode_data: &[u8],
		resources: &[u8],
		layers: Option<i16>,
		image: &[u8],
	) -> Vec<u8> {
		let mut out = b"8BPS".to_vec();
		out.extend(1u16.to_be_bytes());
		out.extend([0; 6]);
		out.extend(channels.to_be_bytes());
		out.extend(height.to_be_bytes());
		out.extend(width.to_be_bytes());
		out.extend(depth.to_be_bytes());
		out.extend(mode.to_be_bytes());
		out.extend((mode_data.len() as u32).to_be_bytes());
		out.extend(mode_data);
		out.extend((resources.len() as u32).to_be_bytes());
		out.extend(resources);
		match layers {
			Some(count) => {
				// Layer info holding only the count (layer records omitted).
				out.extend(10u32.to_be_bytes());
				out.extend(2u32.to_be_bytes());
				out.extend(count.to_be_bytes());
				out.extend(0u32.to_be_bytes());
			},
			None => out.extend(0u32.to_be_bytes()),
		}
		out.extend(image);
		out
	}

	fn raw(planes: &[&[u8]]) -> Vec<u8> {
		let mut out = 0u16.to_be_bytes().to_vec();
		for plane in planes {
			out.extend(*plane);
		}
		out
	}

	fn pixels(bytes: &[u8]) -> Vec<Rgba8> {
		assert_eq!(Format::sniff(bytes), Some(Format::Psd));
		decode(Format::Psd, bytes, Limits::NONE).unwrap().pixels
	}

	#[test]
	fn raw_rgb_and_saved_selections() {
		let image = raw(&[&[255, 0], &[0, 255], &[0, 0], &[9, 9]]);
		// A fourth channel without transparency is a saved selection.
		let file = psd((4, 2, 1, 8, 3), &[], &[], None, &image);
		assert_eq!(pixels(&file), [Rgba8([255, 0, 0, 255]), Rgba8([0, 255, 0, 255])]);
		let meta = crate::info(&file).unwrap();
		assert_eq!((meta.width, meta.height, meta.color), (2, 1, ColorType::Rgb));
	}

	#[test]
	fn rle_composite_with_merged_transparency() {
		// Two rows of 3 per channel: R = [run 3 × 255], G = literal, B = run
		// of 0, alpha = 255, 128, 0 in each row.
		let rows: [&[u8]; 8] = [
			&[0xfe, 255],
			&[0xfe, 255],
			&[2, 10, 20, 30],
			&[2, 10, 20, 30],
			&[0xfe, 0],
			&[0xfe, 0],
			&[2, 255, 128, 0],
			&[2, 255, 128, 0],
		];
		let mut image = 1u16.to_be_bytes().to_vec();
		for row in rows {
			image.extend((row.len() as u16).to_be_bytes());
		}
		for row in rows {
			image.extend(row);
		}
		let file = psd((4, 3, 2, 8, 3), &[], &[], Some(-1), &image);
		let px = pixels(&file);
		assert_eq!(px[0], Rgba8([255, 10, 0, 255]));
		// Matted against white at half alpha: (20 − 127) clamps to 0.
		assert_eq!(px[1], Rgba8([255, 0, 0, 128]));
		assert_eq!(px[2], Rgba8([0, 0, 0, 0]));
		assert_eq!(px[3..], px[..3]);
		assert_eq!(crate::info(&file).unwrap().color, ColorType::Rgba);
	}

	#[test]
	fn gray_sixteen_bit_bitmap_and_indexed() {
		let gray16 = psd((1, 2, 1, 16, 1), &[], &[], None, &raw(&[&[0xff, 0xff, 0x80, 0x00]]));
		assert_eq!(pixels(&gray16), [Rgba8([255, 255, 255, 255]), Rgba8([128, 128, 128, 255])]);
		// Bitmap: 1 is black; rows pad to bytes.
		let bitmap = psd((1, 3, 1, 1, 0), &[], &[], None, &raw(&[&[0b0100_0000]]));
		let (w, k) = (Rgba8([255, 255, 255, 255]), Rgba8([0, 0, 0, 255]));
		assert_eq!(pixels(&bitmap), [w, k, w]);
		let mut palette = vec![0; 768];
		palette[1] = 200;
		palette[256 + 2] = 100;
		// Resource 1047: entry 2 is transparent.
		let mut resources = b"8BIM".to_vec();
		resources.extend(1047u16.to_be_bytes());
		resources.extend([0, 0]);
		resources.extend(2u32.to_be_bytes());
		resources.extend(2u16.to_be_bytes());
		let indexed = psd((1, 3, 1, 8, 2), &palette, &resources, None, &raw(&[&[1, 2, 0]]));
		assert_eq!(pixels(&indexed), [
			Rgba8([200, 0, 0, 255]),
			Rgba8([0, 100, 0, 0]),
			Rgba8([0, 0, 0, 255])
		]);
	}

	#[test]
	fn cmyk_lab_and_float() {
		// Stored CMYK is inverted: 255 is no ink.
		let cmyk = psd((4, 1, 1, 8, 4), &[], &[], None, &raw(&[&[255], &[0], &[255], &[255]]));
		assert_eq!(pixels(&cmyk), [Rgba8([255, 0, 255, 255])]);
		let lab = psd((3, 2, 1, 8, 9), &[], &[], None, &raw(&[&[255, 0], &[128, 128], &[128, 128]]));
		let px = pixels(&lab);
		assert!(px[0].0.iter().all(|&c| c >= 253), "{:?}", px[0]);
		assert!(px[1].0[..3].iter().all(|&c| c <= 2), "{:?}", px[1]);
		let one = 1f32.to_be_bytes();
		let half = 0.5f32.to_be_bytes();
		let float = psd((3, 1, 1, 32, 3), &[], &[], None, &raw(&[&one, &half, &[0; 4]]));
		assert_eq!(pixels(&float), [Rgba8([255, 188, 0, 255])]);
	}

	#[test]
	fn zip_stops_after_the_composite_channels() {
		// A stored block missing the last sample and four-byte zlib checksum.
		let samples = [10, 20, 30, 40, 50, 60, 70, 80];
		let data = miniz_oxide::deflate::compress_to_vec_zlib(&samples, 0);
		for compression in [2u16, 3] {
			let mut image = compression.to_be_bytes().to_vec();
			image.extend(&data[..data.len() - 5]);

			// A saved selection can be skipped, but merged alpha is required.
			let file = psd((4, 1, 2, 8, 3), &[], &[], None, &image);
			assert_eq!(pixels(&file), [Rgba8([10, 30, 50, 255]), Rgba8([20, 40, 60, 255])]);
			let file = psd((4, 1, 2, 8, 3), &[], &[], Some(-1), &image);
			assert!(decode(Format::Psd, &file, Limits::NONE).is_err());
		}
	}

	#[test]
	fn zip_with_prediction() {
		let deltas = [10u8, 5, 5, 200, 56];
		let mut data = 3u16.to_be_bytes().to_vec();
		data.extend(miniz_oxide::deflate::compress_to_vec_zlib(&deltas, 6));
		let file = psd((1, 5, 1, 8, 1), &[], &[], None, &data);
		let values: Vec<u8> = pixels(&file).iter().map(|p| p.0[0]).collect();
		assert_eq!(values, [10, 15, 20, 220, 20]);
		let mut line = [0x00, 0x01, 0x00, 0x01];
		unpredict(&mut line, 16, 2);
		assert_eq!(line, [0x00, 0x01, 0x00, 0x02]);
		// 32-bit: byte planes [a0 b0][a1 b1]… delta-coded across the row.
		let mut line = [1, 1, 0, 0, 0, 0, 0, 0];
		unpredict(&mut line, 32, 2);
		assert_eq!(line, [1, 2, 2, 2, 2, 2, 2, 2]);
	}

	#[test]
	fn malformed_input_errors() {
		let file = psd((3, 2, 2, 8, 3), &[], &[], Some(1), &raw(&[&[1; 4], &[2; 4], &[3; 4]]));
		assert!(decode(Format::Psd, &file, Limits::NONE).is_ok());
		for cut in 0..file.len() {
			assert!(decode(Format::Psd, &file[..cut], Limits::NONE).is_err(), "cut {cut}");
		}
		assert!(
			decode(Format::Psd, &psd((2, 1, 1, 8, 3), &[], &[], None, &raw(&[])), Limits::NONE)
				.is_err()
		);
		assert!(
			decode(Format::Psd, &psd((1, 1, 1, 12, 1), &[], &[], None, &raw(&[&[0]])), Limits::NONE)
				.is_err()
		);
		assert_eq!(
			decode(Format::Psd, &file, Limits { side: 1, ..Limits::NONE }),
			Err(Error::TooLarge)
		);
	}
}
