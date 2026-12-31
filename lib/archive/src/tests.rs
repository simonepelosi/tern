//! Comprehensive unit tests covering every supported archive & compression
//! format, password-protected ZIP (`ZipCrypto` and `WinZip` AES), 7z (plain,
//! encrypted file, encrypted header), RAR4/RAR5 (stored, compressed, and
//! password-protected RAR5 file & header), zip-bomb [`Limits`], and
//! truncated/corrupt input handling.

use std::io::Write;

use aes::{
	Aes128, Aes256,
	cipher::{Array, BlockCipherEncrypt, KeyInit, KeyIvInit, StreamCipher},
};
use ctr::Ctr128LE;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use sha2::{Digest, Sha256};

use super::*;
use crate::{
	gzip::{crc32, crc32_byte},
	util::{crc16_arc, pbkdf2_hmac_sha1},
	zip::Builder as ZipBuilder,
};

// ──────────────────────────────────────────────────────────────────────────────
// Pure-Rust test fixture builders
// ──────────────────────────────────────────────────────────────────────────────

struct MsbBitWriter {
	out:  Vec<u8>,
	cur:  u8,
	bits: u8,
}

impl MsbBitWriter {
	const fn new() -> Self {
		Self { out: Vec::new(), cur: 0, bits: 0 }
	}

	fn write(&mut self, val: u64, count: usize) {
		for i in (0..count).rev() {
			let bit = ((val >> i) & 1) as u8;
			self.cur = (self.cur << 1) | bit;
			self.bits += 1;
			if self.bits == 8 {
				self.out.push(self.cur);
				self.cur = 0;
				self.bits = 0;
			}
		}
	}

	fn finish(mut self) -> Vec<u8> {
		if self.bits > 0 {
			self.out.push(self.cur << (8 - self.bits));
		}
		self.out
	}
}

fn pack_tar(files: &[(&str, &[u8])]) -> Vec<u8> {
	let mut builder = ::tar::Builder::new(Vec::new());
	for &(name, data) in files {
		let mut header = ::tar::Header::new_gnu();
		header.set_size(data.len() as u64);
		header.set_mode(0o644);
		header.set_mtime(1_700_000_000);
		header.set_cksum();
		builder.append_data(&mut header, name, data).unwrap();
	}
	builder.into_inner().unwrap()
}

fn pack_zstd(data: &[u8]) -> Vec<u8> {
	ruzstd::encoding::compress_to_vec(data, ruzstd::encoding::CompressionLevel::Fastest)
}

fn encode_xz_vint(mut val: u64, out: &mut Vec<u8>) {
	loop {
		let mut b = (val & 0x7f) as u8;
		val >>= 7;
		if val != 0 {
			b |= 0x80;
		}
		out.push(b);
		if val == 0 {
			break;
		}
	}
}

/// Encodes `data` into a spec-compliant XZ stream using LZMA2 uncompressed
/// chunks and CRC-32 check.
fn pack_xz(data: &[u8]) -> Vec<u8> {
	let mut out = Vec::new();
	// Stream header (12 bytes): magic + flags [0x00, 0x01 (CRC32)] + CRC32.
	out.extend_from_slice(&[0xfd, b'7', b'z', b'X', b'Z', 0x00, 0x00, 0x01]);
	out.extend_from_slice(&crc32(&[0x00, 0x01]).to_le_bytes());

	// Block header (12 bytes): encoded size = 2 ((2+1)*4=12), flags=0 (1
	// filter), filter LZMA2 (0x21), prop len 1, dict prop 0 (4 KiB), 3 pad
	// bytes, CRC32.
	let hdr_body = [2u8, 0x00, 0x21, 0x01, 0x00, 0x00, 0x00, 0x00];
	out.extend_from_slice(&hdr_body);
	out.extend_from_slice(&crc32(&hdr_body).to_le_bytes());

	// LZMA2 uncompressed chunks + 0x00 end marker.
	let mut comp = Vec::new();
	for (idx, chunk) in data.chunks(65_536).enumerate() {
		comp.push(if idx == 0 { 0x01 } else { 0x02 });
		let len_minus_1 = (chunk.len() - 1) as u16;
		comp.extend_from_slice(&len_minus_1.to_be_bytes());
		comp.extend_from_slice(chunk);
	}
	comp.push(0x00);
	let comp_len = comp.len();
	out.extend_from_slice(&comp);
	let pad = (4 - (comp_len % 4)) % 4;
	out.resize(out.len() + pad, 0);
	out.extend_from_slice(&crc32(data).to_le_bytes());

	let unpadded_size = (12 + comp_len + 4) as u64;
	let mut index = vec![0x00];
	encode_xz_vint(1, &mut index);
	encode_xz_vint(unpadded_size, &mut index);
	encode_xz_vint(data.len() as u64, &mut index);
	while !index.len().is_multiple_of(4) {
		index.push(0);
	}
	let index_crc = crc32(&index);
	index.extend_from_slice(&index_crc.to_le_bytes());
	out.extend_from_slice(&index);

	let backward_size = ((index.len() / 4) - 1) as u32;
	let mut footer_fields = Vec::with_capacity(6);
	footer_fields.extend_from_slice(&backward_size.to_le_bytes());
	footer_fields.extend_from_slice(&[0x00, 0x01]);
	out.extend_from_slice(&crc32(&footer_fields).to_le_bytes());
	out.extend_from_slice(&footer_fields);
	out.extend_from_slice(b"YZ");
	out
}

/// Encodes `data` (small test payload) into a valid single-block bzip2 stream.
fn pack_bzip2(data: &[u8]) -> Vec<u8> {
	let mut bw = MsbBitWriter::new();
	// Stream header: BZh1
	for &b in b"BZh1" {
		bw.write(u64::from(b), 8);
	}
	if data.is_empty() {
		bw.write(0x1772_4538_5090, 48);
		bw.write(0, 32);
		return bw.finish();
	}

	// Compute bzip2 MSB-first CRC-32 of original data.
	let rev_bytes: Vec<u8> = data.iter().map(|b| b.reverse_bits()).collect();
	let block_crc = crc32(&rev_bytes).reverse_bits();

	// RLE1 encoding (runs >= 4).
	let mut rle1 = Vec::new();
	let mut i = 0;
	while i < data.len() {
		let b = data[i];
		let mut run = 1;
		while i + run < data.len() && data[i + run] == b && run < 255 {
			run += 1;
		}
		if run >= 4 {
			rle1.extend_from_slice(&[b, b, b, b, (run - 4) as u8]);
		} else {
			for _ in 0..run {
				rle1.push(b);
			}
		}
		i += run;
	}

	// BWT via sorted rotation indices.
	let n = rle1.len();
	let mut order: Vec<usize> = (0..n).collect();
	order.sort_by(|&a, &b| {
		for k in 0..n {
			let ca = rle1[(a + k) % n];
			let cb = rle1[(b + k) % n];
			if ca != cb {
				return ca.cmp(&cb);
			}
		}
		a.cmp(&b)
	});
	let orig_ptr = order.iter().position(|&idx| idx == 0).unwrap() as u64;
	let bwt: Vec<u8> = order.iter().map(|&idx| rle1[(idx + n - 1) % n]).collect();

	// Symbol bitmap.
	let mut used = [false; 256];
	for &b in &bwt {
		used[usize::from(b)] = true;
	}
	let mut used_syms: Vec<u8> = Vec::new();
	for (sym, &present) in used.iter().enumerate() {
		if present {
			used_syms.push(sym as u8);
		}
	}

	// MTF + RLE2.
	let mut mtf = used_syms.clone();
	let mut tokens: Vec<usize> = Vec::new();
	let mut zero_run = 0usize;
	let flush_zeros = |zero_run: &mut usize, tokens: &mut Vec<usize>| {
		let mut z = *zero_run;
		while z > 0 {
			z -= 1;
			tokens.push(z & 1);
			z >>= 1;
		}
		*zero_run = 0;
	};
	for &b in &bwt {
		let pos = mtf.iter().position(|&x| x == b).unwrap();
		if pos == 0 {
			zero_run += 1;
		} else {
			flush_zeros(&mut zero_run, &mut tokens);
			mtf[..=pos].rotate_right(1);
			tokens.push(pos + 1);
		}
	}
	flush_zeros(&mut zero_run, &mut tokens);
	let eob = used_syms.len() + 1;
	tokens.push(eob);

	// Complete canonical Huffman lengths for alpha_size = used_syms.len() + 2.
	let alpha_size = used_syms.len() + 2;
	let k = (alpha_size - 1).bit_width() as u8;
	let short_count = (1usize << k) - alpha_size;
	let mut lengths = vec![k; alpha_size];
	for slot in &mut lengths[..short_count] {
		*slot = k - 1;
	}
	// Canonical ascending codes matching bzip2-rs.
	let mut codes = vec![0u32; alpha_size];
	let mut next_code = 0u32;
	for len in 1..=20u8 {
		for sym in 0..alpha_size {
			if lengths[sym] == len {
				codes[sym] = next_code;
				next_code += 1;
			}
		}
		next_code <<= 1;
	}

	// Block header.
	bw.write(0x3141_5926_5359, 48);
	bw.write(u64::from(block_crc), 32);
	bw.write(0, 1); // not randomised
	bw.write(orig_ptr, 24);

	let mut group_mask = [false; 16];
	for g in 0..16 {
		group_mask[g] = (0..16).any(|s| used[g * 16 + s]);
		bw.write(u64::from(group_mask[g]), 1);
	}
	for g in 0..16 {
		if group_mask[g] {
			for s in 0..16 {
				bw.write(u64::from(used[g * 16 + s]), 1);
			}
		}
	}

	// 2 identical Huffman groups; all selectors choose group 0 (unary `0`).
	let num_groups = 2u64;
	let selectors = tokens.len().div_ceil(50);
	bw.write(num_groups, 3);
	bw.write(selectors as u64, 15);
	for _ in 0..selectors {
		bw.write(0, 1);
	}
	for _ in 0..num_groups {
		let mut cur = lengths[0];
		bw.write(u64::from(cur), 5);
		for &target in &lengths {
			while cur < target {
				bw.write(0b10, 2);
				cur += 1;
			}
			while cur > target {
				bw.write(0b11, 2);
				cur -= 1;
			}
			bw.write(0, 1);
		}
	}
	for &tok in &tokens {
		bw.write(u64::from(codes[tok]), usize::from(lengths[tok]));
	}
	// Stream trailer.
	bw.write(0x1772_4538_5090, 48);
	bw.write(u64::from(block_crc), 32);
	bw.finish()
}

/// Encodes `data` into a valid Unix `compress` (`.Z`) 9-bit block-mode stream.
fn pack_compress_z(data: &[u8]) -> Vec<u8> {
	let mut out = vec![0x1f, 0x9d, 0x80 | 9]; // block mode, max_bits = 9
	let mut bit_buf = 0u32;
	let mut bit_count = 0u32;
	let mut codes_in_group = 0usize;
	let mut dict_head = 257usize;

	fn emit(
		bit_buf: &mut u32,
		bit_count: &mut u32,
		codes_in_group: &mut usize,
		code: u16,
		out: &mut Vec<u8>,
	) {
		*bit_buf |= u32::from(code) << *bit_count;
		*bit_count += 9;
		while *bit_count >= 8 {
			out.push((*bit_buf & 0xff) as u8);
			*bit_buf >>= 8;
			*bit_count -= 8;
		}
		*codes_in_group += 1;
	}

	for &b in data {
		if dict_head >= 512 {
			emit(&mut bit_buf, &mut bit_count, &mut codes_in_group, 256, &mut out); // CLEAR_CODE
			// Align to 9-byte code group boundary (8 codes = 72 bits = 9 bytes).
			let rem = codes_in_group % 8;
			if rem != 0 {
				let pad_bits = (8 - rem) * 9;
				for _ in 0..pad_bits {
					bit_count += 1;
					if bit_count == 8 {
						out.push((bit_buf & 0xff) as u8);
						bit_buf >>= 8;
						bit_count = 0;
					}
				}
			}
			codes_in_group = 0;
			dict_head = 257;
		}
		emit(&mut bit_buf, &mut bit_count, &mut codes_in_group, u16::from(b), &mut out);
		dict_head += 1;
	}
	if bit_count > 0 {
		out.push((bit_buf & 0xff) as u8);
	}
	out
}

