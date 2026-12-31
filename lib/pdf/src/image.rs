//! PDF raster image decoding (ISO 32000-1 §8.9).
//!
//! Handles Image `XObjects`, inline images, stencil masks (`/ImageMask`), soft
//! masks (`/SMask` + `/Matte`), color-key masks (`/Mask`), arbitrary bit depths
//! (`1/2/4/8/16`), `/Decode` mapping, JPEG (`DCTDecode`) via `zune-jpeg`, and
//! JPEG 2000 (`JPXDecode`) via `stencil-image`.

use std::sync::Arc;

use stencil_color::{Rgba8, mul8};
use zune_jpeg::{
	JpegDecoder,
	zune_core::{bytestream::ZCursor, colorspace::ColorSpace as ZuneCs, options::DecoderOptions},
};

use crate::{
	color::{ColorSpace, cmyk_to_srgb},
	error::{PdfError, Result},
	filter::ImageStreamEncoding,
	object::{Dict, ObjRef, Object, Stream},
	ops::PdfImage,
	xref::XRef,
};

/// Maximum allowed single image dimension in pixels.
const MAX_IMAGE_SIDE: u32 = 32_768;

/// Maximum allowed pixel count (`width * height`) for a decoded PDF image.
const MAX_IMAGE_PIXELS: u64 = 64_000_000;

/// Maximum recursion depth for subsidiary `/Mask` and `/SMask` streams.
const MAX_MASK_DEPTH: usize = 2;

/// Decodes a PDF Image `XObject` stream into a GPU-ready [`PdfImage`]
/// (premultiplied RGBA8, or A8 alpha bytes when `/ImageMask true`).
pub fn decode_image_xobject(
	stream: &Stream,
	obj_ref: Option<ObjRef>,
	resources: Option<&Dict>,
	xref: &XRef,
	default_cs: Option<&ColorSpace>,
) -> Result<PdfImage> {
	decode_image_xobject_inner(stream, obj_ref, resources, xref, default_cs, 0)
}

/// Decodes a PDF inline image (`BI` / `ID` / `EI`) dictionary and raw data
/// slice into a [`PdfImage`].
pub fn decode_inline_image(
	dict: &Dict,
	data: &[u8],
	resources: Option<&Dict>,
	xref: &XRef,
) -> Result<PdfImage> {
	let (decoded, encoding) = if dict.contains_key("Filter") || dict.contains_key("F") {
		let normalized = normalize_inline_filter_dict(dict);
		let temp = Stream::from_bytes(normalized, data.to_vec());
		xref.resolve_image_stream(&temp, None)?
	} else {
		(data.to_vec(), ImageStreamEncoding::Raw)
	};
	decode_image_from_payload(dict, &decoded, encoding, resources, xref, None, 0)
}

fn decode_image_xobject_inner(
	stream: &Stream,
	obj_ref: Option<ObjRef>,
	resources: Option<&Dict>,
	xref: &XRef,
	default_cs: Option<&ColorSpace>,
	depth: usize,
) -> Result<PdfImage> {
	let (bytes, encoding) = xref.resolve_image_stream(stream, obj_ref)?;
	decode_image_from_payload(&stream.dict, &bytes, encoding, resources, xref, default_cs, depth)
}

