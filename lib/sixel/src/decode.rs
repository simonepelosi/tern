//! DCS parsing, raster measurement and SIXEL band replay.

use stencil_color::Rgba8;
use stencil_image::Bitmap;

use crate::{Error, MAX_SIXEL_BYTES};

const MAX_DECODED_PIXELS: usize = 4 * 1024 * 1024;
const MAX_IMAGE_EDGE: usize = 8192;

fn decimal(bytes: &[u8], mut index: usize) -> (usize, usize) {
	let mut value = 0usize;
	while let Some(&digit @ b'0'..=b'9') = bytes.get(index) {
		value = value
			.saturating_mul(10)
			.saturating_add((digit - b'0') as usize);
		index += 1;
	}
	(value, index)
}
#[derive(Clone)]
struct Commands<'a> {
	bytes: &'a [u8],
	index: usize,
}

enum Command {
	Sixel(u8, usize),
	Color([usize; 5], usize),
	Raster([usize; 4]),
	CarriageReturn,
	Newline,
}

impl Commands<'_> {
	fn parameters<const N: usize>(&mut self) -> ([usize; N], usize) {
		let mut values = [0; N];
		let mut count = 0;
		loop {
			let (value, end) = decimal(self.bytes, self.index);
			if count < N {
				values[count] = value;
			}
			count += 1;
			self.index = end;
			if self.bytes.get(self.index) != Some(&b';') {
				break;
			}
			self.index += 1;
		}
		(values, count)
	}
}

impl Iterator for Commands<'_> {
	type Item = Command;

	fn next(&mut self) -> Option<Self::Item> {
		while let Some(&byte) = self.bytes.get(self.index) {
			self.index += 1;
			match byte {
				b'?'..=b'~' => return Some(Command::Sixel(byte - b'?', 1)),
				b'!' => {
					let (repeat, end) = decimal(self.bytes, self.index);
					self.index = end;
					if let Some(&value @ b'?'..=b'~') = self.bytes.get(end) {
						self.index += 1;
						return Some(Command::Sixel(value - b'?', repeat.max(1)));
					}
				},
				b'#' => {
					let (values, count) = self.parameters();
					return Some(Command::Color(values, count));
				},
				b'"' => return Some(Command::Raster(self.parameters().0)),
				b'$' => return Some(Command::CarriageReturn),
				b'-' => return Some(Command::Newline),
				0x18 | 0x1a | 0x1b | 0x80..=0x9f => {
					self.index = self.bytes.len();
					return None;
				},
				_ => {},
			}
		}
		None
	}
}

