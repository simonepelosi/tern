//! Shrinking a picture as it decodes ([`Format::shrink`]).
//!
//! A page-long screenshot takes over 100 MB decoded, for a thumbnail of a
//! few hundred px. A PNG is averaged into its final size row by row and a
//! JPEG decodes at ½ to ⅛ size, so neither is ever in memory whole; other
//! formats decode whole first, up to [`WHOLE`].

use std::io::Cursor;

use stencil_color::{PremulRgba8, Rgba8};

use crate::{
	Bitmap, Error, Format, Limits, Orientation, PremulBitmap, decode,
	decode::{admit, orientation},
	decode_reduced, malformed, read_info,
};

/// The largest images that shrink without being decoded whole.
const SOURCE: Limits = Limits { side: 16_384, pixels: 64 << 20 };

/// The largest images decoded whole.
const WHOLE: Limits = Limits { side: SOURCE.side, pixels: Limits::EMBEDDED.pixels };

/// The part of an upright image [`Format::shrink`] keeps and the size it
/// comes out at, as `[x, y]` and `[width, height]` in px.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crop {
	/// The part's top left corner.
	pub at:   [u32; 2],
	/// The part's size.
	pub size: [u32; 2],
	/// The size it is drawn at: at least 1 px and at most [`Self::size`].
	pub to:   [u32; 2],
}

impl Crop {
	/// All of an image of `size`, its long side at most `side` px, never
	/// upscaled.
	pub fn fit(size: [u32; 2], side: u32) -> Self {
		let long = size[0].max(size[1]);
		let to = if long <= side {
			size
		} else {
			size.map(|n| scaled(n, side, long))
		};
		Self { at: [0, 0], size, to }
	}

	/// Whether it lies within a `width × height` image.
	fn inside(&self, width: u32, height: u32) -> bool {
		let within = |axis: usize, len: u32| {
			(1..=self.size[axis]).contains(&self.to[axis])
				&& self.at[axis]
					.checked_add(self.size[axis])
					.is_some_and(|end| end <= len)
		};
		within(0, width) && within(1, height)
	}

	/// The same part of the image decoded at `1 / 2^shift` of its size, to
	/// `bitmap`.
	fn reduced(&self, shift: u32, bitmap: &Bitmap) -> Self {
		let mut crop = *self;
		for (axis, len) in [bitmap.width, bitmap.height].into_iter().enumerate() {
			let end = (self.at[axis] + self.size[axis])
				.div_ceil(1 << shift)
				.min(len);
			crop.at[axis] = self.at[axis] >> shift;
			crop.size[axis] = end.saturating_sub(crop.at[axis]);
			crop.to[axis] = self.to[axis].min(crop.size[axis]);
		}
		crop
	}

	/// Cuts and shrinks the decoded image `bitmap`; `None` when the part is
	/// not inside it.
	fn of(&self, bitmap: &Bitmap) -> Option<PremulBitmap> {
		if !self.inside(bitmap.width, bitmap.height) {
			return None;
		}
		let [x, y] = self.at.map(|n| n as usize);
		let [w, h] = self.size.map(|n| n as usize);
		let mut shrink = Shrink::new(self);
		for row in bitmap
			.pixels
			.chunks_exact(bitmap.width as usize)
			.skip(y)
			.take(h)
		{
			shrink.push(&row[x..x + w], Rgba8::premultiply);
		}
		shrink.finish()
	}
}

/// `n` scaled by `to / from`, rounded up.
#[expect(clippy::cast_possible_truncation, reason = "scaled down, it stays within `n`")]
fn scaled(n: u32, to: u32, from: u32) -> u32 {
	(u64::from(n) * u64::from(to)).div_ceil(u64::from(from)) as u32
}

impl Format {
	/// Whether [`Self::shrink`] takes a still of `width × height` px: up to
	/// 16,384 px a side, with 64 megapixels for the formats that shrink as
	/// they decode (PNG, JPEG) and 16 for the others.
	pub const fn shrinks(self, width: u32, height: u32) -> bool {
		let limits = match self {
			Self::Png | Self::Jpeg => SOURCE,
			_ => WHOLE,
		};
		limits.allow(width, height)
	}