fn decode_image_from_payload(
	dict: &Dict,
	bytes: &[u8],
	encoding: ImageStreamEncoding,
	resources: Option<&Dict>,
	xref: &XRef,
	default_cs: Option<&ColorSpace>,
	depth: usize,
) -> Result<PdfImage> {
	let width = resolve_dict_u32(dict, "Width", "W", xref)
		.ok_or_else(|| PdfError::InvalidPdf("image missing /Width".into()))?;
	let height = resolve_dict_u32(dict, "Height", "H", xref)
		.ok_or_else(|| PdfError::InvalidPdf("image missing /Height".into()))?;
	validate_dimensions(width, height)?;

	let interpolate = resolve_dict_bool(dict, "Interpolate", "I", xref).unwrap_or(false);
	let is_mask = resolve_dict_bool(dict, "ImageMask", "IM", xref).unwrap_or(false);

	// Gracefully handle codecs without a built-in decoder yet so the rest of the
	// page renders.
	if matches!(encoding, ImageStreamEncoding::Jbig2) {
		tracing::debug!(
			?encoding,
			width,
			height,
			is_mask,
			"skipping unsupported PDF image stream encoding with transparent placeholder"
		);
		return Ok(placeholder_image(width, height, is_mask, interpolate));
	}

	let decode_arr = resolve_dict_f32_vec(dict, "Decode", "D", xref)?;

	// Case 1: 1-bit stencil image mask (`/ImageMask true`).
	if is_mask {
		let decode_pair = match decode_arr.as_deref() {
			Some([d0, d1, ..]) => [*d0, *d1],
			_ => [0.0, 1.0],
		};
		let alpha = match encoding {
			ImageStreamEncoding::Jpeg { color_transform } => {
				let (jw, jh, n_ch, samples) = decode_jpeg_samples(bytes, color_transform)?;
				let alpha = decode_mask_8bit(&samples, jw, jh, n_ch, decode_pair);
				return Ok(PdfImage {
					width: jw,
					height: jh,
					pixels: Arc::from(alpha),
					is_mask: true,
					interpolate,
				});
			},
			ImageStreamEncoding::Jpx => {
				let bitmap = decode_jpx_bitmap(bytes)?;
				validate_dimensions(bitmap.width, bitmap.height)?;
				let alpha = decode_mask_from_bitmap(&bitmap, decode_pair);
				return Ok(PdfImage {
					width: bitmap.width,
					height: bitmap.height,
					pixels: Arc::from(alpha),
					is_mask: true,
					interpolate,
				});
			},
			ImageStreamEncoding::Raw => decode_mask_1bit(bytes, width, height, decode_pair),
			ImageStreamEncoding::Jbig2 => unreachable!(),
		};
		return Ok(PdfImage { width, height, pixels: Arc::from(alpha), is_mask: true, interpolate });
	}

	// Resolve optional color-key masking array or explicit stencil mask stream
	// from `/Mask`.
	let mut color_key: Option<Vec<(u32, u32)>> = None;
	let mut explicit_mask_obj: Option<Object> = None;
	if depth < MAX_MASK_DEPTH
		&& let Some(mask_obj) = dict.get("Mask")
	{
		let resolved_mask = xref.resolve(mask_obj)?;
		match resolved_mask.as_ref() {
			Object::Array(arr) => {
				let mut pairs = Vec::with_capacity(arr.len() / 2);
				for chunk in arr.as_chunks::<2>().0 {
					let lo = resolve_obj_i64(&chunk[0], xref).unwrap_or(0).max(0) as u32;
					let hi = resolve_obj_i64(&chunk[1], xref).unwrap_or(0).max(0) as u32;
					pairs.push((lo, hi));
				}
				if !pairs.is_empty() {
					color_key = Some(pairs);
				}
			},
			Object::Stream(_) => {
				explicit_mask_obj = Some(mask_obj.clone());
			},
			_ => {},
		}
	}

	// Decode image payload into straight RGBA8 bytes (already premultiplied when
	// opaque).
	let cs_obj = dict_get_either(dict, "ColorSpace", "CS");
	let (img_w, img_h, color_space, mut rgba, mut has_alpha) = match encoding {
		ImageStreamEncoding::Jpx => {
			let bitmap = decode_jpx_bitmap(bytes)?;
			validate_dimensions(bitmap.width, bitmap.height)?;
			let color_space = if let Some(obj) = cs_obj {
				ColorSpace::parse(obj, resources, xref)?
			} else if let Some(def) = default_cs {
				def.clone()
			} else {
				ColorSpace::DeviceRgb
			};
			let jpx_decode = if cs_obj.is_some() {
				decode_arr.as_deref()
			} else {
				None
			};
			let (rgba, has_alpha) =
				jpx_bitmap_to_rgba8_bytes(&bitmap, jpx_decode, color_key.as_deref());
			(bitmap.width, bitmap.height, color_space, rgba, has_alpha)
		},
		ImageStreamEncoding::Jpeg { color_transform } => {
			let (jw, jh, n_ch, samples) = decode_jpeg_samples(bytes, color_transform)?;
			let color_space = if let Some(obj) = cs_obj {
				ColorSpace::parse(obj, resources, xref)?
			} else if let Some(def) = default_cs {
				def.clone()
			} else {
				match n_ch {
					1 => ColorSpace::DeviceGray,
					4 => ColorSpace::DeviceCmyk,
					_ => ColorSpace::DeviceRgb,
				}
			};
			let rgba = decode_raw_to_rgba8_bytes(
				&samples,
				jw,
				jh,
				8,
				&color_space,
				decode_arr.as_deref(),
				color_key.as_deref(),
			);
			(jw, jh, color_space, rgba, color_key.is_some())
		},
		ImageStreamEncoding::Raw => {
			let bpc = resolve_dict_u32(dict, "BitsPerComponent", "BPC", xref).unwrap_or(8);
			if !matches!(bpc, 1 | 2 | 4 | 8 | 16) {
				return Err(PdfError::InvalidPdf(format!("unsupported /BitsPerComponent {bpc}")));
			}
			let color_space = if let Some(obj) = cs_obj {
				ColorSpace::parse(obj, resources, xref)?
			} else if let Some(def) = default_cs {
				def.clone()
			} else {
				ColorSpace::DeviceRgb
			};
			let rgba = decode_raw_to_rgba8_bytes(
				bytes,
				width,
				height,
				bpc,
				&color_space,
				decode_arr.as_deref(),
				color_key.as_deref(),
			);
			(width, height, color_space, rgba, color_key.is_some())
		},
		ImageStreamEncoding::Jbig2 => unreachable!(),
	};

	// Apply explicit stencil `/Mask` stream if present.
	if let Some(mask_obj) = explicit_mask_obj {
		let mask_ref = mask_obj.as_ref();
		let mask_resolved = xref.resolve(&mask_obj)?;
		if let Some(mask_stream) = mask_resolved.as_stream()
			&& let Ok(mask_img) = decode_image_xobject_inner(
				mask_stream,
				mask_ref,
				resources,
				xref,
				Some(&ColorSpace::DeviceGray),
				depth + 1,
			) {
			let mask_alpha = if mask_img.is_mask {
				mask_img.pixels.to_vec()
			} else {
				// Fallback if mask omitted `/ImageMask true`: use luminance/alpha.
				mask_img
					.pixels
					.as_chunks::<4>()
					.0
					.iter()
					.map(|c| c[0])
					.collect()
			};
			apply_stencil_mask(&mut rgba, img_w, img_h, &mask_alpha, mask_img.width, mask_img.height);
			has_alpha = true;
		}
	}

	// Apply soft mask (`/SMask`) and optional `/Matte` un-matting in place, or
	// premultiply in place only when transparency is present (opaque images
	// already have `alpha == 255` and need no second pass).
	if depth < MAX_MASK_DEPTH
		&& let Some(smask_obj) = dict.get("SMask")
		&& let Ok(Some(smask)) = decode_soft_mask(smask_obj, xref)
	{
		let resized = if smask.width == img_w && smask.height == img_h {
			smask.alpha
		} else {
			resize_mask_bilinear(&smask.alpha, smask.width, smask.height, img_w, img_h)
		};
		let matte_rgb = smask.matte.as_deref().map(|m| color_space.to_rgba(m));
		apply_soft_mask_and_premultiply_in_place(&mut rgba, &resized, matte_rgb);
	} else if has_alpha {
		premultiply_rgba8_in_place(&mut rgba);
	}

	Ok(PdfImage {
		width: img_w,
		height: img_h,
		pixels: Arc::from(rgba),
		is_mask: false,
		interpolate,
	})
}

fn validate_dimensions(width: u32, height: u32) -> Result<()> {
	if width == 0 || height == 0 {
		return Err(PdfError::InvalidPdf("image has zero width or height".into()));
	}
	if width > MAX_IMAGE_SIDE
		|| height > MAX_IMAGE_SIDE
		|| u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
	{
		return Err(PdfError::InvalidPdf(format!("image dimensions {width}x{height} exceed limit")));
	}
	Ok(())
}

fn placeholder_image(width: u32, height: u32, is_mask: bool, interpolate: bool) -> PdfImage {
	let byte_len = (width as usize) * (height as usize) * if is_mask { 1 } else { 4 };
	PdfImage { width, height, pixels: Arc::from(vec![0u8; byte_len]), is_mask, interpolate }
}

// ---------------------------------------------------------------------------
// JPEG 2000 decoding via stencil-image
// ---------------------------------------------------------------------------

/// Decodes a JPEG 2000 (`JPXDecode`) stream into a straight sRGB RGBA8 bitmap
/// via `stencil-image`.
fn decode_jpx_bitmap(bytes: &[u8]) -> Result<stencil_image::Bitmap> {
	stencil_image::decode(stencil_image::Format::Jp2, bytes, stencil_image::Limits {
		side:   MAX_IMAGE_SIDE,
		pixels: MAX_IMAGE_PIXELS,
	})
	.map_err(|e| PdfError::StreamDecode { filter: "JPXDecode".into(), message: e.to_string() })
}