/// Decode one SIXEL control string with 7-bit or C1 framing and RGB or HLS
/// registers. Raster attributes and painted bands determine the bitmap size.
///
/// # Errors
/// Rejects missing introducers, input over [`MAX_SIXEL_BYTES`], and images
/// over 8192 pixels on either side or 4,194,304 pixels in total. The limits
/// also apply to transparent spans. Repeated overpainting is bounded
/// separately.
pub fn decode(bytes: &[u8]) -> Result<Bitmap, Error> {
	if bytes.len() > MAX_SIXEL_BYTES {
		return Err(Error::PayloadLimit);
	}
	let start = bytes
		.array_windows()
		.position(|pair| pair == b"\x1bP")
		.map(|i| i + 2)
		.or_else(|| bytes.iter().position(|&byte| byte == 0x90).map(|i| i + 1))
		.ok_or(Error::MissingDcs)?;
	let q = bytes[start..]
		.iter()
		.position(|&byte| byte == b'q')
		.map(|i| start + i)
		.ok_or(Error::MissingQ)?;
	let header = &bytes[start..q];
	let transparent = header
		.split(|&byte| byte == b';')
		.nth(1)
		.is_some_and(|parameter| decimal(parameter, 0).0 == 1);
	let commands = Commands { bytes, index: q + 1 };
	let (mut width, mut height, mut x, mut y) = (1_usize, 1_usize, 0_usize, 0_usize);
	// Trailing transparent spans do not enlarge the bitmap, but their combined
	// bounding box must still fit, even across carriage returns and rasters.
	let (mut span_width, mut span_height) = (1, 1);
	// Bound expansion of short repeats that repaint the same scanlines.
	let mut writes_left = MAX_DECODED_PIXELS * 16;
	for command in commands.clone() {
		match command {
			Command::Sixel(bits, repeat) => {
				x = x.saturating_add(repeat);
				span_width = span_width.max(x);
				span_height = span_height.max(y + 6);
				if bits != 0 {
					writes_left = writes_left
						.checked_sub(repeat.saturating_mul(bits.count_ones() as usize))
						.ok_or(Error::DecodeDimensions)?;
					width = width.max(x);
					height = height.max(y + 6);
				}
			},
			Command::Raster(values) => {
				width = width.max(values[2]);
				height = height.max(values[3]);
			},
			Command::CarriageReturn => {
				x = 0;
				continue;
			},
			Command::Newline => {
				x = 0;
				// At most one newline per input byte, even on 32-bit targets.
				y += 6;
				continue;
			},
			Command::Color(..) => continue,
		}
		let w = width.max(span_width);
		let h = height.max(span_height);
		if w > MAX_IMAGE_EDGE || h > MAX_IMAGE_EDGE || w * h > MAX_DECODED_PIXELS {
			return Err(Error::DecodeDimensions);
		}
	}
	let mut palette = default_palette();
	let background = if transparent {
		Rgba8::TRANSPARENT
	} else {
		palette[0]
	};
	let mut pixels = vec![background; width * height];
	let mut color = palette[0];
	x = 0;
	y = 0;
	for command in commands {
		match command {
			Command::Sixel(bits, repeat) => {
				for bit in 0..6 {
					if bits & (1 << bit) != 0 {
						let start = (y + bit) * width + x;
						pixels[start..start + repeat].fill(color);
					}
				}
				x += repeat;
			},
			Command::Color(values, count) => {
				let index = values[0].min(palette.len() - 1);
				if count >= 5 {
					match values[1] {
						1 => palette[index] = hls(values[2], values[3], values[4]),
						2 => {
							palette[index] =
								Rgba8([percent(values[2]), percent(values[3]), percent(values[4]), 255]);
						},
						_ => {},
					}
				}
				color = palette[index];
			},
			Command::CarriageReturn => x = 0,
			Command::Newline => {
				x = 0;
				y += 6;
			},
			Command::Raster(_) => {},
		}
	}
	Ok(Bitmap { width: width as u32, height: height as u32, pixels })
}

fn percent(value: usize) -> u8 {
	((value.min(100) * 255 + 50) / 100) as u8
}

fn default_palette() -> [Rgba8; 256] {
	let mut palette = [Rgba8([255; 4]); 256];
	let base = [
		[0, 0, 0],
		[20, 20, 80],
		[80, 13, 13],
		[20, 80, 20],
		[80, 20, 80],
		[20, 80, 80],
		[80, 80, 20],
		[53, 53, 53],
		[26, 26, 26],
		[33, 33, 60],
		[60, 26, 26],
		[33, 60, 33],
		[60, 33, 60],
		[33, 60, 60],
		[60, 60, 33],
		[80, 80, 80],
	];
	for (entry, color) in palette.iter_mut().zip(base) {
		let [r, g, b] = color.map(percent);
		*entry = Rgba8([r, g, b, 255]);
	}
	for index in 0..216 {
		palette[index + 16] = Rgba8([
			percent(index / 36 * 20),
			percent(index / 6 % 6 * 20),
			percent(index % 6 * 20),
			255,
		]);
	}
	for level in 0..24 {
		let value = percent(level * 100 / 23);
		palette[232 + level] = Rgba8([value, value, value, 255]);
	}
	palette
}

fn hls(hue: usize, lightness: usize, saturation: usize) -> Rgba8 {
	let hue = ((hue % 360 + 240) % 360) as f64 / 60.0;
	let lightness = lightness.min(100) as f64 / 100.0;
	let saturation = saturation.min(100) as f64 / 100.0;
	let chroma = (1.0 - (lightness + lightness - 1.0).abs()) * saturation;
	let secondary = chroma * (1.0 - (hue % 2.0 - 1.0).abs());
	let rgb = match hue as usize {
		0 => [chroma, secondary, 0.0],
		1 => [secondary, chroma, 0.0],
		2 => [0.0, chroma, secondary],
		3 => [0.0, secondary, chroma],
		4 => [secondary, 0.0, chroma],
		_ => [chroma, 0.0, secondary],
	};
	let [r, g, b] = rgb.map(|channel| ((channel + lightness - chroma / 2.0) * 255.0).round() as u8);
	Rgba8([r, g, b, 255])
}