	/// Decodes the part `crop` of the image `bytes`, area averaged to its
	/// size (a JPEG decoded reduced may come out smaller), without holding
	/// more than 16 megapixels of the source at once.
	///
	/// `None` when the image does not decode, is too large
	/// ([`Self::shrinks`]; also a large interlaced or EXIF-rotated PNG and a
	/// large JPEG with no reduced decode) or `crop` reaches past it.
	///
	/// ```
	/// use stencil_color::Rgba8;
	/// use stencil_image::{Crop, Format, encode_png};
	///
	/// let mut png = Vec::new();
	/// encode_png(2, 6000, &[Rgba8::new(255, 0, 0, 255); 12_000], &mut png)?;
	/// let middle = Crop { at: [0, 2999], size: [2, 2], to: [1, 1] };
	/// let pixel = Format::Png.shrink(&png, middle).expect("a PNG");
	/// assert_eq!(pixel.pixels[0].0, [255, 0, 0, 255]);
	/// # std::io::Result::Ok(())
	/// ```
	pub fn shrink(self, bytes: &[u8], crop: Crop) -> Option<PremulBitmap> {
		let _span = tracing::debug_span!("shrink", format = ?self, bytes = bytes.len()).entered();
		// Whole at its own size, decoding straight into place is cheaper.
		let plain = crop.at == [0, 0] && crop.size == crop.to;
		if !plain {
			let shrunk = match self {
				Self::Png => png(bytes, &crop),
				Self::Jpeg => jpeg(bytes, &crop),
				_ => Ok(None),
			};
			if let Some(bitmap) = shrunk.ok()? {
				return Some(bitmap);
			}
		}
		let bitmap = decode(self, bytes, WHOLE).ok()?;
		if plain && crop.size == [bitmap.width, bitmap.height] {
			return Some(bitmap.premultiply());
		}
		crop.of(&bitmap)
	}
}

/// Shrinks a PNG as its rows decode, stopping below the part. `None` when
/// its rows do not come upright, top to bottom (interlaced, EXIF-rotated).
fn png(bytes: &[u8], crop: &Crop) -> Result<Option<PremulBitmap>, Error> {
	let mut decoder = png::Decoder::new(Cursor::new(bytes));
	decoder.set_transformations(png::Transformations::normalize_to_color8());
	let mut reader = decoder.read_info().map_err(malformed)?;
	let info = reader.info();
	let (width, height) = admit(info.width as usize, info.height as usize, SOURCE)?;
	if info.interlaced
		|| orientation(info.exif_metadata.as_deref()) != Orientation::Normal
		|| !crop.inside(width, height)
	{
		return Ok(None);
	}
	let (color, _) = reader.output_color_type();
	let [x, y] = crop.at.map(|n| n as usize);
	let [w, h] = crop.size.map(|n| n as usize);
	let mut shrink = Shrink::new(crop);
	let mut line = 0;
	while line < y + h
		&& let Some(row) = reader.next_row().map_err(malformed)?
	{
		line += 1;
		if line <= y {
			continue;
		}
		let row = row.data();
		match color {
			png::ColorType::Rgba => {
				shrink.push(&row.as_chunks().0[x..x + w], |px| Rgba8(px).premultiply());
			},
			png::ColorType::Rgb => {
				shrink.push(&row.as_chunks().0[x..x + w], |[r, g, b]| PremulRgba8([r, g, b, 255]));
			},
			png::ColorType::GrayscaleAlpha => {
				shrink.push(&row.as_chunks().0[x..x + w], |[v, a]| Rgba8([v, v, v, a]).premultiply());
			},
			png::ColorType::Grayscale => {
				shrink.push(&row[x..x + w], |v| PremulRgba8([v, v, v, 255]));
			},
			png::ColorType::Indexed => {
				return Err(malformed(stencil_i18n::tr!("error.unexpanded_png_palette")));
			},
		}
	}
	Ok(shrink.finish())
}

/// Shrinks a JPEG from the coarsest DCT scale that still resolves the part,
/// or a coarser one to stay within [`WHOLE`]. `None` when it decodes whole:
/// it hardly shrinks, or its coding has no reduced decode.
fn jpeg(bytes: &[u8], crop: &Crop) -> Result<Option<PremulBitmap>, Error> {
	let info = read_info(Format::Jpeg, bytes)?;
	if !crop.inside(info.width, info.height) {
		return Ok(None);
	}
	let ratio = (crop.size[0] / crop.to[0]).min(crop.size[1] / crop.to[1]);
	let holds =
		|shift: u32| WHOLE.allow(info.width.div_ceil(1 << shift), info.height.div_ceil(1 << shift));
	let mut shift = ratio.ilog2().min(3);
	while shift < 3 && !holds(shift) {
		shift += 1;
	}
	if shift == 0 {
		return Ok(None);
	}
	let Some(reduced) = decode_reduced(Format::Jpeg, bytes, SOURCE, shift)? else {
		return Ok(None);
	};
	// A progressive file's software decode is always ⅛.
	if reduced.shift > shift && holds(0) {
		return Ok(None);
	}
	Ok(crop
		.reduced(reduced.shift, &reduced.bitmap)
		.of(&reduced.bitmap))
}