/// Converts a decoded `JPXDecode` bitmap into tightly packed straight RGBA8
/// bytes, applying optional `/Decode` and `/Mask` color-key ranges, and reports
/// whether any pixel has alpha `< 255`.
fn jpx_bitmap_to_rgba8_bytes(
	bitmap: &stencil_image::Bitmap,
	decode: Option<&[f32]>,
	color_key: Option<&[(u32, u32)]>,
) -> (Vec<u8>, bool) {
	let decode_rgb = match decode {
		Some([r0, r1, g0, g1, b0, b1, ..]) => Some([(*r0, *r1), (*g0, *g1), (*b0, *b1)]),
		Some([d0, d1]) => Some([(*d0, *d1), (*d0, *d1), (*d0, *d1)]),
		_ => None,
	}
	.filter(|pairs| {
		pairs
			.iter()
			.any(|&(lo, hi)| (lo - 0.0).abs() > f32::EPSILON || (hi - 1.0).abs() > f32::EPSILON)
	});

	let mut out = Vec::with_capacity(bitmap.pixels.len() * 4);
	let mut has_alpha = false;
	for &Rgba8([mut r, mut g, mut b, mut a]) in &bitmap.pixels {
		if let Some(ck) = color_key {
			let matched = match ck.len() {
				1 => matches_color_key(&[u32::from(r)], ck),
				3 => matches_color_key(&[u32::from(r), u32::from(g), u32::from(b)], ck),
				_ => false,
			};
			if matched {
				a = 0;
			}
		}
		if let Some([(r0, r1), (g0, g1), (b0, b1)]) = decode_rgb {
			let remap = |v: u8, lo: f32, hi: f32| -> u8 {
				let mapped = lo + (f32::from(v) / 255.0) * (hi - lo);
				(mapped.clamp(0.0, 1.0) * 255.0).round() as u8
			};
			r = remap(r, r0, r1);
			g = remap(g, g0, g1);
			b = remap(b, b0, b1);
		}
		if a < 255 {
			has_alpha = true;
		}
		out.extend_from_slice(&[r, g, b, a]);
	}
	(out, has_alpha)
}

/// Converts a decoded `JPXDecode` bitmap into `A8` stencil mask alpha bytes
/// using `/Decode`.
fn decode_mask_from_bitmap(bitmap: &stencil_image::Bitmap, decode: [f32; 2]) -> Vec<u8> {
	let mut out = Vec::with_capacity(bitmap.pixels.len());
	for &Rgba8([r, ..]) in &bitmap.pixels {
		let s = f32::from(r) / 255.0;
		let d = decode[0] + s * (decode[1] - decode[0]);
		out.push(((1.0 - d).clamp(0.0, 1.0) * 255.0).round() as u8);
	}
	out
}

// ---------------------------------------------------------------------------
// JPEG decoding via zune-jpeg
// ---------------------------------------------------------------------------

/// Decodes a JPEG stream into 8-bit interleaved samples `(width, height,
/// channels, samples)`.
fn decode_jpeg_samples(
	bytes: &[u8],
	color_transform: Option<i64>,
) -> Result<(u32, u32, usize, Vec<u8>)> {
	let base_opts = DecoderOptions::default()
		.set_max_width(MAX_IMAGE_SIDE as usize)
		.set_max_height(MAX_IMAGE_SIDE as usize);
	let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), base_opts);
	decoder
		.decode_headers()
		.map_err(|e| PdfError::StreamDecode {
			filter:  "DCTDecode".into(),
			message: e.to_string(),
		})?;

	let (w, h) = decoder.dimensions().ok_or_else(|| PdfError::StreamDecode {
		filter:  "DCTDecode".into(),
		message: "JPEG missing dimensions".into(),
	})?;
	// The JPEG frame can disagree with the enclosing PDF image dictionary.
	validate_dimensions(w as u32, h as u32)?;
	let input_cs = decoder
		.input_colorspace()
		.ok_or_else(|| PdfError::StreamDecode {
			filter:  "DCTDecode".into(),
			message: "JPEG missing color space".into(),
		})?;

	// Choose output color space honoring PDF `/ColorTransform`.
	let (out_cs, channels, convert_ycck) = match input_cs {
		ZuneCs::Luma => (ZuneCs::Luma, 1usize, false),
		ZuneCs::YCbCr => {
			if color_transform == Some(0) {
				// Raw untransformed 3-channel data (e.g. RGB or Lab stored without
				// YCbCr).
				(ZuneCs::YCbCr, 3usize, false)
			} else {
				(ZuneCs::RGB, 3usize, false)
			}
		},
		ZuneCs::RGB => (ZuneCs::RGB, 3usize, false),
		ZuneCs::CMYK => (ZuneCs::CMYK, 4usize, color_transform == Some(1)),
		ZuneCs::YCCK => (ZuneCs::YCCK, 4usize, color_transform != Some(0)),
		other => (other, 3usize, false),
	};

	decoder.set_options(base_opts.jpeg_set_out_colorspace(out_cs));
	let mut samples = decoder.decode().map_err(|e| PdfError::StreamDecode {
		filter:  "DCTDecode".into(),
		message: e.to_string(),
	})?;

	// Convert YCCK (Y, Cb, Cr, K_inv) to Adobe-convention (255-C, 255-M, 255-Y,
	// 255-K) so PDF's `/Decode [1 0 1 0 1 0 1 0]` restores the CMYK ink values
	// cleanly.
	if convert_ycck && channels == 4 {
		for px in samples.as_chunks_mut::<4>().0 {
			let [r, g, b] = ycbcr_to_rgb(px[0], px[1], px[2]);
			px[0] = r;
			px[1] = g;
			px[2] = b;
		}
	}

	Ok((w as u32, h as u32, channels, samples))
}

/// JFIF full-range BT.601 YCbCr -> RGB conversion.
fn ycbcr_to_rgb(y: u8, cb: u8, cr: u8) -> [u8; 3] {
	let y = f32::from(y);
	let cb = f32::from(cb) - 128.0;
	let cr = f32::from(cr) - 128.0;
	[
		1.402f32.mul_add(cr, y).round().clamp(0.0, 255.0) as u8,
		0.714_136f32
			.mul_add(-cr, 0.344_136f32.mul_add(-cb, y))
			.round()
			.clamp(0.0, 255.0) as u8,
		1.772f32.mul_add(cb, y).round().clamp(0.0, 255.0) as u8,
	]
}

// ---------------------------------------------------------------------------
// Stencil mask & raw sample unpacking
// ---------------------------------------------------------------------------

