//! The decoders: each checks the header against the [`Limits`], converts
//! the codec's native output to straight RGBA8, and reports the file's EXIF
//! orientation, which [`decode`] then applies.

use std::io::Cursor;

use stencil_color::{Rgb8, Rgba8, mul8};
use zune_jpeg::{
	JpegDecoder,
	zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions},
};

use crate::{Bitmap, Error, Format, Limits, Orientation, exif, jpeg, malformed, orient};

/// Decodes `bytes` as `format` into straight RGBA8, upright.
///
/// The EXIF orientation of a JPEG (`APP1`), PNG (`eXIf`) or WebP (`EXIF`) is
/// applied, as browsers do, so the size matches [`info`](crate::info).
///
/// Fails with [`Error::TooLarge`] when the header's size exceeds `limits`
/// (before any pixel is decoded), and with [`Error::Malformed`] for invalid
/// or empty images.
pub fn decode(format: Format, bytes: &[u8], limits: Limits) -> Result<Bitmap, Error> {
	decode_impl(format, bytes, limits, true)
}

/// Like [`decode`], but keeps the stored axes and pixel order instead of
/// applying EXIF orientation. Use this when coordinates refer to the encoded
/// raster rather than the displayed image.
pub fn decode_unoriented(format: Format, bytes: &[u8], limits: Limits) -> Result<Bitmap, Error> {
	decode_impl(format, bytes, limits, false)
}

fn decode_impl(
	format: Format,
	bytes: &[u8],
	limits: Limits,
	upright: bool,
) -> Result<Bitmap, Error> {
	let span = tracing::debug_span!(
		"decode",
		format = ?format,
		bytes = bytes.len(),
		width = tracing::field::Empty,
		height = tracing::field::Empty
	)
	.entered();
	let (bitmap, orientation) = match format {
		Format::Png => png(bytes, limits),
		Format::Jpeg => jpeg(bytes, limits),
		Format::Gif => gif(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::Webp => webp(bytes, limits),
		Format::Bmp => crate::bmp::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::Ico => crate::ico::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::Tiff => crate::tiff::decode(bytes, limits),
		Format::Tga => crate::tga::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::Dds => crate::dds::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::Ktx => {
			crate::ktx::decode_ktx(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal))
		},
		Format::Ktx2 => {
			crate::ktx::decode_ktx2(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal))
		},
		Format::Basis => {
			crate::basis::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal))
		},
		Format::Avif => crate::avif::decode(bytes, limits),
		Format::Psd => crate::psd::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::Hdr => crate::hdr::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		#[cfg(target_vendor = "apple")]
		Format::Heif => {
			crate::apple::decode_heif(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal))
		},
		#[cfg(not(target_vendor = "apple"))]
		Format::Heif => Err(malformed(stencil_i18n::tr!("error.not_a_recognized_image_format"))),
		Format::Jp2 => crate::jp2::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::Cur => crate::ico::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::Icns => {
			crate::icns::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal))
		},
		Format::Ani => crate::ani::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::Pcx => crate::pcx::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::Sgi => crate::sgi::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::SunRas => {
			crate::sunras::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal))
		},
		Format::Xbm => crate::xbm::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::Xpm => crate::xpm::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::Wbmp => {
			crate::wbmp::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal))
		},
		Format::Raw => crate::raw::decode(bytes, limits),
		Format::Netpbm => {
			crate::netpbm::decode_netpbm(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal))
		},
		Format::Pfm => {
			crate::netpbm::decode_pfm(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal))
		},
		Format::Qoi => crate::qoi::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::Farbfeld => {
			crate::farbfeld::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal))
		},
		Format::Jxl => crate::jxl::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
		Format::Exr => crate::exr::decode(bytes, limits).map(|bitmap| (bitmap, Orientation::Normal)),
	}?;
	let len = u64::from(bitmap.width) * u64::from(bitmap.height);
	if bitmap.pixels.len() as u64 != len {
		return Err(malformed(stencil_i18n::tr!("error.decoded_pixels_do_not_match_the_image_size")));
	}
	let bitmap = if upright {
		orient(bitmap, orientation)
	} else {
		bitmap
	};
	span
		.record("width", bitmap.width)
		.record("height", bitmap.height);
	Ok(bitmap)
}