/// Averages the rows of a part, pushed top to bottom, into its final size.
///
/// Along each axis a source pixel is as many units long as the result has
/// pixels, and a result pixel as many as the source has, so both sides are
/// equally long and every overlap is a whole number: the means are exact.
struct Shrink {
	/// Source and result size.
	size: [u32; 2],
	to:   [u32; 2],
	/// The source row, averaged across.
	line: Vec<[u32; 4]>,
	/// The result row being summed, and the units it still lacks.
	sum:  Vec<[u64; 4]>,
	room: u32,
	out:  Vec<PremulRgba8>,
}

impl Shrink {
	fn new(crop: &Crop) -> Self {
		let width = crop.to[0] as usize;
		Self {
			size: crop.size,
			to:   crop.to,
			line: vec![[0; 4]; width],
			sum:  vec![[0; 4]; width],
			room: crop.size[1],
			out:  Vec::with_capacity(width * crop.to[1] as usize),
		}
	}

	/// Adds the next source row, its pixels premultiplied by `load`.
	#[expect(clippy::cast_possible_truncation, reason = "means of bytes are bytes")]
	fn push<P: Copy>(&mut self, row: &[P], load: impl Fn(P) -> PremulRgba8) {
		self.line.fill([0; 4]);
		let (mut x, mut room) = (0, self.size[0]);
		for &px in row {
			let px = load(px).0;
			let mut left = self.to[0];
			while left > 0 {
				let part = left.min(room);
				for (sum, channel) in self.line[x].iter_mut().zip(px) {
					*sum += u32::from(channel) * part;
				}
				left -= part;
				room -= part;
				if room == 0 {
					x += 1;
					room = self.size[0];
				}
			}
		}
		let area = u64::from(self.size[0]) * u64::from(self.size[1]);
		let mut left = self.to[1];
		while left > 0 {
			let part = left.min(self.room);
			for (sum, line) in self.sum.iter_mut().zip(&self.line) {
				for (sum, &channel) in sum.iter_mut().zip(line) {
					*sum += u64::from(channel) * u64::from(part);
				}
			}
			left -= part;
			self.room -= part;
			if self.room == 0 {
				self.room = self.size[1];
				self.out.extend(
					self
						.sum
						.iter()
						.map(|sum| PremulRgba8(sum.map(|n| ((n + area / 2) / area) as u8))),
				);
				self.sum.fill([0; 4]);
			}
		}
	}

