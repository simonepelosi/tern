//! PDF stream filter decoders and predictors (ISO 32000-1 §7.4).
//!
//! Implements `FlateDecode`, `ASCIIHexDecode`, `ASCII85Decode`, `LZWDecode`,
//! `RunLengthDecode`, `CCITTFaxDecode` (Group 3 1D/2D & Group 4 2D), `Crypt`
//! pass-through, and TIFF Predictor 2 + PNG Predictors 10–15.

use std::io::Read;

use flate2::read::{DeflateDecoder, ZlibDecoder};
use stencil_image::ccitt::{CcittParams, decode_ccitt};

use crate::{
	error::{PdfError, Result},
	lexer::{hex_nibble, is_whitespace},
	object::{Dict, Object},
};

/// Terminal image encoding left for the image decoder after any outer stream
/// filters run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageStreamEncoding {
	/// Raw uncompressed sample bytes ready for color-space decoding.
	Raw,
	/// JPEG (`DCTDecode`) bitstream.
	Jpeg {
		/// Optional `/ColorTransform` decode parameter (`0` = none, `1` =
		/// YCbCr/YCCK).
		color_transform: Option<i64>,
	},
	/// JPEG 2000 (`JPXDecode`) bitstream.
	Jpx,
	/// JBIG2 (`JBIG2Decode`) bitstream.
	Jbig2,
}

/// Decodes a PDF stream by applying its full `/Filter` chain and
/// `/DecodeParms`.
pub fn decode_stream(
	raw: &[u8],
	dict: &Dict,
	resolve: &dyn Fn(&Object) -> Object,
) -> Result<Vec<u8>> {
	let steps = extract_filter_chain(dict, resolve);
	if steps.is_empty() {
		return Ok(raw.to_vec());
	}

	let mut buf = raw.to_vec();
	for (name, parms) in steps {
		buf = apply_single_filter(&buf, &name, parms.as_ref())?;
	}
	Ok(buf)
}

/// Decodes all filters preceding a terminal image codec (`DCTDecode`,
/// `JPXDecode`, `JBIG2Decode`), returning the resulting bytes together with
/// their [`ImageStreamEncoding`].
pub fn decode_stream_for_image(
	raw: &[u8],
	dict: &Dict,
	resolve: &dyn Fn(&Object) -> Object,
) -> Result<(Vec<u8>, ImageStreamEncoding)> {
	let steps = extract_filter_chain(dict, resolve);
	if steps.is_empty() {
		return Ok((raw.to_vec(), ImageStreamEncoding::Raw));
	}

	let mut buf = raw.to_vec();
	let last_idx = steps.len() - 1;
	for (idx, (name, parms)) in steps.into_iter().enumerate() {
		if idx == last_idx {
			match canonical_filter_name(&name) {
				"DCTDecode" => {
					let color_transform = parms.as_ref().and_then(|d| d.get_i64("ColorTransform"));
					return Ok((buf, ImageStreamEncoding::Jpeg { color_transform }));
				},
				"JPXDecode" => return Ok((buf, ImageStreamEncoding::Jpx)),
				"JBIG2Decode" => return Ok((buf, ImageStreamEncoding::Jbig2)),
				_ => {},
			}
		}
		buf = apply_single_filter(&buf, &name, parms.as_ref())?;
	}

	Ok((buf, ImageStreamEncoding::Raw))
}

/// Normalizes inline-image and PDF shorthand filter names to their canonical
/// names.
fn canonical_filter_name(name: &str) -> &str {
	match name {
		"Fl" | "FlateDecode" => "FlateDecode",
		"AHx" | "ASCIIHexDecode" => "ASCIIHexDecode",
		"A85" | "ASCII85Decode" => "ASCII85Decode",
		"LZW" | "LZWDecode" => "LZWDecode",
		"RL" | "RunLengthDecode" => "RunLengthDecode",
		"CCF" | "CCITTFaxDecode" => "CCITTFaxDecode",
		"DCT" | "DCTDecode" => "DCTDecode",
		other => other,
	}
}

