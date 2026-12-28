//! TIFF: single- and multi-page baseline files and common extensions — strips
//! or tiles, uncompressed, `PackBits`, LZW, Deflate, CCITT Group 3/4
//! (compressions 2, 3 and 4) and JPEG-in-TIFF (compressions 6 and 7), with
//! horizontal differencing (predictor 2) and floating-point differencing
//! (predictor 3). Supports bilevel, grayscale, palette, RGB, YCbCr and CMYK
//! samples of unsigned/signed integers (1–32 bits) and IEEE floating point
//! (16-, 32- and 64-bit, tone-mapped to sRGB), contiguous or planar, with
//! associated or unassociated alpha. The Orientation tag is reported for
//! [`crate::decode`] to apply. `BigTIFF` files are refused. Segments missing
//! from a truncated file stay black and transparent.

use std::collections::BTreeSet;

use stencil_color::{PremulRgba8, Rgb8, Rgba, Rgba8, mul8};
use zune_jpeg::{
	JpegDecoder,
	zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions},
};

use crate::{
	Bitmap, ColorType, Error, Format, Info, Limits, Orientation,
	ccitt::{CcittParams, decode_ccitt},
	decode::admit,
	exif::{Entry, Tiff},
	info::still,
	malformed, texture,
};

/// Maximum number of IFD pages followed in one TIFF file.
const MAX_PAGES: usize = 1024;

/// The tags read.
mod tag {
	pub const WIDTH: u16 = 256;
	pub const HEIGHT: u16 = 257;
	pub const BITS: u16 = 258;
	pub const COMPRESSION: u16 = 259;
	pub const PHOTOMETRIC: u16 = 262;
	pub const FILL_ORDER: u16 = 266;
	pub const STRIP_OFFSETS: u16 = 273;
	pub const ORIENTATION: u16 = 274;
	pub const SAMPLES: u16 = 277;
	pub const ROWS_PER_STRIP: u16 = 278;
	pub const STRIP_COUNTS: u16 = 279;
	pub const X_RESOLUTION: u16 = 282;
	pub const PLANAR: u16 = 284;
	pub const T4_OPTIONS: u16 = 292;
	pub const T6_OPTIONS: u16 = 293;
	pub const RESOLUTION_UNIT: u16 = 296;
	pub const PREDICTOR: u16 = 317;
	pub const COLOR_MAP: u16 = 320;
	pub const TILE_WIDTH: u16 = 322;
	pub const TILE_LENGTH: u16 = 323;
	pub const TILE_OFFSETS: u16 = 324;
	pub const TILE_COUNTS: u16 = 325;
	pub const EXTRA_SAMPLES: u16 = 338;
	pub const SAMPLE_FORMAT: u16 = 339;
	pub const JPEG_TABLES: u16 = 347;
	pub const JPEG_INTERCHANGE_FORMAT: u16 = 513;
	pub const JPEG_INTERCHANGE_FORMAT_LENGTH: u16 = 514;
	pub const JPEG_Q_TABLES: u16 = 519;
	pub const JPEG_DC_TABLES: u16 = 520;
	pub const JPEG_AC_TABLES: u16 = 521;
	pub const YCBCR_SUBSAMPLING: u16 = 530;
}

/// Photometric interpretations.
const WHITE_IS_ZERO: u32 = 0;
const BLACK_IS_ZERO: u32 = 1;
const RGB: u32 = 2;
const PALETTE: u32 = 3;
const SEPARATED: u32 = 5;
const YCBCR: u32 = 6;

/// Sample formats (tag 339).
const SAMPLE_UINT: u32 = 1;
const SAMPLE_SINT: u32 = 2;
const SAMPLE_FLOAT: u32 = 3;

/// One IFD image's description.
struct Image<'a> {
	/// The file.
	tiff:             Tiff<'a>,
	width:            u32,
	height:           u32,
	/// Bits per sample (the first sample's; all are alike in practice).
	bits:             u32,
	/// Samples per pixel.
	samples:          u32,
	/// Sample format (1 = uint, 2 = sint, 3 = IEEE float).
	sample_format:    u32,
	photometric:      u32,
	compression:      u32,
	/// Bit fill order within bytes (1 = MSB-first, 2 = LSB-first).
	fill_order:       u32,
	/// Group 3 (T.4) options (tag 292).
	t4_options:       u32,
	/// Group 4 (T.6) options (tag 293).
	t6_options:       u32,
	/// Samples stored in separate planes.
	planar:           bool,
	predictor:        u32,
	/// The extra sample after the color channels is alpha: associated
	/// (premultiplied) or not.
	alpha:            Option<bool>,
	/// The palette's entry.
	color_map:        Option<Entry>,
	orientation:      Orientation,
	density:          Option<f32>,
	/// Whether the image is tiled (vs stripped).
	tiled:            bool,
	/// The strips' or tiles' offsets and byte counts.
	offsets:          Vec<u32>,
	counts:           Vec<u32>,
	/// A strip's or tile's width and height in px.
	segment:          (u32, u32),
	/// Shared JPEG tables (tag 347, compression 7).
	jpeg_tables:      Option<&'a [u8]>,
	/// Old-style JPEG interchange offset & optional length (tags 513 & 514).
	jpeg_interchange: Option<(u32, Option<u32>)>,
	/// Old-style JPEG table offset arrays (tags 519, 520, 521).
	jpeg_q_tables:    Vec<u32>,
	jpeg_dc_tables:   Vec<u32>,
	jpeg_ac_tables:   Vec<u32>,
	/// YCbCr chroma subsampling factors (tag 530; default `[2, 2]`).
	ycbcr_sub:        [u8; 2],
}

/// Whether `bytes` start like a TIFF (either byte order; not `BigTIFF`).
pub fn sniff(bytes: &[u8]) -> bool {
	bytes.len() >= 8 && (bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*"))
}

/// Walks the IFD chain from the header, guarding against cycles and capping at
/// [`MAX_PAGES`].
fn ifd_offsets(tiff: &Tiff<'_>) -> Vec<u32> {
	let mut offsets = Vec::new();
	let mut seen = BTreeSet::new();
	let Some(mut cur) = tiff.u32(4).filter(|&o| o != 0) else {
		return offsets;
	};
	while offsets.len() < MAX_PAGES && seen.insert(cur) {
		if tiff.u16(cur as usize).is_none() {
			break;
		}
		offsets.push(cur);
		let Some(next) = tiff.next_ifd(cur) else {
			break;
		};
		cur = next;
	}
	offsets
}

/// The number of image pages (IFDs) in a TIFF file (`0` if not a valid TIFF).
pub fn page_count(bytes: &[u8]) -> u32 {
	let Some(tiff) = Tiff::new(bytes) else {
		return 0;
	};
	ifd_offsets(&tiff).len() as u32
}

/// Every value of a `SHORT` or `LONG` entry.
fn uints(tiff: &Tiff<'_>, entry: &Entry) -> Vec<u32> {
	let Some(range) = tiff.value(entry) else {
		return Vec::new();
	};
	match entry.kind {
		3 => range
			.step_by(2)
			.filter_map(|at| tiff.u16(at).map(u32::from))
			.collect(),
		4 => range.step_by(4).filter_map(|at| tiff.u32(at)).collect(),
		_ => Vec::new(),
	}
}

/// Reads IFD `page` (0-based) and returns `(image, total_pages)`.
fn image_at(bytes: &[u8], page: u32) -> Result<(Image<'_>, u32), Error> {
	let tiff =
		Tiff::new(bytes).ok_or_else(|| malformed(stencil_i18n::tr!("error.not_a_tiff_image")))?;
	let ifds = ifd_offsets(&tiff);
	if ifds.is_empty() {
		return Err(malformed(stencil_i18n::tr!("error.truncated_tiff_header")));
	}
	let total = ifds.len() as u32;
	let Some(&ifd) = ifds.get(page as usize) else {
		return Err(malformed(stencil_i18n::tr!(
			"error.image_page_out_of_range",
			page = page.saturating_add(1).to_string()
		)));
	};
	let entries = tiff.entries(ifd);
	let find = |tag: u16| entries.iter().find(|e| e.tag == tag).copied();
	let uint = |tag: u16, default: u32| find(tag).and_then(|e| tiff.uint(&e)).unwrap_or(default);
	let width = uint(tag::WIDTH, 0);
	let height = uint(tag::HEIGHT, 0);
	let samples = uint(tag::SAMPLES, 1);
	let compression = uint(tag::COMPRESSION, 1);
	// One value per sample: three or more sit at an offset.
	let sample_format = find(tag::SAMPLE_FORMAT)
		.and_then(|e| uints(&tiff, &e).first().copied())
		.unwrap_or(SAMPLE_UINT);
	if !matches!(sample_format, SAMPLE_UINT | SAMPLE_SINT | SAMPLE_FLOAT) {
		return Err(malformed(stencil_i18n::tr!("error.unsupported_tiff_sample_format")));
	}
	let alpha = find(tag::EXTRA_SAMPLES)
		.and_then(|e| uints(&tiff, &e).first().copied())
		.and_then(|kind| match kind {
			1 => Some(true),
			2 => Some(false),
			_ => None,
		});
	let density = find(tag::X_RESOLUTION)
		.and_then(|e| tiff.rational(&e))
		.and_then(|x| match uint(tag::RESOLUTION_UNIT, 2) {
			2 => Some(x as f32),
			3 => Some((x * 2.54) as f32),
			_ => None,
		})
		.filter(|d| *d > 0.0);
	let (tiled, offsets, counts, segment) = if let Some(tile_width) = find(tag::TILE_WIDTH) {
		let w = tiff.uint(&tile_width).unwrap_or(0);
		let h = uint(tag::TILE_LENGTH, 0);
		let offsets = find(tag::TILE_OFFSETS).map_or_default(|e| uints(&tiff, &e));
		let counts = find(tag::TILE_COUNTS).map_or_default(|e| uints(&tiff, &e));
		(true, offsets, counts, (w, h))
	} else {
		let rows = uint(tag::ROWS_PER_STRIP, height).clamp(1, height.max(1));
		let offsets = find(tag::STRIP_OFFSETS).map_or_default(|e| uints(&tiff, &e));
		let counts = find(tag::STRIP_COUNTS).map_or_default(|e| uints(&tiff, &e));
		(false, offsets, counts, (width, rows))
	};
	let default_bits = if matches!(compression, 6 | 7) { 8 } else { 1 };
	let bits = find(tag::BITS)
		.and_then(|e| uints(&tiff, &e).first().copied())
		.unwrap_or(default_bits);
	let jpeg_tables = find(tag::JPEG_TABLES).and_then(|e| tiff.slice(&e));
	let jpeg_interchange = find(tag::JPEG_INTERCHANGE_FORMAT)
		.and_then(|e| tiff.uint(&e))
		.map(|off| (off, find(tag::JPEG_INTERCHANGE_FORMAT_LENGTH).and_then(|e| tiff.uint(&e))));
	let jpeg_q_tables = find(tag::JPEG_Q_TABLES).map_or_default(|e| uints(&tiff, &e));
	let jpeg_dc_tables = find(tag::JPEG_DC_TABLES).map_or_default(|e| uints(&tiff, &e));
	let jpeg_ac_tables = find(tag::JPEG_AC_TABLES).map_or_default(|e| uints(&tiff, &e));
	let ycbcr_sub = find(tag::YCBCR_SUBSAMPLING)
		.map(|e| uints(&tiff, &e))
		.filter(|v| v.len() >= 2)
		.map_or([2, 2], |v| [v[0].clamp(1, 4) as u8, v[1].clamp(1, 4) as u8]);
	let image = Image {
		width,
		height,
		bits,
		samples,
		sample_format,
		photometric: uint(tag::PHOTOMETRIC, BLACK_IS_ZERO),
		compression,
		fill_order: uint(tag::FILL_ORDER, 1),
		t4_options: uint(tag::T4_OPTIONS, 0),
		t6_options: uint(tag::T6_OPTIONS, 0),
		planar: uint(tag::PLANAR, 1) == 2 && samples > 1,
		predictor: uint(tag::PREDICTOR, 1),
		alpha,
		color_map: find(tag::COLOR_MAP),
		orientation: Orientation::from_exif(uint(tag::ORIENTATION, 1) as u16).unwrap_or_default(),
		density,
		tiled,
		offsets,
		counts,
		segment,
		jpeg_tables,
		jpeg_interchange,
		jpeg_q_tables,
		jpeg_dc_tables,
		jpeg_ac_tables,
		ycbcr_sub,
		tiff,
	};
	Ok((image, total))
}

impl Image<'_> {
	/// The color channels before any extra sample.
	fn channels(&self) -> Result<u32, Error> {
		match self.photometric {
			WHITE_IS_ZERO | BLACK_IS_ZERO | PALETTE => Ok(1),
			RGB | YCBCR => Ok(3),
			SEPARATED => Ok(4),
			other => Err(malformed(stencil_i18n::tr!(
				"error.unsupported_tiff_color_model",
				other = other.to_string()
			))),
		}
	}

	/// The sample index of alpha, when an extra sample is alpha.
	fn alpha_at(&self) -> Option<usize> {
		let channels = self.channels().ok()?;
		(self.alpha.is_some() && self.samples > channels).then_some(channels as usize)
	}
}