	/// The result, once every row was pushed.
	fn finish(self) -> Option<PremulBitmap> {
		let [width, height] = self.to;
		(self.out.len() == width as usize * height as usize).then_some(Bitmap {
			width,
			height,
			pixels: self.out,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{encode_bmp, encode_jpeg, encode_png, exif::tests::Rng};

	fn noise(w: u32, h: u32) -> Bitmap {
		let mut rng = Rng(7);
		let pixels = (0..w * h)
			.map(|_| Rgba8(std::array::from_fn(|_| rng.next() as u8)))
			.collect();
		Bitmap { width: w, height: h, pixels }
	}

	fn encoded(bitmap: &Bitmap) -> Vec<u8> {
		let mut png = Vec::new();
		encode_png(bitmap.width, bitmap.height, &bitmap.pixels, &mut png).expect("PNG");
		png
	}

	/// The mean of `crop`'s source under result pixel `(x, y)`, by its areas.
	fn mean(bitmap: &Bitmap, crop: &Crop, x: u32, y: u32) -> [u8; 4] {
		let overlap = |axis: usize, out: u32, src: u32| {
			let ratio = f64::from(crop.size[axis]) / f64::from(crop.to[axis]);
			let (lo, hi) = (f64::from(out) * ratio, f64::from(out + 1) * ratio);
			(hi.min(f64::from(src + 1)) - lo.max(f64::from(src))).max(0.0) / ratio
		};
		let mut sum = [0.0; 4];
		for sy in 0..crop.size[1] {
			for sx in 0..crop.size[0] {
				let at = (crop.at[1] + sy) * bitmap.width + crop.at[0] + sx;
				let px = bitmap.pixels[at as usize].premultiply().0;
				let weight = overlap(0, x, sx) * overlap(1, y, sy);
				for (sum, channel) in sum.iter_mut().zip(px) {
					*sum += f64::from(channel) * weight;
				}
			}
		}
		sum.map(|n| n.round() as u8)
	}

	#[test]
	fn a_part_comes_out_as_the_mean_of_what_each_pixel_covers() {
		let source = noise(23, 41);
		let crop = Crop { at: [3, 11], size: [17, 26], to: [5, 7] };
		let shrunk = Format::Png.shrink(&encoded(&source), crop).expect("PNG");
		assert_eq!((shrunk.width, shrunk.height), (5, 7));
		for y in 0..7 {
			for x in 0..5 {
				let (got, want) = (shrunk.pixels[(y * 5 + x) as usize].0, mean(&source, &crop, x, y));
				let off = got.iter().zip(want).map(|(a, b)| a.abs_diff(b)).max();
				assert!(off <= Some(1), "({x}, {y}): {got:?}, not {want:?}");
				assert!(got[..3].iter().all(|&c| c <= got[3]), "premultiplied: {got:?}");
			}
		}
	}

	#[test]
	fn png_rows_of_any_color_type_and_a_whole_decode_shrink_alike() {
		let crop = Crop { at: [1, 2], size: [6, 4], to: [3, 2] };
		// One gray, so each color type stores the same picture.
		let gray: Vec<u8> = (0..64).map(|n| n * 4).collect();
		let write = |color: png::ColorType, samples: &[u8]| {
			let mut bytes = Vec::new();
			let mut encoder = png::Encoder::new(&mut bytes, 8, 8);
			encoder.set_color(color);
			encoder.set_depth(png::BitDepth::Eight);
			if color == png::ColorType::Indexed {
				encoder.set_palette((0..=255).flat_map(|n| [n; 3]).collect::<Vec<u8>>());
			}
			let mut writer = encoder.write_header().expect("header");
			writer.write_image_data(samples).expect("pixels");
			writer.finish().expect("PNG");
			bytes
		};
		let spread = |f: &dyn Fn(u8) -> Vec<u8>| gray.iter().flat_map(|&v| f(v)).collect::<Vec<u8>>();
		let want = Format::Png
			.shrink(&write(png::ColorType::Grayscale, &gray), crop)
			.expect("gray");
		// Rows 2 and 3, columns 1 and 2: 17, 18, 25, 26 fourfold.
		assert_eq!(want.pixels[0].0, [86, 86, 86, 255]);
		for (color, samples) in [
			(png::ColorType::Indexed, gray.clone()),
			(png::ColorType::GrayscaleAlpha, spread(&|v| vec![v, 255])),
			(png::ColorType::Rgb, spread(&|v| vec![v; 3])),
			(png::ColorType::Rgba, spread(&|v| vec![v, v, v, 255])),
		] {
			assert_eq!(
				Format::Png.shrink(&write(color, &samples), crop),
				Some(want.clone()),
				"{color:?}"
			);
		}
		let pixels: Vec<Rgba8> = gray.iter().map(|&v| Rgba8([v, v, v, 255])).collect();
		let mut bmp = Vec::new();
		encode_bmp(8, 8, &pixels, &mut bmp).expect("BMP");
		assert_eq!(Format::Bmp.shrink(&bmp, crop), Some(want));
	}

	#[test]
	fn a_jpeg_keeps_the_part_asked_for_from_its_reduced_decode() {
		// Red over blue; the part is all blue.
		let (w, h) = (64, 640);
		let pixels: Vec<Rgba8> = (0..w * h)
			.map(|n| {
				if n < w * h / 2 {
					Rgba8::new(255, 0, 0, 255)
				} else {
					Rgba8::new(0, 0, 255, 255)
				}
			})
			.collect();
		let mut jpeg = Vec::new();
		encode_jpeg(w, h, &pixels, 90, &mut jpeg).expect("JPEG");
		let crop = Crop { at: [0, 400], size: [64, 64], to: [16, 16] };
		let part = Format::Jpeg.shrink(&jpeg, crop).expect("JPEG");
		assert_eq!((part.width, part.height), (16, 16));
		for px in &part.pixels {
			let [r, _, b, _] = px.0;
			assert!(r < 10 && b > 245, "{px:?}");
		}
	}

	#[test]
	fn fitting_keeps_the_ratio_and_never_upscales() {
		assert_eq!(Crop::fit([2880, 5440], 4096).to, [2169, 4096]);
		assert_eq!(Crop::fit([1, 9000], 100).to, [1, 100]);
		assert_eq!(Crop::fit([30, 20], 100).to, [30, 20]);
	}

	#[test]
	fn sources_past_the_limits_and_parts_past_the_source_are_refused() {
		let line = |h: u32| encoded(&noise(1, h));
		let top = Crop { at: [0, 0], size: [1, 16_384], to: [1, 4] };
		assert!(Format::Png.shrink(&line(16_384), top).is_some());
		assert!(Format::Png.shrink(&line(16_385), top).is_none(), "too tall");
		assert!(Format::Png.shrink(&line(100), top).is_none(), "reaches past the end");
		assert!(Format::Png.shrinks(2880, 15_680), "a long page");
		assert!(!Format::Webp.shrinks(2880, 15_680), "it would decode whole");
		assert!(Format::Webp.shrinks(2880, 5440));
	}
}
