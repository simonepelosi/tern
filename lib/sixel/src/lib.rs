//! SIXEL terminal graphics. [`encode`] produces a complete DCS string from
//! image bytes. [`decode`] and [`decode_to_png`] read a captured string into
//! straight-alpha RGBA or PNG, measuring the raster before allocating pixels.

mod decode;
mod encode;
#[cfg(test)]
mod tests;

pub use decode::decode;
use image::{RgbaImage, imageops::FilterType};
use stencil_color::{Rgb8, Rgba8};
use stencil_filetype::FileType;
use stencil_image::{Format, Limits};

/// Largest accepted SIXEL input, in bytes.
pub const MAX_SIXEL_BYTES: usize = 20 << 20;
/// Largest input image and decoded RGBA buffer, in bytes.
pub const MAX_IMAGE_BYTES: usize = 512 << 20;
const MAX_PNG_BYTES: usize = 20 << 20;

/// Why a SIXEL conversion failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
	/// The control string exceeds [`MAX_SIXEL_BYTES`].
	#[error("SIXEL payload exceeds the 20 MiB limit")]
	PayloadLimit,
	/// No DCS start sequence was found.
	#[error("SIXEL data is missing a DCS introducer")]
	MissingDcs,
	/// The DCS does not introduce a SIXEL payload.
	#[error("SIXEL data is missing its q introducer")]
	MissingQ,
	/// The declared raster or expanded commands exceed the decoder's limits.
	#[error("SIXEL image dimensions exceed the decode limit")]
	DecodeDimensions,
	/// PNG encoding failed.
	#[error("Failed to encode decoded SIXEL as PNG: {0}")]
	EncodePng(#[source] std::io::Error),
	/// The resulting PNG is too large.
	#[error("Decoded SIXEL PNG exceeds the 20 MiB limit")]
	PngLimit,
	/// The input image exceeds [`MAX_IMAGE_BYTES`].
	#[error("Image payload exceeds the 512 MiB limit")]
	ImageLimit,
	/// An output dimension was zero.
	#[error("Target SIXEL dimensions must be greater than zero")]
	EmptyTarget,
	/// The requested raster or a resize buffer would be too large.
	#[error("Target SIXEL dimensions exceed the encode limit")]
	EncodeDimensions,
	/// The background contains bits outside RGB.
	#[error("SIXEL background must be a packed 24-bit RGB color")]
	Background,
	/// The input is not a supported image format.
	#[error("Failed to decode image: unsupported image format")]
	UnsupportedFormat,
	/// A recognized image could not be decoded.
	#[error("Failed to decode image: {0}")]
	DecodeImage(#[source] stencil_image::Error),
}

/// Decode a SIXEL control string into a PNG of at most 20 MiB.
///
/// # Errors
/// Returns [`decode`] errors or an error encoding the bounded PNG.
pub fn decode_to_png(bytes: &[u8]) -> Result<Vec<u8>, Error> {
	let rgba = decode(bytes)?;
	let mut png = Vec::with_capacity((rgba.pixels.len() * 4).min(MAX_PNG_BYTES));
	stencil_image::encode_png(rgba.width, rgba.height, &rgba.pixels, &mut png)
		.map_err(Error::EncodePng)?;
	if png.len() > MAX_PNG_BYTES {
		return Err(Error::PngLimit);
	}
	Ok(png)
}

/// Convert PNG, JPEG, WebP, GIF or BMP bytes into a SIXEL control string.
///
/// The image is resized to the requested dimensions using premultiplied
/// Lanczos filtering only when needed. Transparent holes remain transparent;
/// partially covered pixels are composited against packed `0xRRGGBB`. A final
/// partial six-row band is cropped unless the image is shorter than one band.
///
/// # Errors
/// Rejects invalid dimensions or colors, oversized inputs or working buffers,
/// and unsupported or malformed images.
pub fn encode(
	bytes: &[u8],
	target_width_px: u32,
	target_height_px: u32,
	background_rgb: u32,
) -> Result<String, Error> {
	if bytes.len() > MAX_IMAGE_BYTES {
		return Err(Error::ImageLimit);
	}
	if target_width_px == 0 || target_height_px == 0 {
		return Err(Error::EmptyTarget);
	}
	if background_rgb > 0xffffff {
		return Err(Error::Background);
	}
	// Bound both the 256-register band scratch and the target raster.
	if target_width_px as usize > MAX_IMAGE_BYTES / 256
		|| u64::from(target_width_px) * u64::from(target_height_px) > (MAX_IMAGE_BYTES / 4) as u64
	{
		return Err(Error::EncodeDimensions);
	}

	let mut rgba = decode_image_from_bytes(bytes)?;
	let premultiplied = rgba.dimensions() != (target_width_px, target_height_px);
	if premultiplied {
		// Lanczos samples vertically first, storing an RGBA f32 intermediate.
		if u64::from(rgba.width()) * u64::from(target_height_px) > (MAX_IMAGE_BYTES / 16) as u64 {
			return Err(Error::EncodeDimensions);
		}
		// Filter coverage and coverage-weighted RGB together so invisible
		// colors can't bleed into visible edges. Leave background blending
		// until after resizing.
		for pixel in rgba.pixels_mut() {
			if pixel[3] != 255 {
				pixel.0 = Rgba8(pixel.0).premultiply().0;
			}
		}
		rgba =
			image::imageops::resize(&rgba, target_width_px, target_height_px, FilterType::Lanczos3);
	}
	let width = target_width_px as usize;
	let rows = band_rows(target_height_px) as usize;
	let background = Rgb8::from_u32(background_rgb).0.map(u32::from);
	for pixel in rgba.pixels_mut().take(width * rows) {
		let alpha = u32::from(pixel[3]);
		// Keep holes transparent; opaque pixels need no background contribution.
		if alpha == 0 || alpha == 255 {
			continue;
		}
		// SIXEL supports only fully visible or fully transparent pixels. For
		// partial coverage, add the background's uncovered share:
		// RGB * alpha + background * (1 - alpha), with alpha normalized to 0..1.
		// Premultiplied RGB already includes alpha; multiplying it again would
		// darken edges. Only the unscaled, straight-RGB path still needs it.
		for channel in 0..3 {
			let foreground = u32::from(pixel[channel]);
			let covered = if premultiplied {
				// Lanczos can overshoot near sharp edges. A coverage-weighted
				// channel cannot exceed alpha (half-visible white is at most 128).
				foreground.min(alpha) * 255
			} else {
				foreground * alpha
			};
			// Alpha uses 0..255 here; +127 rounds the division to nearest.
			pixel[channel] = ((covered + background[channel] * (255 - alpha) + 127) / 255) as u8;
		}
		pixel[3] = 255;
	}
	Ok(encode::pixels(&rgba.as_raw()[..width * rows * 4], width, rows))
}

/// Pixel rows of a `height_px` image that SIXEL can show without growing it.
///
/// SIXEL draws in 6-pixel bands and terminals size a partial last band as a
/// whole one, so an image whose height is not a multiple of 6 reaches up to
/// 5 pixels further down: past the bottom of its cell box, which then takes an
/// extra text row. Cropping that band instead of scaling the image keeps the
/// rest pixel-exact. An image shorter than one band keeps its rows.
const fn band_rows(height_px: u32) -> u32 {
	if height_px < 6 {
		height_px
	} else {
		height_px - height_px % 6
	}
}

fn decode_image_from_bytes(bytes: &[u8]) -> Result<RgbaImage, Error> {
	let Some(format @ (Format::Png | Format::Jpeg | Format::Webp | Format::Gif | Format::Bmp)) =
		FileType::from_signature(bytes).and_then(Format::from_file_type)
	else {
		return Err(Error::UnsupportedFormat);
	};
	// Terminal dimensions refer to the encoded axes, before EXIF orientation.
	let limits = Limits { pixels: (MAX_IMAGE_BYTES / 4) as u64, ..Limits::NONE };
	let bitmap =
		stencil_image::decode_unoriented(format, bytes, limits).map_err(Error::DecodeImage)?;
	Ok(RgbaImage::from_raw(
		bitmap.width,
		bitmap.height,
		bytemuck::allocation::cast_vec(bitmap.pixels),
	)
	.expect("decoded bitmap dimensions match the RGBA buffer"))
}