/// Metadata of a TIFF's first image (with total page count in `info.pages`).
pub fn info(bytes: &[u8]) -> Result<Info, Error> {
	info_page(bytes, 0)
}

/// Metadata of a TIFF's `page`-th image (0-based), with total page count in
/// `info.pages`.
pub fn info_page(bytes: &[u8], page: u32) -> Result<Info, Error> {
	let (image, pages) = image_at(bytes, page)?;
	let alpha = image.alpha_at().is_some();
	let color = match image.photometric {
		WHITE_IS_ZERO | BLACK_IS_ZERO if alpha => ColorType::GrayAlpha,
		WHITE_IS_ZERO | BLACK_IS_ZERO => ColorType::Gray,
		PALETTE => ColorType::Indexed,
		SEPARATED => ColorType::Cmyk,
		YCBCR => ColorType::YCbCr,
		_ if alpha => ColorType::Rgba,
		_ => ColorType::Rgb,
	};
	let depth = image.bits.min(u32::from(u8::MAX)) as u8;
	let mut info = still(Format::Tiff, image.width, image.height, depth, color);
	info.density = image.density;
	info.orientation = image.orientation;
	info.pages = pages;
	Ok(info)
}

/// Decodes a TIFF's first image, as stored, with the orientation to show
/// it in.
pub fn decode(bytes: &[u8], limits: Limits) -> Result<(Bitmap, Orientation), Error> {
	decode_page(bytes, 0, limits)
}

/// Decodes a TIFF's `page`-th image (0-based), as stored, with the orientation
/// to show it in.
pub fn decode_page(
	bytes: &[u8],
	page: u32,
	limits: Limits,
) -> Result<(Bitmap, Orientation), Error> {
	let (image, _) = image_at(bytes, page)?;
	let (width, height) = admit(image.width as usize, image.height as usize, limits)?;
	let (w, h) = (width as usize, height as usize);

	if matches!(image.compression, 6 | 7) {
		return decode_jpeg_tiff(&image, bytes, width, height);
	}

	let bits = image.bits as usize;
	let spp = image.samples as usize;
	let channels = image.channels()? as usize;
	let valid_depth = match image.sample_format {
		SAMPLE_UINT => matches!(bits, 1 | 2 | 4 | 8 | 16 | 32),
		SAMPLE_SINT => matches!(bits, 8 | 16 | 32),
		SAMPLE_FLOAT => matches!(bits, 16 | 32 | 64),
		_ => false,
	};
	if !valid_depth {
		return Err(malformed(stencil_i18n::tr!(
			"error.unsupported_tiff_depth",
			bits = bits.to_string()
		)));
	}
	if spp < channels || spp > 16 {
		return Err(malformed(stencil_i18n::tr!("error.unsupported_tiff_samples_per_pixel")));
	}
	if image.photometric == PALETTE && (image.sample_format != SAMPLE_UINT || bits > 8) {
		return Err(malformed(stencil_i18n::tr!("error.unsupported_tiff_palette_depth")));
	}
	if image.offsets.is_empty() {
		return Err(malformed(stencil_i18n::tr!("error.the_tiff_has_no_strips_or_tiles")));
	}
	let (sw, sh) = (image.segment.0 as usize, image.segment.1 as usize);
	// A segment may overhang the image, but by no more than a tile.
	let seg_pixels = (sw as u64).checked_mul(sh as u64);
	let max_seg_pixels = (w as u64).saturating_mul(h as u64).max(1 << 22);
	if sw == 0 || sh == 0 || seg_pixels.is_none_or(|p| p > max_seg_pixels) {
		return Err(malformed(stencil_i18n::tr!("error.bad_tiff_strip_or_tile_size")));
	}
	let (planes, per) = if image.planar { (spp, 1) } else { (1, spp) };
	if matches!(image.compression, 2..=4) && (bits != 1 || per != 1) {
		return Err(malformed(stencil_i18n::tr!(
			"error.unsupported_tiff_depth",
			bits = bits.to_string()
		)));
	}
	let row_bits = sw
		.checked_mul(per)
		.and_then(|n| n.checked_mul(bits))
		.ok_or(Error::TooLarge)?;
	let row_bytes = row_bits.div_ceil(8);
	let segment_bytes = row_bytes.checked_mul(sh).ok_or(Error::TooLarge)?;
	let little = image.tiff.little;
	let (across, down) = (w.div_ceil(sw), h.div_ceil(sh));
	let total_samples = w
		.checked_mul(h)
		.and_then(|n| n.checked_mul(spp))
		.ok_or(Error::TooLarge)?;

	if image.sample_format == SAMPLE_FLOAT {
		return decode_float_tiff(
			&image,
			bytes,
			width,
			height,
			(sw, sh, planes, per, row_bytes, segment_bytes, across, down, total_samples),
		);
	}

	let index_samples = image.photometric == PALETTE;
	let mut samples = vec![0u8; total_samples];
	let mut buf = Vec::new();
	let mut scratch = Vec::new();
	for plane in 0..planes {
		for sy in 0..down {
			let y0 = sy * sh;
			let seg_rows = if image.tiled {
				sh
			} else {
				sh.min(h.saturating_sub(y0))
			};
			let expected = row_bytes * seg_rows;
			for sx in 0..across {
				let index = (plane * down + sy) * across + sx;
				let Some(&offset) = image.offsets.get(index) else {
					continue;
				};
				let count = image
					.counts
					.get(index)
					.map_or(segment_bytes, |&c| c as usize);
				let start = offset as usize;
				let Some(src) = bytes.get(start..start.saturating_add(count).min(bytes.len())) else {
					continue;
				};
				decompress_segment(&image, src, sw, seg_rows, expected, &mut buf)?;
				undo_predictor(&image, &mut buf, row_bytes, sw, per, &mut scratch)?;
				let x0 = sx * sw;
				for (r, row) in buf.chunks_exact(row_bytes).enumerate() {
					let y = y0 + r;
					if y >= h {
						break;
					}
					for c in 0..sw.min(w.saturating_sub(x0)) {
						let pixel = (y * w + x0 + c) * spp;
						for s in 0..per {
							let channel = if image.planar { plane } else { s };
							samples[pixel + channel] = int_sample_u8(
								row,
								c * per + s,
								bits,
								image.sample_format,
								little,
								index_samples,
							);
						}
					}
				}
			}
		}
	}
	let map = image.color_map.map_or_default(|e| uints(&image.tiff, &e));
	let colors = 1usize << bits.min(8);
	let alpha_at = image.alpha_at();
	let pixels = samples
		.chunks_exact(spp)
		.map(|s| {
			let [r, g, b] = match image.photometric {
				WHITE_IS_ZERO => [255 - s[0]; 3],
				BLACK_IS_ZERO => [s[0]; 3],
				RGB => [s[0], s[1], s[2]],
				PALETTE => {
					let i = usize::from(s[0]);
					let at = |k: usize| map.get(k * colors + i).map_or_default(|v| (v >> 8) as u8);
					[at(0), at(1), at(2)]
				},
				YCBCR => ycbcr_to_rgb(s[0], s[1], s[2]).0,
				_ => {
					let k = 255 - s[3];
					[mul8(255 - s[0], k), mul8(255 - s[1], k), mul8(255 - s[2], k)]
				},
			};
			let a = alpha_at.map_or(255, |i| s[i]);
			if image.alpha == Some(true) {
				PremulRgba8([r, g, b, a]).unpremultiply()
			} else {
				Rgba8::new(r, g, b, a)
			}
		})
		.collect();
	Ok((Bitmap { width, height, pixels }, image.orientation))
}

