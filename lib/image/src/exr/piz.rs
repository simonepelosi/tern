//! `OpenEXR` PIZ decompression: bitmap lookup table, canonical Huffman decoding
//! with run-length symbol expansion, and 2D Haar wavelet reconstruction
//! (`wdec14` / `wdec16`).

use crate::{Error, malformed};

/// Bytes in the 65,536-bit value-presence bitmap (`65536 / 8`).
const BITMAP_SIZE: usize = 8192;
/// Number of 16-bit symbol slots in the reverse lookup table.
const USHORT_RANGE: usize = 1 << 16;
/// Maximum symbol count in `OpenEXR`'s Huffman table (`0..=65535` plus RLE).
const HUF_ENCSIZE: usize = USHORT_RANGE + 1;
/// Bits indexed directly by the fast Huffman decode table.
const HUF_DECBITS: u32 = 14;
/// Entries in the fast Huffman decode table (`1 << 14`).
const HUF_DECSIZE: usize = 1 << HUF_DECBITS;
/// Mask for [`HUF_DECBITS`] low bits.
const HUF_DECMASK: u128 = (HUF_DECSIZE as u128) - 1;
/// Maximum Huffman code bit length supported by `OpenEXR`.
const MAX_CODE_LEN: u32 = 58;
/// Code-length table symbol starting short zero runs (lengths 2..=5).
const SHORT_ZEROCODE_RUN: u32 = 59;
/// Code-length table symbol starting long zero runs (lengths 6..=261).
const LONG_ZEROCODE_RUN: u32 = 63;
/// Shortest run encoded by [`LONG_ZEROCODE_RUN`].
const SHORTEST_LONG_RUN: usize = 2 + (LONG_ZEROCODE_RUN - SHORT_ZEROCODE_RUN) as usize;
/// Cap on binary-trie nodes for codes longer than 14 bits.
const MAX_TRIE_NODES: usize = 200_000;

/// Per-channel dimensions inside a PIZ chunk.
#[derive(Clone, Copy, Debug)]
pub struct ChannelPlan {
	/// Samples per row in this chunk.
	pub nx:               usize,
	/// Rows present for this channel in this chunk.
	pub ny:               usize,
	/// 16-bit words per sample (`1` for `HALF`, `2` for `FLOAT` / `UINT`).
	pub words_per_sample: usize,
	/// Vertical subsampling factor (`>= 1`).
	pub y_sampling:       i32,
}