/// Unpacks a 1-bit `/ImageMask true` stream into `A8` alpha bytes (0 =
/// transparent, 255 = paint).
///
/// With default `/Decode [0 1]`, sample bit `0` paints (alpha 255) and bit `1`
/// is masked (alpha 0).
fn decode_mask_1bit(bytes: &[u8], width: u32, height: u32, decode: [f32; 2]) -> Vec<u8> {
	let (w, h) = (width as usize, height as usize);
	let row_bytes = w.div_ceil(8);
	let mut out = vec![0u8; w * h];
	let alpha0 = ((1.0 - decode[0]).clamp(0.0, 1.0) * 255.0).round() as u8;
	let alpha1 = ((1.0 - decode[1]).clamp(0.0, 1.0) * 255.0).round() as u8;

	for y in 0..h {
		let row_start = y * row_bytes;
		let dst_start = y * w;
		for x in 0..w {
			let byte = bytes.get(row_start + (x >> 3)).copied().unwrap_or(0);
			let bit = (byte >> (7 - (x & 7))) & 1;
			out[dst_start + x] = if bit == 0 { alpha0 } else { alpha1 };
		}
	}
	out
}

/// Converts 8-bit decoded mask samples into `A8` alpha bytes using `/Decode`.
fn decode_mask_8bit(
	samples: &[u8],
	width: u32,
	height: u32,
	channels: usize,
	decode: [f32; 2],
) -> Vec<u8> {
	let count = (width as usize) * (height as usize);
	let ch = channels.max(1);
	let mut out = vec![0u8; count];
	for (i, slot) in out.iter_mut().enumerate() {
		let s = f32::from(samples.get(i * ch).copied().unwrap_or(0)) / 255.0;
		let d = decode[0] + s * (decode[1] - decode[0]);
		*slot = ((1.0 - d).clamp(0.0, 1.0) * 255.0).round() as u8;
	}
	out
}

/// Decodes raw bit-packed image samples directly into tightly packed RGBA8
/// bytes (alpha = `255` everywhere unless `color_key` matches).
fn decode_raw_to_rgba8_bytes(
	samples: &[u8],
	width: u32,
	height: u32,
	bpc: u32,
	color_space: &ColorSpace,
	decode: Option<&[f32]>,
	color_key: Option<&[(u32, u32)]>,
) -> Vec<u8> {
	let (w, h) = (width as usize, height as usize);
	let pixel_count = w * h;
	let n_comp = color_space.num_components().max(1);
	let max_sample = ((1u32 << bpc) - 1) as f32;

	// Build effective `/Decode` pairs for every component.
	let mut decode_pairs = Vec::with_capacity(n_comp);
	for c in 0..n_comp {
		if let Some(d) = decode
			&& d.len() >= 2 * (c + 1)
		{
			decode_pairs.push((d[2 * c], d[2 * c + 1]));
		} else if matches!(color_space, ColorSpace::Indexed { .. }) {
			decode_pairs.push((0.0, max_sample));
		} else {
			decode_pairs.push(color_space.component_range(c));
		}
	}

	let is_default_decode = decode.is_none();

	// Fast paths for common 8-bit images with default `/Decode` and no color-key
	// mask.
	if bpc == 8 && is_default_decode && color_key.is_none() {
		match color_space {
			ColorSpace::DeviceRgb => {
				let mut out = vec![0u8; pixel_count * 4];
				let dst_pixels = out.as_chunks_mut::<4>().0;
				let src_pixels = samples.as_chunks::<3>().0;
				let count = dst_pixels.len().min(src_pixels.len());
				for (px, chunk) in dst_pixels[..count].iter_mut().zip(&src_pixels[..count]) {
					*px = [chunk[0], chunk[1], chunk[2], 255];
				}
				for px in &mut dst_pixels[count..] {
					px[3] = 255;
				}
				return out;
			},
			ColorSpace::DeviceGray => {
				let mut out = vec![0u8; pixel_count * 4];
				let dst_pixels = out.as_chunks_mut::<4>().0;
				let count = dst_pixels.len().min(samples.len());
				for (px, &g) in dst_pixels[..count].iter_mut().zip(&samples[..count]) {
					*px = [g, g, g, 255];
				}
				for px in &mut dst_pixels[count..] {
					px[3] = 255;
				}
				return out;
			},
			ColorSpace::DeviceCmyk => {
				let mut out = vec![0u8; pixel_count * 4];
				let dst_pixels = out.as_chunks_mut::<4>().0;
				let src_pixels = samples.as_chunks::<4>().0;
				let count = dst_pixels.len().min(src_pixels.len());
				for (px, chunk) in dst_pixels[..count].iter_mut().zip(&src_pixels[..count]) {
					let [r, g, b] = cmyk_to_srgb(
						f32::from(chunk[0]) / 255.0,
						f32::from(chunk[1]) / 255.0,
						f32::from(chunk[2]) / 255.0,
						f32::from(chunk[3]) / 255.0,
					);
					*px = [
						(r * 255.0).round() as u8,
						(g * 255.0).round() as u8,
						(b * 255.0).round() as u8,
						255,
					];
				}
				for px in &mut dst_pixels[count..] {
					px[3] = 255;
				}
				return out;
			},
			ColorSpace::Indexed { base, hival, lookup } => {
				// Precompute 256-entry RGBA8 palette for O(1) lookup per pixel.
				let mut palette = [[0u8, 0, 0, 255]; 256];
				let max_idx = usize::from(*hival);
				if matches!(base.as_ref(), ColorSpace::DeviceRgb) {
					for (i, slot) in palette.iter_mut().enumerate().take(max_idx + 1) {
						let base_off = i * 3;
						if base_off + 2 < lookup.len() {
							*slot = [lookup[base_off], lookup[base_off + 1], lookup[base_off + 2], 255];
						}
					}
				} else {
					for (i, slot) in palette.iter_mut().enumerate().take(max_idx + 1) {
						*slot = color_space.to_rgba(&[i as f32]).to_rgba8().0;
					}
				}
				let mut out = vec![0u8; pixel_count * 4];
				let dst_pixels = out.as_chunks_mut::<4>().0;
				let count = dst_pixels.len().min(samples.len());
				for (px, &idx) in dst_pixels[..count].iter_mut().zip(&samples[..count]) {
					*px = palette[usize::from(idx.min(*hival))];
				}
				for px in &mut dst_pixels[count..] {
					px[3] = 255;
				}
				return out;
			},
			_ => {},
		}
	}

	// General path: supports 1/2/4/8/16 bpc, row byte-alignment, arbitrary
	// `/Decode`, any `ColorSpace`, and color-key masking.
	let bits_per_row = w * n_comp * (bpc as usize);
	let row_bytes = bits_per_row.div_ceil(8);
	let mut out = vec![0u8; pixel_count * 4];
	let dst_pixels = out.as_chunks_mut::<4>().0;
	let mut raw_buf = vec![0u32; n_comp];
	let mut comp_buf = vec![0.0f32; n_comp];

	for y in 0..h {
		let row_start = y * row_bytes;
		let row_slice = samples.get(row_start..).unwrap_or(&[]);
		let dst_row = y * w;

		for x in 0..w {
			let base_sample = x * n_comp;
			for c in 0..n_comp {
				let raw = read_row_sample(row_slice, base_sample + c, bpc);
				raw_buf[c] = raw;
				let (d_min, d_max) = decode_pairs[c];
				comp_buf[c] = d_min + (raw as f32) * (d_max - d_min) / max_sample;
			}
			let mut rgba8 = color_space.to_rgba(&comp_buf).to_rgba8().0;
			if let Some(ck) = color_key
				&& matches_color_key(&raw_buf, ck)
			{
				rgba8[3] = 0;
			}
			dst_pixels[dst_row + x] = rgba8;
		}
	}
	out
}

