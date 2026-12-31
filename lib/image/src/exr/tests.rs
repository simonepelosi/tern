use std::{cmp::Reverse, collections::BinaryHeap};

use miniz_oxide::deflate::compress_to_vec_zlib;
use stencil_color::Rgba8;

use super::*;
use crate::{decode, info as read_info};

/// Encodes a finite `f32` to IEEE 754 binary16 bits (for test fixtures).
const fn f32_to_half(value: f32) -> u16 {
	let bits = value.to_bits();
	let sign = ((bits >> 16) & 0x8000) as u16;
	let exp = ((bits >> 23) & 0xff) as i32 - 127;
	let frac = bits & 0x7f_ffff;
	if exp == -127 {
		return sign;
	}
	if exp < -14 {
		let shift = (-14 - exp) as u32;
		if shift >= 24 {
			return sign;
		}
		let mant = (frac | 0x80_0000) >> (shift + 13);
		return sign | (mant as u16);
	}
	if exp > 15 {
		return sign | 0x7bff;
	}
	let h_exp = ((exp + 15) as u16) << 10;
	let h_frac = (frac >> 13) as u16;
	sign | h_exp | h_frac
}

/// Forward `OpenEXR` even/odd split + horizontal byte predictor.
fn split_and_predict(raw: &[u8]) -> Vec<u8> {
	let n = raw.len();
	let half = n.div_ceil(2);
	let mut tmp = vec![0u8; n];
	for (i, &b) in raw.iter().enumerate() {
		if i % 2 == 0 {
			tmp[i / 2] = b;
		} else {
			tmp[half + i / 2] = b;
		}
	}
	if n > 1 {
		let mut prev = tmp[0];
		for byte in &mut tmp[1..] {
			let cur = *byte;
			*byte = cur.wrapping_sub(prev).wrapping_add(128);
			prev = cur;
		}
	}
	tmp
}

/// Forward `OpenEXR` signed-byte RLE compressor.
fn rle_compress(src: &[u8]) -> Vec<u8> {
	let mut out = Vec::new();
	let mut i = 0usize;
	while i < src.len() {
		let mut run = 1usize;
		while i + run < src.len() && run < 128 && src[i + run] == src[i] {
			run += 1;
		}
		if run >= 3 {
			out.push((run - 1) as u8);
			out.push(src[i]);
			i += run;
		} else {
			let start = i;
			let mut lit = 0usize;
			while i < src.len() && lit < 128 {
				if i + 2 < src.len() && src[i] == src[i + 1] && src[i] == src[i + 2] {
					break;
				}
				i += 1;
				lit += 1;
			}
			out.push((-(lit as i32)) as i8 as u8);
			out.extend_from_slice(&src[start..start + lit]);
		}
	}
	out
}

/// Forward 14-bit Haar wavelet butterfly (`ImfWav.cpp` `wenc14`).
const fn wenc14(a: u16, b: u16) -> (u16, u16) {
	let as_ = a as i16 as i32;
	let bs = b as i16 as i32;
	let ms = (as_ + bs) >> 1;
	let ds = as_ - bs;
	(ms as u16, ds as u16)
}

/// Forward 16-bit modulo Haar wavelet butterfly (`ImfWav.cpp` `wenc16`).
const fn wenc16(a: u16, b: u16) -> (u16, u16) {
	let ao = (a as i32 + 0x8000) & 0xffff;
	let mut m = (ao + b as i32) >> 1;
	let mut d = ao - b as i32;
	if d < 0 {
		m = (m + 0x8000) & 0xffff;
	}
	d &= 0xffff;
	(m as u16, d as u16)
}

/// Forward 2D Haar wavelet transform (`ImfWav.cpp` `wav2Encode`).
fn wav2_encode(buf: &mut [u16], nx: usize, ox: usize, ny: usize, oy: usize, max_value: u16) {
	let w14 = max_value < (1 << 14);
	let n = nx.min(ny);
	let mut p = 1usize;
	let mut p2 = 2usize;
	while p2 <= n {
		let ox1 = ox * p;
		let oy1 = oy * p;
		let mut y = 0usize;
		while y + p2 <= ny {
			let mut x = 0usize;
			while x + p2 <= nx {
				let idx00 = y * oy + x * ox;
				let idx01 = idx00 + ox1;
				let idx10 = idx00 + oy1;
				let idx11 = idx10 + ox1;
				let (p00, p01, p10, p11) = if w14 {
					let (i00, i01) = wenc14(buf[idx00], buf[idx01]);
					let (i10, i11) = wenc14(buf[idx10], buf[idx11]);
					let (p00, p10) = wenc14(i00, i10);
					let (p01, p11) = wenc14(i01, i11);
					(p00, p01, p10, p11)
				} else {
					let (i00, i01) = wenc16(buf[idx00], buf[idx01]);
					let (i10, i11) = wenc16(buf[idx10], buf[idx11]);
					let (p00, p10) = wenc16(i00, i10);
					let (p01, p11) = wenc16(i01, i11);
					(p00, p01, p10, p11)
				};
				buf[idx00] = p00;
				buf[idx01] = p01;
				buf[idx10] = p10;
				buf[idx11] = p11;
				x += p2;
			}
			if nx & p != 0 {
				let idx00 = y * oy + x * ox;
				let idx10 = idx00 + oy1;
				let (l, h) = if w14 {
					wenc14(buf[idx00], buf[idx10])
				} else {
					wenc16(buf[idx00], buf[idx10])
				};
				buf[idx00] = l;
				buf[idx10] = h;
			}
			y += p2;
		}
		if ny & p != 0 {
			let mut x = 0usize;
			while x + p2 <= nx {
				let idx00 = y * oy + x * ox;
				let idx01 = idx00 + ox1;
				let (l, h) = if w14 {
					wenc14(buf[idx00], buf[idx01])
				} else {
					wenc16(buf[idx00], buf[idx01])
				};
				buf[idx00] = l;
				buf[idx01] = h;
				x += p2;
			}
		}
		p = p2;
		p2 <<= 1;
	}
}