/// Decompresses a PIZ chunk into `OpenEXR`'s standard scanline-interleaved
/// little-endian byte order.
pub fn decompress(
	compressed: &[u8],
	channels: &[ChannelPlan],
	y_start: i32,
	chunk_lines: usize,
) -> Result<Vec<u8>, Error> {
	let mut total_words: usize = 0;
	for ch in channels {
		let count = ch
			.nx
			.checked_mul(ch.ny)
			.and_then(|n| n.checked_mul(ch.words_per_sample))
			.ok_or(Error::TooLarge)?;
		total_words = total_words.checked_add(count).ok_or(Error::TooLarge)?;
	}
	if total_words == 0 {
		return Ok(Vec::new());
	}
	let header = compressed
		.get(..4)
		.ok_or_else(|| malformed("truncated OpenEXR PIZ header"))?;
	let min_non_zero = usize::from(u16::from_le_bytes([header[0], header[1]]));
	let max_non_zero = usize::from(u16::from_le_bytes([header[2], header[3]]));
	if max_non_zero >= BITMAP_SIZE {
		return Err(malformed("invalid OpenEXR PIZ bitmap range"));
	}

	let mut bitmap = vec![0u8; BITMAP_SIZE];
	let mut at = 4usize;
	if min_non_zero <= max_non_zero {
		let len = max_non_zero - min_non_zero + 1;
		let end = at
			.checked_add(len)
			.ok_or_else(|| malformed("truncated OpenEXR PIZ bitmap"))?;
		let slice = compressed
			.get(at..end)
			.ok_or_else(|| malformed("truncated OpenEXR PIZ bitmap"))?;
		bitmap[min_non_zero..=max_non_zero].copy_from_slice(slice);
		at = end;
	}

	let mut lut = vec![0u16; USHORT_RANGE];
	let max_value = reverse_lut_from_bitmap(&bitmap, &mut lut);

	let len_bytes: [u8; 4] = compressed
		.get(at..at + 4)
		.and_then(|s| s.try_into().ok())
		.ok_or_else(|| malformed("truncated OpenEXR PIZ Huffman length"))?;
	at += 4;
	let huf_len = i32::from_le_bytes(len_bytes);
	if huf_len < 0 {
		return Err(malformed("negative OpenEXR PIZ Huffman length"));
	}
	let huf_end = at
		.checked_add(huf_len as usize)
		.ok_or_else(|| malformed("truncated OpenEXR PIZ Huffman payload"))?;
	let huf_data = compressed
		.get(at..huf_end)
		.ok_or_else(|| malformed("truncated OpenEXR PIZ Huffman payload"))?;

	let mut words = vec![0u16; total_words];
	huf_uncompress(huf_data, &mut words)?;

	let mut offset = 0usize;
	for ch in channels {
		let count = ch.nx * ch.ny * ch.words_per_sample;
		// A subsampled channel may have no word planes in this block.
		if count == 0 {
			continue;
		}
		let slice = &mut words[offset..offset + count];
		for j in 0..ch.words_per_sample {
			wav2_decode(
				&mut slice[j..],
				ch.nx,
				ch.words_per_sample,
				ch.ny,
				ch.nx * ch.words_per_sample,
				max_value,
			);
		}
		offset += count;
	}

	for word in &mut words {
		*word = lut[usize::from(*word)];
	}

	let byte_len = total_words.checked_mul(2).ok_or(Error::TooLarge)?;
	let mut out = Vec::with_capacity(byte_len);
	let mut ch_pos = Vec::with_capacity(channels.len());
	let mut acc = 0usize;
	for ch in channels {
		ch_pos.push(acc);
		acc += ch.nx * ch.ny * ch.words_per_sample;
	}
	for dy in 0..chunk_lines {
		let sy = i64::from(y_start) + dy as i64;
		for (idx, ch) in channels.iter().enumerate() {
			if sy.rem_euclid(i64::from(ch.y_sampling)) == 0 {
				let row_words = ch.nx * ch.words_per_sample;
				let start = ch_pos[idx];
				for &word in &words[start..start + row_words] {
					out.extend_from_slice(&word.to_le_bytes());
				}
				ch_pos[idx] = start + row_words;
			}
		}
	}
	Ok(out)
}

/// Builds the reverse lookup table from `bitmap` and returns the highest valid
/// mapped index (`max_value`). Value `0` is always present at index `0`.
fn reverse_lut_from_bitmap(bitmap: &[u8], lut: &mut [u16]) -> u16 {
	let mut k = 0usize;
	for i in 0..USHORT_RANGE {
		if i == 0 || (bitmap[i >> 3] & (1 << (i & 7))) != 0 {
			lut[k] = i as u16;
			k += 1;
		}
	}
	(k - 1) as u16
}

/// Inverse 14-bit Haar wavelet butterfly (`max_value < 16384`).
const fn wdec14(l: u16, h: u16) -> (u16, u16) {
	let ls = l as i16 as i32;
	let hi = h as i16 as i32;
	let ai = ls + (hi & 1) + (hi >> 1);
	(ai as u16, (ai - hi) as u16)
}

/// Inverse 16-bit modulo Haar wavelet butterfly (`max_value >= 16384`).
const fn wdec16(l: u16, h: u16) -> (u16, u16) {
	let m = l as i32;
	let d = h as i32;
	let bb = (m - (d >> 1)) & 0xffff;
	let aa = (d + bb - 0x8000) & 0xffff;
	(aa as u16, bb as u16)
}