/// Decodes an IEEE floating-point TIFF (16-, 32- or 64-bit samples),
/// tone-mapping linear values to 8-bit sRGB via [`texture::tonemap`].
fn decode_float_tiff(
	image: &Image<'_>,
	bytes: &[u8],
	width: u32,
	height: u32,
	layout: (usize, usize, usize, usize, usize, usize, usize, usize, usize),
) -> Result<(Bitmap, Orientation), Error> {
	let (sw, sh, planes, per, row_bytes, segment_bytes, across, down, total_samples) = layout;
	let (w, h) = (width as usize, height as usize);
	let bits = image.bits as usize;
	let spp = image.samples as usize;
	let little = image.tiff.little;
	let mut samples = vec![0f32; total_samples];
	let mut buf = Vec::new();
	let mut scratch = Vec::new();

	for plane in 0..planes {
		for sy in 0..down {
			let y0 = sy * sh;
			let seg_rows = if image.tiled {
				sh
			} else {
				sh.min(h.saturating_sub(y0))
			};
			let expected = row_bytes * seg_rows;
			for sx in 0..across {
				let index = (plane * down + sy) * across + sx;
				let Some(&offset) = image.offsets.get(index) else {
					continue;
				};
				let count = image
					.counts
					.get(index)
					.map_or(segment_bytes, |&c| c as usize);
				let start = offset as usize;
				let Some(src) = bytes.get(start..start.saturating_add(count).min(bytes.len())) else {
					continue;
				};
				decompress_segment(image, src, sw, seg_rows, expected, &mut buf)?;
				undo_predictor(image, &mut buf, row_bytes, sw, per, &mut scratch)?;
				let x0 = sx * sw;
				for (r, row) in buf.chunks_exact(row_bytes).enumerate() {
					let y = y0 + r;
					if y >= h {
						break;
					}
					for c in 0..sw.min(w.saturating_sub(x0)) {
						let pixel = (y * w + x0 + c) * spp;
						for s in 0..per {
							let channel = if image.planar { plane } else { s };
							samples[pixel + channel] = float_sample(row, c * per + s, bits, little);
						}
					}
				}
			}
		}
	}

	let alpha_at = image.alpha_at();
	let linear: Vec<Rgba> = samples
		.chunks_exact(spp)
		.map(|s| {
			let [mut r, mut g, mut b] = match image.photometric {
				WHITE_IS_ZERO => [1.0 - s[0]; 3],
				BLACK_IS_ZERO => [s[0]; 3],
				RGB => [s[0], s[1], s[2]],
				YCBCR => {
					let (y, cb, cr) = (s[0], s[1] - 0.5, s[2] - 0.5);
					[
						1.402f32.mul_add(cr, y),
						0.714_136f32.mul_add(-cr, 0.344_136f32.mul_add(-cb, y)),
						1.772f32.mul_add(cb, y),
					]
				},
				_ => {
					let k = 1.0 - s[3];
					[(1.0 - s[0]) * k, (1.0 - s[1]) * k, (1.0 - s[2]) * k]
				},
			};
			let a = alpha_at.map_or(1.0, |i| s[i]);
			if image.alpha == Some(true) && a > 0.0 && a.is_finite() {
				r /= a;
				g /= a;
				b /= a;
			}
			Rgba([r, g, b, a])
		})
		.collect();
	let pixels = texture::tonemap(&linear);
	Ok((Bitmap { width, height, pixels }, image.orientation))
}

/// Decodes JPEG-in-TIFF: compression 7 (Tech Note 2, with optional
/// `JPEGTables`) and compression 6 (old-style JPEG via `JPEGInterchangeFormat`
/// or strip fallback with `JPEGQTables`/`JPEGDCTables`/`JPEGACTables`).
fn decode_jpeg_tiff(
	image: &Image<'_>,
	bytes: &[u8],
	width: u32,
	height: u32,
) -> Result<(Bitmap, Orientation), Error> {
	let channels = image.channels()? as usize;
	let (w, h) = (width as usize, height as usize);
	let total_pixels = w.checked_mul(h).ok_or(Error::TooLarge)?;

	// Compression 6: try `JPEGInterchangeFormat` directly when it holds a
	// complete JPEG image stream.
	let mut interchange_tables: Option<&[u8]> = None;
	if image.compression == 6
		&& let Some((off, len)) = image.jpeg_interchange
	{
		let start = off as usize;
		let end = len.map_or(bytes.len(), |l| start.saturating_add(l as usize).min(bytes.len()));
		if let Some(src) = bytes.get(start..end)
			&& src.starts_with(&[0xff, 0xd8])
		{
			if jpeg_has_sos(src) {
				let mut pixels = vec![Rgba8::TRANSPARENT; total_pixels];
				decode_jpeg_segment_into(
					src,
					image.photometric,
					image.alpha,
					w,
					h,
					(0, 0, w, h),
					&mut pixels,
				)?;
				return Ok((Bitmap { width, height, pixels }, image.orientation));
			}
			interchange_tables = Some(src);
		}
	}

	if image.offsets.is_empty() {
		return Err(malformed(stencil_i18n::tr!("error.the_tiff_has_no_strips_or_tiles")));
	}
	let (sw, sh) = (image.segment.0 as usize, image.segment.1 as usize);
	let seg_pixels = (sw as u64).checked_mul(sh as u64);
	let max_seg_pixels = (w as u64).saturating_mul(h as u64).max(1 << 22);
	if sw == 0 || sh == 0 || seg_pixels.is_none_or(|p| p > max_seg_pixels) {
		return Err(malformed(stencil_i18n::tr!("error.bad_tiff_strip_or_tile_size")));
	}

	let shared_tables = if let Some(t) = image.jpeg_tables {
		extract_jpeg_table_segments(t)
	} else if let Some(t) = interchange_tables {
		extract_jpeg_table_segments(t)
	} else if image.compression == 6 {
		build_old_jpeg_tables(image, bytes)
	} else {
		Vec::new()
	};

	let spp = image.samples as usize;
	let (across, down) = (w.div_ceil(sw), h.div_ceil(sh));
	let mut pixels = vec![Rgba8::TRANSPARENT; total_pixels];
	let mut merged = Vec::new();

	// Only separate planes are sized and indexed by the TIFF's sample count.
	// Interleaved segments decode to the JPEG stream's own component count.
	if image.planar {
		if spp < channels || spp > 16 {
			return Err(malformed(stencil_i18n::tr!("error.unsupported_tiff_samples_per_pixel")));
		}
		// JPEG is lossy, so it cannot hold palette indexes.
		if image.photometric == PALETTE {
			return Err(malformed(stencil_i18n::tr!(
				"error.unsupported_tiff_color_model",
				other = image.photometric.to_string()
			)));
		}
		let mut plane_samples = vec![0u8; total_pixels.checked_mul(spp).ok_or(Error::TooLarge)?];
		let mut seg_buf = Vec::new();
		for plane in 0..spp {
			for sy in 0..down {
				let y0 = sy * sh;
				let seg_rows = if image.tiled {
					sh
				} else {
					sh.min(h.saturating_sub(y0))
				};
				for sx in 0..across {
					let index = (plane * down + sy) * across + sx;
					let Some(&offset) = image.offsets.get(index) else {
						continue;
					};
					let Some(&count) = image.counts.get(index) else {
						continue;
					};
					let start = offset as usize;
					let Some(src) =
						bytes.get(start..start.saturating_add(count as usize).min(bytes.len()))
					else {
						continue;
					};
					if src.is_empty() {
						continue;
					}
					let stream =
						prepare_jpeg_stream(src, &shared_tables, image, sw, seg_rows, 1, &mut merged)?;
					let (jw, jh) = decode_jpeg_luma(stream, sw.max(w), sh.max(h), &mut seg_buf)?;
					let x0 = sx * sw;
					let copy_w = jw.min(sw).min(w.saturating_sub(x0));
					let copy_h = jh.min(sh).min(h.saturating_sub(y0));
					for r in 0..copy_h {
						for c in 0..copy_w {
							plane_samples[((y0 + r) * w + x0 + c) * spp + plane] = seg_buf[r * jw + c];
						}
					}
				}
			}
		}
		let alpha_at = image.alpha_at();
		for (dst, s) in pixels.iter_mut().zip(plane_samples.chunks_exact(spp)) {
			let [r, g, b] = match image.photometric {
				WHITE_IS_ZERO => [255 - s[0]; 3],
				BLACK_IS_ZERO => [s[0]; 3],
				RGB => [s[0], s[1], s[2]],
				YCBCR => ycbcr_to_rgb(s[0], s[1], s[2]).0,
				_ => {
					let k = 255 - s[3];
					[mul8(255 - s[0], k), mul8(255 - s[1], k), mul8(255 - s[2], k)]
				},
			};
			let a = alpha_at.map_or(255, |i| s[i]);
			*dst = if image.alpha == Some(true) {
				PremulRgba8([r, g, b, a]).unpremultiply()
			} else {
				Rgba8::new(r, g, b, a)
			};
		}
		return Ok((Bitmap { width, height, pixels }, image.orientation));
	}

	for sy in 0..down {
		let y0 = sy * sh;
		let seg_rows = if image.tiled {
			sh
		} else {
			sh.min(h.saturating_sub(y0))
		};
		for sx in 0..across {
			let index = sy * across + sx;
			let Some(&offset) = image.offsets.get(index) else {
				continue;
			};
			let Some(&count) = image.counts.get(index) else {
				continue;
			};
			let start = offset as usize;
			let Some(src) = bytes.get(start..start.saturating_add(count as usize).min(bytes.len()))
			else {
				continue;
			};
			if src.is_empty() {
				continue;
			}
			let stream =
				prepare_jpeg_stream(src, &shared_tables, image, sw, seg_rows, spp, &mut merged)?;
			decode_jpeg_segment_into(
				stream,
				image.photometric,
				image.alpha,
				w,
				h,
				(sx * sw, y0, sw, sh),
				&mut pixels,
			)?;
		}
	}

	Ok((Bitmap { width, height, pixels }, image.orientation))
}

/// Checks whether a JPEG byte stream contains a Start-of-Scan (`0xFF 0xDA`)
/// marker.
fn jpeg_has_sos(bytes: &[u8]) -> bool {
	let mut at = 2;
	while at + 1 < bytes.len() {
		if bytes[at] != 0xff {
			return false;
		}
		while at < bytes.len() && bytes[at] == 0xff {
			at += 1;
		}
		let Some(&marker) = bytes.get(at) else {
			return false;
		};
		at += 1;
		match marker {
			0xda => return true,
			0xd9 => return false,
			0x01 | 0xd0..=0xd8 => {},
			_ => {
				let Some(&[hi, lo]) = bytes.get(at..at + 2) else {
					return false;
				};
				let len = usize::from(u16::from_be_bytes([hi, lo]));
				if len < 2 {
					return false;
				}
				at = at.saturating_add(len);
			},
		}
	}
	false
}