/// Extracts `(filter_name, optional_decode_parms)` pairs from `/Filter`/`/F`
/// and `/DecodeParms`/`/DP`.
fn extract_filter_chain(
	dict: &Dict,
	resolve: &dyn Fn(&Object) -> Object,
) -> Vec<(String, Option<Dict>)> {
	let Some(filter_obj) = dict.get("Filter").or_else(|| dict.get("F")) else {
		return Vec::new();
	};
	let filter_resolved = resolve(filter_obj);

	let names: Vec<String> = match filter_resolved {
		Object::Name(n) => vec![n.to_string()],
		Object::Array(arr) => arr
			.iter()
			.filter_map(|item| resolve(item).as_name().map(str::to_string))
			.collect(),
		_ => return Vec::new(),
	};

	if names.is_empty() {
		return Vec::new();
	}

	let parms_resolved = dict
		.get("DecodeParms")
		.or_else(|| dict.get("DP"))
		.map(resolve);
	let mut out = Vec::with_capacity(names.len());

	for (i, name) in names.into_iter().enumerate() {
		let parm = match &parms_resolved {
			Some(Object::Dict(d)) if i == 0 => Some(d.clone()),
			Some(Object::Array(arr)) => arr.get(i).and_then(|item| resolve(item).as_dict().cloned()),
			_ => None,
		};
		out.push((name, parm));
	}

	out
}

/// Applies one PDF stream filter.
fn apply_single_filter(data: &[u8], name: &str, parms: Option<&Dict>) -> Result<Vec<u8>> {
	match canonical_filter_name(name) {
		"FlateDecode" => {
			let decoded = decode_flate(data)?;
			Ok(apply_predictor(&decoded, parms))
		},
		"ASCIIHexDecode" => Ok(decode_ascii_hex(data)),
		"ASCII85Decode" => decode_ascii85(data),
		"LZWDecode" => {
			let early_change = parms.and_then(|d| d.get_i64("EarlyChange")).unwrap_or(1) != 0;
			let decoded = decode_lzw(data, early_change)?;
			Ok(apply_predictor(&decoded, parms))
		},
		"RunLengthDecode" => Ok(decode_run_length(data)),
		"CCITTFaxDecode" => Ok(decode_ccitt_fax(data, parms)),
		"Crypt" => Ok(data.to_vec()),
		other => Err(PdfError::UnsupportedFilter(other.to_string())),
	}
}

// ─────────────────────────────────────────────────────────────────────────────
// FlateDecode
// ─────────────────────────────────────────────────────────────────────────────

/// Decodes a zlib/deflate stream with fallbacks for broken headers and
/// truncated streams.
fn decode_flate(data: &[u8]) -> Result<Vec<u8>> {
	if data.is_empty() {
		return Ok(Vec::new());
	}

	// 1. Standard zlib via flate2.
	let mut zlib_out = Vec::new();
	if ZlibDecoder::new(data).read_to_end(&mut zlib_out).is_ok() {
		return Ok(zlib_out);
	}

	// 2. Retry after trimming leading whitespace (some PDFs inject stray
	//    newlines).
	let trimmed_start = data
		.iter()
		.position(|&b| !is_whitespace(b))
		.unwrap_or(data.len());
	if trimmed_start > 0 && trimmed_start < data.len() {
		let mut trimmed_out = Vec::new();
		if ZlibDecoder::new(&data[trimmed_start..])
			.read_to_end(&mut trimmed_out)
			.is_ok()
		{
			return Ok(trimmed_out);
		}
	}

	// 3. miniz_oxide zlib (tolerates some header quirks) and partial output
	//    recovery.
	let mut best_partial = zlib_out;
	match miniz_oxide::inflate::decompress_to_vec_zlib(data) {
		Ok(v) => return Ok(v),
		Err(err) if err.output.len() > best_partial.len() => best_partial = err.output,
		Err(_) => {},
	}

	// 4. Raw deflate without zlib header, or skipping a corrupt 2-byte zlib
	//    header.
	let mut raw_out = Vec::new();
	if DeflateDecoder::new(data).read_to_end(&mut raw_out).is_ok() && !raw_out.is_empty() {
		return Ok(raw_out);
	}
	if raw_out.len() > best_partial.len() {
		best_partial = raw_out;
	}

	if data.len() > 2 {
		let mut skip2_out = Vec::new();
		if DeflateDecoder::new(&data[2..])
			.read_to_end(&mut skip2_out)
			.is_ok()
			&& !skip2_out.is_empty()
		{
			return Ok(skip2_out);
		}
		if skip2_out.len() > best_partial.len() {
			best_partial = skip2_out;
		}
		match miniz_oxide::inflate::decompress_to_vec(&data[2..]) {
			Ok(v) if !v.is_empty() => return Ok(v),
			Err(err) if err.output.len() > best_partial.len() => best_partial = err.output,
			_ => {},
		}
	}

	match miniz_oxide::inflate::decompress_to_vec(data) {
		Ok(v) if !v.is_empty() => return Ok(v),
		Err(err) if err.output.len() > best_partial.len() => best_partial = err.output,
		_ => {},
	}

	// 5. Like PDF.js, keep partial decoded bytes on truncated streams instead of
	//    failing hard.
	if !best_partial.is_empty() {
		return Ok(best_partial);
	}

	Err(PdfError::StreamDecode {
		filter:  "FlateDecode".to_string(),
		message: "failed to inflate zlib/deflate payload".to_string(),
	})
}