/// 2D inverse Haar wavelet transform (`ImfWav.cpp` `wav2Decode`).
pub(super) fn wav2_decode(
	buf: &mut [u16],
	nx: usize,
	ox: usize,
	ny: usize,
	oy: usize,
	max_value: u16,
) {
	let w14 = max_value < (1 << 14);
	let n = nx.min(ny);
	if n < 2 {
		return;
	}
	let mut p = 1usize;
	while p <= n {
		p <<= 1;
	}
	p >>= 1;
	let mut p2 = p;
	p >>= 1;

	while p >= 1 {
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
					let (i00, i10) = wdec14(buf[idx00], buf[idx10]);
					let (i01, i11) = wdec14(buf[idx01], buf[idx11]);
					let (p00, p01) = wdec14(i00, i01);
					let (p10, p11) = wdec14(i10, i11);
					(p00, p01, p10, p11)
				} else {
					let (i00, i10) = wdec16(buf[idx00], buf[idx10]);
					let (i01, i11) = wdec16(buf[idx01], buf[idx11]);
					let (p00, p01) = wdec16(i00, i01);
					let (p10, p11) = wdec16(i10, i11);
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
				let (a, b) = if w14 {
					wdec14(buf[idx00], buf[idx10])
				} else {
					wdec16(buf[idx00], buf[idx10])
				};
				buf[idx00] = a;
				buf[idx10] = b;
			}
			y += p2;
		}
		if ny & p != 0 {
			let mut x = 0usize;
			while x + p2 <= nx {
				let idx00 = y * oy + x * ox;
				let idx01 = idx00 + ox1;
				let (a, b) = if w14 {
					wdec14(buf[idx00], buf[idx01])
				} else {
					wdec16(buf[idx00], buf[idx01])
				};
				buf[idx00] = a;
				buf[idx01] = b;
				x += p2;
			}
		}
		p2 = p;
		p >>= 1;
	}
}

/// Fast-table entry for 14-bit prefix lookup.
#[derive(Clone, Copy, Debug)]
enum FastEntry {
	Empty,
	/// Code of length `1..=14` bits decoding directly to `sym`.
	Short {
		len: u8,
		sym: u32,
	},
	/// Root index into [`DecodeTable::trie`] for codes of length `15..=58`.
	Long(u32),
}

/// Node in the binary trie used for Huffman codes longer than 14 bits.
#[derive(Clone, Copy, Debug)]
enum TrieNode {
	Branch([u32; 2]),
	Leaf(u32),
}

/// Sentinel for an absent trie child.
const NO_CHILD: u32 = u32::MAX;

/// Hybrid 14-bit fast lookup table + binary trie for `OpenEXR` canonical
/// Huffman codes up to 58 bits.
struct DecodeTable {
	fast: Vec<FastEntry>,
	trie: Vec<TrieNode>,
}

impl DecodeTable {
	fn build(lengths: &[u8], im: usize, i_max: usize) -> Result<Self, Error> {
		let mut count = [0u64; MAX_CODE_LEN as usize + 1];
		for &len in &lengths[im..=i_max] {
			if u32::from(len) > MAX_CODE_LEN {
				return Err(malformed("invalid OpenEXR PIZ Huffman code length"));
			}
			count[usize::from(len)] += 1;
		}
		// OpenEXR canonical code assignment: longest codes start at 0.
		let mut next_code = [0u64; MAX_CODE_LEN as usize + 1];
		let mut c = 0u64;
		for l in (1..=MAX_CODE_LEN as usize).rev() {
			let nc = u64::midpoint(c, count[l]);
			next_code[l] = c;
			c = nc;
		}

		let mut table = Self { fast: vec![FastEntry::Empty; HUF_DECSIZE], trie: Vec::new() };

		for (sym, &len_u8) in lengths.iter().enumerate().take(i_max + 1).skip(im) {
			let len = u32::from(len_u8);
			if len == 0 {
				continue;
			}
			let code = next_code[len as usize];
			next_code[len as usize] += 1;
			if code >= (1u64 << len) {
				return Err(malformed("invalid OpenEXR PIZ canonical Huffman table"));
			}
			if len <= HUF_DECBITS {
				let shift = HUF_DECBITS - len;
				let base = (code << shift) as usize;
				let span = 1usize << shift;
				let entry = FastEntry::Short { len: len_u8, sym: sym as u32 };
				for slot in &mut table.fast[base..base + span] {
					if !matches!(*slot, FastEntry::Empty) {
						return Err(malformed("colliding OpenEXR PIZ Huffman codes"));
					}
					*slot = entry;
				}
			} else {
				let prefix = (code >> (len - HUF_DECBITS)) as usize;
				let root = match table.fast[prefix] {
					FastEntry::Empty => {
						let idx = table.push_branch()?;
						table.fast[prefix] = FastEntry::Long(idx);
						idx
					},
					FastEntry::Long(idx) => idx,
					FastEntry::Short { .. } => {
						return Err(malformed("colliding OpenEXR PIZ Huffman prefix"));
					},
				};
				let mut node = root;
				let rem = len - HUF_DECBITS;
				for bit_idx in (0..rem).rev() {
					let bit = ((code >> bit_idx) & 1) as usize;
					let is_leaf = bit_idx == 0;
					let child = match table.trie[node as usize] {
						TrieNode::Branch(children) => children[bit],
						TrieNode::Leaf(_) => {
							return Err(malformed("colliding OpenEXR PIZ Huffman leaf"));
						},
					};
					if is_leaf {
						if child != NO_CHILD {
							return Err(malformed("duplicate OpenEXR PIZ Huffman code"));
						}
						let leaf = table.push_leaf(sym as u32)?;
						if let TrieNode::Branch(ref mut children) = table.trie[node as usize] {
							children[bit] = leaf;
						}
					} else if child == NO_CHILD {
						let next = table.push_branch()?;
						if let TrieNode::Branch(ref mut children) = table.trie[node as usize] {
							children[bit] = next;
						}
						node = next;
					} else {
						node = child;
					}
				}
			}
		}
		Ok(table)
	}