/// MSB-first bit writer for test PIZ Huffman encoding.
struct BitWriter {
	bytes:   Vec<u8>,
	buf:     u128,
	in_buf:  u32,
	written: usize,
}

impl BitWriter {
	const fn new() -> Self {
		Self { bytes: Vec::new(), buf: 0, in_buf: 0, written: 0 }
	}

	fn write_bits(&mut self, value: u64, n: u32) {
		self.buf = (self.buf << n) | u128::from(value & ((1u64 << n) - 1));
		self.in_buf += n;
		self.written += n as usize;
		while self.in_buf >= 8 {
			self.in_buf -= 8;
			self.bytes.push(((self.buf >> self.in_buf) & 0xff) as u8);
		}
	}

	fn finish(mut self) -> (Vec<u8>, usize) {
		if self.in_buf > 0 {
			let pad = 8 - self.in_buf;
			self.bytes.push(((self.buf << pad) & 0xff) as u8);
		}
		(self.bytes, self.written)
	}
}

/// Minimal `OpenEXR` PIZ Huffman encoder (`ImfHuf.cpp` wire format) for tests.
fn huf_compress(words: &[u16]) -> Vec<u8> {
	enum Tok {
		Sym(u16),
		Rle(u8),
	}
	let mut tokens = Vec::new();
	let mut i = 0usize;
	while i < words.len() {
		let val = words[i];
		let mut run = 1usize;
		while i + run < words.len() && words[i + run] == val {
			run += 1;
		}
		if run >= 4 {
			tokens.push(Tok::Sym(val));
			let mut rem = run - 1;
			while rem > 0 {
				let step = rem.min(255);
				tokens.push(Tok::Rle(step as u8));
				rem -= step;
			}
		} else {
			for _ in 0..run {
				tokens.push(Tok::Sym(val));
			}
		}
		i += run;
	}

	let max_word = words.iter().copied().max().unwrap_or(0) as usize;
	let rlc = max_word + 1;
	let mut freq = vec![0u64; rlc + 1];
	for tok in &tokens {
		match *tok {
			Tok::Sym(v) => freq[usize::from(v)] += 1,
			Tok::Rle(_) => freq[rlc] += 1,
		}
	}
	// Guarantee at least 2 symbols so every active symbol has length >= 1.
	if freq[rlc] == 0 {
		freq[rlc] = 1;
	}
	let im = freq.iter().position(|&f| f > 0).unwrap();
	let i_max = rlc;

	// Build Huffman tree.
	struct Node {
		left:  Option<usize>,
		right: Option<usize>,
		sym:   Option<usize>,
	}
	let mut nodes = Vec::new();
	let mut heap = BinaryHeap::new();
	for (sym, &f) in freq.iter().enumerate() {
		if f > 0 {
			let id = nodes.len();
			nodes.push(Node { left: None, right: None, sym: Some(sym) });
			heap.push(Reverse((f, id)));
		}
	}
	while heap.len() > 1 {
		let Reverse((f1, id1)) = heap.pop().unwrap();
		let Reverse((f2, id2)) = heap.pop().unwrap();
		let parent = nodes.len();
		nodes.push(Node { left: Some(id1), right: Some(id2), sym: None });
		heap.push(Reverse((f1 + f2, parent)));
	}
	let root = heap.pop().unwrap().0.1;
	let mut lens = vec![0u8; i_max + 1];
	let mut stack = vec![(root, 0u8)];
	while let Some((id, depth)) = stack.pop() {
		let node = &nodes[id];
		if let Some(sym) = node.sym {
			lens[sym] = depth.max(1);
		} else {
			stack.push((node.left.unwrap(), depth + 1));
			stack.push((node.right.unwrap(), depth + 1));
		}
	}

	// OpenEXR canonical code assignment: longest codes start at 0.
	let mut count = [0u64; 59];
	for &l in &lens[im..=i_max] {
		count[usize::from(l)] += 1;
	}
	let mut next_code = [0u64; 59];
	let mut c = 0u64;
	for l in (1..=58).rev() {
		let nc = u64::midpoint(c, count[l]);
		next_code[l] = c;
		c = nc;
	}
	let mut codes = vec![0u64; i_max + 1];
	for (sym, &l_u8) in lens.iter().enumerate().take(i_max + 1).skip(im) {
		let l = usize::from(l_u8);
		if l > 0 {
			codes[sym] = next_code[l];
			next_code[l] += 1;
		}
	}

	// Pack code lengths with zero-run compression.
	let mut table_writer = BitWriter::new();
	let mut idx = im;
	while idx <= i_max {
		if lens[idx] == 0 {
			let mut zrun = 1usize;
			while idx + zrun <= i_max && lens[idx + zrun] == 0 && zrun < 261 {
				zrun += 1;
			}
			if zrun >= 6 {
				table_writer.write_bits(63, 6);
				table_writer.write_bits((zrun - 6) as u64, 8);
				idx += zrun;
			} else if zrun >= 2 {
				table_writer.write_bits((59 + zrun - 2) as u64, 6);
				idx += zrun;
			} else {
				table_writer.write_bits(0, 6);
				idx += 1;
			}
		} else {
			table_writer.write_bits(u64::from(lens[idx]), 6);
			idx += 1;
		}
	}
	let (table_bytes, _) = table_writer.finish();

	// Encode bitstream.
	let mut bit_writer = BitWriter::new();
	for tok in &tokens {
		match *tok {
			Tok::Sym(v) => {
				let sym = usize::from(v);
				bit_writer.write_bits(codes[sym], u32::from(lens[sym]));
			},
			Tok::Rle(run) => {
				bit_writer.write_bits(codes[rlc], u32::from(lens[rlc]));
				bit_writer.write_bits(u64::from(run), 8);
			},
		}
	}
	let (bitstream, n_bits) = bit_writer.finish();

	let mut out = Vec::with_capacity(20 + table_bytes.len() + bitstream.len());
	out.extend_from_slice(&(im as u32).to_le_bytes());
	out.extend_from_slice(&(i_max as u32).to_le_bytes());
	out.extend_from_slice(&(table_bytes.len() as u32).to_le_bytes());
	out.extend_from_slice(&(n_bits as u32).to_le_bytes());
	out.extend_from_slice(&0u32.to_le_bytes());
	out.extend_from_slice(&table_bytes);
	out.extend_from_slice(&bitstream);
	out
}