// ─────────────────────────────────────────────────────────────────────────────
// ASCIIHexDecode
// ─────────────────────────────────────────────────────────────────────────────

/// Decodes an `ASCIIHexDecode` stream (ISO 32000-1 §7.4.2).
fn decode_ascii_hex(data: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(data.len() / 2);
	let mut high: Option<u8> = None;

	for &b in data {
		if b == b'>' {
			break;
		}
		if is_whitespace(b) {
			continue;
		}
		if let Some(nibble) = hex_nibble(b) {
			if let Some(hi) = high.take() {
				out.push((hi << 4) | nibble);
			} else {
				high = Some(nibble);
			}
		}
	}

	if let Some(hi) = high {
		out.push(hi << 4);
	}
	out
}

// ─────────────────────────────────────────────────────────────────────────────
// ASCII85Decode
// ─────────────────────────────────────────────────────────────────────────────

/// Decodes an `ASCII85Decode` stream (ISO 32000-1 §7.4.3).
fn decode_ascii85(data: &[u8]) -> Result<Vec<u8>> {
	let mut out = Vec::with_capacity((data.len() * 4) / 5);
	let mut group = [0u8; 5];
	let mut count = 0usize;
	let mut i = 0usize;

	while i < data.len() {
		let b = data[i];
		i += 1;

		if is_whitespace(b) {
			continue;
		}
		if b == b'~' {
			// Consume optional `>` and end decoding.
			break;
		}
		if b == b'z' {
			if count != 0 {
				return Err(PdfError::StreamDecode {
					filter:  "ASCII85Decode".to_string(),
					message: "`z` shorthand inside partial 5-tuple".to_string(),
				});
			}
			out.extend_from_slice(&[0, 0, 0, 0]);
			continue;
		}
		if !(b'!'..=b'u').contains(&b) {
			continue;
		}

		group[count] = b - b'!';
		count += 1;
		if count == 5 {
			let mut acc = 0u64;
			for &digit in &group {
				acc = acc * 85 + u64::from(digit);
			}
			if acc > u64::from(u32::MAX) {
				return Err(PdfError::StreamDecode {
					filter:  "ASCII85Decode".to_string(),
					message: "ASCII85 tuple overflows 32 bits".to_string(),
				});
			}
			out.extend_from_slice(&(acc as u32).to_be_bytes());
			count = 0;
		}
	}

	if count >= 2 {
		let mut acc = 0u64;
		for &digit in &group[..count] {
			acc = acc * 85 + u64::from(digit);
		}
		for _ in count..5 {
			acc = acc * 85 + 84;
		}
		let bytes = (acc.min(u64::from(u32::MAX)) as u32).to_be_bytes();
		out.extend_from_slice(&bytes[..count - 1]);
	}

	Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// LZWDecode
// ─────────────────────────────────────────────────────────────────────────────

/// MSB-first bit reader over a byte slice.
struct MsbBitReader<'a> {
	data:     &'a [u8],
	byte_pos: usize,
	bit_pos:  u8,
}

impl<'a> MsbBitReader<'a> {
	const fn new(data: &'a [u8]) -> Self {
		Self { data, byte_pos: 0, bit_pos: 0 }
	}

	/// Reads `n` bits (1..=16) MSB-first, returning `None` if insufficient bits
	/// remain.
	fn read_bits(&mut self, n: u8) -> Option<u16> {
		let mut val = 0u32;
		let mut remaining = n;
		while remaining > 0 {
			let byte = *self.data.get(self.byte_pos)?;
			let avail = 8 - self.bit_pos;
			let take = remaining.min(avail);
			let shift = avail - take;
			let mask = ((1u16 << take) - 1) as u8;
			let bits = (byte >> shift) & mask;
			val = (val << take) | u32::from(bits);
			self.bit_pos += take;
			if self.bit_pos == 8 {
				self.bit_pos = 0;
				self.byte_pos += 1;
			}
			remaining -= take;
		}
		Some(val as u16)
	}
}