	fn push_branch(&mut self) -> Result<u32, Error> {
		if self.trie.len() >= MAX_TRIE_NODES {
			return Err(malformed("OpenEXR PIZ Huffman tree too large"));
		}
		let idx = self.trie.len() as u32;
		self.trie.push(TrieNode::Branch([NO_CHILD; 2]));
		Ok(idx)
	}

	fn push_leaf(&mut self, sym: u32) -> Result<u32, Error> {
		if self.trie.len() >= MAX_TRIE_NODES {
			return Err(malformed("OpenEXR PIZ Huffman tree too large"));
		}
		let idx = self.trie.len() as u32;
		self.trie.push(TrieNode::Leaf(sym));
		Ok(idx)
	}
}

/// MSB-first bit reader with exact remaining-bit accounting.
struct BitReader<'a> {
	bytes:     &'a [u8],
	pos:       usize,
	buf:       u128,
	in_buf:    u32,
	bits_left: usize,
}

impl<'a> BitReader<'a> {
	const fn new(bytes: &'a [u8], total_bits: usize) -> Self {
		Self { bytes, pos: 0, buf: 0, in_buf: 0, bits_left: total_bits }
	}

	fn refill(&mut self) {
		while self.in_buf <= 64 && self.bits_left > 0 {
			let Some(&byte) = self.bytes.get(self.pos) else {
				break;
			};
			self.pos += 1;
			if self.bits_left >= 8 {
				self.buf = (self.buf << 8) | u128::from(byte);
				self.in_buf += 8;
				self.bits_left -= 8;
			} else {
				let k = self.bits_left;
				self.buf = (self.buf << k) | u128::from(byte >> (8 - k));
				self.in_buf += k as u32;
				self.bits_left = 0;
			}
		}
	}

	fn read_bits(&mut self, n: u32) -> Result<u32, Error> {
		self.refill();
		if self.in_buf < n {
			return Err(malformed("truncated OpenEXR PIZ bitstream"));
		}
		self.in_buf -= n;
		let mask = (1u128 << n) - 1;
		Ok(((self.buf >> self.in_buf) & mask) as u32)
	}
}

/// Unpacks the 6-bit-per-entry zero-run-encoded Huffman code length table and
/// returns the number of bytes consumed from `data`.
fn unpack_enc_table(
	data: &[u8],
	im: usize,
	i_max: usize,
	lengths: &mut [u8],
) -> Result<usize, Error> {
	let mut reader = BitReader::new(data, data.len().saturating_mul(8));
	let mut bits_read = 0usize;
	let mut i = im;
	while i <= i_max {
		let l = reader.read_bits(6)?;
		bits_read += 6;
		if l == LONG_ZEROCODE_RUN {
			let zerun = reader.read_bits(8)? as usize + SHORTEST_LONG_RUN;
			bits_read += 8;
			if i + zerun > i_max + 1 {
				return Err(malformed("OpenEXR PIZ Huffman table zero run overflows"));
			}
			lengths[i..i + zerun].fill(0);
			i += zerun;
		} else if l >= SHORT_ZEROCODE_RUN {
			let zerun = (l - SHORT_ZEROCODE_RUN) as usize + 2;
			if i + zerun > i_max + 1 {
				return Err(malformed("OpenEXR PIZ Huffman table zero run overflows"));
			}
			lengths[i..i + zerun].fill(0);
			i += zerun;
		} else {
			lengths[i] = l as u8;
			i += 1;
		}
	}
	Ok(bits_read.div_ceil(8))
}