/// Forward PIZ compressor matching `piz::decompress`.
fn piz_compress(
	raw: &[u8],
	plans: &[piz::ChannelPlan],
	y_start: i32,
	chunk_lines: usize,
) -> Vec<u8> {
	let total_words: usize = plans.iter().map(|p| p.nx * p.ny * p.words_per_sample).sum();
	let mut words = vec![0u16; total_words];
	let mut ch_pos = Vec::with_capacity(plans.len());
	let mut acc = 0usize;
	for p in plans {
		ch_pos.push(acc);
		acc += p.nx * p.ny * p.words_per_sample;
	}
	let mut raw_at = 0usize;
	for dy in 0..chunk_lines {
		let sy = i64::from(y_start) + dy as i64;
		for (ci, p) in plans.iter().enumerate() {
			if sy.rem_euclid(i64::from(p.y_sampling)) == 0 {
				let row_words = p.nx * p.words_per_sample;
				let start = ch_pos[ci];
				for w in &mut words[start..start + row_words] {
					*w = u16::from_le_bytes([raw[raw_at], raw[raw_at + 1]]);
					raw_at += 2;
				}
				ch_pos[ci] = start + row_words;
			}
		}
	}

	let mut bitmap = vec![0u8; 8192];
	for &w in &words {
		bitmap[usize::from(w) >> 3] |= 1 << (usize::from(w) & 7);
	}
	bitmap[0] &= !1;
	let min_nz = bitmap.iter().position(|&b| b != 0);
	let max_nz = bitmap.iter().rposition(|&b| b != 0);
	let (min_non_zero, max_non_zero) = match (min_nz, max_nz) {
		(Some(lo), Some(hi)) => (lo as u16, hi as u16),
		_ => (8191u16, 0u16),
	};

	let mut fwd_lut = vec![0u16; 65536];
	let mut k = 0usize;
	for (i, slot) in fwd_lut.iter_mut().enumerate() {
		if i == 0 || (bitmap[i >> 3] & (1 << (i & 7))) != 0 {
			*slot = k as u16;
			k += 1;
		}
	}
	let max_value = (k - 1) as u16;

	for w in &mut words {
		*w = fwd_lut[usize::from(*w)];
	}

	let mut offset = 0usize;
	for p in plans {
		let count = p.nx * p.ny * p.words_per_sample;
		let slice = &mut words[offset..offset + count];
		for j in 0..p.words_per_sample {
			wav2_encode(
				&mut slice[j..],
				p.nx,
				p.words_per_sample,
				p.ny,
				p.nx * p.words_per_sample,
				max_value,
			);
		}
		offset += count;
	}

	let huf = huf_compress(&words);
	let mut out = Vec::new();
	out.extend_from_slice(&min_non_zero.to_le_bytes());
	out.extend_from_slice(&max_non_zero.to_le_bytes());
	if min_non_zero <= max_non_zero {
		out.extend_from_slice(&bitmap[usize::from(min_non_zero)..=usize::from(max_non_zero)]);
	}
	out.extend_from_slice(&(huf.len() as i32).to_le_bytes());
	out.extend_from_slice(&huf);
	out
}

/// Appends one `OpenEXR` header attribute.
fn push_attr(out: &mut Vec<u8>, name: &str, attr_type: &str, value: &[u8]) {
	out.extend_from_slice(name.as_bytes());
	out.push(0);
	out.extend_from_slice(attr_type.as_bytes());
	out.push(0);
	out.extend_from_slice(&(value.len() as i32).to_le_bytes());
	out.extend_from_slice(value);
}