/// Builds an ASAR archive with optional SHA-256 integrity hashes.
fn pack_asar(files: &[(&str, &[u8])]) -> Vec<u8> {
	let mut payload = Vec::new();
	let mut json = String::from(r#"{"files":{"#);
	for (i, &(name, data)) in files.iter().enumerate() {
		if i > 0 {
			json.push(',');
		}
		let digest = Sha256::digest(data);
		let mut hex = String::with_capacity(digest.len() * 2);
		for b in digest {
			let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{b:02x}"));
		}
		let off = payload.len();
		payload.extend_from_slice(data);
		let _ = std::fmt::Write::write_fmt(
			&mut json,
			format_args!(
				r#""{name}":{{"size":{},"offset":"{off}","integrity":{{"algorithm":"SHA256","hash":"{hex}","blockSize":4194304,"blocks":["{hex}"]}}}}"#,
				data.len()
			),
		);
	}
	json.push_str("}}");
	let json_bytes = json.as_bytes();
	let padded_json = (json_bytes.len() + 3) & !3;
	let inner_payload = 4 + padded_json;
	let header_size = 4 + inner_payload;

	let mut out = Vec::new();
	out.extend_from_slice(&4u32.to_le_bytes());
	out.extend_from_slice(&(header_size as u32).to_le_bytes());
	out.extend_from_slice(&(inner_payload as u32).to_le_bytes());
	out.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
	out.extend_from_slice(json_bytes);
	out.resize(16 + padded_json, 0);
	out.extend_from_slice(&payload);
	out
}

/// Builds a CPIO newc (`070701`) archive.
fn pack_cpio_newc(files: &[(&str, &[u8])]) -> Vec<u8> {
	let mut out = Vec::new();
	let write_entry = |out: &mut Vec<u8>, ino: u32, mode: u32, name: &str, data: &[u8]| {
		let name_len = name.len() + 1;
		let hdr = format!(
			"070701{ino:08x}{mode:08x}00000000000000000000000100000000{:\
			 08x}00000000000000000000000000000000{name_len:08x}00000000",
			data.len()
		);
		out.extend_from_slice(hdr.as_bytes());
		out.extend_from_slice(name.as_bytes());
		out.push(0);
		while !out.len().is_multiple_of(4) {
			out.push(0);
		}
		out.extend_from_slice(data);
		while !out.len().is_multiple_of(4) {
			out.push(0);
		}
	};
	for (i, &(name, data)) in files.iter().enumerate() {
		write_entry(&mut out, (i + 1) as u32, 0o100_644, name, data);
	}
	write_entry(&mut out, 0, 0, "TRAILER!!!", b"");
	out
}

/// Builds a minimal RPM v3 package wrapping a compressed CPIO payload.
fn pack_rpm(compressor: &str, compressed_cpio: &[u8]) -> Vec<u8> {
	let mut out = Vec::new();
	// 96-byte lead.
	let mut lead = [0u8; 96];
	lead[0..4].copy_from_slice(&[0xed, 0xab, 0xee, 0xdb]);
	lead[4] = 3; // major
	lead[78..80].copy_from_slice(&5u16.to_be_bytes()); // header signature type
	out.extend_from_slice(&lead);

	// Empty signature header (16 bytes intro, 0 entries, 0 data) -> already
	// 8-byte aligned.
	out.extend_from_slice(&0x8ead_e801u32.to_be_bytes());
	out.extend_from_slice(&[0; 4]);
	out.extend_from_slice(&0u32.to_be_bytes());
	out.extend_from_slice(&0u32.to_be_bytes());

	// Main header with PAYLOADFORMAT=cpio (1124) and PAYLOADCOMPRESSOR (1125).
	let mut store = Vec::new();
	let fmt_off = store.len() as u32;
	store.extend_from_slice(b"cpio\0");
	let comp_off = store.len() as u32;
	store.extend_from_slice(compressor.as_bytes());
	store.push(0);

	out.extend_from_slice(&0x8ead_e801u32.to_be_bytes());
	out.extend_from_slice(&[0; 4]);
	out.extend_from_slice(&2u32.to_be_bytes()); // 2 index entries
	out.extend_from_slice(&(store.len() as u32).to_be_bytes());
	// Tag 1124 (string type 6, count 1)
	out.extend_from_slice(&1124u32.to_be_bytes());
	out.extend_from_slice(&6u32.to_be_bytes());
	out.extend_from_slice(&fmt_off.to_be_bytes());
	out.extend_from_slice(&1u32.to_be_bytes());
	// Tag 1125 (string type 6, count 1)
	out.extend_from_slice(&1125u32.to_be_bytes());
	out.extend_from_slice(&6u32.to_be_bytes());
	out.extend_from_slice(&comp_off.to_be_bytes());
	out.extend_from_slice(&1u32.to_be_bytes());
	out.extend_from_slice(&store);

	out.extend_from_slice(compressed_cpio);
	out
}

/// Builds a Unix `ar` archive (supporting GNU `//` long names and short names).
fn pack_unix_ar(members: &[(&str, &[u8])]) -> Vec<u8> {
	let mut out = b"!<arch>\n".to_vec();
	for &(name, data) in members {
		let header = format!(
			"{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
			"1700000000",
			"0",
			"0",
			"100644",
			data.len()
		);
		assert_eq!(header.len(), 60);
		out.extend_from_slice(header.as_bytes());
		out.extend_from_slice(data);
		if !data.len().is_multiple_of(2) {
			out.push(b'\n');
		}
	}
	out
}

/// Builds an ISO 9660 image with a single root directory and files.
fn pack_iso(files: &[(&str, &[u8])]) -> Vec<u8> {
	const SECTOR: usize = 2048;
	let write_both16 = |buf: &mut [u8], off: usize, v: u16| {
		buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
		buf[off + 2..off + 4].copy_from_slice(&v.to_be_bytes());
	};
	let write_both32 = |buf: &mut [u8], off: usize, v: u32| {
		buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
		buf[off + 4..off + 8].copy_from_slice(&v.to_be_bytes());
	};
	let make_rec = |extent: u32, size: u32, flags: u8, id: &[u8]| -> Vec<u8> {
		let pad = usize::from(id.len().is_multiple_of(2));
		let len = 33 + id.len() + pad;
		let mut r = vec![0u8; len];
		r[0] = len as u8;
		write_both32(&mut r, 2, extent);
		write_both32(&mut r, 10, size);
		r[18..25].copy_from_slice(&[124, 1, 15, 12, 0, 0, 0]);
		r[25] = flags;
		write_both16(&mut r, 28, 1);
		r[32] = id.len() as u8;
		r[33..33 + id.len()].copy_from_slice(id);
		r
	};

	// Layout: sectors 0..16 system area, 16 PVD, 17 terminator, 18 root dir, 19+
	// files.
	let mut dir_sector = Vec::new();
	dir_sector.extend_from_slice(&make_rec(18, SECTOR as u32, 0x02, &[0]));
	dir_sector.extend_from_slice(&make_rec(18, SECTOR as u32, 0x02, &[1]));

	let mut next_sector = 19u32;
	let mut file_sectors: Vec<(u32, &[u8])> = Vec::new();
	for &(name, data) in files {
		let id = format!("{name};1");
		dir_sector.extend_from_slice(&make_rec(next_sector, data.len() as u32, 0x00, id.as_bytes()));
		let count = data.len().div_ceil(SECTOR).max(1) as u32;
		file_sectors.push((next_sector, data));
		next_sector += count;
	}
	dir_sector.resize(SECTOR, 0);

	let mut img = vec![0u8; (next_sector as usize) * SECTOR];
	// Sector 16: Primary Volume Descriptor.
	let pvd = &mut img[16 * SECTOR..17 * SECTOR];
	pvd[0] = 1;
	pvd[1..6].copy_from_slice(b"CD001");
	pvd[6] = 1;
	write_both32(pvd, 80, next_sector);
	write_both16(pvd, 120, 1);
	write_both16(pvd, 124, 1);
	write_both16(pvd, 128, SECTOR as u16);
	write_both32(pvd, 132, 0);
	let root_rec = make_rec(18, SECTOR as u32, 0x02, &[0]);
	pvd[156..156 + root_rec.len()].copy_from_slice(&root_rec);

	// Sector 17: Volume Descriptor Set Terminator.
	let term = &mut img[17 * SECTOR..18 * SECTOR];
	term[0] = 255;
	term[1..6].copy_from_slice(b"CD001");
	term[6] = 1;

	// Sector 18: Root directory.
	img[18 * SECTOR..19 * SECTOR].copy_from_slice(&dir_sector);

	// File extents.
	for (sector, data) in file_sectors {
		let start = (sector as usize) * SECTOR;
		img[start..start + data.len()].copy_from_slice(data);
	}
	img
}

/// Builds a level-0 stored (`-lh0-`) LZH archive.
fn pack_lzh_stored(files: &[(&str, &[u8])]) -> Vec<u8> {
	let mut out = Vec::new();
	for &(name, data) in files {
		let name_bytes = name.as_bytes();
		let mut body = Vec::new();
		body.extend_from_slice(b"-lh0-");
		body.extend_from_slice(&(data.len() as u32).to_le_bytes());
		body.extend_from_slice(&(data.len() as u32).to_le_bytes());
		body.extend_from_slice(&0x5821_0000u32.to_le_bytes()); // DOS time
		body.push(0x20); // attr
		body.push(0); // level 0
		body.push(name_bytes.len() as u8);
		body.extend_from_slice(name_bytes);
		body.extend_from_slice(&crc16_arc(data, 0).to_le_bytes());
		let sum: u8 = body.iter().fold(0u8, |a, &b| a.wrapping_add(b));
		out.push(body.len() as u8);
		out.push(sum);
		out.extend_from_slice(&body);
		out.extend_from_slice(data);
	}
	out.push(0);
	out
}

/// Builds a stored (method 0) ARJ archive.
fn pack_arj_stored(files: &[(&str, &[u8])]) -> Vec<u8> {
	let mut out = Vec::new();
	let push_block = |out: &mut Vec<u8>, body: &[u8]| {
		out.extend_from_slice(&[0x60, 0xea]);
		out.extend_from_slice(&(body.len() as u16).to_le_bytes());
		out.extend_from_slice(body);
		out.extend_from_slice(&crc32(body).to_le_bytes());
		out.extend_from_slice(&0u16.to_le_bytes()); // no extended headers
	};
	// Main header (type 2).
	let mut main = vec![0u8; 30];
	main[0] = 30;
	main[1] = 6;
	main[2] = 1;
	main[6] = 2;
	main.extend_from_slice(b"test.arj\0\0");
	push_block(&mut out, &main);

	for &(name, data) in files {
		let mut hdr = vec![0u8; 30];
		hdr[0] = 30;
		hdr[1] = 6;
		hdr[2] = 1;
		hdr[5] = 0; // stored
		hdr[6] = 0; // binary file
		hdr[12..16].copy_from_slice(&(data.len() as u32).to_le_bytes());
		hdr[16..20].copy_from_slice(&(data.len() as u32).to_le_bytes());
		hdr[20..24].copy_from_slice(&crc32(data).to_le_bytes());
		hdr.extend_from_slice(name.as_bytes());
		hdr.push(0);
		hdr.push(0); // empty comment
		push_block(&mut out, &hdr);
		out.extend_from_slice(data);
	}
	// End-of-archive marker (body size = 0).
	out.extend_from_slice(&[0x60, 0xea, 0x00, 0x00]);
	out
}

/// Encodes a RAR5 variable-length integer.
fn write_rar5_vint(mut val: u64, out: &mut Vec<u8>) {
	loop {
		let mut b = (val & 0x7f) as u8;
		val >>= 7;
		if val != 0 {
			b |= 0x80;
		}
		out.push(b);
		if val == 0 {
			break;
		}
	}
}

/// Frames a RAR5 header body with its CRC-32 and size.
fn frame_rar5_header(body: &[u8]) -> Vec<u8> {
	let mut sized = Vec::new();
	write_rar5_vint(body.len() as u64, &mut sized);
	sized.extend_from_slice(body);
	let mut out = Vec::with_capacity(4 + sized.len());
	out.extend_from_slice(&crc32(&sized).to_le_bytes());
	out.extend_from_slice(&sized);
	out
}

/// Builds a RAR5 archive holding one symlink, `link` → `target`, whose header
/// declares `name_size` and `target_size` whatever the real lengths are.
fn pack_rar5_symlink(name_size: u64, target_size: u64) -> Vec<u8> {
	let mut rec = Vec::new();
	write_rar5_vint(5, &mut rec); // extra record type 5 = redirection
	write_rar5_vint(1, &mut rec); // Unix symlink
	write_rar5_vint(0, &mut rec); // flags
	write_rar5_vint(target_size, &mut rec);
	rec.extend_from_slice(b"target");
	let mut extra = Vec::new();
	write_rar5_vint(rec.len() as u64, &mut extra);
	extra.extend_from_slice(&rec);

	let mut file_hdr = Vec::new();
	write_rar5_vint(2, &mut file_hdr); // header type 2 = file
	write_rar5_vint(1, &mut file_hdr); // flags: extra area
	write_rar5_vint(extra.len() as u64, &mut file_hdr);
	for _ in 0..5 {
		write_rar5_vint(0, &mut file_hdr); // file flags, size, attributes, compression, host OS
	}
	write_rar5_vint(name_size, &mut file_hdr);
	file_hdr.extend_from_slice(b"link");
	file_hdr.extend_from_slice(&extra);

	let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
	out.extend_from_slice(&frame_rar5_header(&[1, 0, 0])); // main header
	out.extend_from_slice(&frame_rar5_header(&file_hdr));
	out
}

/// Builds a RAR4 stored archive.
fn pack_rar4_stored(files: &[(&str, &[u8])]) -> Vec<u8> {
	let mut out = vec![0x52, 0x61, 0x72, 0x21, 0x1a, 0x07, 0x00];
	let push_hdr = |out: &mut Vec<u8>, hdr_type: u8, flags: u16, body: &[u8]| {
		let size = (7 + body.len()) as u16;
		let mut raw = Vec::with_capacity(usize::from(size) - 2);
		raw.push(hdr_type);
		raw.extend_from_slice(&flags.to_le_bytes());
		raw.extend_from_slice(&size.to_le_bytes());
		raw.extend_from_slice(body);
		let crc = (crc32(&raw) & 0xffff) as u16;
		out.extend_from_slice(&crc.to_le_bytes());
		out.extend_from_slice(&raw);
	};
	// Main header (0x73) with 6 reserved zero bytes.
	push_hdr(&mut out, 0x73, 0, &[0; 6]);
	for &(name, data) in files {
		let mut body = Vec::new();
		body.extend_from_slice(&(data.len() as u32).to_le_bytes()); // packed (add_size)
		body.extend_from_slice(&(data.len() as u32).to_le_bytes()); // unpacked
		body.push(3); // Unix host OS
		body.extend_from_slice(&crc32(data).to_le_bytes());
		body.extend_from_slice(&0x5821_0000u32.to_le_bytes());
		body.push(29); // version
		body.push(0x30); // stored
		body.extend_from_slice(&(name.len() as u16).to_le_bytes());
		body.extend_from_slice(&0o100_644u32.to_le_bytes());
		body.extend_from_slice(name.as_bytes());
		push_hdr(&mut out, 0x74, 0x8000, &body);
		out.extend_from_slice(data);
	}
	push_hdr(&mut out, 0x7b, 0, &[]);
	out
}

/// Builds a RAR5 archive (optionally with AES-256-CBC encrypted file data or
/// encrypted headers!).
fn pack_rar5(name: &str, data: &[u8], password: Option<&str>, encrypt_headers: bool) -> Vec<u8> {
	let aes_cbc_enc = |key: &[u8; 32], iv: &[u8; 16], plain: &[u8]| -> Vec<u8> {
		let mut padded = plain.to_vec();
		let rem = padded.len() % 16;
		if rem != 0 || padded.is_empty() {
			padded.resize(padded.len() + (16 - rem), 0);
		}
		let cipher = Aes256::new(&Array::from(*key));
		let mut prev = *iv;
		for chunk in padded.as_chunks_mut::<16>().0 {
			for (b, p) in chunk.iter_mut().zip(prev.iter()) {
				*b ^= *p;
			}
			let mut block = Array::from(*chunk);
			cipher.encrypt_block(&mut block);
			chunk.copy_from_slice(&block);
			prev.copy_from_slice(&block);
		}
		padded
	};
	let derive =
		|pw: &str, salt: &[u8; 16], kdf_count: u8| -> ([u8; 32], [u8; 32], [u8; 8], [u8; 4]) {
			type HmacSha256 = Hmac<Sha256>;
			let iter = 1usize << kdf_count;
			let mut mac = HmacSha256::new_from_slice(pw.as_bytes()).unwrap();
			mac.update(salt);
			mac.update(&[0, 0, 0, 1]);
			let mut u = [0u8; 32];
			u.copy_from_slice(&mac.finalize().into_bytes());
			let mut t = u;
			let mut aes_key = [0u8; 32];
			let mut hash_key = [0u8; 32];
			if iter == 1 {
				aes_key = t;
			}
			for step in 1..(iter + 32) {
				let mut m = HmacSha256::new_from_slice(pw.as_bytes()).unwrap();
				m.update(&u);
				u.copy_from_slice(&m.finalize().into_bytes());
				for (a, b) in t.iter_mut().zip(u.iter()) {
					*a ^= *b;
				}
				if step + 1 == iter {
					aes_key = t;
				} else if step + 1 == iter + 16 {
					hash_key = t;
				}
			}
			let mut check = [0u8; 8];
			for (i, &b) in t.iter().enumerate() {
				check[i & 7] ^= b;
			}
			let digest = Sha256::digest(check);
			let csum: [u8; 4] = digest[..4].try_into().unwrap();
			(aes_key, hash_key, check, csum)
		};

	let mut out = vec![0x52, 0x61, 0x72, 0x21, 0x1a, 0x07, 0x01, 0x00];
	let hdr_salt = [0x11u8; 16];
	let kdf_count = 4u8; // 16 iterations (fast in tests)
	let mut hdr_key: Option<[u8; 32]> = None;

	if encrypt_headers {
		let pw = password.expect("password required for encrypted headers");
		let (aes_key, _, check, csum) = derive(pw, &hdr_salt, kdf_count);
		hdr_key = Some(aes_key);
		let mut enc_hdr = Vec::new();
		write_rar5_vint(4, &mut enc_hdr); // header type 4
		write_rar5_vint(0, &mut enc_hdr); // flags
		write_rar5_vint(0, &mut enc_hdr); // enc version 0
		write_rar5_vint(1, &mut enc_hdr); // enc flags: PswCheck present
		enc_hdr.push(kdf_count);
		enc_hdr.extend_from_slice(&hdr_salt);
		enc_hdr.extend_from_slice(&check);
		enc_hdr.extend_from_slice(&csum);
		out.extend_from_slice(&frame_rar5_header(&enc_hdr));
	}

	let push_block = |out: &mut Vec<u8>, body: &[u8], iv_seed: u8| {
		let framed = frame_rar5_header(body);
		if let Some(key) = &hdr_key {
			let iv = [iv_seed; 16];
			out.extend_from_slice(&iv);
			out.extend_from_slice(&aes_cbc_enc(key, &iv, &framed));
		} else {
			out.extend_from_slice(&framed);
		}
	};

	// Main archive header (type 1).
	let mut main = Vec::new();
	write_rar5_vint(1, &mut main);
	write_rar5_vint(0, &mut main);
	write_rar5_vint(0, &mut main);
	push_block(&mut out, &main, 0x22);

	// File payload (optionally AES-256-CBC encrypted).
	let mut extra = Vec::new();
	let (payload, file_crc) = if let Some(pw) = password {
		let salt = [0x33u8; 16];
		let iv = [0x44u8; 16];
		let (aes_key, hash_key, check, csum) = derive(pw, &salt, kdf_count);
		let enc_payload = aes_cbc_enc(&aes_key, &iv, data);
		// UseMac: XOR-fold HMAC-SHA256(hash_key, crc32(data).to_le_bytes()).
		let mut mac = <Hmac<Sha256>>::new_from_slice(&hash_key).unwrap();
		mac.update(&crc32(data).to_le_bytes());
		let mac_bytes = mac.finalize().into_bytes();
		let mut folded = [0u8; 4];
		for (i, &b) in mac_bytes.iter().enumerate() {
			folded[i & 3] ^= b;
		}
		let mut rec = Vec::new();
		write_rar5_vint(1, &mut rec); // extra record type 1 = encryption
		write_rar5_vint(0, &mut rec); // version 0
		write_rar5_vint(0x03, &mut rec); // flags: PswCheck | UseMac
		rec.push(kdf_count);
		rec.extend_from_slice(&salt);
		rec.extend_from_slice(&iv);
		rec.extend_from_slice(&check);
		rec.extend_from_slice(&csum);
		write_rar5_vint(rec.len() as u64, &mut extra);
		extra.extend_from_slice(&rec);
		(enc_payload, u32::from_le_bytes(folded))
	} else {
		(data.to_vec(), crc32(data))
	};

	// File header (type 2).
	let mut file_hdr = Vec::new();
	write_rar5_vint(2, &mut file_hdr);
	let hdr_flags = if extra.is_empty() { 2 } else { 3 }; // data | optional extra
	write_rar5_vint(hdr_flags, &mut file_hdr);
	if !extra.is_empty() {
		write_rar5_vint(extra.len() as u64, &mut file_hdr);
	}
	write_rar5_vint(payload.len() as u64, &mut file_hdr);
	write_rar5_vint(4, &mut file_hdr); // file_flags: CRC32 present
	write_rar5_vint(data.len() as u64, &mut file_hdr);
	write_rar5_vint(0o644, &mut file_hdr);
	file_hdr.extend_from_slice(&file_crc.to_le_bytes());
	write_rar5_vint(0, &mut file_hdr); // compression: v0, non-solid, method 0 (stored)
	write_rar5_vint(1, &mut file_hdr); // host OS Unix
	write_rar5_vint(name.len() as u64, &mut file_hdr);
	file_hdr.extend_from_slice(name.as_bytes());
	file_hdr.extend_from_slice(&extra);
	push_block(&mut out, &file_hdr, 0x55);
	out.extend_from_slice(&payload);

	// End of archive header (type 5).
	let mut end = Vec::new();
	write_rar5_vint(5, &mut end);
	write_rar5_vint(0, &mut end);
	write_rar5_vint(0, &mut end);
	push_block(&mut out, &end, 0x66);
	out
}

/// Builds a minimal 7z archive (COPY codec, optional AES-256-SHA256 file
/// encryption).
fn pack_7z_copy(name: &str, data: &[u8], password: Option<&str>) -> Vec<u8> {
	let write_7z_num = |v: u64, out: &mut Vec<u8>| {
		assert!(v < 128, "small test helper values");
		out.push(v as u8);
	};

	let (packed, aes_props) = if let Some(pw) = password {
		let pw_utf16: Vec<u8> = pw.encode_utf16().flat_map(u16::to_le_bytes).collect();
		let salt = [0x2au8; 4];
		let iv = [0x55u8; 16];
		let power = 4u8; // 16 rounds
		let mut sha = Sha256::new();
		let mut extra = [0u8; 8];
		for _ in 0..(1u64 << power) {
			sha.update(salt);
			sha.update(&pw_utf16);
			sha.update(extra);
			for b in &mut extra {
				*b = b.wrapping_add(1);
				if *b != 0 {
					break;
				}
			}
		}
		let mut key = [0u8; 32];
		key.copy_from_slice(&sha.finalize());
		let cipher = Aes256::new(&Array::from(key));
		let mut padded = data.to_vec();
		let rem = padded.len() % 16;
		if rem != 0 || padded.is_empty() {
			padded.resize(padded.len() + (16 - rem), 0);
		}
		let mut prev = iv;
		for chunk in padded.as_chunks_mut::<16>().0 {
			for (b, p) in chunk.iter_mut().zip(prev.iter()) {
				*b ^= *p;
			}
			let mut block = Array::from(*chunk);
			cipher.encrypt_block(&mut block);
			chunk.copy_from_slice(&block);
			prev.copy_from_slice(&block);
		}
		// Properties: b0 = power | 0x80 (has salt) | 0x40 (has iv), b1 =
		// ((salt-1)<<4)|(iv-1).
		let mut props = vec![power | 0xc0, ((salt.len() as u8 - 1) << 4) | (iv.len() as u8 - 1)];
		props.extend_from_slice(&salt);
		props.extend_from_slice(&iv);
		(padded, Some(props))
	} else {
		(data.to_vec(), None)
	};

	let mut hdr = Vec::new();
	hdr.push(0x01); // kHeader
	hdr.push(0x04); // kMainStreamsInfo
	// kPackInfo
	hdr.push(0x06);
	write_7z_num(0, &mut hdr); // pack_pos
	write_7z_num(1, &mut hdr); // num_pack_streams
	hdr.push(0x09); // kSize
	write_7z_num(packed.len() as u64, &mut hdr);
	hdr.push(0x00); // kEnd pack info
	// kUnpackInfo
	hdr.push(0x07);
	hdr.push(0x0b); // kFolder
	write_7z_num(1, &mut hdr); // 1 folder
	hdr.push(0x00); // external = 0
	write_7z_num(1, &mut hdr); // 1 coder
	if let Some(props) = &aes_props {
		hdr.push(0x20 | 4); // has_props | id_size=4
		hdr.extend_from_slice(&[0x06, 0xf1, 0x07, 0x01]);
		write_7z_num(props.len() as u64, &mut hdr);
		hdr.extend_from_slice(props);
	} else {
		hdr.push(1); // id_size=1, simple, no props
		hdr.push(0x00); // COPY
	}
	hdr.push(0x0c); // kCodersUnpackSize
	write_7z_num(data.len() as u64, &mut hdr);
	hdr.push(0x0a); // kCRC
	hdr.push(0x01); // all_defined
	hdr.extend_from_slice(&crc32(data).to_le_bytes());
	hdr.push(0x00); // kEnd unpack info
	// kSubStreamsInfo
	hdr.push(0x08);
	hdr.push(0x0d); // kNumUnpackStream
	write_7z_num(1, &mut hdr);
	hdr.push(0x00); // kEnd sub streams info
	hdr.push(0x00); // kEnd main streams info

	// kFilesInfo
	hdr.push(0x05);
	write_7z_num(1, &mut hdr); // 1 file
	hdr.push(0x11); // kName
	let utf16_name: Vec<u8> = name
		.encode_utf16()
		.chain(std::iter::once(0))
		.flat_map(u16::to_le_bytes)
		.collect();
	write_7z_num((1 + utf16_name.len()) as u64, &mut hdr);
	hdr.push(0x00); // external = 0
	hdr.extend_from_slice(&utf16_name);
	hdr.push(0x00); // kEnd files info
	hdr.push(0x00); // kEnd header

	let mut start_info = Vec::with_capacity(20);
	start_info.extend_from_slice(&(packed.len() as u64).to_le_bytes()); // next header offset
	start_info.extend_from_slice(&(hdr.len() as u64).to_le_bytes()); // next header size
	start_info.extend_from_slice(&crc32(&hdr).to_le_bytes());

	let mut out = Vec::new();
	out.extend_from_slice(&[b'7', b'z', 0xbc, 0xaf, 0x27, 0x1c, 0x00, 0x04]);
	out.extend_from_slice(&crc32(&start_info).to_le_bytes());
	out.extend_from_slice(&start_info);
	out.extend_from_slice(&packed);
	out.extend_from_slice(&hdr);
	out
}

/// Builds a `ZipCrypto`-encrypted stored ZIP archive.
fn pack_zip_zipcrypto(name: &str, data: &[u8], password: &str) -> Vec<u8> {
	let crc = crc32(data);
	let mut keys = [0x1234_5678u32, 0x2345_6789, 0x3456_7890];
	let update = |k: &mut [u32; 3], c: u8| {
		k[0] = crc32_byte(k[0], c);
		k[1] = k[1]
			.wrapping_add(k[0] & 0xff)
			.wrapping_mul(134_775_813)
			.wrapping_add(1);
		k[2] = crc32_byte(k[2], (k[1] >> 24) as u8);
	};
	let keystream = |k: &[u32; 3]| -> u8 {
		let t = (k[2] | 2) as u16;
		((u32::from(t) * u32::from(t ^ 1)) >> 8) as u8
	};
	for &b in password.as_bytes() {
		update(&mut keys, b);
	}
	let header = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, (crc >> 24) as u8];
	let mut payload = Vec::with_capacity(12 + data.len());
	for &plain in &header {
		let enc = plain ^ keystream(&keys);
		update(&mut keys, plain);
		payload.push(enc);
	}
	for &plain in data {
		let enc = plain ^ keystream(&keys);
		update(&mut keys, plain);
		payload.push(enc);
	}
	ZipBuilder::new()
		.raw_entry(name.as_bytes(), &payload, data.len() as u64, crc, 0, 1 | (1 << 11), &[])
		.finish(b"")
}