/// Reads the `sample_idx`-th sample of width `bpc` (`1/2/4/8/16`) from a
/// byte-aligned scanline.
#[inline]
fn read_row_sample(row: &[u8], sample_idx: usize, bpc: u32) -> u32 {
	match bpc {
		1 => {
			let b = row.get(sample_idx >> 3).copied().unwrap_or(0);
			u32::from((b >> (7 - (sample_idx & 7))) & 1)
		},
		2 => {
			let b = row.get(sample_idx >> 2).copied().unwrap_or(0);
			let shift = 6 - 2 * (sample_idx & 3);
			u32::from((b >> shift) & 0x03)
		},
		4 => {
			let b = row.get(sample_idx >> 1).copied().unwrap_or(0);
			let shift = 4 - 4 * (sample_idx & 1);
			u32::from((b >> shift) & 0x0f)
		},
		8 => u32::from(row.get(sample_idx).copied().unwrap_or(0)),
		16 => {
			let off = sample_idx * 2;
			let hi = row.get(off).copied().unwrap_or(0);
			let lo = row.get(off + 1).copied().unwrap_or(0);
			u32::from(u16::from_be_bytes([hi, lo]))
		},
		_ => 0,
	}
}

fn matches_color_key(raw: &[u32], key: &[(u32, u32)]) -> bool {
	if raw.is_empty() || key.len() < raw.len() {
		return false;
	}
	raw.iter()
		.zip(key)
		.all(|(&v, &(lo, hi))| v >= lo && v <= hi)
}

// ---------------------------------------------------------------------------
// Stencil mask, Soft mask (`/SMask`), `/Matte` un-matting & premultiplication
// ---------------------------------------------------------------------------

struct SoftMaskData {
	width:  u32,
	height: u32,
	alpha:  Vec<u8>,
	matte:  Option<Vec<f32>>,
}

fn decode_soft_mask(smask_obj: &Object, xref: &XRef) -> Result<Option<SoftMaskData>> {
	let smask_ref = smask_obj.as_ref();
	let resolved = xref.resolve(smask_obj)?;
	let Some(stream) = resolved.as_stream() else {
		return Ok(None);
	};
	let dict = &stream.dict;
	let width = resolve_dict_u32(dict, "Width", "W", xref)
		.ok_or_else(|| PdfError::InvalidPdf("SMask missing /Width".into()))?;
	let height = resolve_dict_u32(dict, "Height", "H", xref)
		.ok_or_else(|| PdfError::InvalidPdf("SMask missing /Height".into()))?;
	validate_dimensions(width, height)?;

	let (bytes, encoding) = xref.resolve_image_stream(stream, smask_ref)?;
	let decode_pair = match resolve_dict_f32_vec(dict, "Decode", "D", xref)?.as_deref() {
		Some([d0, d1, ..]) => [*d0, *d1],
		_ => [0.0, 1.0],
	};
	let matte = resolve_dict_f32_vec(dict, "Matte", "Matte", xref)?;

	let (sw, sh, alpha) = match encoding {
		ImageStreamEncoding::Jpeg { color_transform } => {
			let (jw, jh, ch, samples) = decode_jpeg_samples(&bytes, color_transform)?;
			let count = (jw as usize) * (jh as usize);
			let ch = ch.max(1);
			let mut a = Vec::with_capacity(count);
			for i in 0..count {
				let s = f32::from(samples.get(i * ch).copied().unwrap_or(0)) / 255.0;
				let d = decode_pair[0] + s * (decode_pair[1] - decode_pair[0]);
				a.push((d.clamp(0.0, 1.0) * 255.0).round() as u8);
			}
			(jw, jh, a)
		},
		ImageStreamEncoding::Raw => {
			let bpc = resolve_dict_u32(dict, "BitsPerComponent", "BPC", xref).unwrap_or(8);
			if !matches!(bpc, 1 | 2 | 4 | 8 | 16) {
				return Err(PdfError::InvalidPdf(format!("unsupported SMask /BitsPerComponent {bpc}")));
			}
			let a = decode_gray_alpha(&bytes, width, height, bpc, decode_pair);
			(width, height, a)
		},
		ImageStreamEncoding::Jpx => {
			let bitmap = decode_jpx_bitmap(&bytes)?;
			validate_dimensions(bitmap.width, bitmap.height)?;
			let mut a = Vec::with_capacity(bitmap.pixels.len());
			for &Rgba8([r, ..]) in &bitmap.pixels {
				let s = f32::from(r) / 255.0;
				let d = decode_pair[0] + s * (decode_pair[1] - decode_pair[0]);
				a.push((d.clamp(0.0, 1.0) * 255.0).round() as u8);
			}
			(bitmap.width, bitmap.height, a)
		},
		ImageStreamEncoding::Jbig2 => {
			(width, height, vec![255u8; (width as usize) * (height as usize)])
		},
	};

	Ok(Some(SoftMaskData { width: sw, height: sh, alpha, matte }))
}

/// Unpacks a grayscale soft mask stream into `0..=255` alpha bytes (`0.0 =
/// transparent`, `1.0 = opaque`).
fn decode_gray_alpha(bytes: &[u8], width: u32, height: u32, bpc: u32, decode: [f32; 2]) -> Vec<u8> {
	let (w, h) = (width as usize, height as usize);
	let row_bytes = (w * (bpc as usize)).div_ceil(8);
	let max_sample = ((1u32 << bpc) - 1) as f32;
	let mut out = vec![0u8; w * h];

	if bpc == 8 && (decode[0] - 0.0).abs() < f32::EPSILON && (decode[1] - 1.0).abs() < f32::EPSILON {
		let copy_len = out.len().min(bytes.len());
		out[..copy_len].copy_from_slice(&bytes[..copy_len]);
		return out;
	}

	for y in 0..h {
		let row = bytes.get(y * row_bytes..).unwrap_or(&[]);
		let dst = y * w;
		for x in 0..w {
			let raw = read_row_sample(row, x, bpc);
			let d = decode[0] + (raw as f32) * (decode[1] - decode[0]) / max_sample;
			out[dst + x] = (d.clamp(0.0, 1.0) * 255.0).round() as u8;
		}
	}
	out
}