/// Checks whether a JPEG header contains an Adobe `APP14` marker.
fn jpeg_has_adobe_app14(bytes: &[u8]) -> bool {
	let mut at = 2;
	while at + 1 < bytes.len() {
		if bytes[at] != 0xff {
			break;
		}
		while at < bytes.len() && bytes[at] == 0xff {
			at += 1;
		}
		let Some(&marker) = bytes.get(at) else {
			break;
		};
		at += 1;
		match marker {
			0xda | 0xd9 => break,
			0x01 | 0xd0..=0xd8 => {},
			_ => {
				let Some(&[hi, lo]) = bytes.get(at..at + 2) else {
					break;
				};
				let len = usize::from(u16::from_be_bytes([hi, lo]));
				if len < 2 {
					break;
				}
				if marker == 0xee
					&& let Some(start) = at.checked_add(2)
					&& let Some(end) = at.checked_add(len)
					&& bytes
						.get(start..end)
						.is_some_and(|s| s.starts_with(b"Adobe"))
				{
					return true;
				}
				at = at.saturating_add(len);
			},
		}
	}
	false
}

/// Extracts marker segments (DQT/DHT/DRI/etc.) from an abbreviated `JPEGTables`
/// stream, stripping its leading `SOI` (`FF D8`) and stopping at `EOI`
/// (`FF D9`) or `SOS` (`FF DA`).
fn extract_jpeg_table_segments(tables: &[u8]) -> Vec<u8> {
	let mut out = Vec::new();
	let mut at = if tables.starts_with(&[0xff, 0xd8]) {
		2
	} else {
		0
	};
	while at + 1 < tables.len() {
		if tables[at] != 0xff {
			break;
		}
		let seg_start = at;
		while at < tables.len() && tables[at] == 0xff {
			at += 1;
		}
		let Some(&marker) = tables.get(at) else {
			break;
		};
		at += 1;
		match marker {
			0xd9 | 0xda => break,
			0x01 | 0xd0..=0xd8 => {},
			_ => {
				let Some(&[hi, lo]) = tables.get(at..at + 2) else {
					break;
				};
				let len = usize::from(u16::from_be_bytes([hi, lo]));
				if len < 2 {
					break;
				}
				let Some(end) = at.checked_add(len).filter(|&e| e <= tables.len()) else {
					break;
				};
				out.extend_from_slice(&tables[seg_start..end]);
				at = end;
			},
		}
	}
	out
}

/// Builds JPEG `DQT` and `DHT` marker segments from old-style TIFF tags 519,
/// 520 and 521 (`JPEGQTables`, `JPEGDCTables`, `JPEGACTables`).
fn build_old_jpeg_tables(image: &Image<'_>, bytes: &[u8]) -> Vec<u8> {
	let mut out = Vec::new();
	for (id, &off) in image.jpeg_q_tables.iter().take(4).enumerate() {
		let start = off as usize;
		if let Some(table) = bytes.get(start..start.saturating_add(64))
			&& table.len() == 64
		{
			out.extend_from_slice(&[0xff, 0xdb, 0x00, 67, id as u8]);
			out.extend_from_slice(table);
		}
	}
	for (class, offsets) in [(0x00u8, &image.jpeg_dc_tables), (0x10u8, &image.jpeg_ac_tables)] {
		for (id, &off) in offsets.iter().take(4).enumerate() {
			let start = off as usize;
			let Some(end16) = start.checked_add(16) else {
				continue;
			};
			let Some(counts) = bytes.get(start..end16) else {
				continue;
			};
			let total: usize = counts.iter().map(|&c| usize::from(c)).sum();
			let Some(end_vals) = end16.checked_add(total) else {
				continue;
			};
			let Some(vals) = bytes.get(end16..end_vals) else {
				continue;
			};
			let Ok(seg_len) = u16::try_from(19 + total) else {
				continue;
			};
			out.extend_from_slice(&[0xff, 0xc4]);
			out.extend_from_slice(&seg_len.to_be_bytes());
			out.push(class | (id as u8));
			out.extend_from_slice(counts);
			out.extend_from_slice(vals);
		}
	}
	out
}

/// Prepares a standalone JPEG byte stream for `zune-jpeg` by merging shared
/// `tables` with a strip/tile `src`, or wrapping raw old-style JPEG entropy
/// data with synthesized `SOF0` and `SOS` headers.
fn prepare_jpeg_stream<'a>(
	src: &'a [u8],
	tables: &[u8],
	image: &Image<'_>,
	seg_w: usize,
	seg_h: usize,
	comps: usize,
	merged: &'a mut Vec<u8>,
) -> Result<&'a [u8], Error> {
	if src.starts_with(&[0xff, 0xd8]) {
		if tables.is_empty() {
			return Ok(src);
		}
		merged.clear();
		merged.reserve(tables.len() + src.len() + 2);
		merged.extend_from_slice(&[0xff, 0xd8]);
		merged.extend_from_slice(tables);
		merged.extend_from_slice(&src[2..]);
		return Ok(merged.as_slice());
	}

	if image.compression != 6 {
		return Err(malformed(stencil_i18n::tr!("error.bad_tiff_jpeg_data")));
	}

	// Raw entropy-coded scan (old-style compression 6 with tags 519/520/521).
	merged.clear();
	let comps = comps.clamp(1, 4);
	merged.extend_from_slice(&[0xff, 0xd8]);
	merged.extend_from_slice(tables);
	// SOF0
	let sof_len = (8 + 3 * comps) as u16;
	merged.extend_from_slice(&[0xff, 0xc0]);
	merged.extend_from_slice(&sof_len.to_be_bytes());
	merged.push(8);
	merged.extend_from_slice(&(seg_h.min(usize::from(u16::MAX)) as u16).to_be_bytes());
	merged.extend_from_slice(&(seg_w.min(usize::from(u16::MAX)) as u16).to_be_bytes());
	merged.push(comps as u8);
	let q_count = image.jpeg_q_tables.len().max(1);
	for i in 0..comps {
		let sampling = if i == 0 && image.photometric == YCBCR && comps == 3 {
			(image.ycbcr_sub[0] << 4) | image.ycbcr_sub[1]
		} else {
			0x11
		};
		merged.extend_from_slice(&[(i + 1) as u8, sampling, i.min(q_count - 1) as u8]);
	}
	// SOS
	let sos_len = (6 + 2 * comps) as u16;
	merged.extend_from_slice(&[0xff, 0xda]);
	merged.extend_from_slice(&sos_len.to_be_bytes());
	merged.push(comps as u8);
	let dc_count = image.jpeg_dc_tables.len().max(1);
	let ac_count = image.jpeg_ac_tables.len().max(1);
	for i in 0..comps {
		let dc = i.min(dc_count - 1) as u8;
		let ac = i.min(ac_count - 1) as u8;
		merged.extend_from_slice(&[(i + 1) as u8, (dc << 4) | ac]);
	}
	merged.extend_from_slice(&[0, 63, 0]);
	merged.extend_from_slice(src);
	if !src.ends_with(&[0xff, 0xd9]) {
		merged.extend_from_slice(&[0xff, 0xd9]);
	}
	Ok(merged.as_slice())
}

/// Decodes a single-channel (luma) JPEG segment into `out` and returns its
/// `(width, height)`.
fn decode_jpeg_luma(
	stream: &[u8],
	max_w: usize,
	max_h: usize,
	out: &mut Vec<u8>,
) -> Result<(usize, usize), Error> {
	let options = DecoderOptions::default()
		.set_max_width(max_w)
		.set_max_height(max_h)
		.jpeg_set_out_colorspace(ColorSpace::Luma);
	let mut decoder = JpegDecoder::new_with_options(ZCursor::new(stream), options);
	decoder.decode_headers().map_err(malformed)?;
	let (jw, jh) = decoder
		.dimensions()
		.ok_or_else(|| malformed(stencil_i18n::tr!("error.bad_tiff_jpeg_data")))?;
	if jw == 0 || jh == 0 || jw > max_w || jh > max_h {
		return Err(malformed(stencil_i18n::tr!("error.bad_tiff_jpeg_data")));
	}
	*out = decoder.decode().map_err(malformed)?;
	if out.len() != jw.saturating_mul(jh) {
		return Err(malformed(stencil_i18n::tr!("error.bad_tiff_jpeg_data")));
	}
	Ok((jw, jh))
}