/// Builds a `WinZip` AES-128 AE-2 encrypted deflated ZIP archive.
fn pack_zip_winzip_aes128(name: &str, data: &[u8], password: &str) -> Vec<u8> {
	let deflated = miniz_oxide::deflate::compress_to_vec(data, 6);
	let salt = [0x42u8; 8];
	let mut derived = [0u8; 34];
	pbkdf2_hmac_sha1(password.as_bytes(), &salt, 1000, &mut derived);
	let enc_key: [u8; 16] = derived[0..16].try_into().unwrap();
	let mac_key = &derived[16..32];
	let pw_verify = &derived[32..34];

	let mut iv = [0u8; 16];
	iv[0] = 1;
	let mut ciphertext = deflated;
	let mut cipher = Ctr128LE::<Aes128>::new(&enc_key.into(), &iv.into());
	cipher.apply_keystream(&mut ciphertext);

	let mut mac = <Hmac<Sha1>>::new_from_slice(mac_key).unwrap();
	mac.update(&ciphertext);
	let tag = mac.finalize().into_bytes();

	let mut payload = Vec::new();
	payload.extend_from_slice(&salt);
	payload.extend_from_slice(pw_verify);
	payload.extend_from_slice(&ciphertext);
	payload.extend_from_slice(&tag[..10]);

	// Extra field 0x9901: len=7, AE-2 (2), "AE", strength=1 (AES-128), method=8
	// (Deflate).
	let extra = [0x01, 0x99, 7, 0, 2, 0, b'A', b'E', 1, 8, 0];
	ZipBuilder::new()
		.raw_entry(name.as_bytes(), &payload, data.len() as u64, 0, 99, 1 | (1 << 11), &extra)
		.finish(b"")
}