/// Applies an explicit stencil mask (`mask_alpha`) to `rgba` bytes in place,
/// nearest-neighbor scaling if sizes differ.
fn apply_stencil_mask(
	rgba: &mut [u8],
	width: u32,
	height: u32,
	mask_alpha: &[u8],
	mw: u32,
	mh: u32,
) {
	if mw == 0 || mh == 0 || mask_alpha.is_empty() {
		return;
	}
	let (w, h) = (width as usize, height as usize);
	let (mw_u, mh_u) = (mw as usize, mh as usize);
	let pixels = rgba.as_chunks_mut::<4>().0;
	if mw == width && mh == height {
		for (px, &m) in pixels.iter_mut().zip(mask_alpha) {
			px[3] = mul8(px[3], m);
		}
		return;
	}
	for y in 0..h {
		let sy = (y * mh_u) / h;
		for x in 0..w {
			let sx = (x * mw_u) / w;
			let m = mask_alpha.get(sy * mw_u + sx).copied().unwrap_or(255);
			let px = &mut pixels[y * w + x];
			px[3] = mul8(px[3], m);
		}
	}
}

/// Resizes a 1-channel alpha mask from `(sw, sh)` to `(dw, dh)` using bilinear
/// interpolation.
fn resize_mask_bilinear(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
	let (sw_u, sh_u) = (sw as usize, sh as usize);
	let (dw_u, dh_u) = (dw as usize, dh as usize);
	let mut out = vec![0u8; dw_u * dh_u];
	if sw_u == 0 || sh_u == 0 || src.is_empty() {
		return out;
	}
	let x_scale = (sw_u as f32) / (dw_u as f32);
	let y_scale = (sh_u as f32) / (dh_u as f32);

	for y in 0..dh_u {
		let fy = ((y as f32 + 0.5) * y_scale - 0.5).clamp(0.0, (sh_u - 1) as f32);
		let y0 = fy.floor() as usize;
		let y1 = (y0 + 1).min(sh_u - 1);
		let wy = fy - (y0 as f32);

		for x in 0..dw_u {
			let fx = ((x as f32 + 0.5) * x_scale - 0.5).clamp(0.0, (sw_u - 1) as f32);
			let x0 = fx.floor() as usize;
			let x1 = (x0 + 1).min(sw_u - 1);
			let wx = fx - (x0 as f32);

			let p00 = f32::from(src.get(y0 * sw_u + x0).copied().unwrap_or(0));
			let p10 = f32::from(src.get(y0 * sw_u + x1).copied().unwrap_or(0));
			let p01 = f32::from(src.get(y1 * sw_u + x0).copied().unwrap_or(0));
			let p11 = f32::from(src.get(y1 * sw_u + x1).copied().unwrap_or(0));

			let top = p00 + (p10 - p00) * wx;
			let bot = p01 + (p11 - p01) * wx;
			let val = top + (bot - top) * wy;
			out[y * dw_u + x] = val.round().clamp(0.0, 255.0) as u8;
		}
	}
	out
}

/// Combines straight `rgba` bytes with soft mask `alpha` and optional
/// pre-blended `/Matte`, premultiplying in place for `stencil-gfx`.
fn apply_soft_mask_and_premultiply_in_place(
	rgba: &mut [u8],
	mask: &[u8],
	matte: Option<stencil_color::Rgba>,
) {
	let pixels = rgba.as_chunks_mut::<4>().0;
	if let Some(m) = matte {
		let [mr, mg, mb, _] = m.0;
		for (px, &ma) in pixels.iter_mut().zip(mask) {
			let a = mul8(px[3], ma);
			if a == 0 {
				*px = [0, 0, 0, 0];
				continue;
			}
			// If `c' = a*c + (1-a)*m`, then premultiplied `a*c = c' - (1-a)*m`,
			// clamped to `[0, a]`.
			let af = f32::from(a) / 255.0;
			let inv_a = 1.0 - af;
			let pr = ((f32::from(px[0]) / 255.0 - mr * inv_a).clamp(0.0, af) * 255.0).round() as u8;
			let pg = ((f32::from(px[1]) / 255.0 - mg * inv_a).clamp(0.0, af) * 255.0).round() as u8;
			let pb = ((f32::from(px[2]) / 255.0 - mb * inv_a).clamp(0.0, af) * 255.0).round() as u8;
			*px = [pr, pg, pb, a];
		}
	} else {
		for (px, &ma) in pixels.iter_mut().zip(mask) {
			let a = mul8(px[3], ma);
			if a == 255 {
				px[3] = 255;
			} else if a == 0 {
				*px = [0, 0, 0, 0];
			} else {
				*px = Rgba8::new(px[0], px[1], px[2], a).premultiply().0;
			}
		}
	}
}

fn premultiply_rgba8_in_place(rgba: &mut [u8]) {
	for px in rgba.as_chunks_mut::<4>().0 {
		let a = px[3];
		if a == 255 {
			continue;
		}
		if a == 0 {
			*px = [0, 0, 0, 0];
		} else {
			*px = Rgba8::new(px[0], px[1], px[2], a).premultiply().0;
		}
	}
}

// ---------------------------------------------------------------------------
// Inline filter normalization & dictionary helpers
// ---------------------------------------------------------------------------

fn normalize_inline_filter_dict(dict: &Dict) -> Dict {
	let mut out = dict.clone();
	if let Some(f_obj) = dict.get("Filter").or_else(|| dict.get("F")) {
		out.insert("Filter", expand_inline_filter_names(f_obj));
	}
	if !out.contains_key("DecodeParms")
		&& let Some(dp) = dict.get("DP")
	{
		out.insert("DecodeParms", dp.clone());
	}
	out
}

fn expand_inline_filter_names(obj: &Object) -> Object {
	match obj {
		Object::Name(name) => Object::Name(Arc::from(expand_filter_abbrev(name.as_ref()))),
		Object::Array(arr) => Object::Array(arr.iter().map(expand_inline_filter_names).collect()),
		other => other.clone(),
	}
}