/// Decodes one JPEG strip/tile (or full old-style interchange image) and blits
/// it into `pixels` (`w × h`) at `(x0, y0)` clipped to `(sw, sh)`.
fn decode_jpeg_segment_into(
	stream: &[u8],
	photometric: u32,
	alpha: Option<bool>,
	w: usize,
	h: usize,
	(x0, y0, sw, sh): (usize, usize, usize, usize),
	pixels: &mut [Rgba8],
) -> Result<(), Error> {
	let max_w = sw.max(w);
	let max_h = sh.max(h);
	let options = DecoderOptions::default()
		.set_max_width(max_w)
		.set_max_height(max_h)
		.jpeg_set_out_colorspace(ColorSpace::RGBA);
	let mut decoder = JpegDecoder::new_with_options(ZCursor::new(stream), options);
	decoder.decode_headers().map_err(malformed)?;
	let (jw, jh) = decoder
		.dimensions()
		.ok_or_else(|| malformed(stencil_i18n::tr!("error.bad_tiff_jpeg_data")))?;
	if jw == 0 || jh == 0 || jw > max_w || jh > max_h {
		return Err(malformed(stencil_i18n::tr!("error.bad_tiff_jpeg_data")));
	}
	let space = decoder
		.input_colorspace()
		.ok_or_else(|| malformed(stencil_i18n::tr!("error.bad_tiff_jpeg_data")))?;
	let copy_w = jw.min(sw).min(w.saturating_sub(x0));
	let copy_h = jh.min(sh).min(h.saturating_sub(y0));
	let seg_count = jw.checked_mul(jh).ok_or(Error::TooLarge)?;

	// When TIFF PhotometricInterpretation is RGB and the JPEG omits APP14,
	// `zune-jpeg` guesses YCbCr; requesting YCbCr output skips conversion so
	// raw RGB channels pass through untouched.
	let out_space = match space {
		ColorSpace::YCbCr if photometric == RGB => ColorSpace::YCbCr,
		ColorSpace::YCbCr => ColorSpace::RGBA,
		ColorSpace::Luma => ColorSpace::Luma,
		ColorSpace::RGB => ColorSpace::RGB,
		ColorSpace::CMYK => ColorSpace::CMYK,
		ColorSpace::YCCK => ColorSpace::YCCK,
		_ => {
			return Err(malformed(stencil_i18n::tr!(
				"error.unsupported_jpeg_color_space",
				space = format!("{space:?}")
			)));
		},
	};
	decoder.set_options(options.jpeg_set_out_colorspace(out_space));
	let samples = decoder.decode().map_err(malformed)?;

	match out_space {
		ColorSpace::RGBA => {
			if samples.len() != seg_count * 4 {
				return Err(malformed(stencil_i18n::tr!("error.bad_tiff_jpeg_data")));
			}
			for r in 0..copy_h {
				for c in 0..copy_w {
					let i = (r * jw + c) * 4;
					pixels[(y0 + r) * w + x0 + c] =
						Rgba8::new(samples[i], samples[i + 1], samples[i + 2], 255);
				}
			}
		},
		ColorSpace::YCbCr | ColorSpace::RGB => {
			if samples.len() != seg_count * 3 {
				return Err(malformed(stencil_i18n::tr!("error.bad_tiff_jpeg_data")));
			}
			for r in 0..copy_h {
				for c in 0..copy_w {
					let i = (r * jw + c) * 3;
					pixels[(y0 + r) * w + x0 + c] =
						Rgba8::new(samples[i], samples[i + 1], samples[i + 2], 255);
				}
			}
		},
		ColorSpace::Luma => {
			if samples.len() != seg_count {
				return Err(malformed(stencil_i18n::tr!("error.bad_tiff_jpeg_data")));
			}
			let invert = photometric == WHITE_IS_ZERO;
			for r in 0..copy_h {
				for c in 0..copy_w {
					let v = samples[r * jw + c];
					let v = if invert { 255 - v } else { v };
					pixels[(y0 + r) * w + x0 + c] = Rgba8::new(v, v, v, 255);
				}
			}
		},
		ColorSpace::CMYK => {
			if samples.len() != seg_count * 4 {
				return Err(malformed(stencil_i18n::tr!("error.bad_tiff_jpeg_data")));
			}
			let adobe = jpeg_has_adobe_app14(stream);
			for r in 0..copy_h {
				for c in 0..copy_w {
					let i = (r * jw + c) * 4;
					let [s0, s1, s2, s3] = [samples[i], samples[i + 1], samples[i + 2], samples[i + 3]];
					pixels[(y0 + r) * w + x0 + c] = if photometric == RGB {
						if alpha == Some(true) {
							PremulRgba8([s0, s1, s2, s3]).unpremultiply()
						} else {
							Rgba8::new(s0, s1, s2, s3)
						}
					} else if adobe {
						Rgba8::new(mul8(s0, s3), mul8(s1, s3), mul8(s2, s3), 255)
					} else {
						let k = 255 - s3;
						Rgba8::new(mul8(255 - s0, k), mul8(255 - s1, k), mul8(255 - s2, k), 255)
					};
				}
			}
		},
		ColorSpace::YCCK => {
			if samples.len() != seg_count * 4 {
				return Err(malformed(stencil_i18n::tr!("error.bad_tiff_jpeg_data")));
			}
			for r in 0..copy_h {
				for c in 0..copy_w {
					let i = (r * jw + c) * 4;
					let [y, cb, cr, k] = [samples[i], samples[i + 1], samples[i + 2], samples[i + 3]];
					pixels[(y0 + r) * w + x0 + c] =
						Rgb8(ycbcr_to_rgb(y, cb, cr).0.map(|ch| mul8(255 - ch, k))).opaque();
				}
			}
		},
		_ => {},
	}
	Ok(())
}

/// JFIF (full-range BT.601) YCbCr → RGB.
fn ycbcr_to_rgb(y: u8, cb: u8, cr: u8) -> Rgb8 {
	let (y, cb, cr) = (f32::from(y), f32::from(cb) - 128.0, f32::from(cr) - 128.0);
	let to_u8 = |v: f32| v.round().clamp(0.0, 255.0) as u8;
	Rgb8([
		to_u8(1.402f32.mul_add(cr, y)),
		to_u8(0.714_136f32.mul_add(-cr, 0.344_136f32.mul_add(-cb, y))),
		to_u8(1.772f32.mul_add(cb, y)),
	])
}

/// Reads sample `i` of an unsigned or signed integer row and converts it to
/// 8-bit (`palette` indices stay raw).
fn int_sample_u8(
	row: &[u8],
	i: usize,
	bits: usize,
	sample_format: u32,
	little: bool,
	index: bool,
) -> u8 {
	if sample_format == SAMPLE_SINT {
		return match bits {
			8 => {
				let v = row.get(i).copied().unwrap_or(0).cast_signed();
				texture::snorm8(f32::from(v.max(-127)) / 127.0)
			},
			16 => {
				let v = row
					.get(i * 2..)
					.and_then(<[u8]>::first_chunk)
					.map_or(0i16, |&b| {
						if little {
							i16::from_le_bytes(b)
						} else {
							i16::from_be_bytes(b)
						}
					});
				texture::snorm8(f32::from(v.max(-32767)) / 32767.0)
			},
			32 => {
				let v = row
					.get(i * 4..)
					.and_then(<[u8]>::first_chunk)
					.map_or(0i32, |&b| {
						if little {
							i32::from_le_bytes(b)
						} else {
							i32::from_be_bytes(b)
						}
					});
				texture::snorm8(v.max(-i32::MAX) as f32 / i32::MAX as f32)
			},
			_ => 0,
		};
	}

	match bits {
		8 => row.get(i).copied().unwrap_or(0),
		16 => {
			let v = row
				.get(i * 2..)
				.and_then(<[u8]>::first_chunk)
				.map_or(0u16, |&b| {
					if little {
						u16::from_le_bytes(b)
					} else {
						u16::from_be_bytes(b)
					}
				});
			(v >> 8) as u8
		},
		32 => {
			let v = row
				.get(i * 4..)
				.and_then(<[u8]>::first_chunk)
				.map_or(0u32, |&b| {
					if little {
						u32::from_le_bytes(b)
					} else {
						u32::from_be_bytes(b)
					}
				});
			(v >> 24) as u8
		},
		_ => {
			let bit = i * bits;
			let v = row.get(bit / 8).map_or(0u16, |&byte| {
				u16::from((byte >> (8 - bits - bit % 8)) & ((1u16 << bits) - 1) as u8)
			});
			if index {
				v as u8
			} else {
				(u32::from(v) * 255 / ((1 << bits) - 1)) as u8
			}
		},
	}
}

/// Reads sample `i` of a 16-, 32- or 64-bit IEEE floating-point row.
fn float_sample(row: &[u8], i: usize, bits: usize, little: bool) -> f32 {
	match bits {
		16 => row
			.get(i * 2..)
			.and_then(<[u8]>::first_chunk)
			.map_or(0.0, |&b| {
				let bits = if little {
					u16::from_le_bytes(b)
				} else {
					u16::from_be_bytes(b)
				};
				texture::half(bits)
			}),
		32 => row
			.get(i * 4..)
			.and_then(<[u8]>::first_chunk)
			.map_or(0.0, |&b| {
				if little {
					f32::from_le_bytes(b)
				} else {
					f32::from_be_bytes(b)
				}
			}),
		64 => row
			.get(i * 8..)
			.and_then(<[u8]>::first_chunk)
			.map_or(0.0, |&b| {
				(if little {
					f64::from_le_bytes(b)
				} else {
					f64::from_be_bytes(b)
				}) as f32
			}),
		_ => 0.0,
	}
}

/// Decompresses one strip or tile into `out`, exactly `expected` bytes
/// (missing ones zero).
fn decompress_segment(
	image: &Image<'_>,
	src: &[u8],
	sw: usize,
	seg_rows: usize,
	expected: usize,
	out: &mut Vec<u8>,
) -> Result<(), Error> {
	out.clear();
	let lsb_first = image.fill_order == 2;
	match image.compression {
		1 => {
			out.extend_from_slice(&src[..src.len().min(expected)]);
			if lsb_first && image.bits < 8 {
				for b in out.iter_mut() {
					*b = b.reverse_bits();
				}
			}
		},
		2 => {
			*out = decode_ccitt(src, CcittParams::tiff_rle(sw, seg_rows, lsb_first));
		},
		3 => {
			*out =
				decode_ccitt(src, CcittParams::tiff_group3(sw, seg_rows, image.t4_options, lsb_first));
		},
		4 => {
			let _ = image.t6_options;
			*out = decode_ccitt(src, CcittParams::tiff_group4(sw, seg_rows, lsb_first));
		},
		32773 => {
			packbits(src, expected, out);
			if lsb_first && image.bits < 8 {
				for b in out.iter_mut() {
					*b = b.reverse_bits();
				}
			}
		},
		5 => lzw(src, expected, out)?,
		8 | 32946 => {
			*out = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(src, expected).map_err(
				|e| {
					malformed(stencil_i18n::tr!(
						"error.bad_tiff_deflate_data",
						detail = format!("{:?}", e.status)
					))
				},
			)?;
		},
		other => {
			return Err(malformed(stencil_i18n::tr!(
				"error.unsupported_tiff_compression",
				other = other.to_string()
			)));
		},
	}
	out.truncate(expected);
	out.resize(expected, 0);
	Ok(())
}

/// Undoes horizontal differencing (predictor 2) or floating-point byte
/// differencing (predictor 3, Adobe TIFF Technical Note 3) row by row.
fn undo_predictor(
	image: &Image<'_>,
	buf: &mut [u8],
	row_bytes: usize,
	sw: usize,
	per: usize,
	scratch: &mut Vec<u8>,
) -> Result<(), Error> {
	let (predictor, sample_format, bits, little) =
		(image.predictor, image.sample_format, image.bits as usize, image.tiff.little);
	match (predictor, bits) {
		(1, _) => {},
		(2, 8) => {
			for row in buf.chunks_exact_mut(row_bytes) {
				for i in per..row.len() {
					row[i] = row[i].wrapping_add(row[i - per]);
				}
			}
		},
		(2, 16) => {
			let get = |pair: [u8; 2]| {
				if little {
					u16::from_le_bytes(pair)
				} else {
					u16::from_be_bytes(pair)
				}
			};
			for row in buf.chunks_exact_mut(row_bytes) {
				let (pairs, _) = row.as_chunks_mut::<2>();
				for i in per..pairs.len() {
					let v = get(pairs[i]).wrapping_add(get(pairs[i - per]));
					pairs[i] = if little {
						v.to_le_bytes()
					} else {
						v.to_be_bytes()
					};
				}
			}
		},
		(2, 32) => {
			let get = |quad: [u8; 4]| {
				if little {
					u32::from_le_bytes(quad)
				} else {
					u32::from_be_bytes(quad)
				}
			};
			for row in buf.chunks_exact_mut(row_bytes) {
				let (quads, _) = row.as_chunks_mut::<4>();
				for i in per..quads.len() {
					let v = get(quads[i]).wrapping_add(get(quads[i - per]));
					quads[i] = if little {
						v.to_le_bytes()
					} else {
						v.to_be_bytes()
					};
				}
			}
		},
		(3, 16 | 32 | 64) if sample_format == SAMPLE_FLOAT => {
			let bps = bits / 8;
			let count = sw * per;
			if count * bps != row_bytes {
				return Err(malformed(stencil_i18n::tr!(
					"error.unsupported_tiff_predictor",
					predictor = predictor.to_string()
				)));
			}
			scratch.resize(row_bytes, 0);
			for row in buf.chunks_exact_mut(row_bytes) {
				for i in per..row.len() {
					row[i] = row[i].wrapping_add(row[i - per]);
				}
				scratch.copy_from_slice(row);
				// Adobe TIFF Tech Note 3 stores de-interleaved bytes MSB-plane
				// first; re-interleave into the file's byte order so the float
				// sample reader reads them directly.
				for s in 0..count {
					for b in 0..bps {
						let dst_byte = if little { bps - 1 - b } else { b };
						row[s * bps + dst_byte] = scratch[b * count + s];
					}
				}
			}
		},
		_ => {
			return Err(malformed(stencil_i18n::tr!(
				"error.unsupported_tiff_predictor",
				predictor = predictor.to_string()
			)));
		},
	}
	Ok(())
}