/// Decodes a PDF `LZWDecode` stream (MSB-first, 9–12 bit codes, ISO 32000-1
/// §7.4.4).
fn decode_lzw(data: &[u8], early_change: bool) -> Result<Vec<u8>> {
	const CLEAR_CODE: u16 = 256;
	const EOD_CODE: u16 = 257;
	const MAX_TABLE: usize = 4096;

	let mut reader = MsbBitReader::new(data);
	let mut table: Vec<Vec<u8>> = Vec::with_capacity(MAX_TABLE);
	let reset_table = |tbl: &mut Vec<Vec<u8>>| {
		tbl.clear();
		for b in 0u16..=255 {
			tbl.push(vec![b as u8]);
		}
		tbl.push(Vec::new()); // 256: Clear
		tbl.push(Vec::new()); // 257: EOD
	};
	reset_table(&mut table);

	let mut code_size: u8 = 9;
	let early_adj = usize::from(early_change);
	let mut prev: Option<Vec<u8>> = None;
	let mut out = Vec::new();

	while let Some(code) = reader.read_bits(code_size) {
		if code == EOD_CODE {
			break;
		}
		if code == CLEAR_CODE {
			reset_table(&mut table);
			code_size = 9;
			prev = None;
			continue;
		}

		let idx = usize::from(code);
		let entry = match idx.cmp(&table.len()) {
			std::cmp::Ordering::Less => table[idx].clone(),
			std::cmp::Ordering::Equal => {
				let Some(ref p) = prev else {
					return Err(PdfError::StreamDecode {
						filter:  "LZWDecode".to_string(),
						message: format!("invalid initial LZW code {code}"),
					});
				};
				let mut next = p.clone();
				if let Some(&first) = p.first() {
					next.push(first);
				}
				next
			},
			std::cmp::Ordering::Greater => {
				return Err(PdfError::StreamDecode {
					filter:  "LZWDecode".to_string(),
					message: format!("out-of-range LZW code {code} (table size {})", table.len()),
				});
			},
		};

		out.extend_from_slice(&entry);

		if let Some(ref p) = prev
			&& table.len() < MAX_TABLE
		{
			let mut combined = Vec::with_capacity(p.len() + 1);
			combined.extend_from_slice(p);
			if let Some(&first) = entry.first() {
				combined.push(first);
			}
			table.push(combined);

			if code_size < 12 && table.len() + early_adj >= (1usize << code_size) {
				code_size += 1;
			}
		}

		prev = Some(entry);
	}

	Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// RunLengthDecode
// ─────────────────────────────────────────────────────────────────────────────

/// Decodes a `RunLengthDecode` (`PackBits`) stream (ISO 32000-1 §7.4.5).
fn decode_run_length(data: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(data.len());
	let mut i = 0;

	while i < data.len() {
		let len_byte = data[i];
		i += 1;
		match len_byte.cmp(&128) {
			std::cmp::Ordering::Equal => break,
			std::cmp::Ordering::Less => {
				let count = usize::from(len_byte) + 1;
				let avail = count.min(data.len().saturating_sub(i));
				out.extend_from_slice(&data[i..i + avail]);
				i += avail;
			},
			std::cmp::Ordering::Greater => {
				if i >= data.len() {
					break;
				}
				let count = 257 - usize::from(len_byte);
				let val = data[i];
				i += 1;
				out.extend(std::iter::repeat_n(val, count));
			},
		}
	}

	out
}

// ─────────────────────────────────────────────────────────────────────────────
// Predictors (TIFF Predictor 2 & PNG Predictors 10–15)
// ─────────────────────────────────────────────────────────────────────────────

/// Applies PDF `/Predictor` post-processing to `data` (ISO 32000-1 §7.4.4.4).
fn apply_predictor(data: &[u8], parms: Option<&Dict>) -> Vec<u8> {
	let Some(parms) = parms else {
		return data.to_vec();
	};
	let predictor = parms.get_i64("Predictor").unwrap_or(1);
	if predictor <= 1 || data.is_empty() {
		return data.to_vec();
	}

	let colors = parms.get_i64("Colors").unwrap_or(1).max(1) as usize;
	let bpc = parms.get_i64("BitsPerComponent").unwrap_or(8).clamp(1, 16) as usize;
	let columns = parms.get_i64("Columns").unwrap_or(1).max(1) as usize;

	if predictor == 2 {
		return apply_tiff_predictor2(data, colors, bpc, columns);
	}
	if (10..=15).contains(&predictor) {
		return apply_png_predictor(data, colors, bpc, columns);
	}

	data.to_vec()
}

/// Applies TIFF Predictor 2 (horizontal differencing) for 1/2/4/8/16-bit
/// components.
fn apply_tiff_predictor2(data: &[u8], colors: usize, bpc: usize, columns: usize) -> Vec<u8> {
	let Some(samples_per_row) = columns.checked_mul(colors) else {
		return data.to_vec();
	};
	let Some(row_bits) = samples_per_row.checked_mul(bpc) else {
		return data.to_vec();
	};
	let row_bytes = row_bits.div_ceil(8);
	if row_bytes == 0 {
		return data.to_vec();
	}

	let mut out = data.to_vec();
	match bpc {
		8 => {
			for row in out.chunks_mut(row_bytes) {
				for i in colors..row.len() {
					row[i] = row[i].wrapping_add(row[i - colors]);
				}
			}
		},
		16 => {
			let comp_stride = colors * 2;
			for row in out.chunks_mut(row_bytes) {
				let mut i = comp_stride;
				while i + 1 < row.len() {
					let prev = u16::from_be_bytes([row[i - comp_stride], row[i - comp_stride + 1]]);
					let cur = u16::from_be_bytes([row[i], row[i + 1]]);
					let sum = cur.wrapping_add(prev).to_be_bytes();
					row[i] = sum[0];
					row[i + 1] = sum[1];
					i += 2;
				}
			}
		},
		1 | 2 | 4 => {
			let mask = ((1u16 << bpc) - 1) as u8;
			let samples_per_byte = 8 / bpc;
			let total_samples = samples_per_row.min(data.len().saturating_mul(samples_per_byte));
			let mut samples = vec![0u8; total_samples];

			for row in out.chunks_mut(row_bytes) {
				for (s_idx, slot) in samples.iter_mut().enumerate() {
					let byte_idx = s_idx / samples_per_byte;
					if byte_idx >= row.len() {
						*slot = 0;
						continue;
					}
					let shift = 8 - bpc * ((s_idx % samples_per_byte) + 1);
					*slot = (row[byte_idx] >> shift) & mask;
				}
				for i in colors..total_samples {
					samples[i] = samples[i].wrapping_add(samples[i - colors]) & mask;
				}
				row.fill(0);
				for (s_idx, &val) in samples.iter().enumerate() {
					let byte_idx = s_idx / samples_per_byte;
					if byte_idx >= row.len() {
						break;
					}
					let shift = 8 - bpc * ((s_idx % samples_per_byte) + 1);
					row[byte_idx] |= (val & mask) << shift;
				}
			}
		},
		_ => {},
	}
	out
}

/// Applies PNG row predictors (10–15: None, Sub, Up, Average, Paeth).
fn apply_png_predictor(data: &[u8], colors: usize, bpc: usize, columns: usize) -> Vec<u8> {
	// A truncated first row can only contain the bytes after its filter.
	let row_bytes = columns
		.saturating_mul(colors)
		.saturating_mul(bpc)
		.div_ceil(8)
		.min(data.len().saturating_sub(1));
	if row_bytes == 0 {
		return Vec::new();
	}
	let bpp = colors.saturating_mul(bpc).div_ceil(8).max(1);
	let mut out = Vec::with_capacity(data.len() - data.len().div_ceil(row_bytes + 1));
	let mut prev_row = vec![0u8; row_bytes];
	let mut cur_row = vec![0u8; row_bytes];

	let mut pos = 0;
	while pos < data.len() {
		let filter = data[pos];
		pos += 1;
		let avail = row_bytes.min(data.len() - pos);
		if avail == 0 {
			break;
		}
		let src = &data[pos..pos + avail];
		pos += avail;

		cur_row.fill(0);
		match filter {
			0 => cur_row[..avail].copy_from_slice(src),
			1 => {
				for i in 0..avail {
					let left = if i >= bpp { cur_row[i - bpp] } else { 0 };
					cur_row[i] = src[i].wrapping_add(left);
				}
			},
			2 => {
				for i in 0..avail {
					cur_row[i] = src[i].wrapping_add(prev_row[i]);
				}
			},
			3 => {
				for i in 0..avail {
					let left = if i >= bpp { cur_row[i - bpp] } else { 0 };
					let up = prev_row[i];
					let avg = u16::midpoint(u16::from(left), u16::from(up)) as u8;
					cur_row[i] = src[i].wrapping_add(avg);
				}
			},
			4 => {
				for i in 0..avail {
					let left = if i >= bpp { cur_row[i - bpp] } else { 0 };
					let up = prev_row[i];
					let up_left = if i >= bpp { prev_row[i - bpp] } else { 0 };
					cur_row[i] = src[i].wrapping_add(paeth_predictor(left, up, up_left));
				}
			},
			_ => cur_row[..avail].copy_from_slice(src),
		}

		out.extend_from_slice(&cur_row[..avail]);
		std::mem::swap(&mut prev_row, &mut cur_row);
	}

	out
}

/// Standard PNG Paeth predictor (RFC 2083 §6.6).
#[inline]
const fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
	let a_i = a as i32;
	let b_i = b as i32;
	let c_i = c as i32;
	let p = a_i + b_i - c_i;
	let pa = (p - a_i).abs();
	let pb = (p - b_i).abs();
	let pc = (p - c_i).abs();
	if pa <= pb && pa <= pc {
		a
	} else if pb <= pc {
		b
	} else {
		c
	}
}