/// Encodes a `box2i` attribute value.
fn box2i_bytes(x_min: i32, y_min: i32, x_max: i32, y_max: i32) -> [u8; 16] {
	let mut b = [0u8; 16];
	b[0..4].copy_from_slice(&x_min.to_le_bytes());
	b[4..8].copy_from_slice(&y_min.to_le_bytes());
	b[8..12].copy_from_slice(&x_max.to_le_bytes());
	b[12..16].copy_from_slice(&y_max.to_le_bytes());
	b
}

/// Encodes a `chlist` attribute value from `(name, pixel_type_code, xs, ys)`
/// specs.
fn chlist_bytes(specs: &[(&str, i32, i32, i32)]) -> Vec<u8> {
	let mut out = Vec::new();
	for &(name, ptype, xs, ys) in specs {
		out.extend_from_slice(name.as_bytes());
		out.push(0);
		out.extend_from_slice(&ptype.to_le_bytes());
		out.extend_from_slice(&[0u8; 4]); // pLinear + reserved
		out.extend_from_slice(&xs.to_le_bytes());
		out.extend_from_slice(&ys.to_le_bytes());
	}
	out.push(0);
	out
}

/// Compresses a raw chunk payload according to `comp` (falling back to raw if
/// compression doesn't shrink it, matching `OpenEXR`).
fn compress_payload(
	comp: u8,
	raw: &[u8],
	plans: &[piz::ChannelPlan],
	y_start: i32,
	chunk_lines: usize,
) -> Vec<u8> {
	let candidate = match comp {
		0 => return raw.to_vec(),
		1 => rle_compress(&split_and_predict(raw)),
		2 | 3 => compress_to_vec_zlib(&split_and_predict(raw), 6),
		4 => piz_compress(raw, plans, y_start, chunk_lines),
		_ => unreachable!(),
	};
	if candidate.len() < raw.len() {
		candidate
	} else {
		raw.to_vec()
	}
}

/// Builds a single-part scanline `OpenEXR` file and counts chunks stored
/// compressed. `sample_fn(channel_index, x, y)` writes the raw little-endian
/// sample bytes.
fn build_scanline_exr(
	data_win: (i32, i32, i32, i32),
	disp_win: (i32, i32, i32, i32),
	comp: u8,
	channels: &[(&str, i32, i32, i32)],
	mut sample_fn: impl FnMut(usize, i32, i32, &mut Vec<u8>),
) -> (Vec<u8>, usize) {
	let mut out = Vec::new();
	out.extend_from_slice(&MAGIC);
	out.extend_from_slice(&2u32.to_le_bytes());
	push_attr(&mut out, "channels", "chlist", &chlist_bytes(channels));
	push_attr(&mut out, "compression", "compression", &[comp]);
	push_attr(
		&mut out,
		"dataWindow",
		"box2i",
		&box2i_bytes(data_win.0, data_win.1, data_win.2, data_win.3),
	);
	push_attr(
		&mut out,
		"displayWindow",
		"box2i",
		&box2i_bytes(disp_win.0, disp_win.1, disp_win.2, disp_win.3),
	);
	push_attr(&mut out, "lineOrder", "lineOrder", &[0]);
	out.push(0); // end of header

	let height = (data_win.3 - data_win.1 + 1) as usize;
	let lines_per_block = match comp {
		0..=2 => 1,
		3 => 16,
		4 => 32,
		_ => 1,
	};
	let num_chunks = height.div_ceil(lines_per_block);
	let table_start = out.len();
	out.resize(table_start + num_chunks * 8, 0);

	let mut compressed_chunks = 0;
	for chunk_idx in 0..num_chunks {
		let y = data_win.1 + (chunk_idx * lines_per_block) as i32;
		let chunk_lines = lines_per_block.min((data_win.3 - y + 1) as usize);
		let mut raw = Vec::new();
		let mut plans = Vec::with_capacity(channels.len());
		for &(_, ptype, xs, ys) in channels {
			let nx = num_samples(xs, data_win.0, data_win.2);
			let ny = (0..chunk_lines)
				.filter(|&dy| (i64::from(y) + dy as i64).rem_euclid(i64::from(ys)) == 0)
				.count();
			if nx == 0 || ny == 0 {
				continue;
			}
			plans.push(piz::ChannelPlan {
				nx,
				ny,
				words_per_sample: if ptype == 1 { 1 } else { 2 },
				y_sampling: ys,
			});
		}
		for dy in 0..chunk_lines {
			let sy = y + dy as i32;
			for (ci, &(_, _, xs, ys)) in channels.iter().enumerate() {
				if i64::from(sy).rem_euclid(i64::from(ys)) != 0 {
					continue;
				}
				for sx in data_win.0..=data_win.2 {
					if i64::from(sx).rem_euclid(i64::from(xs)) == 0 {
						sample_fn(ci, sx, sy, &mut raw);
					}
				}
			}
		}
		let payload = compress_payload(comp, &raw, &plans, y, chunk_lines);
		if payload.len() < raw.len() {
			compressed_chunks += 1;
		}
		let offset = out.len() as u64;
		out[table_start + chunk_idx * 8..table_start + (chunk_idx + 1) * 8]
			.copy_from_slice(&offset.to_le_bytes());
		out.extend_from_slice(&y.to_le_bytes());
		out.extend_from_slice(&(payload.len() as i32).to_le_bytes());
		out.extend_from_slice(&payload);
	}
	(out, compressed_chunks)
}