/// `PackBits` runs.
fn packbits(src: &[u8], expected: usize, out: &mut Vec<u8>) {
	let mut i = 0;
	while i < src.len() && out.len() < expected {
		let n = src[i] as i8;
		i += 1;
		if n >= 0 {
			let end = (i + n as usize + 1).min(src.len());
			out.extend_from_slice(&src[i..end]);
			i = end;
		} else if n != -128 {
			let Some(&b) = src.get(i) else {
				break;
			};
			i += 1;
			out.extend(std::iter::repeat_n(b, (1 - isize::from(n)) as usize));
		}
	}
}

/// TIFF's LZW: codes of 9 to 12 bits, most significant bit first, widened
/// one code early; Clear (256) restarts the table, 257 ends.
fn lzw(src: &[u8], expected: usize, out: &mut Vec<u8>) -> Result<(), Error> {
	const CLEAR: usize = 256;
	const END: usize = 257;
	const SIZE: usize = 4096;
	if src.starts_with(&[0, 1]) {
		return Err(malformed(stencil_i18n::tr!("error.unsupported_old_style_tiff_lzw")));
	}
	let mut prefix = vec![0u16; SIZE];
	let mut suffix = vec![0u8; SIZE];
	let mut first = vec![0u8; SIZE];
	let mut length = vec![0u16; SIZE];
	for i in 0..256 {
		(suffix[i], first[i], length[i]) = (i as u8, i as u8, 1);
	}
	let (mut next, mut width) = (258usize, 9u32);
	let mut prev: Option<usize> = None;
	let (mut acc, mut held, mut i) = (0u32, 0u32, 0usize);
	while out.len() < expected {
		while held < width {
			let Some(&b) = src.get(i) else {
				return Ok(());
			};
			i += 1;
			acc = (acc << 8) | u32::from(b);
			held += 8;
		}
		held -= width;
		let code = ((acc >> held) & ((1 << width) - 1)) as usize;
		acc &= (1 << held) - 1;
		match code {
			CLEAR => (next, width, prev) = (258, 9, None),
			END => break,
			_ => {
				let known = code < 256 || (code > END && code < next);
				match prev {
					Some(p) => {
						if !known && code != next {
							return Err(malformed(stencil_i18n::tr!("error.bad_tiff_lzw_code")));
						}
						if next < SIZE {
							let f = if known { first[code] } else { first[p] };
							prefix[next] = p as u16;
							suffix[next] = f;
							first[next] = first[p];
							length[next] = length[p] + 1;
							next += 1;
						}
					},
					None if !known => {
						return Err(malformed(stencil_i18n::tr!("error.bad_tiff_lzw_code")));
					},
					None => {},
				}
				let len = usize::from(length[code]);
				let start = out.len();
				out.resize(start + len, 0);
				let mut c = code;
				for slot in out[start..].iter_mut().rev() {
					*slot = suffix[c];
					c = usize::from(prefix[c]);
				}
				prev = Some(code);
				if next + 1 >= 1 << width && width < 12 {
					width += 1;
				}
			},
		}
	}
	out.truncate(expected);
	Ok(())
}

#[cfg(test)]
mod tests {
	use stencil_color::Rgba8;

	use super::{page_count, tag};
	use crate::{
		Error, Format, Limits, decode, decode_page, encode_jpeg, exif::tests::tiff, info, info_page,
	};

	type Field = (u16, u16, u32, Vec<u8>);

	fn short(little: bool, v: u16) -> Vec<u8> {
		crate::exif::tests::short(little, v)
	}

	fn long(little: bool, v: u32) -> Vec<u8> {
		(if little {
			v.to_le_bytes()
		} else {
			v.to_be_bytes()
		})
		.to_vec()
	}

	fn shorts(little: bool, vs: &[u16]) -> Vec<u8> {
		vs.iter().flat_map(|&v| short(little, v)).collect()
	}

	/// A TIFF of `fields` whose one strip (or tile, with `tiles`) holds
	/// `data`, placed after the IFD.
	fn file(little: bool, fields: &[Field], tiles: bool, data: &[u8]) -> Vec<u8> {
		let (offsets, counts) = if tiles {
			(tag::TILE_OFFSETS, tag::TILE_COUNTS)
		} else {
			(tag::STRIP_OFFSETS, tag::STRIP_COUNTS)
		};
		// The offset is an inline LONG: the block's length doesn't depend on it.
		let build = |at: u32| {
			let mut all = fields.to_vec();
			all.push((offsets, 4, 1, long(little, at)));
			all.push((counts, 4, 1, long(little, data.len() as u32)));
			tiff(little, &all, &[])
		};
		let at = build(0).len() as u32;
		let mut out = build(at);
		out.extend_from_slice(data);
		out
	}

	/// Builds a multi-page TIFF chaining `pages` IFDs, each with its own
	/// single-strip payload.
	fn multipage_file(little: bool, pages: &[(Vec<Field>, Vec<u8>)]) -> Vec<u8> {
		let u16b = |v: u16| {
			if little {
				v.to_le_bytes()
			} else {
				v.to_be_bytes()
			}
		};
		let u32b = |v: u32| {
			if little {
				v.to_le_bytes()
			} else {
				v.to_be_bytes()
			}
		};
		let mut out = Vec::new();
		out.extend_from_slice(if little { b"II*\0" } else { b"MM\0*" });
		out.extend_from_slice(&u32b(8));

		let mut next_ifd_patch: Option<usize> = None;
		for (base_fields, strip_data) in pages {
			let ifd_start = out.len() as u32;
			if let Some(patch) = next_ifd_patch {
				out[patch..patch + 4].copy_from_slice(&u32b(ifd_start));
			}
			let mut all = base_fields.clone();
			// Reserve two inline LONG entries for strip offset and count.
			let count_entries = all.len() + 2;
			let ifd_len = 2 + count_entries * 12 + 4;
			let mut extra_data = Vec::new();
			let mut extra_at = (ifd_start as usize) + ifd_len;
			// Measure extra value bytes first so we know where strip_data lands.
			for (_, _, _, v) in &all {
				if v.len() > 4 {
					extra_at += v.len();
				}
			}
			let strip_offset = extra_at as u32;
			all.push((tag::STRIP_OFFSETS, 4, 1, long(little, strip_offset)));
			all.push((tag::STRIP_COUNTS, 4, 1, long(little, strip_data.len() as u32)));
			all.sort_by_key(|e| e.0);

			let mut val_cursor = (ifd_start as usize) + ifd_len;
			out.extend_from_slice(&u16b(all.len() as u16));
			for (t, kind, count, val) in all {
				out.extend_from_slice(&u16b(t));
				out.extend_from_slice(&u16b(kind));
				out.extend_from_slice(&u32b(count));
				if val.len() <= 4 {
					let mut inline = val;
					inline.resize(4, 0);
					out.extend_from_slice(&inline);
				} else {
					out.extend_from_slice(&u32b(val_cursor as u32));
					val_cursor += val.len();
					extra_data.extend_from_slice(&val);
				}
			}
			next_ifd_patch = Some(out.len());
			out.extend_from_slice(&u32b(0));
			out.extend_from_slice(&extra_data);
			out.extend_from_slice(strip_data);
		}
		out
	}

	/// The fields of a `width × height` image of `bits` per sample
	/// (`samples` of them), color model `photometric`, `compression`.
	fn fields(
		little: bool,
		(width, height): (u16, u16),
		bits: u16,
		samples: u16,
		photometric: u16,
		compression: u16,
	) -> Vec<Field> {
		vec![
			(tag::WIDTH, 3, 1, short(little, width)),
			(tag::HEIGHT, 3, 1, short(little, height)),
			(tag::BITS, 3, u32::from(samples), shorts(little, &vec![bits; usize::from(samples)])),
			(tag::COMPRESSION, 3, 1, short(little, compression)),
			(tag::PHOTOMETRIC, 3, 1, short(little, photometric)),
			(tag::SAMPLES, 3, 1, short(little, samples)),
		]
	}

	fn pixels(bytes: &[u8]) -> Vec<Rgba8> {
		assert_eq!(Format::sniff(bytes), Some(Format::Tiff));
		decode(Format::Tiff, bytes, Limits::NONE).unwrap().pixels
	}

	const RED: Rgba8 = Rgba8::new(255, 0, 0, 255);
	const GREEN: Rgba8 = Rgba8::new(0, 255, 0, 255);
	const BLUE: Rgba8 = Rgba8::new(0, 0, 255, 255);
	const WHITE: Rgba8 = Rgba8::new(255, 255, 255, 255);
	const BLACK: Rgba8 = Rgba8::new(0, 0, 0, 255);

	/// 9-bit LZW codes, most significant bit first.
	fn lzw_codes(codes: &[u16]) -> Vec<u8> {
		let (mut out, mut acc, mut held) = (Vec::new(), 0u32, 0);
		for &c in codes {
			acc = (acc << 9) | u32::from(c);
			held += 9;
			while held >= 8 {
				held -= 8;
				out.push((acc >> held) as u8);
			}
		}
		if held > 0 {
			out.push((acc << (8 - held)) as u8);
		}
		out
	}