/// Decodes `page` (0-based) of `bytes` as `format` into straight RGBA8,
/// upright.
///
/// For non-TIFF formats, page `0` delegates to [`decode`] and any higher page
/// fails with [`Error::Malformed`].
pub fn decode_page(
	format: Format,
	bytes: &[u8],
	page: u32,
	limits: Limits,
) -> Result<Bitmap, Error> {
	if format != Format::Tiff {
		if page == 0 {
			return decode(format, bytes, limits);
		}
		return Err(malformed(stencil_i18n::tr!(
			"error.image_page_out_of_range",
			page = page.saturating_add(1).to_string()
		)));
	}
	let span = tracing::debug_span!(
		"decode_page",
		format = ?format,
		page,
		bytes = bytes.len(),
		width = tracing::field::Empty,
		height = tracing::field::Empty
	)
	.entered();
	let (bitmap, orientation) = crate::tiff::decode_page(bytes, page, limits)?;
	let len = u64::from(bitmap.width) * u64::from(bitmap.height);
	if bitmap.pixels.len() as u64 != len {
		return Err(malformed(stencil_i18n::tr!("error.decoded_pixels_do_not_match_the_image_size")));
	}
	let bitmap = orient(bitmap, orientation);
	span
		.record("width", bitmap.width)
		.record("height", bitmap.height);
	Ok(bitmap)
}

/// The orientation an EXIF block states (normal when it states none).
pub fn orientation(block: Option<&[u8]>) -> Orientation {
	block
		.and_then(|block| exif::parse(block).orientation)
		.unwrap_or_default()
}

/// The header's `width × height` as `u32`s, when non-empty and within
/// `limits`.
pub fn admit(width: usize, height: usize, limits: Limits) -> Result<(u32, u32), Error> {
	if width == 0 || height == 0 {
		return Err(malformed(stencil_i18n::tr!("error.the_image_has_no_pixels")));
	}
	let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
		return Err(Error::TooLarge);
	};
	if limits.allow(width, height) {
		Ok((width, height))
	} else {
		Err(Error::TooLarge)
	}
}

/// Packed samples of `N` channels (gray, gray + alpha, RGB or RGBA) →
/// pixels, opaque unless the samples carry alpha.
fn expand<const N: usize>(samples: &[u8]) -> Vec<Rgba8> {
	let expand = |px: &[u8; N]| {
		Rgba8(match N {
			1 => [px[0], px[0], px[0], 255],
			2 => [px[0], px[0], px[0], px[1]],
			3 => [px[0], px[1], px[2], 255],
			_ => [px[0], px[1], px[2], px[3]],
		})
	};
	samples.as_chunks::<N>().0.iter().map(expand).collect()
}

/// PNG: palettes, low and 16-bit depths are normalized to 8-bit samples
/// first.
fn png(bytes: &[u8], limits: Limits) -> Result<(Bitmap, Orientation), Error> {
	let mut decoder = png::Decoder::new(Cursor::new(bytes));
	decoder.set_transformations(png::Transformations::normalize_to_color8());
	let mut reader = decoder.read_info().map_err(malformed)?;
	let (width, height) = reader.info().size();
	let (width, height) = admit(width as usize, height as usize, limits)?;
	let orientation = orientation(reader.info().exif_metadata.as_deref());
	let size = reader.output_buffer_size().ok_or(Error::TooLarge)?;
	let mut buffer = vec![0; size];
	let info = reader.next_frame(&mut buffer).map_err(malformed)?;
	buffer.truncate(info.buffer_size());
	let pixels = match info.color_type {
		png::ColorType::Rgba => Rgba8::vec_from_bytes(buffer),
		png::ColorType::Rgb => expand::<3>(&buffer),
		png::ColorType::GrayscaleAlpha => expand::<2>(&buffer),
		png::ColorType::Grayscale => expand::<1>(&buffer),
		png::ColorType::Indexed => {
			return Err(malformed(stencil_i18n::tr!("error.unexpanded_png_palette")));
		},
	};
	Ok((Bitmap { width, height, pixels }, orientation))
}

/// Images at least this large (px) with restart markers decode in bands on
/// several threads: below it, handing bands to the pool costs more than it
/// saves.
const BAND_PIXELS: usize = 1 << 21;