// ──────────────────────────────────────────────────────────────────────────────
// Format detection & path normalization tests
// ──────────────────────────────────────────────────────────────────────────────

#[test]
fn format_sniff_all_containers_and_wrappers() {
	assert_eq!(Format::sniff(b"PK\x03\x04rest"), Some(Format::Zip));
	assert_eq!(Format::sniff(b"PK\x05\x06empty"), Some(Format::Zip));
	assert_eq!(Format::sniff(b"PK\x07\x08spanned"), Some(Format::Zip));
	assert_eq!(Format::sniff(b"\x1f\x8b\x08\x00"), Some(Format::Gzip));
	assert_eq!(Format::sniff(b"BZh9rest"), Some(Format::Bzip2));
	assert_eq!(Format::sniff(b"\xfd7zXZ\x00rest"), Some(Format::Xz));
	assert_eq!(Format::sniff(b"\x28\xb5\x2f\xfdrest"), Some(Format::Zstd));
	assert_eq!(Format::sniff(b"\x1f\x9d\x90rest"), Some(Format::CompressZ));
	assert_eq!(Format::sniff(b"7z\xbc\xaf\x27\x1crest"), Some(Format::SevenZ));
	assert_eq!(Format::sniff(b"Rar!\x1a\x07\x00rest"), Some(Format::Rar));
	assert_eq!(Format::sniff(b"Rar!\x1a\x07\x01\x00rest"), Some(Format::Rar));
	assert_eq!(Format::sniff(b"!<arch>\nrest"), Some(Format::UnixAr));
	assert_eq!(Format::sniff(&pack_tar(&[("a.txt", b"hi")])), Some(Format::Tar));
	assert_eq!(Format::sniff(&pack_iso(&[("A.TXT", b"hi")])), Some(Format::Iso));
	assert_eq!(Format::sniff(&pack_asar(&[("a.txt", b"hi")])), Some(Format::Asar));
	assert_eq!(Format::sniff(&pack_cpio_newc(&[("a.txt", b"hi")])), Some(Format::Cpio));
	assert_eq!(Format::sniff(&pack_lzh_stored(&[("a.txt", b"hi")])), Some(Format::Lzh));
	assert_eq!(Format::sniff(&pack_arj_stored(&[("a.txt", b"hi")])), Some(Format::Arj));
	assert_eq!(Format::sniff(&pack_xar("<xar><toc/></xar>", b"")), Some(Format::Xar));
	let mut bom_head = [0u8; 32];
	bom_head[..8].copy_from_slice(b"BOMStore");
	bom_head[8..12].copy_from_slice(&1u32.to_be_bytes());
	assert_eq!(Format::sniff(&bom_head), Some(Format::Car));
	assert_eq!(Format::sniff(b"plain text"), None);
	assert_eq!(Format::sniff(b""), None);
}

#[test]
fn format_from_name_longest_suffix_wins() {
	assert_eq!(Format::from_name("archive.tar.gz"), Some(Format::TarGz));
	assert_eq!(Format::from_name("archive.tgz"), Some(Format::TarGz));
	assert_eq!(Format::from_name("pkg.crate"), Some(Format::TarGz));
	assert_eq!(Format::from_name("archive.tar.bz2"), Some(Format::TarBz2));
	assert_eq!(Format::from_name("archive.tbz2"), Some(Format::TarBz2));
	assert_eq!(Format::from_name("archive.tbz"), Some(Format::TarBz2));
	assert_eq!(Format::from_name("archive.tar.xz"), Some(Format::TarXz));
	assert_eq!(Format::from_name("archive.txz"), Some(Format::TarXz));
	assert_eq!(Format::from_name("archive.tar.zst"), Some(Format::TarZst));
	assert_eq!(Format::from_name("archive.tzst"), Some(Format::TarZst));
	assert_eq!(Format::from_name("archive.tar.Z"), Some(Format::TarZ));
	assert_eq!(Format::from_name("file.gz"), Some(Format::Gzip));
	assert_eq!(Format::from_name("file.bz2"), Some(Format::Bzip2));
	assert_eq!(Format::from_name("file.xz"), Some(Format::Xz));
	assert_eq!(Format::from_name("file.zst"), Some(Format::Zstd));
	assert_eq!(Format::from_name("file.Z"), Some(Format::CompressZ));
	assert_eq!(Format::from_name("file.lzma"), Some(Format::Lzma));
	assert_eq!(Format::from_name("comic.cbr"), Some(Format::Rar));
	assert_eq!(Format::from_name("comic.cbz"), Some(Format::Zip));
	assert_eq!(Format::from_name("disk.iso"), Some(Format::Iso));
	assert_eq!(Format::from_name("app.asar"), Some(Format::Asar));
	assert_eq!(Format::from_name("pkg.7z"), Some(Format::SevenZ));
	assert_eq!(Format::from_name("setup.cab"), Some(Format::Cab));
	assert_eq!(Format::from_name("initrd.cpio"), Some(Format::Cpio));
	assert_eq!(Format::from_name("pkg.rpm"), Some(Format::Rpm));
	assert_eq!(Format::from_name("libfoo.a"), Some(Format::UnixAr));
	assert_eq!(Format::from_name("pkg.deb"), Some(Format::Deb));
	assert_eq!(Format::from_name("old.lha"), Some(Format::Lzh));
	assert_eq!(Format::from_name("old.arj"), Some(Format::Arj));
	assert_eq!(Format::from_name("installer.pkg"), Some(Format::Xar));
	assert_eq!(Format::from_name("bundle.xar"), Some(Format::Xar));
	assert_eq!(Format::from_name("Assets.car"), Some(Format::Car));
	assert_eq!(Format::from_name("android.aar"), Some(Format::Zip));
	assert_eq!(Format::from_name("python.egg"), Some(Format::Zip));
	assert_eq!(Format::from_name("earth.kmz"), Some(Format::Zip));
	assert_eq!(Format::from_name("archive.tar"), Some(Format::Tar));
	assert_eq!(Format::from_name("dir/a"), None);
	assert_eq!(Format::from_name("readme.md"), None);
	assert_eq!(Format::from_name(""), None);
	assert_eq!(Format::from_name("."), None);
}

#[test]
fn normalize_paths() {
	assert_eq!(normalize_path("./dir\\x.png"), "dir/x.png");
	assert_eq!(normalize_path("/word/document.xml"), "word/document.xml");
	assert_eq!(normalize_path("a/b/../c/./d.txt"), "a/c/d.txt");
	assert_eq!(normalize_path("abkit/../../evil"), "../evil");
	assert_eq!(normalize_path("///a//b/"), "a/b");
	assert_eq!(normalize_path("  "), "");
}

// ──────────────────────────────────────────────────────────────────────────────
// ZIP + ZipCrypto + WinZip AES + limits
// ──────────────────────────────────────────────────────────────────────────────

#[test]
fn archive_zip_lists_entries_finds_and_reads() {
	let repeated = b"hello world! ".repeat(64);
	let bytes = ZipBuilder::new()
		.stored("dir/", b"")
		.stored("dir/first.txt", b"stored payload")
		.deflated("dir/second.txt", &repeated)
		.finish(b"");
	let archive = Archive::open_zip(&bytes, Limits::DEFAULT).unwrap();
	assert_eq!(archive.format(), Format::Zip);
	assert!(!archive.needs_password());
	assert_eq!(archive.entries().len(), 3);

	let first = archive.first().unwrap();
	assert_eq!(first.path, "dir/first.txt");
	assert!(matches!(
		archive.read_entry(first, Limits::DEFAULT).unwrap(),
		Cow::Borrowed(b"stored payload")
	));
	assert_eq!(
		archive
			.read("/DIR/SECOND.TXT", Limits::DEFAULT)
			.unwrap()
			.as_ref(),
		&repeated
	);
	assert!(matches!(archive.read("missing.txt", Limits::DEFAULT), Err(Error::NotFound(_))));
}

#[test]
fn archive_zip_zipcrypto_and_winzip_aes_passwords() {
	let secret = b"top secret zip payload ".repeat(16);

	// Traditional PKWARE ZipCrypto.
	let zc_bytes = pack_zip_zipcrypto("secret.txt", &secret, "hunter2");
	let zc = Archive::open(&zc_bytes, Format::Zip, Limits::DEFAULT).unwrap();
	assert!(zc.needs_password());
	assert!(matches!(zc.read("secret.txt", Limits::DEFAULT), Err(Error::PasswordRequired)));
	assert!(matches!(
		zc.read_with_password("secret.txt", Limits::DEFAULT, Some("wrong")),
		Err(Error::WrongPassword)
	));
	assert_eq!(
		zc.read_with_password("secret.txt", Limits::DEFAULT, Some("hunter2"))
			.unwrap()
			.as_ref(),
		&secret
	);

	// WinZip AES-128 AE-2 + Deflate.
	let aes_bytes = pack_zip_winzip_aes128("aes.txt", &secret, "correct-horse");
	let aes_ar =
		Archive::open_with_password(&aes_bytes, Format::Zip, Limits::DEFAULT, Some("correct-horse"))
			.unwrap();
	assert!(aes_ar.needs_password());
	assert_eq!(aes_ar.entries()[0].method, Method::Deflate);
	assert_eq!(aes_ar.read("aes.txt", Limits::DEFAULT).unwrap().as_ref(), &secret);
	assert!(matches!(
		aes_ar.read_with_password("aes.txt", Limits::DEFAULT, Some("bad")),
		Err(Error::WrongPassword)
	));
	let aes_no_pw = Archive::open(&aes_bytes, Format::Zip, Limits::DEFAULT).unwrap();
	assert!(matches!(aes_no_pw.read("aes.txt", Limits::DEFAULT), Err(Error::PasswordRequired)));
}