/// Builds a single-part tiled `OpenEXR` file (`ONE_LEVEL` or `MIPMAP_LEVELS`).
fn build_tiled_exr(
	w: i32,
	h: i32,
	tile_w: u32,
	tile_h: u32,
	level_mode: u8,
	comp: u8,
	channels: &[(&str, i32, i32, i32)],
	mut sample_fn: impl FnMut(usize, i32, i32, &mut Vec<u8>),
) -> Vec<u8> {
	let mut out = Vec::new();
	out.extend_from_slice(&MAGIC);
	out.extend_from_slice(&(2u32 | FLAG_TILED).to_le_bytes());
	push_attr(&mut out, "channels", "chlist", &chlist_bytes(channels));
	push_attr(&mut out, "compression", "compression", &[comp]);
	push_attr(&mut out, "dataWindow", "box2i", &box2i_bytes(0, 0, w - 1, h - 1));
	push_attr(&mut out, "displayWindow", "box2i", &box2i_bytes(0, 0, w - 1, h - 1));
	push_attr(&mut out, "lineOrder", "lineOrder", &[0]);
	let mut tiledesc = [0u8; 9];
	tiledesc[0..4].copy_from_slice(&tile_w.to_le_bytes());
	tiledesc[4..8].copy_from_slice(&tile_h.to_le_bytes());
	tiledesc[8] = level_mode; // ROUND_DOWN
	push_attr(&mut out, "tiles", "tiledesc", &tiledesc);
	out.push(0);

	let levels = if level_mode == 1 {
		num_levels((w.max(h)) as usize, RoundingMode::Down)
	} else {
		1
	};
	let mut tile_coords = Vec::new();
	for l in 0..levels {
		let lw = level_size(w as usize, l, RoundingMode::Down);
		let lh = level_size(h as usize, l, RoundingMode::Down);
		let nx = lw.div_ceil(tile_w as usize);
		let ny = lh.div_ceil(tile_h as usize);
		for ty in 0..ny {
			for tx in 0..nx {
				tile_coords.push((tx, ty, l, lw, lh));
			}
		}
	}

	let table_start = out.len();
	out.resize(table_start + tile_coords.len() * 8, 0);

	for (idx, &(tx, ty, l, lw, lh)) in tile_coords.iter().enumerate() {
		let ox = tx * tile_w as usize;
		let oy = ty * tile_h as usize;
		let tw = (tile_w as usize).min(lw - ox);
		let th = (tile_h as usize).min(lh - oy);
		let mut raw = Vec::new();
		let plans: Vec<piz::ChannelPlan> = channels
			.iter()
			.map(|&(_, ptype, ..)| piz::ChannelPlan {
				nx:               tw,
				ny:               th,
				words_per_sample: if ptype == 1 { 1 } else { 2 },
				y_sampling:       1,
			})
			.collect();
		for dy in 0..th {
			for (ci, &(_, ptype, ..)) in channels.iter().enumerate() {
				for dx in 0..tw {
					if l == 0 {
						sample_fn(ci, (ox + dx) as i32, (oy + dy) as i32, &mut raw);
					} else {
						// Dummy zero bytes for higher mip levels.
						let sz = if ptype == 1 { 2 } else { 4 };
						raw.resize(raw.len() + sz, 0);
					}
				}
			}
		}
		let payload = compress_payload(comp, &raw, &plans, 0, th);
		let offset = out.len() as u64;
		out[table_start + idx * 8..table_start + (idx + 1) * 8]
			.copy_from_slice(&offset.to_le_bytes());
		out.extend_from_slice(&(tx as i32).to_le_bytes());
		out.extend_from_slice(&(ty as i32).to_le_bytes());
		out.extend_from_slice(&(l as i32).to_le_bytes());
		out.extend_from_slice(&(l as i32).to_le_bytes());
		out.extend_from_slice(&(payload.len() as i32).to_le_bytes());
		out.extend_from_slice(&payload);
	}
	out
}