/// JPEG: the decoder emits the file's own color space and this converts it.
/// A large file with restart markers decodes in bands on several threads
/// ([`jpeg::strips`], [`jpeg::in_bands`]).
pub fn jpeg(bytes: &[u8], limits: Limits) -> Result<(Bitmap, Orientation), Error> {
	jpeg_in(bytes, limits, BAND_PIXELS, jpeg::threads())
}

/// [`jpeg`] in up to `threads` bands when the image has at least
/// `band_pixels`.
fn jpeg_in(
	bytes: &[u8],
	limits: Limits,
	band_pixels: usize,
	threads: usize,
) -> Result<(Bitmap, Orientation), Error> {
	// The limits (checked below) bound the size, not the decoder's defaults.
	// YCbCr converts to RGBA in the decoder, which picks its converter as
	// it reads the headers.
	let options = DecoderOptions::default()
		.set_max_width(usize::MAX)
		.set_max_height(usize::MAX)
		.jpeg_set_out_colorspace(ColorSpace::RGBA);
	let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
	decoder.decode_headers().map_err(malformed)?;
	let orientation = orientation(decoder.exif().map(Vec::as_slice));
	let (width, height) = decoder
		.dimensions()
		.ok_or_else(|| malformed(stencil_i18n::tr!("error.jpeg_without_dimensions")))?;
	let (width, height) = admit(width, height, limits)?;
	let space = decoder
		.input_colorspace()
		.ok_or_else(|| malformed(stencil_i18n::tr!("error.jpeg_without_a_color_space")))?;
	if !matches!(
		space,
		ColorSpace::YCbCr | ColorSpace::Luma | ColorSpace::RGB | ColorSpace::CMYK | ColorSpace::YCCK
	) {
		return Err(malformed(stencil_i18n::tr!(
			"error.unsupported_jpeg_color_space",
			space = format!("{:?}", space)
		)));
	}
	let (w, h) = (width as usize, height as usize);
	let mut pixels = vec![Rgba8::TRANSPARENT; w * h];
	let strips = if w * h >= band_pixels {
		jpeg::strips(bytes, threads)
	} else {
		None
	};
	match strips {
		Some(strips) => {
			let mut jobs = Vec::with_capacity(strips.len());
			let mut rest = pixels.as_mut_slice();
			for (strip, _, rows) in &strips {
				let (band, tail) = rest.split_at_mut((rows * w).min(rest.len()));
				jobs.push((strip.as_slice(), *rows, band));
				rest = tail;
			}
			let band = |(strip, rows, out): (&[u8], usize, &mut [Rgba8])| {
				let mut decoder = JpegDecoder::new_with_options(ZCursor::new(strip), options);
				decoder.decode_headers().map_err(malformed)?;
				if decoder.dimensions() != Some((w, rows)) || decoder.input_colorspace() != Some(space)
				{
					return Err(malformed(stencil_i18n::tr!(
						"error.jpeg_restart_band_does_not_match_the_image"
					)));
				}
				jpeg_into(decoder, options, space, out)
			};
			jpeg::in_bands(jobs, &band)?;
		},
		None => jpeg_into(decoder, options, space, &mut pixels)?,
	}
	Ok((Bitmap { width, height, pixels }, orientation))
}

/// Decodes the image of `decoder` (headers read with RGBA output, of color
/// space `space`) into `out`, one pixel per sample.
fn jpeg_into(
	mut decoder: JpegDecoder<ZCursor<&[u8]>>,
	options: DecoderOptions,
	space: ColorSpace,
	out: &mut [Rgba8],
) -> Result<(), Error> {
	// YCbCr comes out as RGBA from the decoder's SIMD color conversion,
	// straight into place; the rest are converted here.
	if space == ColorSpace::YCbCr {
		return decoder
			.decode_into(bytemuck::cast_slice_mut(out))
			.map_err(malformed);
	}
	decoder.set_options(options.jpeg_set_out_colorspace(space));
	let samples = decoder.decode().map_err(malformed)?;
	let channels = match space {
		ColorSpace::Luma => 1,
		ColorSpace::RGB => 3,
		_ => 4,
	};
	if samples.len() != out.len() * channels {
		return Err(malformed(stencil_i18n::tr!("error.decoded_pixels_do_not_match_the_image_size")));
	}
	match space {
		ColorSpace::Luma => {
			for (px, &l) in out.iter_mut().zip(&samples) {
				*px = Rgba8::new(l, l, l, 255);
			}
		},
		ColorSpace::RGB => {
			for (px, &[r, g, b]) in out.iter_mut().zip(samples.as_chunks::<3>().0) {
				*px = Rgba8::new(r, g, b, 255);
			}
		},
		// Adobe stores inverted inks: the channels are already `255 - ink`.
		ColorSpace::CMYK => {
			for (px, &[c, m, y, k]) in out.iter_mut().zip(samples.as_chunks::<4>().0) {
				*px = Rgba8::new(mul8(c, k), mul8(m, k), mul8(y, k), 255);
			}
		},
		_ => {
			for (px, &[y, cb, cr, k]) in out.iter_mut().zip(samples.as_chunks::<4>().0) {
				*px = Rgb8(ycbcr_to_rgb(y, cb, cr).0.map(|c| mul8(255 - c, k))).opaque();
			}
		},
	}
	Ok(())
}