#[test]
fn archive_zip_enforces_limits_and_reports_errors() {
	let bomb = b"0".repeat(16_384);
	let bytes = ZipBuilder::new()
		.deflated("a.bin", &bomb)
		.stored("b.bin", b"ok")
		.finish(b"");

	assert!(matches!(
		Archive::open_zip(&bytes, Limits { max_entries: 1, ..Limits::DEFAULT }),
		Err(Error::TooLarge(_))
	));
	assert!(matches!(
		Archive::open_zip(&bytes, Limits { max_total_size: 4096, ..Limits::DEFAULT }),
		Err(Error::TooLarge(_))
	));
	let archive = Archive::open_zip(&bytes, Limits::DEFAULT).unwrap();
	assert!(matches!(
		archive.read("a.bin", Limits { max_entry_size: 1024, ..Limits::DEFAULT }),
		Err(Error::TooLarge(_))
	));
	assert!(matches!(
		archive.read("a.bin", Limits { max_ratio: 10, ..Limits::DEFAULT }),
		Err(Error::TooLarge(_))
	));
	assert!(matches!(
		Archive::open_zip(&bytes[..bytes.len() / 2], Limits::DEFAULT),
		Err(Error::Malformed(_))
	));
}

// ──────────────────────────────────────────────────────────────────────────────
// TAR, compressed TARs, and single-stream compressors
// ──────────────────────────────────────────────────────────────────────────────

#[test]
fn tar_and_all_compressed_tar_variants() {
	let raw_tar =
		pack_tar(&[("hello.txt", b"hello from tar"), ("sub/nested.txt", b"nested content")]);

	// Plain tar.
	let ar = Archive::open(&raw_tar, Format::Tar, Limits::DEFAULT).unwrap();
	assert_eq!(ar.entries().len(), 2);
	assert!(matches!(
		ar.read("hello.txt", Limits::DEFAULT).unwrap(),
		Cow::Borrowed(b"hello from tar")
	));
	assert_eq!(ar.read("sub/nested.txt", Limits::DEFAULT).unwrap().as_ref(), b"nested content");

	// tar.gz (and auto-detect tar when opened as Format::Gzip!)
	let tgz = gzip::tests::pack(&raw_tar, None);
	for fmt in [Format::TarGz, Format::Gzip] {
		let ar = Archive::open(&tgz, fmt, Limits::DEFAULT).unwrap();
		assert_eq!(ar.entries().len(), 2);
		assert_eq!(ar.read("hello.txt", Limits::DEFAULT).unwrap().as_ref(), b"hello from tar");
	}

	// tar.bz2 (and auto-detect as Format::Bzip2)
	let tbz2 = pack_bzip2(&raw_tar);
	for fmt in [Format::TarBz2, Format::Bzip2] {
		let ar = Archive::open(&tbz2, fmt, Limits::DEFAULT).unwrap();
		assert_eq!(ar.read("hello.txt", Limits::DEFAULT).unwrap().as_ref(), b"hello from tar");
	}

	// tar.xz (and auto-detect as Format::Xz)
	let txz = pack_xz(&raw_tar);
	for fmt in [Format::TarXz, Format::Xz] {
		let ar = Archive::open(&txz, fmt, Limits::DEFAULT).unwrap();
		assert_eq!(ar.read("sub/nested.txt", Limits::DEFAULT).unwrap().as_ref(), b"nested content");
	}

	// tar.zst (and auto-detect as Format::Zstd)
	let tzst = pack_zstd(&raw_tar);
	for fmt in [Format::TarZst, Format::Zstd] {
		let ar = Archive::open(&tzst, fmt, Limits::DEFAULT).unwrap();
		assert_eq!(ar.read("hello.txt", Limits::DEFAULT).unwrap().as_ref(), b"hello from tar");
	}

	// tar.Z (and auto-detect as Format::CompressZ)
	let tz = pack_compress_z(&raw_tar);
	for fmt in [Format::TarZ, Format::CompressZ] {
		let ar = Archive::open(&tz, fmt, Limits::DEFAULT).unwrap();
		assert_eq!(ar.read("sub/nested.txt", Limits::DEFAULT).unwrap().as_ref(), b"nested content");
	}
}

/// One tar block group: a header of `kind` named `name`, plus its payload.
fn append_tar_entry(
	builder: &mut ::tar::Builder<Vec<u8>>,
	kind: ::tar::EntryType,
	name: &str,
	data: &[u8],
) {
	let mut header = ::tar::Header::new_ustar();
	header.set_entry_type(kind);
	header.set_path(name).unwrap();
	header.set_size(data.len() as u64);
	header.set_cksum();
	builder.append(&header, data).unwrap();
}

/// Encodes PAX `<len> <key>=<value>\n` records, where `len` counts itself.
fn pax_records(records: &[(&str, &str)]) -> Vec<u8> {
	let mut out = Vec::new();
	for (key, value) in records {
		let rest = key.len() + value.len() + 3;
		let mut len = rest + 1;
		while len != rest + len.to_string().len() {
			len = rest + len.to_string().len();
		}
		writeln!(out, "{len} {key}={value}").unwrap();
	}
	out
}

#[test]
fn tar_global_pax_names_apply_until_overridden() {
	use ::tar::EntryType;

	let mut builder = ::tar::Builder::new(Vec::new());
	let global = pax_records(&[("path", "shared/name"), ("linkpath", "target"), ("mtime", "7")]);
	append_tar_entry(&mut builder, EntryType::XGlobalHeader, "g", &global);
	append_tar_entry(&mut builder, EntryType::Regular, "own", b"one");
	let local = pax_records(&[("path", "local"), ("mtime", "9")]);
	append_tar_entry(&mut builder, EntryType::XHeader, "x", &local);
	append_tar_entry(&mut builder, EntryType::Symlink, "own", b"");
	append_tar_entry(&mut builder, EntryType::XHeader, "x", &pax_records(&[("mtime", "11")]));
	append_tar_entry(&mut builder, EntryType::Regular, "own", b"");
	let raw = builder.into_inner().unwrap();

	let ar = Archive::open(&raw, Format::Tar, Limits::DEFAULT).unwrap();
	let seen: Vec<_> = ar
		.entries()
		.iter()
		.map(|e| (e.path.as_str(), e.link_target.as_deref(), e.modified))
		.collect();
	assert_eq!(seen, [
		("shared/name", None, Some(7)),
		("local", Some("target"), Some(9)),
		("shared/name", None, Some(11)),
	]);
	assert_eq!(ar.read("shared/name", Limits::DEFAULT).unwrap().as_ref(), b"one");
}

#[test]
fn tar_global_pax_names_are_bounded_across_entries() {
	use ::tar::EntryType;

	let long = "a".repeat(250_000);
	let blank = "/".repeat(250_000);
	// (global key, its value, type of the zero-byte entries repeating it)
	for (key, value, kind) in [
		("path", &long, EntryType::Regular),
		("linkpath", &long, EntryType::Symlink),
		("linkpath", &long, EntryType::Link),
		// Normalizes to nothing, so no entry is listed, but still costs work.
		("path", &blank, EntryType::Regular),
	] {
		let mut builder = ::tar::Builder::new(Vec::new());
		append_tar_entry(&mut builder, EntryType::XGlobalHeader, "g", &pax_records(&[(key, value)]));
		for _ in 0..400 {
			append_tar_entry(&mut builder, kind, "own", b"");
		}
		let raw = builder.into_inner().unwrap();
		let tgz = gzip::tests::pack(&raw, None);
		for (bytes, format) in [(&raw, Format::Tar), (&tgz, Format::TarGz)] {
			assert!(
				matches!(Archive::open(bytes, format, Limits::DEFAULT), Err(Error::TooLarge(_))),
				"{key} on {kind:?} as {format:?}"
			);
		}
	}
}

#[test]
fn tar_with_many_long_names_of_its_own_opens() {
	// 20 MB of names, more than entries may inherit from a global header.
	let dir = "long-directory-name/".repeat(500);
	let names: Vec<_> = (0..2_000).map(|i| format!("{dir}{i}")).collect();
	let files: Vec<_> = names.iter().map(|name| (name.as_str(), &b""[..])).collect();

	let raw = pack_tar(&files);
	let ar = Archive::open(&raw, Format::Tar, Limits::DEFAULT).unwrap();
	assert!(ar.entries().iter().map(|e| &e.path).eq(&names));
}

#[test]
fn tar_hard_links_read_their_target() {
	use ::tar::EntryType;

	let mut builder = ::tar::Builder::new(Vec::new());
	append_tar_entry(&mut builder, EntryType::Regular, "first", b"1");
	append_tar_entry(&mut builder, EntryType::Regular, "Second", b"two");
	for (name, target) in [("exact", "Second"), ("folded", "second")] {
		let local = pax_records(&[("path", name), ("linkpath", target)]);
		append_tar_entry(&mut builder, EntryType::XHeader, "x", &local);
		append_tar_entry(&mut builder, EntryType::Link, "own", b"");
	}
	let raw = builder.into_inner().unwrap();

	let ar = Archive::open(&raw, Format::Tar, Limits::DEFAULT).unwrap();
	assert_eq!(ar.read("exact", Limits::DEFAULT).unwrap().as_ref(), b"two");
	assert_eq!(ar.read("folded", Limits::DEFAULT).unwrap().as_ref(), b"two");
}

#[test]
fn single_stream_compressors_and_limits() {
	let body = b"line one\nline two\n".repeat(40);

	// Gzip (with FNAME).
	let gz = gzip::tests::pack(&body, Some(b"notes.txt"));
	let ar = Archive::open(&gz, Format::Gzip, Limits::DEFAULT).unwrap();
	assert_eq!(ar.entries().len(), 1);
	assert_eq!(ar.first().unwrap().path, "notes.txt");
	assert_eq!(ar.read("notes.txt", Limits::DEFAULT).unwrap().as_ref(), &body);
	assert!(matches!(
		ar.read("notes.txt", Limits { max_entry_size: 64, ..Limits::DEFAULT }),
		Err(Error::TooLarge(_))
	));
	assert!(matches!(
		Archive::open(&gz, Format::Gzip, Limits { max_entries: 0, ..Limits::DEFAULT }),
		Err(Error::TooLarge(_))
	));
	assert!(matches!(Archive::open(&gz[..8], Format::Gzip, Limits::DEFAULT), Err(Error::Gzip(_))));

	// Bzip2 single stream.
	let bz2 = pack_bzip2(b"single bzip2 payload!");
	let ar = Archive::open(&bz2, Format::Bzip2, Limits::DEFAULT).unwrap();
	assert_eq!(ar.entries().len(), 1);
	assert_eq!(
		ar.read_entry(&ar.entries()[0], Limits::DEFAULT)
			.unwrap()
			.as_ref(),
		b"single bzip2 payload!"
	);
	assert!(Archive::open(&bz2[..12], Format::Bzip2, Limits::DEFAULT).is_err());

	// XZ single stream.
	let xz = pack_xz(b"single xz payload!");
	let ar = Archive::open(&xz, Format::Xz, Limits::DEFAULT).unwrap();
	assert_eq!(
		ar.read_entry(&ar.entries()[0], Limits::DEFAULT)
			.unwrap()
			.as_ref(),
		b"single xz payload!"
	);
	assert!(Archive::open(&xz[..10], Format::Xz, Limits::DEFAULT).is_err());

	// Zstd single stream + bomb ratio check.
	let zst = pack_zstd(&body);
	let ar = Archive::open(&zst, Format::Zstd, Limits::DEFAULT).unwrap();
	assert_eq!(
		ar.read_entry(&ar.entries()[0], Limits::DEFAULT)
			.unwrap()
			.as_ref(),
		&body
	);
	let zst_bomb = pack_zstd(&vec![0u8; 16_384]);
	assert!(matches!(
		Archive::open(&zst_bomb, Format::Zstd, Limits { max_ratio: 10, ..Limits::DEFAULT }),
		Err(Error::TooLarge(_))
	));

	// Unix compress (.Z) single stream.
	let cz = pack_compress_z(b"unix compress LZW stream");
	let ar = Archive::open(&cz, Format::CompressZ, Limits::DEFAULT).unwrap();
	assert_eq!(
		ar.read_entry(&ar.entries()[0], Limits::DEFAULT)
			.unwrap()
			.as_ref(),
		b"unix compress LZW stream"
	);
	assert!(Archive::open(&cz[..2], Format::CompressZ, Limits::DEFAULT).is_err());

	// LZMA-alone verified vector ("Hello, world!").
	let lzma_vec: &[u8] = &[
		93, 0, 0, 128, 0, 255, 255, 255, 255, 255, 255, 255, 255, 0, 36, 25, 73, 152, 111, 22, 2,
		140, 232, 230, 91, 177, 71, 198, 206, 183, 99, 255, 255, 60, 172, 0, 0,
	];
	let ar = Archive::open(lzma_vec, Format::Lzma, Limits::DEFAULT).unwrap();
	assert_eq!(
		ar.read_entry(&ar.entries()[0], Limits::DEFAULT)
			.unwrap()
			.as_ref(),
		b"Hello, world!"
	);
	assert!(Archive::open(&lzma_vec[..8], Format::Lzma, Limits::DEFAULT).is_err());
}