#[test]
fn scanline_compressions_none_rle_zips_zip_piz() {
	// 20x35 image: spans multiple ZIP (16-line) and PIZ (32-line) blocks,
	// with odd height to exercise partial trailing blocks and odd wavelet rows.
	let (w, h) = (20i32, 35i32);
	let channels = [("B", 1, 1, 1), ("G", 1, 1, 1), ("R", 1, 1, 1)];
	// Banded pattern: compresses well under RLE, ZIPS, ZIP, and PIZ.
	let pixel_rgb = |x: i32, y: i32| -> [f32; 3] {
		if y < 17 {
			if x < 10 {
				[1.0, 0.0, 0.0]
			} else {
				[0.0, 0.5, 0.0]
			}
		} else if x < 10 {
			[0.0, 0.0, 1.0]
		} else {
			[1.0, 0.5, 0.25]
		}
	};

	let mut reference = None;
	for comp in [0u8, 1, 2, 3, 4] {
		let (bytes, compressed_chunks) = build_scanline_exr(
			(0, 0, w - 1, h - 1),
			(0, 0, w - 1, h - 1),
			comp,
			&channels,
			|ci, x, y, out| {
				let [r, g, b] = pixel_rgb(x, y);
				let val = match ci {
					0 => b,
					1 => g,
					_ => r,
				};
				out.extend_from_slice(&f32_to_half(val).to_le_bytes());
			},
		);
		if comp != 0 {
			assert!(
				compressed_chunks > 0,
				"compression {comp} should exercise decompressor, not raw fallback"
			);
		}
		assert_eq!(Format::sniff(&bytes), Some(Format::Exr));
		let meta = read_info(&bytes).unwrap();
		assert_eq!((meta.format, meta.width, meta.height), (Format::Exr, 20, 35));
		assert_eq!((meta.depth, meta.color), (16, ColorType::Rgb));

		let bitmap = decode(Format::Exr, &bytes, Limits::NONE).unwrap();
		assert_eq!((bitmap.width, bitmap.height), (20, 35));
		assert_eq!(bitmap.pixel(0, 0), Rgba8([255, 0, 0, 255]));
		assert_eq!(bitmap.pixel(15, 0), Rgba8([0, 188, 0, 255]));
		assert_eq!(bitmap.pixel(0, 20), Rgba8([0, 0, 255, 255]));
		assert_eq!(bitmap.pixel(15, 34), Rgba8([255, 188, 137, 255]));

		if let Some(ref expected) = reference {
			assert_eq!(&bitmap.pixels, expected, "compression {comp} differs from NONE");
		} else {
			reference = Some(bitmap.pixels);
		}
	}
}

#[test]
fn piz_scanlines_preserve_channels_across_unsampled_blocks() {
	// With 2x48 sampling, B and G have rows at y=0 and y=48, but none in the
	// final block (y=64..95). The same pattern is representable at full
	// resolution.
	let window = (0, 0, 31, 95);
	for (xs, ys) in [(2, 48), (1, 1)] {
		let channels = [("A", 1, 1, 1), ("B", 2, xs, ys), ("G", 0, xs, ys), ("R", 2, 1, 1)];
		let (bytes, compressed_chunks) =
			build_scanline_exr(window, window, 4, &channels, |ci, x, y, out| match ci {
				0 => out.extend_from_slice(&f32_to_half(0.5).to_le_bytes()),
				1 => out.extend_from_slice(&((x / 2 % 2) as f32).to_le_bytes()),
				2 => {
					let green: u32 = if y < 48 { 0x4000_0000 } else { 0x8000_0000 };
					out.extend_from_slice(&green.to_le_bytes());
				},
				_ => out.extend_from_slice(&((y % 2) as f32).to_le_bytes()),
			});
		assert_eq!(compressed_chunks, 3, "all blocks must exercise PIZ, not raw fallback");
		let meta = read_info(&bytes).unwrap();
		assert_eq!((meta.depth, meta.color), (32, ColorType::Rgba));
		let bitmap = decode(Format::Exr, &bytes, Limits::NONE).unwrap();
		assert_eq!((bitmap.width, bitmap.height), (32, 96));
		for y in 0..96 {
			let r = if y % 2 == 0 { 0 } else { 255 };
			let g = if y < 48 { 137 } else { 188 };
			for x in 0..32 {
				let b = if x % 4 < 2 { 0 } else { 255 };
				assert_eq!(bitmap.pixel(x, y), Rgba8([r, g, b, 128]), "{xs}x{ys} at ({x}, {y})");
			}
		}
	}
}

#[test]
fn tiled_exr_level_zero_and_mipmaps() {
	// 10x7 image with 4x4 tiles: right column is 2px wide, bottom row is 3px
	// tall.
	let channels = [("A", 1, 1, 1), ("B", 1, 1, 1), ("G", 1, 1, 1), ("R", 1, 1, 1)];
	for (level_mode, comp) in [(0u8, 0u8), (0, 3), (1, 4)] {
		let bytes = build_tiled_exr(10, 7, 4, 4, level_mode, comp, &channels, |ci, x, y, out| {
			let val = match ci {
				0 => 0.5, // A
				1 => {
					if x >= 4 && y >= 4 {
						1.0
					} else {
						0.0
					}
				}, // B
				2 => {
					if y < 4 {
						0.5
					} else {
						0.0
					}
				}, // G
				_ => {
					if x < 4 {
						1.0
					} else {
						0.0
					}
				}, // R
			};
			out.extend_from_slice(&f32_to_half(val).to_le_bytes());
		});
		let meta = read_info(&bytes).unwrap();
		assert_eq!((meta.width, meta.height, meta.color), (10, 7, ColorType::Rgba));
		let bitmap = decode(Format::Exr, &bytes, Limits::NONE).unwrap();
		assert_eq!((bitmap.width, bitmap.height), (10, 7));
		assert_eq!(bitmap.pixel(0, 0), Rgba8([255, 188, 0, 128]));
		assert_eq!(bitmap.pixel(9, 0), Rgba8([0, 188, 0, 128]));
		assert_eq!(bitmap.pixel(0, 6), Rgba8([255, 0, 0, 128]));
		assert_eq!(bitmap.pixel(9, 6), Rgba8([0, 0, 255, 128]));
	}
}