fn expand_filter_abbrev(name: &str) -> &str {
	match name {
		"AHx" => "ASCIIHexDecode",
		"A85" => "ASCII85Decode",
		"LZW" => "LZWDecode",
		"Fl" => "FlateDecode",
		"RL" => "RunLengthDecode",
		"CCF" => "CCITTFaxDecode",
		"DCT" => "DCTDecode",
		other => other,
	}
}

fn dict_get_either<'a>(dict: &'a Dict, full: &str, short: &str) -> Option<&'a Object> {
	dict.get(full).or_else(|| dict.get(short))
}

fn resolve_obj_i64(obj: &Object, xref: &XRef) -> Option<i64> {
	match obj {
		Object::Reference(_) => xref.resolve(obj).ok()?.as_i64(),
		other => other.as_i64(),
	}
}

fn resolve_dict_u32(dict: &Dict, full: &str, short: &str, xref: &XRef) -> Option<u32> {
	let obj = dict_get_either(dict, full, short)?;
	let val = resolve_obj_i64(obj, xref)?;
	u32::try_from(val).ok()
}

fn resolve_dict_bool(dict: &Dict, full: &str, short: &str, xref: &XRef) -> Option<bool> {
	let obj = dict_get_either(dict, full, short)?;
	match obj {
		Object::Reference(_) => xref.resolve(obj).ok()?.as_bool(),
		other => other.as_bool(),
	}
}