// ──────────────────────────────────────────────────────────────────────────────
// 7z (plain & password-protected)
// ──────────────────────────────────────────────────────────────────────────────

#[test]
fn archive_7z_plain_and_password_protected() {
	// Plain 7z.
	let plain = pack_7z_copy("readme.txt", b"hello 7z", None);
	let ar = Archive::open(&plain, Format::SevenZ, Limits::DEFAULT).unwrap();
	assert!(!ar.needs_password());
	assert_eq!(ar.read("readme.txt", Limits::DEFAULT).unwrap().as_ref(), b"hello 7z");

	// Encrypted 7z.
	let enc = pack_7z_copy("secret.txt", b"secret 7z payload", Some("open-sesame"));
	let ar = Archive::open(&enc, Format::SevenZ, Limits::DEFAULT).unwrap();
	assert!(ar.needs_password());
	assert!(matches!(ar.read("secret.txt", Limits::DEFAULT), Err(Error::PasswordRequired)));
	assert!(matches!(
		ar.read_with_password("secret.txt", Limits::DEFAULT, Some("wrong")),
		Err(Error::WrongPassword)
	));
	assert_eq!(
		ar.read_with_password("secret.txt", Limits::DEFAULT, Some("open-sesame"))
			.unwrap()
			.as_ref(),
		b"secret 7z payload"
	);

	// Truncated 7z.
	assert!(Archive::open(&plain[..16], Format::SevenZ, Limits::DEFAULT).is_err());
}

// ──────────────────────────────────────────────────────────────────────────────
// RAR4 & RAR5 (stored + password-protected files & headers)
// ──────────────────────────────────────────────────────────────────────────────

#[test]
fn archive_rar4_and_rar5_plain_and_encrypted() {
	// RAR4 stored.
	let rar4 = pack_rar4_stored(&[("hello.txt", b"hello rar4"), ("dir/b.txt", b"second")]);
	let ar = Archive::open(&rar4, Format::Rar, Limits::DEFAULT).unwrap();
	assert_eq!(ar.entries().len(), 2);
	assert_eq!(ar.read("hello.txt", Limits::DEFAULT).unwrap().as_ref(), b"hello rar4");
	assert_eq!(ar.read("dir/b.txt", Limits::DEFAULT).unwrap().as_ref(), b"second");

	// RAR5 plain.
	let rar5 = pack_rar5("note.txt", b"hello rar5", None, false);
	let ar = Archive::open(&rar5, Format::Rar, Limits::DEFAULT).unwrap();
	assert!(!ar.needs_password());
	assert_eq!(ar.read("note.txt", Limits::DEFAULT).unwrap().as_ref(), b"hello rar5");

	// RAR5 encrypted file (plain header).
	let rar5_enc_file = pack_rar5("vault.txt", b"rar5 secret data", Some("s3cr3t"), false);
	let ar = Archive::open(&rar5_enc_file, Format::Rar, Limits::DEFAULT).unwrap();
	assert!(ar.needs_password());
	assert!(matches!(ar.read("vault.txt", Limits::DEFAULT), Err(Error::PasswordRequired)));
	assert!(matches!(
		ar.read_with_password("vault.txt", Limits::DEFAULT, Some("wrong")),
		Err(Error::WrongPassword)
	));
	assert_eq!(
		ar.read_with_password("vault.txt", Limits::DEFAULT, Some("s3cr3t"))
			.unwrap()
			.as_ref(),
		b"rar5 secret data"
	);

	// RAR5 encrypted headers + encrypted file.
	let rar5_enc_hdr = pack_rar5("hidden.txt", b"hidden header secret", Some("topkey"), true);
	assert!(matches!(
		Archive::open(&rar5_enc_hdr, Format::Rar, Limits::DEFAULT),
		Err(Error::PasswordRequired)
	));
	assert!(matches!(
		Archive::open_with_password(&rar5_enc_hdr, Format::Rar, Limits::DEFAULT, Some("nope")),
		Err(Error::WrongPassword)
	));
	let ar =
		Archive::open_with_password(&rar5_enc_hdr, Format::Rar, Limits::DEFAULT, Some("topkey"))
			.unwrap();
	assert_eq!(ar.read("hidden.txt", Limits::DEFAULT).unwrap().as_ref(), b"hidden header secret");

	// Truncated RAR.
	assert!(Archive::open(&rar5[..12], Format::Rar, Limits::DEFAULT).is_err());
}

#[test]
fn rar5_lengths_past_their_area_are_rejected() {
	let valid = pack_rar5_symlink(4, 6);
	let ar = Archive::open(&valid, Format::Rar, Limits::DEFAULT).unwrap();
	assert_eq!(ar.entries()[0].path, "link");
	assert_eq!(ar.entries()[0].link_target.as_deref(), Some("target"));

	// Sizes just past the area, and every size that would wrap an unchecked
	// `cursor + size` back into the archive.
	let wrapping = (0..=valid.len() as u64).map(|back| u64::MAX - back);
	for size in [64, i64::MAX as u64].into_iter().chain(wrapping) {
		let name = pack_rar5_symlink(size, 6);
		assert!(
			matches!(Archive::open(&name, Format::Rar, Limits::DEFAULT), Err(Error::Malformed(_))),
			"name size {size:#x}"
		);

		// A redirection record that does not fit is ignored, like an unknown one.
		let target = pack_rar5_symlink(4, size);
		let ar = Archive::open(&target, Format::Rar, Limits::DEFAULT).unwrap();
		assert_eq!(ar.entries()[0].link_target, None, "target size {size:#x}");
	}
}

// ──────────────────────────────────────────────────────────────────────────────
// CAB, ASAR, ISO 9660, CPIO, RPM, Unix ar, DEB, LZH, ARJ
// ──────────────────────────────────────────────────────────────────────────────

#[test]
fn archive_cab_lists_and_reads() {
	let mut builder = ::cab::CabinetBuilder::new();
	builder
		.add_folder(::cab::CompressionType::MsZip)
		.add_file("docs/readme.txt");
	let mut cursor = std::io::Cursor::new(Vec::new());
	let mut writer = builder.build(&mut cursor).unwrap();
	if let Some(mut f) = writer.next_file().unwrap() {
		f.write_all(b"hello cabinet world!").unwrap();
	}
	writer.finish().unwrap();
	let cab_bytes = cursor.into_inner();

	assert_eq!(Format::sniff(&cab_bytes), Some(Format::Cab));
	let ar = Archive::open(&cab_bytes, Format::Cab, Limits::DEFAULT).unwrap();
	assert_eq!(ar.entries().len(), 1);
	assert_eq!(
		ar.read("docs/readme.txt", Limits::DEFAULT)
			.unwrap()
			.as_ref(),
		b"hello cabinet world!"
	);
	assert!(Archive::open(&cab_bytes[..16], Format::Cab, Limits::DEFAULT).is_err());
}

#[test]
fn archive_asar_lists_verifies_sha256_and_reads() {
	let bytes = pack_asar(&[("index.js", b"console.log(1);"), ("pkg.json", b"{}")]);
	let ar = Archive::open(&bytes, Format::Asar, Limits::DEFAULT).unwrap();
	assert_eq!(ar.entries().len(), 2);
	assert_eq!(ar.read("index.js", Limits::DEFAULT).unwrap().as_ref(), b"console.log(1);");
	// Flip a payload byte -> SHA-256 check must fail.
	let mut bad = bytes.clone();
	let last = bad.len() - 1;
	bad[last] ^= 0xff;
	let bad_ar = Archive::open(&bad, Format::Asar, Limits::DEFAULT).unwrap();
	assert!(matches!(bad_ar.read("pkg.json", Limits::DEFAULT), Err(Error::Malformed(_))));
	assert!(Archive::open(&bytes[..12], Format::Asar, Limits::DEFAULT).is_err());
}

#[test]
fn archive_iso_lists_and_reads() {
	let bytes = pack_iso(&[("README.TXT", b"hello iso 9660")]);
	let ar = Archive::open(&bytes, Format::Iso, Limits::DEFAULT).unwrap();
	assert_eq!(ar.entries().len(), 1);
	assert!(matches!(
		ar.read("readme.txt", Limits::DEFAULT).unwrap(),
		Cow::Borrowed(b"hello iso 9660")
	));
	assert!(Archive::open(&bytes[..100], Format::Iso, Limits::DEFAULT).is_err());
}

#[test]
fn archive_cpio_and_rpm() {
	let cpio = pack_cpio_newc(&[("usr/bin/hello", b"#!/bin/sh\necho hi\n")]);
	let ar = Archive::open(&cpio, Format::Cpio, Limits::DEFAULT).unwrap();
	assert_eq!(ar.entries().len(), 1);
	assert_eq!(ar.read("usr/bin/hello", Limits::DEFAULT).unwrap().as_ref(), b"#!/bin/sh\necho hi\n");

	// RPM wrapping gzip-compressed CPIO.
	let rpm_gz = pack_rpm("gzip", &gzip::tests::pack(&cpio, None));
	assert_eq!(Format::sniff(&rpm_gz), Some(Format::Rpm));
	let ar = Archive::open(&rpm_gz, Format::Rpm, Limits::DEFAULT).unwrap();
	assert_eq!(ar.read("usr/bin/hello", Limits::DEFAULT).unwrap().as_ref(), b"#!/bin/sh\necho hi\n");

	// RPM wrapping XZ-compressed CPIO.
	let rpm_xz = pack_rpm("xz", &pack_xz(&cpio));
	let ar = Archive::open(&rpm_xz, Format::Rpm, Limits::DEFAULT).unwrap();
	assert_eq!(ar.read("usr/bin/hello", Limits::DEFAULT).unwrap().as_ref(), b"#!/bin/sh\necho hi\n");

	assert!(Archive::open(&rpm_gz[..32], Format::Rpm, Limits::DEFAULT).is_err());
}

#[test]
fn deb_counts_retained_tar_padding_and_rejects_duplicate_members() {
	let tar = pack_tar(&[("a", b"x")]);
	let compressed = gzip::tests::pack(&tar, None);
	let package = |extra: Option<(&str, &[u8])>| {
		let mut entries = vec![
			("debian-binary", b"2.0\n".as_slice()),
			("control.tar.gz", &compressed),
			("data.tar.gz", &compressed),
		];
		entries.extend(extra);
		pack_unix_ar(&entries)
	};
	let bytes = package(None);
	let mut limits = Limits { max_total_size: 2 * tar.len() as u64, ..Limits::DEFAULT };
	let deb = Archive::open(&bytes, Format::Deb, limits).unwrap();
	assert_eq!(deb.read("control/a", limits).unwrap().as_ref(), b"x");
	assert_eq!(deb.read("a", limits).unwrap().as_ref(), b"x");
	limits.max_total_size -= 1;
	assert!(matches!(Archive::open(&bytes, Format::Deb, limits), Err(Error::TooLarge(_))));
	let xz = pack_xz(&tar);
	for name in ["control.tar.xz", "data.tar.xz"] {
		let duplicate = package(Some((name, &xz)));
		assert!(
			matches!(
				Archive::open(&duplicate, Format::Deb, Limits::DEFAULT),
				Err(Error::Malformed(_))
			),
			"{name}"
		);
	}
}

#[test]
fn archive_unix_ar_and_deb() {
	let ar_bytes = pack_unix_ar(&[("foo.o/", b"\x7fELF"), ("bar.txt/", b"hello ar")]);
	let ar = Archive::open(&ar_bytes, Format::UnixAr, Limits::DEFAULT).unwrap();
	assert_eq!(ar.entries().len(), 2);
	assert_eq!(ar.read("bar.txt", Limits::DEFAULT).unwrap().as_ref(), b"hello ar");

	// Debian package (.deb).
	let control_tgz = gzip::tests::pack(&pack_tar(&[("control", b"Package: demo\n")]), None);
	let data_txz = pack_xz(&pack_tar(&[("usr/share/doc/demo.txt", b"deb payload")]));
	let deb_bytes = pack_unix_ar(&[
		("debian-binary", b"2.0\n"),
		("control.tar.gz", &control_tgz),
		("data.tar.xz", &data_txz),
	]);
	assert_eq!(Format::sniff(&deb_bytes), Some(Format::Deb));
	let deb = Archive::open(&deb_bytes, Format::Deb, Limits::DEFAULT).unwrap();
	assert_eq!(deb.read("debian-binary", Limits::DEFAULT).unwrap().as_ref(), b"2.0\n");
	assert_eq!(
		deb.read("control/control", Limits::DEFAULT)
			.unwrap()
			.as_ref(),
		b"Package: demo\n"
	);
	assert_eq!(
		deb.read("usr/share/doc/demo.txt", Limits::DEFAULT)
			.unwrap()
			.as_ref(),
		b"deb payload"
	);
}