#[test]
fn channel_types_half_float_uint_and_layouts_rgb_rgba_y() {
	// FLOAT RGBA
	let (bytes, _) = build_scanline_exr(
		(0, 0, 1, 0),
		(0, 0, 1, 0),
		0,
		&[("A", 2, 1, 1), ("B", 2, 1, 1), ("G", 2, 1, 1), ("R", 2, 1, 1)],
		|ci, x, _, out| {
			let px: [f32; 4] = if x == 0 {
				[0.5, 0.0, 0.5, 1.0] // A, B, G, R
			} else {
				[1.0, 1.0, 0.0, 0.0]
			};
			out.extend_from_slice(&px[ci].to_le_bytes());
		},
	);
	let meta = read_info(&bytes).unwrap();
	assert_eq!((meta.depth, meta.color), (32, ColorType::Rgba));
	let bitmap = decode(Format::Exr, &bytes, Limits::NONE).unwrap();
	assert_eq!(bitmap.pixels, [Rgba8([255, 188, 0, 128]), Rgba8([0, 0, 255, 255])]);

	// UINT RGB (normalized 0..=u32::MAX -> 0.0..=1.0)
	let (bytes, _) = build_scanline_exr(
		(0, 0, 1, 0),
		(0, 0, 1, 0),
		0,
		&[("B", 0, 1, 1), ("G", 0, 1, 1), ("R", 0, 1, 1)],
		|ci, x, _, out| {
			let val: u32 = match (x, ci) {
				(0, 2) => u32::MAX,     // R = 1.0
				(1, 1) => u32::MAX / 2, // G ≈ 0.5
				_ => 0,
			};
			out.extend_from_slice(&val.to_le_bytes());
		},
	);
	let meta = read_info(&bytes).unwrap();
	assert_eq!((meta.depth, meta.color), (32, ColorType::Rgb));
	let bitmap = decode(Format::Exr, &bytes, Limits::NONE).unwrap();
	assert_eq!(bitmap.pixels, [Rgba8([255, 0, 0, 255]), Rgba8([0, 188, 0, 255])]);

	// Single-channel Y (grayscale, HALF)
	let (bytes, _) =
		build_scanline_exr((0, 0, 1, 0), (0, 0, 1, 0), 0, &[("Y", 1, 1, 1)], |_, x, _, out| {
			let v = if x == 0 { 1.0 } else { 0.5 };
			out.extend_from_slice(&f32_to_half(v).to_le_bytes());
		});
	let meta = read_info(&bytes).unwrap();
	assert_eq!((meta.depth, meta.color), (16, ColorType::Gray));
	let bitmap = decode(Format::Exr, &bytes, Limits::NONE).unwrap();
	assert_eq!(bitmap.pixels, [Rgba8([255, 255, 255, 255]), Rgba8([188, 188, 188, 255])]);

	// Luminance/chroma Y + 2x2 subsampled RY/BY
	let (bytes, _) = build_scanline_exr(
		(0, 0, 3, 1),
		(0, 0, 3, 1),
		0,
		&[("BY", 2, 2, 2), ("RY", 2, 2, 2), ("Y", 2, 1, 1)],
		|ci, x, _, out| {
			// Left 2x2: pure red (Y=0.2126, RY=1/0.2126-1, BY=-1)
			// Right 2x2: neutral mid-gray (Y=0.5, RY=0, BY=0)
			let val: f32 = if x < 2 {
				match ci {
					0 => -1.0,
					1 => 1.0 / 0.2126 - 1.0,
					_ => 0.2126,
				}
			} else {
				match ci {
					0 | 1 => 0.0,
					_ => 0.5,
				}
			};
			out.extend_from_slice(&val.to_le_bytes());
		},
	);
	let bitmap = decode(Format::Exr, &bytes, Limits::NONE).unwrap();
	assert_eq!(bitmap.pixel(0, 0), Rgba8([255, 0, 0, 255]));
	assert_eq!(bitmap.pixel(1, 1), Rgba8([255, 0, 0, 255]));
	assert_eq!(bitmap.pixel(2, 0), Rgba8([188, 188, 188, 255]));
	assert_eq!(bitmap.pixel(3, 1), Rgba8([188, 188, 188, 255]));
}

#[test]
fn piz_wavelet_roundtrip_w14_and_w16() {
	// Odd dimensions (5x7) and stride 2 (for 32-bit float/uint channels).
	let (nx, ny) = (5usize, 7usize);
	for max_val in [1000u16, 40_000u16] {
		let orig: Vec<u16> = (0..nx * ny * 2)
			.map(|i| ((i as u32 * 997 + 13) % u32::from(max_val + 1)) as u16)
			.collect();
		let mut work = orig.clone();
		for j in 0..2 {
			wav2_encode(&mut work[j..], nx, 2, ny, nx * 2, max_val);
		}
		for j in 0..2 {
			piz::wav2_decode(&mut work[j..], nx, 2, ny, nx * 2, max_val);
		}
		assert_eq!(work, orig, "wav2 roundtrip failed for max_val={max_val}");
	}
}