/// Decompresses an `OpenEXR` PIZ Huffman payload (`ImfHuf.cpp` `hufUncompress`)
/// into `out`.
fn huf_uncompress(data: &[u8], out: &mut [u16]) -> Result<(), Error> {
	if out.is_empty() {
		return Ok(());
	}
	let header = data
		.get(..20)
		.ok_or_else(|| malformed("truncated OpenEXR PIZ Huffman header"))?;
	let u32_le = |off: usize| {
		u32::from_le_bytes([header[off], header[off + 1], header[off + 2], header[off + 3]])
	};
	let im = u32_le(0) as usize;
	let i_max = u32_le(4) as usize;
	// Offset 8 holds the packed table byte length, offset 16 is reserved.
	let n_bits = u32_le(12) as usize;
	if im >= HUF_ENCSIZE || i_max >= HUF_ENCSIZE || im > i_max {
		return Err(malformed("invalid OpenEXR PIZ Huffman symbol range"));
	}

	let mut lengths = vec![0u8; HUF_ENCSIZE];
	let consumed = unpack_enc_table(&data[20..], im, i_max, &mut lengths)?;
	let bitstream = data
		.get(20 + consumed..)
		.ok_or_else(|| malformed("truncated OpenEXR PIZ Huffman stream"))?;
	let needed_bytes = n_bits.div_ceil(8);
	if bitstream.len() < needed_bytes {
		return Err(malformed("truncated OpenEXR PIZ Huffman bitstream"));
	}
	let table = DecodeTable::build(&lengths, im, i_max)?;
	let rlc = i_max as u32;
	let mut reader = BitReader::new(&bitstream[..needed_bytes], n_bits);
	let mut out_idx = 0usize;

	while out_idx < out.len() {
		reader.refill();
		let sym = if reader.in_buf >= HUF_DECBITS {
			let peek = ((reader.buf >> (reader.in_buf - HUF_DECBITS)) & HUF_DECMASK) as usize;
			match table.fast[peek] {
				FastEntry::Short { len, sym } => {
					reader.in_buf -= u32::from(len);
					sym
				},
				FastEntry::Long(mut node) => {
					reader.in_buf -= HUF_DECBITS;
					loop {
						let bit = reader.read_bits(1)? as usize;
						let next = match table.trie[node as usize] {
							TrieNode::Branch(children) => children[bit],
							TrieNode::Leaf(_) => {
								return Err(malformed("corrupt OpenEXR PIZ Huffman trie"));
							},
						};
						if next == NO_CHILD {
							return Err(malformed("invalid OpenEXR PIZ Huffman code"));
						}
						match table.trie[next as usize] {
							TrieNode::Leaf(sym) => break sym,
							TrieNode::Branch(_) => node = next,
						}
					}
				},
				FastEntry::Empty => {
					return Err(malformed("invalid OpenEXR PIZ Huffman code"));
				},
			}
		} else {
			if reader.in_buf == 0 {
				return Err(malformed("unexpected end of OpenEXR PIZ Huffman stream"));
			}
			let mask = (1u128 << reader.in_buf) - 1;
			let peek = (((reader.buf & mask) << (HUF_DECBITS - reader.in_buf)) & HUF_DECMASK) as usize;
			match table.fast[peek] {
				FastEntry::Short { len, sym } if u32::from(len) <= reader.in_buf => {
					reader.in_buf -= u32::from(len);
					sym
				},
				_ => {
					return Err(malformed("truncated OpenEXR PIZ Huffman code"));
				},
			}
		};

		if sym == rlc {
			let run = reader.read_bits(8)? as usize;
			let prev = out_idx
				.checked_sub(1)
				.map(|prev_idx| out[prev_idx])
				.ok_or_else(|| malformed("OpenEXR PIZ run without preceding value"))?;
			let end = out_idx
				.checked_add(run)
				.filter(|&end| end <= out.len())
				.ok_or_else(|| malformed("OpenEXR PIZ Huffman run overflows output"))?;
			out[out_idx..end].fill(prev);
			out_idx = end;
		} else {
			out[out_idx] = sym as u16;
			out_idx += 1;
		}
	}
	Ok(())
}