/// JFIF (full-range BT.601) YCbCr → RGB.
fn ycbcr_to_rgb(y: u8, cb: u8, cr: u8) -> Rgb8 {
	let (y, cb, cr) = (f32::from(y), f32::from(cb) - 128.0, f32::from(cr) - 128.0);
	Rgb8([
		to_u8(1.402f32.mul_add(cr, y)),
		to_u8(0.714_136f32.mul_add(-cr, 0.344_136f32.mul_add(-cb, y))),
		to_u8(1.772f32.mul_add(cb, y)),
	])
}

/// A channel value rounded and clamped to `0..=255`.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0..=255")]
const fn to_u8(value: f32) -> u8 {
	value.round().clamp(0.0, 255.0) as u8
}

/// GIF: the first frame composed on the logical screen (transparent
/// elsewhere).
fn gif(bytes: &[u8], limits: Limits) -> Result<Bitmap, Error> {
	let mut options = gif::DecodeOptions::new();
	options.set_color_output(gif::ColorOutput::RGBA);
	let mut decoder = options.read_info(Cursor::new(bytes)).map_err(malformed)?;
	let (screen_w, screen_h) = (usize::from(decoder.width()), usize::from(decoder.height()));
	let (width, height) = admit(screen_w, screen_h, limits)?;
	let frame = decoder
		.read_next_frame()
		.map_err(malformed)?
		.ok_or_else(|| malformed(stencil_i18n::tr!("error.gif_without_frames")))?;
	let mut pixels = vec![Rgba8::TRANSPARENT; screen_w * screen_h];
	let (left, top, frame_w) =
		(usize::from(frame.left), usize::from(frame.top), usize::from(frame.width));
	let frame_pixels = bytemuck::try_cast_slice::<u8, Rgba8>(&frame.buffer).map_err(malformed)?;
	// Columns of the frame on the screen (none when it starts past the edge).
	let take = frame_w.min(screen_w.saturating_sub(left));
	if take > 0 {
		for (screen_y, row) in (top..screen_h).zip(frame_pixels.chunks_exact(frame_w)) {
			let at = screen_y * screen_w + left;
			pixels[at..at + take].copy_from_slice(&row[..take]);
		}
	}
	Ok(Bitmap { width, height, pixels })
}