// ─────────────────────────────────────────────────────────────────────────────
// CCITTFaxDecode (ITU-T T.4 Group 3 1D/2D & ITU-T T.6 Group 4 2D)
// ─────────────────────────────────────────────────────────────────────────────

/// Decodes a `CCITTFaxDecode` stream (ISO 32000-1 §7.4.6) via
/// [`stencil_image::ccitt`].
fn decode_ccitt_fax(data: &[u8], parms: Option<&Dict>) -> Vec<u8> {
	let params = CcittParams {
		k: parms
			.and_then(|d| d.get_i64("K"))
			.unwrap_or(0)
			.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
		end_of_line: parms.and_then(|d| d.get_bool("EndOfLine")).unwrap_or(false),
		encoded_byte_align: parms
			.and_then(|d| d.get_bool("EncodedByteAlign"))
			.unwrap_or(false),
		columns: parms
			.and_then(|d| d.get_i64("Columns"))
			.unwrap_or(1728)
			.max(1) as usize,
		rows: parms.and_then(|d| d.get_i64("Rows")).unwrap_or(0).max(0) as usize,
		end_of_block: parms.and_then(|d| d.get_bool("EndOfBlock")).unwrap_or(true),
		black_is_1: parms.and_then(|d| d.get_bool("BlackIs1")).unwrap_or(false),
		damaged_rows_before_error: parms
			.and_then(|d| d.get_i64("DamagedRowsBeforeError"))
			.unwrap_or(0)
			.clamp(0, i64::from(u32::MAX)) as u32,
		lsb_first: false,
	};
	decode_ccitt(data, params)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn identity_resolve(obj: &Object) -> Object {
		obj.clone()
	}

	#[test]
	fn predictor_scratch_fits_the_decoded_stream() {
		assert_eq!(apply_tiff_predictor2(&[10, 5], 1, 8, 3), [10, 15]);
		assert_eq!(apply_tiff_predictor2(&[0x12], 1, 4, 50_000), [0x13]);
		assert_eq!(apply_png_predictor(&[0, 4, 2, 5], 1, 8, 1), [4, 9]);
		assert_eq!(apply_tiff_predictor2(&[0x12], 2, 4, usize::MAX), [0x12]);
		assert_eq!(apply_tiff_predictor2(&[0x12], 1, 4, 2), [0x13]);
		assert_eq!(apply_png_predictor(&[1, 5, 3], 1, 8, usize::MAX), [5, 8]);
		assert!(apply_png_predictor(&[2], 2, 8, usize::MAX).is_empty());
	}

	#[test]
	fn flate_decode_and_png_predictor() {
		// Build a 2x3 grayscale image with PNG Up (2) and Sub (1) predictors.
		let row0 = [10u8, 20, 30];
		let row1 = [15u8, 25, 40];
		// Encoded: row0 with Sub (filter 1): [1, 10, 10, 10]
		//          row1 with Up  (filter 2): [2, 5, 5, 10]
		let encoded = [1u8, 10, 10, 10, 2, 5, 5, 10];
		let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&encoded, 6);

		let mut parms = Dict::new();
		parms.insert("Predictor", Object::Int(12));
		parms.insert("Columns", Object::Int(3));
		parms.insert("Colors", Object::Int(1));
		parms.insert("BitsPerComponent", Object::Int(8));

		let mut dict = Dict::new();
		dict.insert("Filter", Object::Name("FlateDecode".into()));
		dict.insert("DecodeParms", Object::Dict(parms));

		let decoded = decode_stream(&compressed, &dict, &identity_resolve).unwrap();
		let mut expected = Vec::new();
		expected.extend_from_slice(&row0);
		expected.extend_from_slice(&row1);
		assert_eq!(decoded, expected);
	}

	#[test]
	fn ascii_hex_and_ascii85_chain() {
		// "Man " encodes in ASCII85 as "9jqo^" and "0000" as "z".
		let a85 = b"9jqo^ z ~>";
		let mut dict = Dict::new();
		dict.insert("Filter", Object::Name("A85".into()));
		assert_eq!(decode_stream(a85, &dict, &identity_resolve).unwrap(), b"Man \0\0\0\0");

		let mut hex_dict = Dict::new();
		hex_dict.insert("Filter", Object::Name("AHx".into()));
		assert_eq!(decode_stream(b"48 69 21>", &hex_dict, &identity_resolve).unwrap(), b"Hi!");
	}

	#[test]
	fn run_length_decode_basic() {
		// Literal 3 bytes "ABC" (2), repeat 'Z' 4 times (257 - 4 = 253), EOD
		// (128).
		let encoded = [2u8, b'A', b'B', b'C', 253, b'Z', 128];
		let mut dict = Dict::new();
		dict.insert("Filter", Object::Name("RL".into()));
		assert_eq!(decode_stream(&encoded, &dict, &identity_resolve).unwrap(), b"ABCZZZZ");
	}

	#[test]
	fn lzw_decode_basic() {
		// Encode [256 (Clear), 65 ('A'), 66 ('B'), 258 ("AB"), 257 (EOD)] as
		// 9-bit MSB codes.
		let codes: [u16; 5] = [256, 65, 66, 258, 257];
		let mut bits = 0u64;
		let mut nbits = 0u8;
		let mut encoded = Vec::new();
		for code in codes {
			bits = (bits << 9) | u64::from(code);
			nbits += 9;
			while nbits >= 8 {
				nbits -= 8;
				encoded.push(((bits >> nbits) & 0xff) as u8);
			}
		}
		if nbits > 0 {
			encoded.push(((bits << (8 - nbits)) & 0xff) as u8);
		}

		let mut dict = Dict::new();
		dict.insert("Filter", Object::Name("LZWDecode".into()));
		assert_eq!(decode_stream(&encoded, &dict, &identity_resolve).unwrap(), b"ABAB");
	}

	#[test]
	fn ccitt_group4_single_row_and_huffman_tree_integrity() {
		// Group 4 row of 8 pixels: 3 white, 2 black, 3 white -> H(3 white, 2
		// black) + V(0) to col 8. H = 001 (3b), white 3 = 1000 (4b), black 2 = 11
		// (2b), V(0) = 1 (1b), EOFB = 000000000001 x2
		let mut bits = 0u64;
		let mut nbits = 0u8;
		let mut push = |val: u16, len: u8, buf: &mut Vec<u8>| {
			bits = (bits << len) | u64::from(val);
			nbits += len;
			while nbits >= 8 {
				nbits -= 8;
				buf.push(((bits >> nbits) & 0xff) as u8);
			}
		};
		let mut stream = Vec::new();
		push(0b001, 3, &mut stream); // Horizontal
		push(0b1000, 4, &mut stream); // 3 white
		push(0b11, 2, &mut stream); // 2 black
		push(0b1, 1, &mut stream); // V(0) -> col 8
		push(0b000000000001, 12, &mut stream); // EOL
		push(0b000000000001, 12, &mut stream); // EOL (EOFB)
		if nbits > 0 {
			stream.push(((bits << (8 - nbits)) & 0xff) as u8);
		}

		let mut parms = Dict::new();
		parms.insert("K", Object::Int(-1));
		parms.insert("Columns", Object::Int(8));
		parms.insert("Rows", Object::Int(1));
		parms.insert("BlackIs1", Object::Bool(true));

		let mut dict = Dict::new();
		dict.insert("Filter", Object::Name("CCITTFaxDecode".into()));
		dict.insert("DecodeParms", Object::Dict(parms));

		let decoded = decode_stream(&stream, &dict, &identity_resolve).unwrap();
		// 3 white (0), 2 black (1), 3 white (0) -> 0b00011000 = 0x18.
		assert_eq!(decoded, vec![0b0001_1000]);
	}

	#[test]
	fn ccitt_group3_2d_mixed_rows_and_end_of_block_false() {
		let mut bits = 0u64;
		let mut nbits = 0u8;
		let mut stream = Vec::new();
		let mut push = |val: u16, len: u8, buf: &mut Vec<u8>| {
			bits = (bits << len) | u64::from(val);
			nbits += len;
			while nbits >= 8 {
				nbits -= 8;
				buf.push(((bits >> nbits) & 0xff) as u8);
			}
		};

		// Row 0 (1D): EOL + tag(1) + 2 white (0111) + 4 black (011) + 2 white
		// (0111) => 0b0011_1100
		push(0b0000_0000_0001, 12, &mut stream);
		push(1, 1, &mut stream);
		push(0b0111, 4, &mut stream); // 2 white
		push(0b011, 3, &mut stream); // 4 black
		push(0b0111, 4, &mut stream); // 2 white

		// Row 1 (2D): pad with extra zero fill bits, EOL + tag(0) + V(0) + VR(1)
		// + V(0) => 2 white, 5 black, 1 white = 0b0011_1110
		push(0, 4, &mut stream); // fill zeros (also tests byte-align fill handling)
		push(0b0000_0000_0001, 12, &mut stream);
		push(0, 1, &mut stream);
		push(0b1, 1, &mut stream); // V(0) -> col 2
		push(0b011, 3, &mut stream); // VR(1) -> col 7
		push(0b1, 1, &mut stream); // V(0) -> col 8

		// Row 2 (2D): EOL + tag(0) + VL(1) + V(0) + V(0)
		// => 1 white, 6 black, 1 white = 0b0111_1110
		push(0b0000_0000_0001, 12, &mut stream);
		push(0, 1, &mut stream);
		push(0b010, 3, &mut stream); // VL(1) -> col 1
		push(0b1, 1, &mut stream); // V(0) -> col 7
		push(0b1, 1, &mut stream); // V(0) -> col 8

		if nbits > 0 {
			stream.push(((bits << (8 - nbits)) & 0xff) as u8);
		}

		// Test with K=1, EndOfBlock=false, EndOfLine omitted (defaults to false).
		let mut parms = Dict::new();
		parms.insert("K", Object::Int(1));
		parms.insert("Columns", Object::Int(8));
		parms.insert("Rows", Object::Int(3));
		parms.insert("EndOfBlock", Object::Bool(false));
		parms.insert("BlackIs1", Object::Bool(true));

		let mut dict = Dict::new();
		dict.insert("Filter", Object::Name("CCITTFaxDecode".into()));
		dict.insert("DecodeParms", Object::Dict(parms));

		let decoded = decode_stream(&stream, &dict, &identity_resolve).unwrap();
		assert_eq!(decoded, vec![0b0011_1100, 0b0011_1110, 0b0111_1110]);

		// Also verify with EncodedByteAlign=true and Rows=0 (auto-detect row
		// count).
		let mut parms_align = Dict::new();
		parms_align.insert("K", Object::Int(1));
		parms_align.insert("Columns", Object::Int(8));
		parms_align.insert("EncodedByteAlign", Object::Bool(true));
		parms_align.insert("EndOfBlock", Object::Bool(false));
		parms_align.insert("BlackIs1", Object::Bool(true));
		let mut dict_align = Dict::new();
		dict_align.insert("Filter", Object::Name("CCITTFaxDecode".into()));
		dict_align.insert("DecodeParms", Object::Dict(parms_align));
		assert_eq!(decode_stream(&stream, &dict_align, &identity_resolve).unwrap(), vec![
			0b0011_1100,
			0b0011_1110,
			0b0111_1110
		]);
	}

	#[test]
	fn decode_stream_for_image_stops_at_terminal_jpeg() {
		let fake_jpeg = b"\xFF\xD8\xFF\xE0JPEG";
		let compressed = miniz_oxide::deflate::compress_to_vec_zlib(fake_jpeg, 6);

		let mut dct_parms = Dict::new();
		dct_parms.insert("ColorTransform", Object::Int(0));

		let mut dict = Dict::new();
		dict.insert(
			"Filter",
			Object::Array(vec![Object::Name("FlateDecode".into()), Object::Name("DCTDecode".into())]),
		);
		dict.insert("DecodeParms", Object::Array(vec![Object::Null, Object::Dict(dct_parms)]));

		let (bytes, enc) = decode_stream_for_image(&compressed, &dict, &identity_resolve).unwrap();
		assert_eq!(bytes, fake_jpeg);
		assert_eq!(enc, ImageStreamEncoding::Jpeg { color_transform: Some(0) });
	}
}