#[test]
fn multipart_reads_first_part_and_hdr_tonemaps() {
	let mut out = Vec::new();
	out.extend_from_slice(&MAGIC);
	out.extend_from_slice(&(2u32 | FLAG_MULTIPART).to_le_bytes());
	// Part 0 header: 2x1 FLOAT Y with bright highlight (4.0) and mid-tone (0.25)
	push_attr(&mut out, "channels", "chlist", &chlist_bytes(&[("Y", 2, 1, 1)]));
	push_attr(&mut out, "compression", "compression", &[0]);
	push_attr(&mut out, "dataWindow", "box2i", &box2i_bytes(0, 0, 1, 0));
	push_attr(&mut out, "displayWindow", "box2i", &box2i_bytes(0, 0, 1, 0));
	push_attr(&mut out, "lineOrder", "lineOrder", &[0]);
	push_attr(&mut out, "type", "string", b"scanlineimage");
	push_attr(&mut out, "chunkCount", "int", &1i32.to_le_bytes());
	out.push(0); // end of part 0 header
	// Part 1 header (skipped)
	push_attr(&mut out, "name", "string", b"second");
	push_attr(&mut out, "type", "string", b"scanlineimage");
	out.push(0); // end of part 1 header
	out.push(0); // end of multipart headers

	// Part 0 offset table (1 chunk) + Part 1 offset table placeholder
	let chunk_offset = (out.len() + 8) as u64;
	out.extend_from_slice(&chunk_offset.to_le_bytes());
	// Multipart scanline chunk: part_number=0, y=0, size=8, two f32s
	out.extend_from_slice(&0i32.to_le_bytes());
	out.extend_from_slice(&0i32.to_le_bytes());
	out.extend_from_slice(&8i32.to_le_bytes());
	out.extend_from_slice(&4.0f32.to_le_bytes());
	out.extend_from_slice(&0.25f32.to_le_bytes());

	let bitmap = decode(Format::Exr, &out, Limits::NONE).unwrap();
	assert_eq!((bitmap.width, bitmap.height), (2, 1));
	assert_eq!(bitmap.pixel(0, 0), Rgba8([255, 255, 255, 255]));
	let mid = bitmap.pixel(1, 0).0[0];
	assert!(mid > 60 && mid < 137, "expected tone-mapped mid-tone, got {mid}");
}

#[test]
fn errors_limits_truncation_deep_and_wrong_magic() {
	// Wrong magic
	assert_eq!(Format::sniff(b"NOT_EXR!"), None);
	assert!(matches!(decode(Format::Exr, b"NOT_EXR!", Limits::NONE), Err(Error::Malformed(_))));

	// Deep flag rejected cleanly
	let mut deep = Vec::new();
	deep.extend_from_slice(&MAGIC);
	deep.extend_from_slice(&(2u32 | FLAG_DEEP).to_le_bytes());
	deep.push(0);
	assert!(matches!(decode(Format::Exr, &deep, Limits::NONE), Err(Error::Malformed(_))));

	// Zero / inverted dimensions (x_max < x_min)
	let mut zero = Vec::new();
	zero.extend_from_slice(&MAGIC);
	zero.extend_from_slice(&2u32.to_le_bytes());
	push_attr(&mut zero, "channels", "chlist", &chlist_bytes(&[("Y", 1, 1, 1)]));
	push_attr(&mut zero, "compression", "compression", &[0]);
	push_attr(&mut zero, "dataWindow", "box2i", &box2i_bytes(5, 0, 4, 0));
	push_attr(&mut zero, "displayWindow", "box2i", &box2i_bytes(0, 0, 0, 0));
	zero.push(0);
	assert!(matches!(decode(Format::Exr, &zero, Limits::NONE), Err(Error::Malformed(_))));

	// Header larger than Limits rejected BEFORE allocation
	let mut huge = Vec::new();
	huge.extend_from_slice(&MAGIC);
	huge.extend_from_slice(&2u32.to_le_bytes());
	push_attr(&mut huge, "channels", "chlist", &chlist_bytes(&[("Y", 1, 1, 1)]));
	push_attr(&mut huge, "compression", "compression", &[0]);
	push_attr(&mut huge, "dataWindow", "box2i", &box2i_bytes(0, 0, 99_999, 99_999));
	push_attr(&mut huge, "displayWindow", "box2i", &box2i_bytes(0, 0, 99_999, 99_999));
	huge.push(0);
	assert_eq!(decode(Format::Exr, &huge, Limits::EMBEDDED), Err(Error::TooLarge));

	// Limits checked against small valid image too
	let (valid, _) =
		build_scanline_exr((0, 0, 3, 2), (0, 0, 3, 2), 3, &[("R", 1, 1, 1)], |_, _, _, out| {
			out.extend_from_slice(&f32_to_half(1.0).to_le_bytes());
		});
	assert!(decode(Format::Exr, &valid, Limits { side: 4, pixels: 12 }).is_ok());
	assert_eq!(
		decode(Format::Exr, &valid, Limits { side: 3, ..Limits::NONE }),
		Err(Error::TooLarge)
	);
	assert_eq!(
		decode(Format::Exr, &valid, Limits { pixels: 11, ..Limits::NONE }),
		Err(Error::TooLarge)
	);

	// Truncated input: every prefix errors cleanly without panicking
	for cut in 0..valid.len() {
		assert!(decode(Format::Exr, &valid[..cut], Limits::NONE).is_err(), "cut {cut}");
	}
	let tiled = build_tiled_exr(4, 4, 2, 2, 0, 0, &[("Y", 1, 1, 1)], |_, _, _, out| {
		out.extend_from_slice(&f32_to_half(0.5).to_le_bytes());
	});
	for cut in 0..tiled.len() {
		assert!(decode(Format::Exr, &tiled[..cut], Limits::NONE).is_err(), "tiled cut {cut}");
	}
}