/// WebP: the still image (or an animation's first frame).
fn webp(bytes: &[u8], limits: Limits) -> Result<(Bitmap, Orientation), Error> {
	let mut decoder = image_webp::WebPDecoder::new(Cursor::new(bytes)).map_err(malformed)?;
	let (width, height) = decoder.dimensions();
	let (width, height) = admit(width as usize, height as usize, limits)?;
	let orientation = orientation(decoder.exif_metadata().map_err(malformed)?.as_deref());
	let size = decoder.output_buffer_size().ok_or(Error::TooLarge)?;
	let mut buffer = vec![0; size];
	decoder.read_image(&mut buffer).map_err(malformed)?;
	let pixels = if decoder.has_alpha() {
		Rgba8::vec_from_bytes(buffer)
	} else {
		expand::<3>(&buffer)
	};
	Ok((Bitmap { width, height, pixels }, orientation))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::encode_png;

	/// A 16×16 JPEG filled with rgb(200, 40, 40) (PIL, quality 90).
	const JPEG: &[u8] = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xdb\x00C\x00\x03\x02\x02\x03\x02\x02\x03\x03\x03\x03\x04\x03\x03\x04\x05\x08\x05\x05\x04\x04\x05\x0a\x07\x07\x06\x08\x0c\x0a\x0c\x0c\x0b\x0a\x0b\x0b\x0d\x0e\x12\x10\x0d\x0e\x11\x0e\x0b\x0b\x10\x16\x10\x11\x13\x14\x15\x15\x15\x0c\x0f\x17\x18\x16\x14\x18\x12\x14\x15\x14\xff\xdb\x00C\x01\x03\x04\x04\x05\x04\x05\x09\x05\x05\x09\x14\x0d\x0b\x0d\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\x14\xff\xc0\x00\x11\x08\x00\x10\x00\x10\x03\x01\x22\x00\x02\x11\x01\x03\x11\x01\xff\xc4\x00\x15\x00\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x07\xff\xc4\x00\x14\x10\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xff\xc4\x00\x15\x01\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x07\x08\xff\xc4\x00\x14\x11\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xff\xda\x00\x0c\x03\x01\x00\x02\x11\x03\x11\x00?\x00\x8a\x007Z\xaf\xff\xd9";

	/// A PNG of `color` samples at 8 bits.
	fn png_of(width: u32, height: u32, color: png::ColorType, samples: &[u8]) -> Vec<u8> {
		let mut out = Vec::new();
		let mut encoder = png::Encoder::new(&mut out, width, height);
		encoder.set_color(color);
		encoder.set_depth(png::BitDepth::Eight);
		let mut writer = encoder.write_header().unwrap();
		writer.write_image_data(samples).unwrap();
		writer.finish().unwrap();
		out
	}

	#[test]
	fn png_color_types_expand_to_rgba() {
		let pixels = |bytes: &[u8]| decode(Format::Png, bytes, Limits::NONE).unwrap().pixels;
		let gray = png_of(2, 1, png::ColorType::Grayscale, &[9, 200]);
		assert_eq!(pixels(&gray), [Rgba8([9, 9, 9, 255]), Rgba8([200, 200, 200, 255])]);
		let gray_alpha = png_of(1, 1, png::ColorType::GrayscaleAlpha, &[7, 70]);
		assert_eq!(pixels(&gray_alpha), [Rgba8([7, 7, 7, 70])]);
		let rgb = png_of(1, 1, png::ColorType::Rgb, &[1, 2, 3]);
		assert_eq!(pixels(&rgb), [Rgba8([1, 2, 3, 255])]);
		let straight_pixels = [Rgba8([1, 2, 3, 0]), Rgba8([4, 5, 6, 128])];
		let mut straight = Vec::new();
		encode_png(2, 1, &straight_pixels, &mut straight).unwrap();
		assert_eq!(pixels(&straight), straight_pixels, "alpha is not premultiplied");
		assert!(matches!(
			decode(Format::Png, b"\x89PNG\r\n\x1a\n\0junk", Limits::NONE),
			Err(Error::Malformed(_))
		));
	}

	#[test]
	fn jpeg_ycbcr_converts_to_opaque_rgb() {
		let bitmap = decode(Format::Jpeg, JPEG, Limits::NONE).unwrap();
		assert_eq!((bitmap.width, bitmap.height), (16, 16));
		for &Rgba8([r, g, b, a]) in &bitmap.pixels {
			assert_eq!(a, 255);
			assert!(r.abs_diff(200) <= 4 && g.abs_diff(40) <= 4 && b.abs_diff(40) <= 4, "{r} {g} {b}");
		}
		assert!(decode(Format::Jpeg, &JPEG[..40], Limits::NONE).is_err());
	}

	#[test]
	fn restart_bands_decode_like_one_pass() {
		use crate::jpeg::tests::{Enc, encode, photo};
		let (w, h) = (200, 120);
		let rgb = photo(w, h);
		// One interval per MCU row (25 MCUs of 8 px, 13 of 16 px, 13 of 16
		// px) so every row can start a band.
		for (enc, restart) in [(Enc::ycc(1, 1), 25), (Enc::ycc(2, 1), 13), (Enc::ycc(2, 2), 13)] {
			let jpeg = encode(w, h, &rgb, Enc { restart, ..enc }, &[]);
			assert!(jpeg::strips(&jpeg, 4).is_some());
			let one = jpeg_in(&jpeg, Limits::NONE, usize::MAX, 1).unwrap().0;
			let banded = jpeg_in(&jpeg, Limits::NONE, 0, 4).unwrap().0;
			assert_eq!((banded.width, banded.height), (one.width, one.height));
			let diff = |a: &Rgba8, b: &Rgba8| {
				a.0.iter()
					.zip(&b.0)
					.map(|(x, y)| x.abs_diff(*y))
					.max()
					.unwrap_or(0)
			};
			let worst = one
				.pixels
				.iter()
				.zip(&banded.pixels)
				.map(|(a, b)| diff(a, b))
				.max()
				.unwrap_or(0);
			if enc.sampling.1 == 1 {
				assert_eq!(worst, 0, "{enc:?}: bands are exact without vertical chroma upsampling");
			} else {
				// Chroma upsampled across band edges reads the band's own
				// edge row instead of the next band's.
				assert!(worst <= 16, "{enc:?}: {worst}");
			}
		}
	}

	#[test]
	fn exif_orientation_turns_the_pixels_upright() {
		// A stored 2×1 [red, blue] PNG tagged "rotate 90° clockwise".
		let block = crate::exif::tests::tiff(
			false,
			&[(0x0112, 3, 1, crate::exif::tests::short(false, 6))],
			&[],
		);
		let mut out = Vec::new();
		let mut encoder = png::Encoder::new(&mut out, 2, 1);
		encoder.set_color(png::ColorType::Rgb);
		let mut writer = encoder.write_header().unwrap();
		writer.write_chunk(png::chunk::eXIf, &block).unwrap();
		writer.write_image_data(&[255, 0, 0, 0, 0, 255]).unwrap();
		writer.finish().unwrap();
		let bitmap = decode(Format::Png, &out, Limits::NONE).unwrap();
		assert_eq!((bitmap.width, bitmap.height), (1, 2));
		assert_eq!(bitmap.pixels, [Rgba8([255, 0, 0, 255]), Rgba8([0, 0, 255, 255])]);
		let info = crate::info(&out).unwrap();
		assert_eq!((info.width, info.height), (bitmap.width, bitmap.height));
		let stored = decode_unoriented(Format::Png, &out, Limits::NONE).unwrap();
		assert_eq!((stored.width, stored.height), (2, 1));
		assert_eq!(stored.pixels, bitmap.pixels);
	}

	#[test]
	fn limits_reject_before_decoding() {
		let png = png_of(4, 2, png::ColorType::Grayscale, &[0; 8]);
		assert!(decode(Format::Png, &png, Limits { side: 4, pixels: 8 }).is_ok());
		assert_eq!(
			decode(Format::Png, &png, Limits { side: 3, ..Limits::NONE }),
			Err(Error::TooLarge)
		);
		assert_eq!(
			decode(Format::Png, &png, Limits { pixels: 7, ..Limits::NONE }),
			Err(Error::TooLarge)
		);
		// The JPEG header is checked before its entropy-coded data.
		assert_eq!(
			decode(Format::Jpeg, JPEG, Limits { side: 15, ..Limits::NONE }),
			Err(Error::TooLarge)
		);
	}

	#[test]
	fn gif_first_frame_lands_on_the_logical_screen() {
		// A 3×2 screen with a 1×1 opaque frame at (2, 1): the rest stays
		// transparent.
		let mut gif = Vec::new();
		{
			let mut encoder = gif::Encoder::new(&mut gif, 3, 2, &[]).unwrap();
			let mut frame = gif::Frame::from_rgba(1, 1, &mut [10, 20, 30, 255]);
			(frame.left, frame.top) = (2, 1);
			encoder.write_frame(&frame).unwrap();
		}
		assert_eq!(Format::sniff(&gif), Some(Format::Gif));
		let bitmap = decode(Format::Gif, &gif, Limits::NONE).unwrap();
		assert_eq!((bitmap.width, bitmap.height), (3, 2));
		let mut expected = vec![Rgba8::TRANSPARENT; 3 * 2];
		expected[5] = Rgba8([10, 20, 30, 255]);
		assert_eq!(bitmap.pixels, expected);
	}

	#[test]
	fn sniffing_needs_the_full_magic() {
		assert_eq!(Format::sniff(JPEG), Some(Format::Jpeg));
		assert_eq!(Format::sniff(b"\xff\xd8"), None);
		assert_eq!(Format::sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some(Format::Webp));
		assert_eq!(Format::sniff(b"RIFF\0\0\0\0WAVE"), None);
		assert_eq!(Format::sniff(b"GIF88a"), None);
	}
}