	/// Splits a standalone JPEG into `(tables_stream, image_stream)` at the
	/// first `SOF` marker so `JPEGTables` + abbreviated strip can be tested.
	fn split_jpeg_tables(jpeg: &[u8]) -> (Vec<u8>, Vec<u8>) {
		let mut tables = vec![0xff, 0xd8];
		let mut image = vec![0xff, 0xd8];
		let mut at = 2;
		while at + 1 < jpeg.len() {
			assert_eq!(jpeg[at], 0xff);
			let start = at;
			at += 1;
			let marker = jpeg[at];
			at += 1;
			if marker == 0xda {
				image.extend_from_slice(&jpeg[start..]);
				break;
			}
			let len = usize::from(u16::from_be_bytes([jpeg[at], jpeg[at + 1]]));
			let end = at + len;
			if matches!(marker, 0xdb | 0xc4) {
				tables.extend_from_slice(&jpeg[start..end]);
			} else {
				image.extend_from_slice(&jpeg[start..end]);
			}
			at = end;
		}
		tables.extend_from_slice(&[0xff, 0xd9]);
		(tables, image)
	}

	/// Encodes a row of floats with Adobe TIFF Technical Note 3 Predictor 3
	/// (MSB-first byte de-interleaving + horizontal byte differencing).
	fn encode_fp_predictor3(floats: &[f32], per: usize) -> Vec<u8> {
		let count = floats.len();
		let mut planes = vec![0u8; count * 4];
		for (s, &v) in floats.iter().enumerate() {
			let be = v.to_be_bytes();
			for b in 0..4 {
				planes[b * count + s] = be[b];
			}
		}
		for i in (per..planes.len()).rev() {
			planes[i] = planes[i].wrapping_sub(planes[i - per]);
		}
		planes
	}

	/// Packs variable-length bit codes MSB-first (for CCITT test streams).
	fn pack_bits(codes: &[(u16, u8)]) -> Vec<u8> {
		let (mut out, mut acc, mut held) = (Vec::new(), 0u64, 0u8);
		for &(val, len) in codes {
			acc = (acc << len) | u64::from(val);
			held += len;
			while held >= 8 {
				held -= 8;
				out.push(((acc >> held) & 0xff) as u8);
			}
		}
		if held > 0 {
			out.push(((acc << (8 - held)) & 0xff) as u8);
		}
		out
	}

	#[test]
	fn rgb_in_both_byte_orders() {
		for little in [true, false] {
			let rgb = fields(little, (2, 1), 8, 3, 2, 1);
			let rgb = file(little, &rgb, false, &[255, 0, 0, 0, 0, 255]);
			assert_eq!(pixels(&rgb), [RED, BLUE], "little: {little}");
			let meta = info(&rgb).unwrap();
			assert_eq!((meta.format, meta.width, meta.height, meta.pages), (Format::Tiff, 2, 1, 1));
			assert_eq!((meta.depth, meta.color), (8, crate::ColorType::Rgb));
		}
	}

	#[test]
	fn multipage_tiff_counts_and_decodes_every_page() {
		let bytes = multipage_file(true, &[
			(fields(true, (2, 1), 8, 3, 2, 1), vec![255, 0, 0, 255, 0, 0]),
			(fields(true, (1, 2), 8, 3, 2, 1), vec![0, 255, 0, 0, 255, 0]),
			(fields(true, (1, 1), 8, 3, 2, 1), vec![0, 0, 255]),
		]);
		assert_eq!(page_count(&bytes), 3);
		assert_eq!(crate::page_count(Format::Tiff, &bytes), 3);
		assert_eq!(crate::page_count(Format::Png, b""), 1);

		let i0 = info_page(Format::Tiff, &bytes, 0).unwrap();
		assert_eq!((i0.width, i0.height, i0.pages), (2, 1, 3));
		let i1 = info_page(Format::Tiff, &bytes, 1).unwrap();
		assert_eq!((i1.width, i1.height, i1.pages), (1, 2, 3));
		let i2 = info_page(Format::Tiff, &bytes, 2).unwrap();
		assert_eq!((i2.width, i2.height, i2.pages), (1, 1, 3));
		assert!(info_page(Format::Tiff, &bytes, 3).is_err());

		let p0 = decode_page(Format::Tiff, &bytes, 0, Limits::NONE).unwrap();
		assert_eq!((p0.width, p0.height), (2, 1));
		assert_eq!(p0.pixels, [RED, RED]);
		let p1 = decode_page(Format::Tiff, &bytes, 1, Limits::NONE).unwrap();
		assert_eq!((p1.width, p1.height), (1, 2));
		assert_eq!(p1.pixels, [GREEN, GREEN]);
		let p2 = decode_page(Format::Tiff, &bytes, 2, Limits::NONE).unwrap();
		assert_eq!((p2.width, p2.height), (1, 1));
		assert_eq!(p2.pixels, [BLUE]);
		assert!(decode_page(Format::Tiff, &bytes, 3, Limits::NONE).is_err());

		// Cycle in IFD next pointer must terminate cleanly.
		let mut cyclic = tiff(true, &fields(true, (1, 1), 8, 1, 1, 1), &[]);
		let next_pos = 8 + 2 + 6 * 12;
		cyclic[next_pos..next_pos + 4].copy_from_slice(&8u32.to_le_bytes());
		assert_eq!(page_count(&cyclic), 1);
	}

	#[test]
	fn jpeg_in_tiff_new_and_old_style() {
		let src_pixels = vec![Rgba8::new(200, 40, 40, 255); 16 * 16];
		let mut jpeg = Vec::new();
		encode_jpeg(16, 16, &src_pixels, 95, &mut jpeg).unwrap();

		// Compression 7 (new-style) standalone strip.
		let f7 = fields(true, (16, 16), 8, 3, 6, 7);
		let tiff_standalone = file(true, &f7, false, &jpeg);
		let decoded = decode(Format::Tiff, &tiff_standalone, Limits::NONE).unwrap();
		assert_eq!((decoded.width, decoded.height), (16, 16));
		for &Rgba8([r, g, b, a]) in &decoded.pixels {
			assert_eq!(a, 255);
			assert!(r.abs_diff(200) <= 6 && g.abs_diff(40) <= 6 && b.abs_diff(40) <= 6);
		}

		// Compression 7 (new-style) with split JPEGTables (tag 347) + abbreviated
		// strip.
		let (tables, abbrev) = split_jpeg_tables(&jpeg);
		let mut f7_tables = fields(true, (16, 16), 8, 3, 6, 7);
		f7_tables.push((tag::JPEG_TABLES, 7, tables.len() as u32, tables));
		let tiff_abbrev = file(true, &f7_tables, false, &abbrev);
		let decoded_abbrev = decode(Format::Tiff, &tiff_abbrev, Limits::NONE).unwrap();
		assert_eq!(decoded_abbrev.pixels, decoded.pixels);

		// Compression 6 (old-style) with JPEGInterchangeFormat (513) + Length
		// (514).
		let build_old = |at: u32| {
			let mut f6 = fields(true, (16, 16), 8, 3, 6, 6);
			f6.push((tag::JPEG_INTERCHANGE_FORMAT, 4, 1, long(true, at)));
			f6.push((tag::JPEG_INTERCHANGE_FORMAT_LENGTH, 4, 1, long(true, jpeg.len() as u32)));
			tiff(true, &f6, &[])
		};
		let at = build_old(0).len() as u32;
		let mut tiff_old = build_old(at);
		tiff_old.extend_from_slice(&jpeg);
		let decoded_old = decode(Format::Tiff, &tiff_old, Limits::NONE).unwrap();
		assert_eq!(decoded_old.pixels, decoded.pixels);
	}

	/// A `4 × 4` planar JPEG-in-TIFF of `samples` planes whose one strip, the
	/// first plane, holds `data`.
	fn planar_jpeg(photometric: u16, samples: u32, data: &[u8]) -> Vec<u8> {
		let mut fields = fields(true, (4, 4), 8, 1, photometric, 7);
		fields.retain(|f| f.0 != tag::SAMPLES);
		fields.push((tag::SAMPLES, 4, 1, long(true, samples)));
		fields.push((tag::PLANAR, 3, 1, short(true, 2)));
		file(true, &fields, false, data)
	}

	#[test]
	fn planar_jpeg_in_tiff_rejects_too_few_samples() {
		// RGB and YCbCr need three planes, CMYK four; JPEG has no palette form.
		for (photometric, samples) in [(2, 2), (6, 2), (5, 2), (5, 3), (3, 2), (3, 3)] {
			let decoded =
				decode(Format::Tiff, &planar_jpeg(photometric, samples, &[]), Limits::EMBEDDED);
			assert!(
				matches!(decoded, Err(Error::Malformed(_))),
				"photometric {photometric}, {samples} samples"
			);
		}
	}

	#[test]
	fn planar_jpeg_in_tiff_rejects_too_many_samples() {
		for samples in [u32::MAX, 17] {
			let decoded = decode(Format::Tiff, &planar_jpeg(2, samples, &[]), Limits::EMBEDDED);
			assert!(matches!(decoded, Err(Error::Malformed(_))), "{samples} samples");
		}
	}

	#[test]
	fn planar_jpeg_in_tiff_decodes_supported_sample_counts() {
		let mut jpeg = Vec::new();
		encode_jpeg(4, 4, &[Rgba8::new(200, 200, 200, 255); 16], 95, &mut jpeg).unwrap();
		for samples in [3, 16] {
			let decoded =
				decode(Format::Tiff, &planar_jpeg(2, samples, &jpeg), Limits::EMBEDDED).unwrap();
			for Rgba8([r, g, b, a]) in decoded.pixels {
				assert!(r.abs_diff(200) <= 2, "{samples} samples: red {r}");
				assert_eq!([g, b, a], [0, 0, 255]);
			}
		}
	}