fn resolve_dict_f32_vec(
	dict: &Dict,
	full: &str,
	short: &str,
	xref: &XRef,
) -> Result<Option<Vec<f32>>> {
	let Some(obj) = dict_get_either(dict, full, short) else {
		return Ok(None);
	};
	let Some(arr) = xref.resolve_array(obj)? else {
		return Ok(None);
	};
	let mut out = Vec::with_capacity(arr.len());
	for item in &arr {
		let val = match item {
			Object::Reference(_) => xref.resolve(item)?.as_f32(),
			other => other.as_f32(),
		};
		if let Some(f) = val {
			out.push(f);
		}
	}
	Ok(Some(out))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn image_mask_1bit_default_and_inverted_decode() {
		// 3x2 1-bit mask (1 byte per row, MSB first):
		// row 0: 0b0100_0000 -> bits [0, 1, 0]
		// row 1: 0b1010_0000 -> bits [1, 0, 1]
		let data = [0b0100_0000u8, 0b1010_0000u8];
		// Default Decode [0, 1]: 0 = paint (255), 1 = transparent (0)
		let def = decode_mask_1bit(&data, 3, 2, [0.0, 1.0]);
		assert_eq!(def, vec![255, 0, 255, 0, 255, 0]);
		// Inverted Decode [1, 0]: 0 = transparent (0), 1 = paint (255)
		let inv = decode_mask_1bit(&data, 3, 2, [1.0, 0.0]);
		assert_eq!(inv, vec![0, 255, 0, 255, 0, 255]);
	}

	#[test]
	fn raw_unpack_1_2_4_8_16_bpc_and_color_key() {
		// 4-bit grayscale 3x1: row_bytes = ceil(3*4/8) = 2 bytes -> [0x0F, 0x80]
		// => samples [0, 15, 8]
		let gray4 =
			decode_raw_to_rgba8_bytes(&[0x0f, 0x80], 3, 1, 4, &ColorSpace::DeviceGray, None, None);
		assert_eq!(&gray4[0..4], &[0, 0, 0, 255]);
		assert_eq!(&gray4[4..8], &[255, 255, 255, 255]);
		assert_eq!(gray4[8], ((8.0f32 / 15.0) * 255.0).round() as u8);

		// 16-bit RGB 1x1: [0xFFFF, 0x8000, 0x0000]
		let rgb16 = decode_raw_to_rgba8_bytes(
			&[0xff, 0xff, 0x80, 0x00, 0x00, 0x00],
			1,
			1,
			16,
			&ColorSpace::DeviceRgb,
			None,
			None,
		);
		assert_eq!(rgb16[0], 255);
		assert!((i32::from(rgb16[1]) - 128).abs() <= 1);
		assert_eq!(rgb16[2], 0);

		// 8-bit RGB with color-key mask removing pure green [0, 255, 0].
		let pixels = [255, 0, 0, 0, 255, 0];
		let keyed = decode_raw_to_rgba8_bytes(
			&pixels,
			2,
			1,
			8,
			&ColorSpace::DeviceRgb,
			None,
			Some(&[(0, 0), (250, 255), (0, 0)]),
		);
		assert_eq!(&keyed[0..4], &[255, 0, 0, 255]);
		assert_eq!(keyed[7], 0);
	}

	#[test]
	fn soft_mask_resize_and_matte_unmatting_premultiply() {
		// 2x1 opaque white-matted red pixel at 50% alpha:
		// blended c' = 0.5 * (1, 0, 0) + 0.5 * (1, 1, 1) = (1.0, 0.5, 0.5) =>
		// (255, 128, 128). With matte=(1,1,1) and mask=128 (~0.5), premultiplied
		// result should be ~(128, 0, 0, 128).
		let mut premul = vec![255, 128, 128, 255, 255, 255, 255, 255];
		let mask = vec![128u8, 0u8];
		apply_soft_mask_and_premultiply_in_place(
			&mut premul,
			&mask,
			Some(stencil_color::Rgba::WHITE),
		);
		assert!((i32::from(premul[0]) - 128).abs() <= 2, "r={}", premul[0]);
		assert!(premul[1] <= 2, "g={}", premul[1]);
		assert!(premul[2] <= 2, "b={}", premul[2]);
		assert_eq!(premul[3], 128);
		assert_eq!(&premul[4..8], &[0, 0, 0, 0]);

		// Bilinear resize of 2x1 mask [0, 255] to 4x1 should produce increasing
		// gradient.
		let resized = resize_mask_bilinear(&[0, 255], 2, 1, 4, 1);
		assert_eq!(resized.len(), 4);
		assert!(resized[0] < resized[1] && resized[1] < resized[2] && resized[2] < resized[3]);
	}

	#[test]
	fn jpeg_frame_is_checked_before_decoding_pixels() {
		let mut jpeg = Vec::new();
		stencil_image::encode_jpeg(8, 8, &[Rgba8::new(20, 40, 60, 255); 64], 95, &mut jpeg).unwrap();
		let frame = jpeg.windows(2).position(|b| b == [0xff, 0xc0]).unwrap();
		jpeg[frame + 5..frame + 9].copy_from_slice(&[0x20, 0, 0x20, 0]);
		assert!(matches!(decode_jpeg_samples(&jpeg, None), Err(PdfError::InvalidPdf(_))));
	}

	#[test]
	fn jpeg_decode_round_trip() {
		let mut jpeg = Vec::new();
		let src = vec![Rgba8::new(220, 40, 20, 255); 8 * 8];
		stencil_image::encode_jpeg(8, 8, &src, 95, &mut jpeg).unwrap();
		let (w, h, ch, samples) = decode_jpeg_samples(&jpeg, None).unwrap();
		assert_eq!((w, h, ch), (8, 8, 3));
		assert_eq!(samples.len(), 8 * 8 * 3);
		// Red-dominant block survives JPEG compression closely.
		assert!(samples[0] > 190 && samples[1] < 70 && samples[2] < 50);
	}

	/// 4×4 lossless 8-bit RGB JPEG 2000 codestream filled with `rgb(200, 40,
	/// 60)`.
	const JPX_RGB_J2K: &[u8] = &[
		0xff, 0x4f, 0xff, 0x51, 0x00, 0x2f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00,
		0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00,
		0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x07, 0x01, 0x01,
		0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0xff, 0x52, 0x00, 0x0c, 0x00, 0x00, 0x00, 0x01, 0x01,
		0x05, 0x04, 0x04, 0x00, 0x01, 0xff, 0x5c, 0x00, 0x13, 0x20, 0x50, 0x58, 0x58, 0x60, 0x58,
		0x58, 0x60, 0x58, 0x58, 0x60, 0x58, 0x58, 0x58, 0x50, 0x50, 0x58, 0xff, 0x64, 0x00, 0x11,
		0x00, 0x01, 0x4b, 0x61, 0x6b, 0x61, 0x64, 0x75, 0x2d, 0x76, 0x35, 0x2e, 0x32, 0x2e, 0x31,
		0xff, 0x90, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x01, 0xff, 0x93, 0xc3,
		0xea, 0x02, 0x05, 0xa0, 0xc1, 0xf3, 0x82, 0x02, 0xb0, 0xcf, 0xc0, 0x08, 0x02, 0xd4, 0x80,
		0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0xff,
		0xd9,
	];

	/// 4×4 lossless 8-bit grayscale JPEG 2000 codestream filled with luma `100`.
	const JPX_GRAY_J2K: &[u8] = &[
		0xff, 0x4f, 0xff, 0x51, 0x00, 0x29, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00,
		0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00,
		0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x07, 0x01, 0x01,
		0xff, 0x52, 0x00, 0x0c, 0x00, 0x00, 0x00, 0x01, 0x00, 0x05, 0x04, 0x04, 0x00, 0x01, 0xff,
		0x5c, 0x00, 0x13, 0x20, 0x48, 0x50, 0x50, 0x58, 0x50, 0x50, 0x58, 0x50, 0x50, 0x58, 0x50,
		0x50, 0x50, 0x48, 0x48, 0x50, 0xff, 0x64, 0x00, 0x11, 0x00, 0x01, 0x4b, 0x61, 0x6b, 0x61,
		0x64, 0x75, 0x2d, 0x76, 0x35, 0x2e, 0x32, 0x2e, 0x31, 0xff, 0x90, 0x00, 0x0a, 0x00, 0x00,
		0x00, 0x00, 0x00, 0x18, 0x00, 0x01, 0xff, 0x93, 0xc3, 0xe7, 0x04, 0x09, 0x68, 0x80, 0x80,
		0x80, 0x80, 0x80, 0xff, 0xd9,
	];

	fn test_xref() -> XRef {
		let pdf = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";
		XRef::parse(Arc::from(pdf.as_slice()), "").unwrap()
	}

	#[test]
	fn jpx_image_xobject_decodes_pixels_and_smask() {
		let xref = test_xref();

		// Opaque RGB JPXDecode Image XObject
		let mut dict = Dict::new();
		dict.insert("Width", Object::Int(4));
		dict.insert("Height", Object::Int(4));
		dict.insert("Filter", Object::Name(Arc::from("JPXDecode")));
		let stream = Stream::from_bytes(dict.clone(), JPX_RGB_J2K.to_vec());
		let img = decode_image_xobject(&stream, None, None, &xref, None).unwrap();
		assert_eq!((img.width, img.height, img.is_mask), (4, 4, false));
		assert_eq!(img.pixels.len(), 4 * 4 * 4);
		for px in img.pixels.as_chunks::<4>().0 {
			assert_eq!(*px, [200, 40, 60, 255]);
		}

		// JPXDecode Image XObject with 50% /SMask -> premultiplied RGBA8
		let mut smask_dict = Dict::new();
		smask_dict.insert("Width", Object::Int(4));
		smask_dict.insert("Height", Object::Int(4));
		smask_dict.insert("BitsPerComponent", Object::Int(8));
		let smask_stream = Stream::from_bytes(smask_dict, vec![128u8; 16]);
		dict.insert("SMask", Object::Stream(smask_stream));
		let masked_stream = Stream::from_bytes(dict, JPX_RGB_J2K.to_vec());
		let masked = decode_image_xobject(&masked_stream, None, None, &xref, None).unwrap();
		let expected_px = Rgba8::new(200, 40, 60, 128).premultiply().0;
		for px in masked.pixels.as_chunks::<4>().0 {
			assert_eq!(*px, expected_px);
		}
	}

	#[test]
	fn jpx_image_mask_and_corrupt_stream() {
		let xref = test_xref();

		// /ImageMask true with JPXDecode grayscale codestream (luma 100 -> alpha
		// 155)
		let mut mask_dict = Dict::new();
		mask_dict.insert("Width", Object::Int(4));
		mask_dict.insert("Height", Object::Int(4));
		mask_dict.insert("ImageMask", Object::Bool(true));
		mask_dict.insert("Filter", Object::Name(Arc::from("JPXDecode")));
		let mask_stream = Stream::from_bytes(mask_dict, JPX_GRAY_J2K.to_vec());
		let mask = decode_image_xobject(&mask_stream, None, None, &xref, None).unwrap();
		assert_eq!((mask.width, mask.height, mask.is_mask), (4, 4, true));
		assert_eq!(mask.pixels.as_ref(), [155u8; 16].as_slice());

		// Corrupt JPX stream fails cleanly with StreamDecode error
		let mut bad_dict = Dict::new();
		bad_dict.insert("Width", Object::Int(4));
		bad_dict.insert("Height", Object::Int(4));
		bad_dict.insert("Filter", Object::Name(Arc::from("JPXDecode")));
		let bad_stream = Stream::from_bytes(bad_dict, b"corrupt jpx payload".to_vec());
		let err = decode_image_xobject(&bad_stream, None, None, &xref, None).unwrap_err();
		assert!(matches!(err, PdfError::StreamDecode { filter, .. } if filter == "JPXDecode"));
	}
}