#[test]
fn archive_lzh_and_arj() {
	let lzh = pack_lzh_stored(&[("hello.txt", b"hello lzh"), ("sub/a.txt", b"lzh2")]);
	let ar = Archive::open(&lzh, Format::Lzh, Limits::DEFAULT).unwrap();
	assert_eq!(ar.entries().len(), 2);
	assert_eq!(ar.read("hello.txt", Limits::DEFAULT).unwrap().as_ref(), b"hello lzh");
	assert_eq!(ar.read("sub/a.txt", Limits::DEFAULT).unwrap().as_ref(), b"lzh2");
	assert!(Archive::open(&lzh[..10], Format::Lzh, Limits::DEFAULT).is_err());

	let arj = pack_arj_stored(&[("first.txt", b"hello arj"), ("dir/two.txt", b"arj2")]);
	let ar = Archive::open(&arj, Format::Arj, Limits::DEFAULT).unwrap();
	assert_eq!(ar.entries().len(), 2);
	assert_eq!(ar.read("first.txt", Limits::DEFAULT).unwrap().as_ref(), b"hello arj");
	assert_eq!(ar.read("dir/two.txt", Limits::DEFAULT).unwrap().as_ref(), b"arj2");
	assert!(Archive::open(&arj[..10], Format::Arj, Limits::DEFAULT).is_err());
}

// ──────────────────────────────────────────────────────────────────────────────
// XAR (.xar / .pkg) and Apple CoreUI BOMStore (.car)
// ──────────────────────────────────────────────────────────────────────────────

/// Packs an XML TOC and heap bytes into a valid 28-byte-header XAR archive.
fn pack_xar(toc_xml: &str, heap: &[u8]) -> Vec<u8> {
	let toc_comp = miniz_oxide::deflate::compress_to_vec_zlib(toc_xml.as_bytes(), 6);
	let mut out = Vec::with_capacity(28 + toc_comp.len() + heap.len());
	out.extend_from_slice(b"xar!");
	out.extend_from_slice(&28u16.to_be_bytes());
	out.extend_from_slice(&1u16.to_be_bytes());
	out.extend_from_slice(&(toc_comp.len() as u64).to_be_bytes());
	out.extend_from_slice(&(toc_xml.len() as u64).to_be_bytes());
	out.extend_from_slice(&1u32.to_be_bytes()); // SHA-1 checksum algorithm id
	out.extend_from_slice(&toc_comp);
	out.extend_from_slice(heap);
	out
}

#[test]
fn archive_xar_pkg_lists_decompresses_and_enforces_limits() {
	let dist_bytes = b"<installer-gui-script minSpecVersion=\"1\"/>";
	let pkg_info_plain = b"<pkg-info identifier=\"so.stencil.demo\" version=\"1.0\"/>";
	let pkg_info_gz = gzip::tests::pack(pkg_info_plain, None);
	let bom_plain = b"synthetic bom payload bytes for zlib gzip-tagged XAR entry";
	let bom_zlib = miniz_oxide::deflate::compress_to_vec_zlib(bom_plain, 6);
	let notes_plain = b"bzip2 release notes inside pkg";
	let notes_bz2 = pack_bzip2(notes_plain);
	let payload_plain = b"xz compressed installer payload content";
	let payload_xz = pack_xz(payload_plain);
	let bomb_plain = vec![b'A'; 16_384];
	let bomb_gz = gzip::tests::pack(&bomb_plain, None);

	let mut heap = Vec::new();
	let off_dist = heap.len();
	heap.extend_from_slice(dist_bytes);
	let off_pkg_info = heap.len();
	heap.extend_from_slice(&pkg_info_gz);
	let off_bom = heap.len();
	heap.extend_from_slice(&bom_zlib);
	let off_notes = heap.len();
	heap.extend_from_slice(&notes_bz2);
	let off_payload = heap.len();
	heap.extend_from_slice(&payload_xz);
	let off_bomb = heap.len();
	heap.extend_from_slice(&bomb_gz);

	let toc = format!(
		concat!(
			"<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
			"<xar><toc>",
			"<file id=\"1\">",
			"<name>Distribution</name><type>file</type>",
			"<mtime>2024-06-15T12:30:00Z</mtime>",
			"<data><offset>{off_dist}</offset><length>{len_dist}</length><size>{len_dist}</size>",
			"<encoding style=\"application/octet-stream\"/></data>",
			"</file>",
			"<file id=\"2\">",
			"<name>App.pkg</name><type>directory</type>",
			"<file id=\"3\">",
			"<name>PackageInfo</name><type>file</type>",
			"<data><offset>{off_pkg_info}</offset><length>{len_pkg_info}</\
			 length><size>{sz_pkg_info}</size>",
			"<encoding style=\"application/x-gzip\"/></data>",
			"</file>",
			"<file id=\"4\">",
			"<name>Bom</name><type>file</type>",
			"<data><offset>{off_bom}</offset><length>{len_bom}</length><size>{sz_bom}</size>",
			"<encoding style=\"application/x-gzip\"/></data>",
			"</file>",
			"<file id=\"5\">",
			"<name>Notes</name><type>file</type>",
			"<data><offset>{off_notes}</offset><length>{len_notes}</length><size>{sz_notes}</size>",
			"<encoding style=\"application/x-bzip2\"/></data>",
			"</file>",
			"<file id=\"6\">",
			"<name>Payload</name><type>file</type>",
			"<data><offset>{off_payload}</offset><length>{len_payload}</length><size>{sz_payload}</\
			 size>",
			"<encoding style=\"application/x-xz\"/></data>",
			"</file>",
			"<file id=\"7\">",
			"<name>Current</name><type>symlink</type><link>Payload</link>",
			"</file>",
			"<file id=\"8\">",
			"<name>Bomb.bin</name><type>file</type>",
			"<data><offset>{off_bomb}</offset><length>{len_bomb}</length><size>{sz_bomb}</size>",
			"<encoding style=\"application/x-gzip\"/></data>",
			"</file>",
			"</file>",
			"</toc></xar>",
		),
		off_dist = off_dist,
		len_dist = dist_bytes.len(),
		off_pkg_info = off_pkg_info,
		len_pkg_info = pkg_info_gz.len(),
		sz_pkg_info = pkg_info_plain.len(),
		off_bom = off_bom,
		len_bom = bom_zlib.len(),
		sz_bom = bom_plain.len(),
		off_notes = off_notes,
		len_notes = notes_bz2.len(),
		sz_notes = notes_plain.len(),
		off_payload = off_payload,
		len_payload = payload_xz.len(),
		sz_payload = payload_plain.len(),
		off_bomb = off_bomb,
		len_bomb = bomb_gz.len(),
		sz_bomb = bomb_plain.len(),
	);

	let xar_bytes = pack_xar(&toc, &heap);
	assert_eq!(Format::sniff(&xar_bytes), Some(Format::Xar));

	let ar = Archive::open(&xar_bytes, Format::Xar, Limits::DEFAULT).unwrap();
	assert_eq!(ar.entries().len(), 8);

	let dist_entry = ar.find("Distribution").unwrap();
	assert_eq!(dist_entry.kind, EntryKind::File);
	assert_eq!(dist_entry.method, Method::Stored);
	assert_eq!(dist_entry.modified, Some(1_718_454_600));
	assert!(matches!(
		ar.read("Distribution", Limits::DEFAULT).unwrap(),
		Cow::Borrowed(slice) if slice == dist_bytes
	));

	let dir_entry = ar.find("App.pkg").unwrap();
	assert_eq!(dir_entry.kind, EntryKind::Directory);
	assert!(
		ar.read_entry(dir_entry, Limits::DEFAULT)
			.unwrap()
			.is_empty()
	);

	assert_eq!(
		ar.read("App.pkg/PackageInfo", Limits::DEFAULT)
			.unwrap()
			.as_ref(),
		pkg_info_plain
	);
	assert_eq!(ar.read("App.pkg/Bom", Limits::DEFAULT).unwrap().as_ref(), bom_plain);
	assert_eq!(ar.read("App.pkg/Notes", Limits::DEFAULT).unwrap().as_ref(), notes_plain);
	assert_eq!(
		ar.read("App.pkg/Payload", Limits::DEFAULT)
			.unwrap()
			.as_ref(),
		payload_plain
	);

	let sym = ar.find("App.pkg/Current").unwrap();
	assert_eq!(sym.kind, EntryKind::Symlink);
	assert_eq!(sym.link_target.as_deref(), Some("Payload"));

	// Limits enforcement.
	assert!(matches!(
		Archive::open(&xar_bytes, Format::Xar, Limits { max_entries: 2, ..Limits::DEFAULT }),
		Err(Error::TooLarge(_))
	));
	assert!(matches!(
		Archive::open(&xar_bytes, Format::Xar, Limits { max_total_size: 64, ..Limits::DEFAULT }),
		Err(Error::TooLarge(_))
	));
	assert!(matches!(
		ar.read("App.pkg/Bomb.bin", Limits { max_entry_size: 1024, ..Limits::DEFAULT }),
		Err(Error::TooLarge(_))
	));
	assert!(matches!(
		ar.read("App.pkg/Bomb.bin", Limits { max_ratio: 5, ..Limits::DEFAULT }),
		Err(Error::TooLarge(_))
	));

	// Truncated and corrupt inputs.
	assert!(matches!(
		Archive::open(&xar_bytes[..16], Format::Xar, Limits::DEFAULT),
		Err(Error::Malformed(_))
	));
	assert!(matches!(
		Archive::open(&xar_bytes[..34], Format::Xar, Limits::DEFAULT),
		Err(Error::Malformed(_))
	));
}

/// Pure-Rust `BOMStore` container builder for `.car` tests.
struct BomBuilder {
	blocks: Vec<Vec<u8>>,
	vars:   Vec<(String, u32)>,
}

impl BomBuilder {
	fn new() -> Self {
		// Block 0 is the reserved null block in Apple BOMStore tables.
		Self { blocks: vec![Vec::new()], vars: Vec::new() }
	}

	fn add_block(&mut self, data: Vec<u8>) -> u32 {
		let idx = self.blocks.len() as u32;
		self.blocks.push(data);
		idx
	}

	fn add_var(&mut self, name: &str, block_idx: u32) {
		self.vars.push((name.to_owned(), block_idx));
	}

	fn add_leaf_node(&mut self, pairs: &[(&[u8], &[u8])]) -> (u32, u32) {
		let mut first_key_idx = 0u32;
		let mut node = Vec::with_capacity(12 + pairs.len() * 8);
		node.extend_from_slice(&1u16.to_be_bytes()); // is_leaf = 1
		node.extend_from_slice(&(pairs.len() as u16).to_be_bytes());
		node.extend_from_slice(&0u32.to_be_bytes()); // forward
		node.extend_from_slice(&0u32.to_be_bytes()); // backward
		for (i, &(k, v)) in pairs.iter().enumerate() {
			let key_idx = self.add_block(k.to_vec());
			let val_idx = self.add_block(v.to_vec());
			if i == 0 {
				first_key_idx = key_idx;
			}
			node.extend_from_slice(&val_idx.to_be_bytes());
			node.extend_from_slice(&key_idx.to_be_bytes());
		}
		(self.add_block(node), first_key_idx)
	}

	fn add_tree_header(&mut self, root: u32, path_count: u32) -> u32 {
		let mut hdr = Vec::with_capacity(21);
		hdr.extend_from_slice(b"tree");
		hdr.extend_from_slice(&1u32.to_be_bytes());
		hdr.extend_from_slice(&root.to_be_bytes());
		hdr.extend_from_slice(&4096u32.to_be_bytes());
		hdr.extend_from_slice(&path_count.to_be_bytes());
		hdr.push(0);
		self.add_block(hdr)
	}

	fn add_leaf_tree(&mut self, pairs: &[(&[u8], &[u8])]) -> u32 {
		let (leaf, _) = self.add_leaf_node(pairs);
		self.add_tree_header(leaf, pairs.len() as u32)
	}

	fn add_two_level_tree(&mut self, left: &[(&[u8], &[u8])], right: &[(&[u8], &[u8])]) -> u32 {
		let (left_idx, left_key) = self.add_leaf_node(left);
		let (right_idx, right_key) = self.add_leaf_node(right);
		let mut root = Vec::with_capacity(12 + 16);
		root.extend_from_slice(&0u16.to_be_bytes()); // is_leaf = 0 (internal)
		root.extend_from_slice(&2u16.to_be_bytes()); // 2 child leaves
		root.extend_from_slice(&0u32.to_be_bytes());
		root.extend_from_slice(&0u32.to_be_bytes());
		root.extend_from_slice(&left_idx.to_be_bytes());
		root.extend_from_slice(&left_key.to_be_bytes());
		root.extend_from_slice(&right_idx.to_be_bytes());
		root.extend_from_slice(&right_key.to_be_bytes());
		let root_idx = self.add_block(root);
		self.add_tree_header(root_idx, (left.len() + right.len()) as u32)
	}