	#[test]
	fn sixteen_bit_and_float_samples_with_predictors() {
		// 16-bit unsigned RGB with Predictor 2.
		let mut f16 = fields(true, (2, 1), 16, 3, 2, 1);
		f16.push((tag::PREDICTOR, 3, 1, short(true, 2)));
		// Pixel 0: (0xff00, 0x0000, 0x0000), Pixel 1 delta -> (0x0000, 0x0000,
		// 0xff00) Delta: r = 0 - 0xff00 = 0x0100, g = 0, b = 0xff00.
		let mut data16 = Vec::new();
		for v in [0xff00u16, 0, 0, 0x0100, 0, 0xff00] {
			data16.extend_from_slice(&v.to_le_bytes());
		}
		assert_eq!(pixels(&file(true, &f16, false, &data16)), [RED, BLUE]);

		// 32-bit IEEE float RGB (LDR & HDR > 1.0 tone-mapped) in both byte
		// orders.
		for little in [true, false] {
			let mut f32_fields = fields(little, (2, 1), 32, 3, 2, 1);
			f32_fields.push((tag::SAMPLE_FORMAT, 3, 3, shorts(little, &[3, 3, 3])));
			let vals = [1.0f32, 0.0, 0.0, 0.0, 0.0, 4.0];
			let data: Vec<u8> = vals
				.iter()
				.flat_map(|v| {
					if little {
						v.to_le_bytes()
					} else {
						v.to_be_bytes()
					}
				})
				.collect();
			let px = pixels(&file(little, &f32_fields, false, &data));
			assert_eq!(px[0].0[3], 255);
			assert!(px[0].0[0] > 180 && px[0].0[1] == 0 && px[0].0[2] == 0, "{:?}", px[0]);
			assert!(px[1].0[2] > 240 && px[1].0[0] == 0 && px[1].0[1] == 0, "{:?}", px[1]);
		}

		// 32-bit IEEE float RGB with Adobe Predictor 3 (floating-point
		// differencing).
		for little in [true, false] {
			let mut fp3 = fields(little, (2, 1), 32, 3, 2, 1);
			fp3.push((tag::SAMPLE_FORMAT, 3, 3, shorts(little, &[3, 3, 3])));
			fp3.push((tag::PREDICTOR, 3, 1, short(little, 3)));
			let encoded = encode_fp_predictor3(&[1.0, 0.0, 0.0, 0.0, 0.0, 1.0], 3);
			assert_eq!(pixels(&file(little, &fp3, false, &encoded)), [RED, BLUE]);
		}

		// 16-bit IEEE half-float RGB (0x3c00 = 1.0, 0x0000 = 0.0).
		let mut f16f = fields(true, (2, 1), 16, 3, 2, 1);
		f16f.push((tag::SAMPLE_FORMAT, 3, 3, shorts(true, &[3, 3, 3])));
		let mut half_data = Vec::new();
		for bits in [0x3c00u16, 0x0000, 0x0000, 0x0000, 0x0000, 0x3c00] {
			half_data.extend_from_slice(&bits.to_le_bytes());
		}
		assert_eq!(pixels(&file(true, &f16f, false, &half_data)), [RED, BLUE]);
	}

	#[test]
	fn ccitt_group3_and_group4_in_tiff() {
		// 8×1 pattern: 3 white, 2 black, 3 white (WhiteIsZero ->
		// [W,W,W,B,B,W,W,W]).
		let expected = [WHITE, WHITE, WHITE, BLACK, BLACK, WHITE, WHITE, WHITE];

		// Compression 2: Modified Huffman 1D byte-aligned (3w=1000, 2b=11,
		// 3w=1000).
		let rle = pack_bits(&[(0b1000, 4), (0b11, 2), (0b1000, 4)]);
		let t2 = file(true, &fields(true, (8, 1), 1, 1, 0, 2), false, &rle);
		assert_eq!(pixels(&t2), expected);

		// Compression 3 (Group 3 1D) with EOL.
		let g3_1d = pack_bits(&[(0b0000_0000_0001, 12), (0b1000, 4), (0b11, 2), (0b1000, 4)]);
		let t3_1d = file(true, &fields(true, (8, 1), 1, 1, 0, 3), false, &g3_1d);
		assert_eq!(pixels(&t3_1d), expected);

		// Compression 3 (Group 3 2D, T4Options = 1) over 2 rows:
		// Row 0 (1D): EOL + tag(1) + 3w + 2b + 3w
		// Row 1 (2D): EOL + tag(0) + V(0) + V(0) + V(0) (copies row 0)
		let g3_2d = pack_bits(&[
			(0b0000_0000_0001, 12),
			(1, 1),
			(0b1000, 4),
			(0b11, 2),
			(0b1000, 4),
			(0b0000_0000_0001, 12),
			(0, 1),
			(0b1, 1),
			(0b1, 1),
			(0b1, 1),
		]);
		let mut f3_2d = fields(true, (8, 2), 1, 1, 0, 3);
		f3_2d.push((tag::T4_OPTIONS, 4, 1, long(true, 1)));
		let t3_2d = file(true, &f3_2d, false, &g3_2d);
		assert_eq!(pixels(&t3_2d), [expected, expected].concat());

		// Compression 4 (Group 4) + FillOrder = 2 (LSB-first).
		let g4 = pack_bits(&[
			(0b001, 3),
			(0b1000, 4),
			(0b11, 2),
			(0b1, 1),
			(0b0000_0000_0001, 12),
			(0b0000_0000_0001, 12),
		]);
		let t4 = file(true, &fields(true, (8, 1), 1, 1, 0, 4), false, &g4);
		assert_eq!(pixels(&t4), expected);

		let g4_lsb: Vec<u8> = g4.iter().map(|b| b.reverse_bits()).collect();
		let mut f4_lsb = fields(true, (8, 1), 1, 1, 0, 4);
		f4_lsb.push((tag::FILL_ORDER, 3, 1, short(true, 2)));
		let t4_lsb = file(true, &f4_lsb, false, &g4_lsb);
		assert_eq!(pixels(&t4_lsb), expected);
	}

	#[test]
	fn bilevel_and_sixteen_bit_gray() {
		// WhiteIsZero: set bits are black.
		let bilevel = file(true, &fields(true, (3, 1), 1, 1, 0, 1), false, &[0b0100_0000]);
		assert_eq!(pixels(&bilevel), [WHITE, BLACK, WHITE]);
		// 16-bit BlackIsZero keeps the high byte.
		let gray = fields(false, (2, 1), 16, 1, 1, 1);
		let gray = file(false, &gray, false, &[0xff, 0x00, 0x80, 0xff]);
		assert_eq!(pixels(&gray), [WHITE, Rgba8::new(128, 128, 128, 255)]);
	}

	#[test]
	fn packbits_with_associated_alpha() {
		let mut f = fields(true, (3, 1), 8, 4, 2, 32773);
		f.push((tag::EXTRA_SAMPLES, 3, 1, short(true, 1)));
		// A literal premultiplied red at half alpha, then a run of eight zeros.
		let data = [3, 128, 0, 0, 128, 0xf9, 0];
		assert_eq!(pixels(&file(true, &f, false, &data)), [
			Rgba8::new(255, 0, 0, 128),
			Rgba8::TRANSPARENT,
			Rgba8::TRANSPARENT,
		]);
		assert_eq!(info(&file(true, &f, false, &data)).unwrap().color, crate::ColorType::Rgba);
	}

	#[test]
	fn lzw_with_differencing() {
		// Gray 3×1, differenced [10, 5, 5]: codes Clear, 10, 5, 5, End.
		let mut f = fields(true, (3, 1), 8, 1, 1, 5);
		f.push((tag::PREDICTOR, 3, 1, short(true, 2)));
		let data = lzw_codes(&[256, 10, 5, 5, 257]);
		let gray = |v| Rgba8::new(v, v, v, 255);
		assert_eq!(pixels(&file(true, &f, false, &data)), [gray(10), gray(15), gray(20)]);
		// A code naming the entry being made (KwKwK): "a", then "aa".
		let f = fields(true, (3, 1), 8, 1, 1, 5);
		let data = lzw_codes(&[256, 97, 258, 257]);
		assert_eq!(pixels(&file(true, &f, false, &data)), [gray(97); 3]);
	}

	#[test]
	fn deflate_palettes_and_tiles() {
		// A palette: index 1 is red.
		let mut map = vec![0u16; 3 * 256];
		map[1] = 0xffff;
		map[512 + 2] = 0xffff;
		let mut f = fields(true, (3, 1), 8, 1, 3, 8);
		f.push((tag::COLOR_MAP, 3, map.len() as u32, shorts(true, &map)));
		let data = miniz_oxide::deflate::compress_to_vec_zlib(&[1, 2, 0], 6);
		assert_eq!(pixels(&file(true, &f, false, &data)), [RED, BLUE, BLACK]);
		// One 16×16 tile over a 2×2 gray image.
		let mut f = fields(true, (2, 2), 8, 1, 1, 1);
		f.push((tag::TILE_WIDTH, 3, 1, short(true, 16)));
		f.push((tag::TILE_LENGTH, 3, 1, short(true, 16)));
		let mut tile = vec![0u8; 256];
		tile[..2].copy_from_slice(&[1, 2]);
		tile[16..18].copy_from_slice(&[3, 4]);
		let gray = |v| Rgba8::new(v, v, v, 255);
		assert_eq!(pixels(&file(true, &f, true, &tile)), [gray(1), gray(2), gray(3), gray(4)]);
	}

	#[test]
	fn orientation_turns_the_image() {
		let mut f = fields(true, (2, 1), 8, 3, 2, 1);
		f.push((tag::ORIENTATION, 3, 1, short(true, 6)));
		let turned = file(true, &f, false, &[255, 0, 0, 0, 0, 255]);
		let meta = info(&turned).unwrap();
		assert_eq!((meta.width, meta.height), (1, 2));
		let bitmap = decode(Format::Tiff, &turned, Limits::NONE).unwrap();
		assert_eq!((bitmap.width, bitmap.height), (1, 2));
	}

	#[test]
	fn limits_and_zero_dimensions_fail_before_allocating() {
		let zero_w = file(true, &fields(true, (0, 2), 8, 1, 1, 1), false, &[]);
		assert!(matches!(decode(Format::Tiff, &zero_w, Limits::NONE), Err(Error::Malformed(_))));
		assert!(matches!(info(&zero_w), Err(Error::Malformed(_))));

		let huge = file(true, &fields(true, (10_000, 10_000), 8, 3, 2, 1), false, &[]);
		assert_eq!(
			decode(Format::Tiff, &huge, Limits { side: 4096, pixels: 16_000_000 }),
			Err(Error::TooLarge)
		);
		assert_eq!(
			decode(Format::Tiff, &huge, Limits { side: u32::MAX, pixels: 1_000_000 }),
			Err(Error::TooLarge)
		);
	}

	#[test]
	fn broken_files_fail_without_panicking() {
		let bad = lzw_codes(&[256, 1, 2, 3, 300]);
		let bad = file(true, &fields(true, (2, 1), 8, 3, 2, 5), false, &bad);
		assert!(decode(Format::Tiff, &bad, Limits::NONE).is_err(), "a code past the table");
		for cut in 0..bad.len() {
			let _ = decode(Format::Tiff, &bad[..cut], Limits::NONE);
			let _ = info(&bad[..cut]);
		}
		let jpeg = file_with_compression(7);
		assert!(decode(Format::Tiff, &jpeg, Limits::NONE).is_err());
	}

	fn file_with_compression(compression: u16) -> Vec<u8> {
		file(true, &fields(true, (1, 1), 8, 1, 1, compression), false, &[0])
	}
}