	fn finish(&self) -> Vec<u8> {
		let mut out = vec![0u8; 32];
		let mut table = Vec::with_capacity(4 + self.blocks.len() * 8);
		table.extend_from_slice(&(self.blocks.len() as u32).to_be_bytes());

		let mut non_null = 0u32;
		for (i, block) in self.blocks.iter().enumerate() {
			if i == 0 {
				table.extend_from_slice(&0u32.to_be_bytes());
				table.extend_from_slice(&0u32.to_be_bytes());
			} else {
				let addr = out.len() as u32;
				out.extend_from_slice(block);
				table.extend_from_slice(&addr.to_be_bytes());
				table.extend_from_slice(&(block.len() as u32).to_be_bytes());
				non_null += 1;
			}
		}

		let index_offset = out.len() as u32;
		let index_length = table.len() as u32;
		out.extend_from_slice(&table);

		let mut vars = Vec::new();
		vars.extend_from_slice(&(self.vars.len() as u32).to_be_bytes());
		for (name, block_idx) in &self.vars {
			vars.extend_from_slice(&block_idx.to_be_bytes());
			vars.push(name.len() as u8);
			vars.extend_from_slice(name.as_bytes());
		}
		let vars_offset = out.len() as u32;
		let vars_length = vars.len() as u32;
		out.extend_from_slice(&vars);

		out[0..8].copy_from_slice(b"BOMStore");
		out[8..12].copy_from_slice(&1u32.to_be_bytes());
		out[12..16].copy_from_slice(&non_null.to_be_bytes());
		out[16..20].copy_from_slice(&index_offset.to_be_bytes());
		out[20..24].copy_from_slice(&index_length.to_be_bytes());
		out[24..28].copy_from_slice(&vars_offset.to_be_bytes());
		out[28..32].copy_from_slice(&vars_length.to_be_bytes());
		out
	}
}

/// Builds a 184-byte `CTSI` (`ISTC`) rendition header followed by `chunk`.
fn pack_csi_chunk(
	name: &str,
	width: u32,
	height: u32,
	scale_factor: u32,
	pixel_format: [u8; 4],
	chunk: &[u8],
) -> Vec<u8> {
	let mut out = vec![0u8; 184 + chunk.len()];
	out[0..4].copy_from_slice(b"ISTC");
	out[4..8].copy_from_slice(&1u32.to_le_bytes());
	out[12..16].copy_from_slice(&width.to_le_bytes());
	out[16..20].copy_from_slice(&height.to_le_bytes());
	out[20..24].copy_from_slice(&scale_factor.to_le_bytes());
	out[24..28].copy_from_slice(&pixel_format);
	out[32..36].copy_from_slice(&1_700_000_000u32.to_le_bytes());
	let name_bytes = name.as_bytes();
	let copy_len = name_bytes.len().min(127);
	out[40..40 + copy_len].copy_from_slice(&name_bytes[..copy_len]);
	out[168..172].copy_from_slice(&0u32.to_le_bytes()); // info_list_length
	out[172..176].copy_from_slice(&1u32.to_le_bytes()); // bitmap_count
	out[176..180].copy_from_slice(&0u32.to_le_bytes()); // offsets[0]
	out[180..184].copy_from_slice(&(chunk.len() as u32).to_le_bytes()); // offsets[1]
	out[184..].copy_from_slice(chunk);
	out
}

fn pack_rawd(raw: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(12 + raw.len());
	out.extend_from_slice(b"DWAR");
	out.extend_from_slice(&0u32.to_le_bytes());
	out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
	out.extend_from_slice(raw);
	out
}

fn pack_celm(flags: u32, data: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(12 + data.len());
	out.extend_from_slice(b"MLEC");
	out.extend_from_slice(&flags.to_le_bytes());
	out.extend_from_slice(&(data.len() as u32).to_le_bytes());
	out.extend_from_slice(data);
	out
}

/// Extracts and inflates the RGBA scanlines from a PNG emitted by `car.rs`.
fn decode_test_png(png: &[u8]) -> (u32, u32, Vec<u8>) {
	assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
	assert_eq!(u32::from_be_bytes(png[8..12].try_into().unwrap()), 13);
	assert_eq!(&png[12..16], b"IHDR");
	let w = u32::from_be_bytes(png[16..20].try_into().unwrap());
	let h = u32::from_be_bytes(png[20..24].try_into().unwrap());
	assert_eq!(png[24], 8); // 8-bit depth
	assert_eq!(png[25], 6); // RGBA color type

	let idat_len = u32::from_be_bytes(png[33..37].try_into().unwrap()) as usize;
	assert_eq!(&png[37..41], b"IDAT");
	let scanlines = miniz_oxide::inflate::decompress_to_vec_zlib(&png[41..41 + idat_len]).unwrap();
	let iend = 41 + idat_len + 4;
	assert_eq!(&png[iend..iend + 12], &[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82]);
	(w, h, scanlines)
}

#[test]
fn archive_car_bomstore_renditions_png_lzvn_and_limits() {
	let mut bom = BomBuilder::new();

	// KEYFORMAT: [Identifier (17), Scale (12)].
	let mut keyfmt = Vec::new();
	keyfmt.extend_from_slice(b"tmfk");
	keyfmt.extend_from_slice(&0u32.to_le_bytes());
	keyfmt.extend_from_slice(&2u32.to_le_bytes());
	keyfmt.extend_from_slice(&17u32.to_le_bytes());
	keyfmt.extend_from_slice(&12u32.to_le_bytes());
	let keyfmt_blk = bom.add_block(keyfmt);
	bom.add_var("KEYFORMAT", keyfmt_blk);

	let facet_val = |id: u16| -> Vec<u8> {
		let mut v = Vec::new();
		v.extend_from_slice(&0u16.to_le_bytes());
		v.extend_from_slice(&0u16.to_le_bytes());
		v.extend_from_slice(&1u16.to_le_bytes());
		v.extend_from_slice(&17u16.to_le_bytes());
		v.extend_from_slice(&id.to_le_bytes());
		v
	};
	let fk_1 = facet_val(1);
	let fk_2 = facet_val(2);
	let fk_3 = facet_val(3);
	let fk_4 = facet_val(4);
	let fk_tree = bom.add_leaf_tree(&[
		(b"Manual", fk_1.as_slice()),
		(b"AppIcon", fk_2.as_slice()),
		(b"Badge", fk_3.as_slice()),
		(b"VectorLogo", fk_4.as_slice()),
	]);
	bom.add_var("FACETKEYS", fk_tree);

	let rend_key = |id: u16, scale: u16| -> [u8; 4] {
		let mut k = [0u8; 4];
		k[0..2].copy_from_slice(&id.to_le_bytes());
		k[2..4].copy_from_slice(&scale.to_le_bytes());
		k
	};

	// 1. CTSI + RAWD PDF rendition.
	let pdf_bytes = b"%PDF-1.4\n1 0 obj<<>>endobj\n%%EOF\n";
	let csi_pdf = pack_csi_chunk("Manual.pdf", 0, 0, 100, *b" FDP", &pack_rawd(pdf_bytes));

	// 2. CTSI + CELM uncompressed 2x2 BGRA bitmap at @2x.
	let bgra_2x2: [u8; 16] = [
		10, 20, 30, 255, // pixel (0,0): R=30, G=20, B=10, A=255
		40, 50, 60, 200, // pixel (1,0): R=60, G=50, B=40, A=200
		70, 80, 90, 128, // pixel (0,1): R=90, G=80, B=70, A=128
		100, 110, 120, 255, // pixel (1,1): R=120, G=110, B=100, A=255
	];
	let csi_png = pack_csi_chunk("AppIcon.png", 2, 2, 200, *b"ARGB", &pack_celm(0, &bgra_2x2));

	// 3. CTSI + CELM LZVN-compressed 2x2 BGRA bitmap (4 identical pixels via
	// bvxn frame: 4 literal bytes + sml_d(M=7, D=4) + sml_m(M=5) + eos).
	let lzvn_body: [u8; 9] = [0xe4, 5, 15, 25, 255, 0x20, 0x04, 0xf5, 0x06];
	let mut bvxn = Vec::new();
	bvxn.extend_from_slice(b"bvxn");
	bvxn.extend_from_slice(&16u32.to_le_bytes());
	bvxn.extend_from_slice(&(lzvn_body.len() as u32).to_le_bytes());
	bvxn.extend_from_slice(&lzvn_body);
	let csi_lzvn = pack_csi_chunk("Badge.png", 2, 2, 100, *b"ARGB", &pack_celm(3, &bvxn));

	// 4. Raw non-CTSI SVG rendition.
	let svg_bytes = b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 10 10\"/>";

	let k1 = rend_key(1, 1);
	let k2 = rend_key(2, 2);
	let k3 = rend_key(3, 1);
	let k4 = rend_key(4, 1);
	let rend_tree =
		bom.add_two_level_tree(&[(&k1[..], csi_pdf.as_slice()), (&k2[..], csi_png.as_slice())], &[
			(&k3[..], csi_lzvn.as_slice()),
			(&k4[..], &svg_bytes[..]),
		]);
	bom.add_var("RENDITIONS", rend_tree);

	let car_bytes = bom.finish();
	assert_eq!(Format::sniff(&car_bytes), Some(Format::Car));

	let ar = Archive::open(&car_bytes, Format::Car, Limits::DEFAULT).unwrap();
	assert_eq!(ar.entries().len(), 4);

	// PDF RAWD unwrapped directly (zero-copy borrow).
	assert!(matches!(
		ar.read("renditions/Manual.pdf", Limits::DEFAULT).unwrap(),
		Cow::Borrowed(slice) if slice == pdf_bytes
	));

	// Uncompressed BGRA bitmap wrapped as valid RGBA PNG.
	let icon_entry = ar.find("renditions/AppIcon@2x.png").unwrap();
	assert_eq!(icon_entry.method, Method::CoreUi);
	assert_eq!(icon_entry.modified, Some(1_700_000_000));
	let icon_png = ar.read_entry(icon_entry, Limits::DEFAULT).unwrap();
	let (w, h, scanlines) = decode_test_png(&icon_png);
	assert_eq!((w, h), (2, 2));
	assert_eq!(scanlines, vec![
		0, 30, 20, 10, 255, 60, 50, 40, 200, // row 0
		0, 90, 80, 70, 128, 120, 110, 100, 255, // row 1
	]);

	// LZVN BGRA bitmap decoded and wrapped as valid RGBA PNG.
	let badge_entry = ar.find("renditions/Badge.png").unwrap();
	assert_eq!(badge_entry.method, Method::Lzvn);
	let badge_png = ar.read_entry(badge_entry, Limits::DEFAULT).unwrap();
	let (bw, bh, bscan) = decode_test_png(&badge_png);
	assert_eq!((bw, bh), (2, 2));
	assert_eq!(bscan, vec![
		0, 25, 15, 5, 255, 25, 15, 5, 255, // row 0
		0, 25, 15, 5, 255, 25, 15, 5, 255, // row 1
	]);

	// Raw SVG rendition.
	let svg_entry = ar.find("renditions/VectorLogo.svg").unwrap();
	assert_eq!(svg_entry.method, Method::Bom);
	assert_eq!(ar.read_entry(svg_entry, Limits::DEFAULT).unwrap().as_ref(), svg_bytes);

	// Limits enforcement.
	assert!(matches!(
		Archive::open(&car_bytes, Format::Car, Limits { max_entries: 1, ..Limits::DEFAULT }),
		Err(Error::TooLarge(_))
	));
	assert!(matches!(
		Archive::open(&car_bytes, Format::Car, Limits { max_total_size: 16, ..Limits::DEFAULT }),
		Err(Error::TooLarge(_))
	));
	assert!(matches!(
		ar.read("renditions/Manual.pdf", Limits { max_entry_size: 8, ..Limits::DEFAULT }),
		Err(Error::TooLarge(_))
	));

	// Fallback BOMStore without RENDITIONS exposes variable blocks under
	// metadata/.
	let mut raw_bom = BomBuilder::new();
	let hdr_blk = raw_bom.add_block(b"CARHEADER_BYTES".to_vec());
	raw_bom.add_var("CARHEADER", hdr_blk);
	let raw_bom_bytes = raw_bom.finish();
	let raw_ar = Archive::open(&raw_bom_bytes, Format::Car, Limits::DEFAULT).unwrap();
	assert_eq!(raw_ar.entries().len(), 1);
	assert_eq!(
		raw_ar
			.read("metadata/CARHEADER", Limits::DEFAULT)
			.unwrap()
			.as_ref(),
		b"CARHEADER_BYTES"
	);

	// Corrupt/hostile BOMStore: truncated header and cyclic B-tree.
	assert!(matches!(
		Archive::open(&car_bytes[..16], Format::Car, Limits::DEFAULT),
		Err(Error::Malformed(_))
	));
	let mut cyclic = BomBuilder::new();
	// Internal node at block 1 pointing back to itself (block 1).
	let mut self_node = Vec::new();
	self_node.extend_from_slice(&0u16.to_be_bytes()); // internal
	self_node.extend_from_slice(&1u16.to_be_bytes()); // 1 child
	self_node.extend_from_slice(&0u32.to_be_bytes());
	self_node.extend_from_slice(&0u32.to_be_bytes());
	self_node.extend_from_slice(&1u32.to_be_bytes()); // child = self (block 1)
	self_node.extend_from_slice(&1u32.to_be_bytes());
	let node_idx = cyclic.add_block(self_node);
	let tree_idx = cyclic.add_tree_header(node_idx, 1);
	cyclic.add_var("RENDITIONS", tree_idx);
	let cyclic_bytes = cyclic.finish();
	assert!(matches!(
		Archive::open(&cyclic_bytes, Format::Car, Limits::DEFAULT),
		Err(Error::Malformed(_))
	));
}
