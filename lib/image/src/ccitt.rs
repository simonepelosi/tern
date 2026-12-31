//! CCITT Group 3 (ITU-T T.4 1D/2D & Modified Huffman) and Group 4 (ITU-T T.6
//! pure 2D) bilevel facsimile decoder, shared by TIFF (compressions 2, 3 and 4)
//! and PDF (`CCITTFaxDecode`, ISO 32000-1 §7.4.6).
//!
//! Every read is bounds-checked and cannot panic on truncated or malformed
//! bitstreams.

use std::sync::LazyLock;

/// Parameters for CCITT Group 3 / Group 4 facsimile decoding
/// (ISO 32000-1 §7.4.6 and TIFF 6.0 §10–11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CcittParams {
	/// Encoding scheme:
	/// - `< 0`: Pure 2D encoding (Group 4, ITU-T T.6).
	/// - `0`: Pure 1D encoding (Group 3 1D, ITU-T T.4 / Modified Huffman).
	/// - `> 0`: Mixed 1D/2D encoding (Group 3 2D, ITU-T T.4).
	pub k: i32,
	/// Whether each scan line is preceded by an end-of-line (EOL) bit pattern.
	pub end_of_line: bool,
	/// Whether each encoded scan line begins on a byte boundary (0-bit padding
	/// before each line).
	pub encoded_byte_align: bool,
	/// Width of the image in pixels (defaults to 1728 in PDF).
	pub columns: usize,
	/// Height of the image in pixels (`0` means unknown; decode until EOFB/RTC
	/// or end of input).
	pub rows: usize,
	/// Whether an end-of-block marker (RTC / EOFB) is expected to terminate
	/// the stream (defaults to `true` in PDF).
	pub end_of_block: bool,
	/// When `true`, `1` bits represent black and `0` bits represent white;
	/// when `false`, `1` bits represent white and `0` bits represent black.
	pub black_is_1: bool,
	/// Number of damaged rows tolerated before stopping (PDF
	/// `/DamagedRowsBeforeError`).
	pub damaged_rows_before_error: u32,
	/// When `true`, bits within each input byte are read LSB-first (TIFF
	/// `FillOrder = 2`); when `false`, MSB-first (standard / `FillOrder = 1`).
	pub lsb_first: bool,
}

impl Default for CcittParams {
	fn default() -> Self {
		Self {
			k: 0,
			end_of_line: false,
			encoded_byte_align: false,
			columns: 1728,
			rows: 0,
			end_of_block: true,
			black_is_1: false,
			damaged_rows_before_error: 0,
			lsb_first: false,
		}
	}
}

impl CcittParams {
	/// Parameters for TIFF compression 2 (CCITT Group 3 1D Modified Huffman
	/// run-length encoding: pure 1D, byte-aligned rows, no EOLs).
	pub const fn tiff_rle(columns: usize, rows: usize, lsb_first: bool) -> Self {
		Self {
			k: 0,
			end_of_line: false,
			encoded_byte_align: true,
			columns,
			rows,
			end_of_block: false,
			black_is_1: true,
			damaged_rows_before_error: 0,
			lsb_first,
		}
	}

	/// Parameters for TIFF compression 3 (ITU-T T.4 Group 3, controlled by
	/// `T4Options` tag 292).
	pub const fn tiff_group3(columns: usize, rows: usize, t4_options: u32, lsb_first: bool) -> Self {
		let is_2d = (t4_options & 1) != 0;
		Self {
			k: if is_2d { 1 } else { 0 },
			end_of_line: true,
			encoded_byte_align: false,
			columns,
			rows,
			end_of_block: true,
			black_is_1: true,
			damaged_rows_before_error: 0,
			lsb_first,
		}
	}

	/// Parameters for TIFF compression 4 (ITU-T T.6 Group 4 pure 2D).
	pub const fn tiff_group4(columns: usize, rows: usize, lsb_first: bool) -> Self {
		Self {
			k: -1,
			end_of_line: false,
			encoded_byte_align: false,
			columns,
			rows,
			end_of_block: true,
			black_is_1: true,
			damaged_rows_before_error: 0,
			lsb_first,
		}
	}
}

/// Bit reader over a byte slice supporting both MSB-first and LSB-first
/// (`FillOrder = 2`) bit order.
struct BitReader<'a> {
	data:      &'a [u8],
	byte_pos:  usize,
	bit_pos:   u8,
	lsb_first: bool,
}

impl<'a> BitReader<'a> {
	const fn new(data: &'a [u8], lsb_first: bool) -> Self {
		Self { data, byte_pos: 0, bit_pos: 0, lsb_first }
	}

	/// Reads a single bit (`0` or `1`), returning `None` at EOF.
	#[inline]
	fn read_bit(&mut self) -> Option<u8> {
		let byte = *self.data.get(self.byte_pos)?;
		let bit = if self.lsb_first {
			(byte >> self.bit_pos) & 1
		} else {
			(byte >> (7 - self.bit_pos)) & 1
		};
		self.bit_pos += 1;
		if self.bit_pos == 8 {
			self.bit_pos = 0;
			self.byte_pos += 1;
		}
		Some(bit)
	}

	/// Advances to the next byte boundary if not already byte-aligned.
	const fn align_to_byte(&mut self) {
		if self.bit_pos != 0 {
			self.bit_pos = 0;
			self.byte_pos += 1;
		}
	}

	/// Returns `true` if all input bits have been consumed.
	const fn is_eof(&self) -> bool {
		self.byte_pos >= self.data.len()
	}

	/// Peeks ahead without advancing to check whether the remaining bits begin
	/// with a CCITT EOL (`>= 11` zero bits followed by a `1` bit).
	fn starts_with_eol(&self) -> bool {
		let mut byte_pos = self.byte_pos;
		let mut bit_pos = self.bit_pos;
		let mut zeros = 0usize;
		while let Some(&byte) = self.data.get(byte_pos) {
			let bit = if self.lsb_first {
				(byte >> bit_pos) & 1
			} else {
				(byte >> (7 - bit_pos)) & 1
			};
			bit_pos += 1;
			if bit_pos == 8 {
				bit_pos = 0;
				byte_pos += 1;
			}
			if bit == 0 {
				zeros += 1;
			} else {
				return zeros >= 11;
			}
		}
		false
	}
}

/// Decoded symbol from a CCITT run-length Huffman tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaxRunSym {
	/// Run length in pixels (terminating `< 64`, make-up `>= 64`).
	Run(u16),
	/// End-of-line marker (`000000000001`).
	Eol,
}

/// Binary Huffman trie node for fast bit-by-bit CCITT decoding.
#[derive(Clone, Copy, Debug)]
struct HuffNode<T: Copy> {
	children: [u16; 2],
	value:    Option<T>,
}

/// Static binary trie for CCITT Huffman codes.
struct HuffTree<T: Copy> {
	nodes: Vec<HuffNode<T>>,
}

impl<T: Copy> HuffTree<T> {
	fn build(entries: &[(u16, u8, T)]) -> Self {
		let mut nodes = vec![HuffNode { children: [0, 0], value: None }];
		for &(code, bits, val) in entries {
			let mut cur = 0usize;
			for shift in (0..bits).rev() {
				let bit = usize::from((code >> shift) & 1);
				if nodes[cur].children[bit] == 0 {
					let next = nodes.len() as u16;
					nodes.push(HuffNode { children: [0, 0], value: None });
					nodes[cur].children[bit] = next;
				}
				cur = usize::from(nodes[cur].children[bit]);
			}
			nodes[cur].value = Some(val);
		}
		Self { nodes }
	}

	fn decode(&self, reader: &mut BitReader<'_>) -> Option<T> {
		let mut cur = 0usize;
		loop {
			let bit = usize::from(reader.read_bit()?);
			let next = self.nodes[cur].children[bit];
			if next == 0 {
				return None;
			}
			cur = usize::from(next);
			if let Some(val) = self.nodes[cur].value {
				return Some(val);
			}
		}
	}
}

/// 2D coding mode symbols (ITU-T T.4 §4.2 / T.6 §2.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode2D {
	Pass,
	Horizontal,
	Vertical(i8),
	Eol,
}

const WHITE_TERM_CODES: [(u16, u8, u16); 64] = [
	(0b00110101, 8, 0),
	(0b000111, 6, 1),
	(0b0111, 4, 2),
	(0b1000, 4, 3),
	(0b1011, 4, 4),
	(0b1100, 4, 5),
	(0b1110, 4, 6),
	(0b1111, 4, 7),
	(0b10011, 5, 8),
	(0b10100, 5, 9),
	(0b00111, 5, 10),
	(0b01000, 5, 11),
	(0b001000, 6, 12),
	(0b000011, 6, 13),
	(0b110100, 6, 14),
	(0b110101, 6, 15),
	(0b101010, 6, 16),
	(0b101011, 6, 17),
	(0b0100111, 7, 18),
	(0b0001100, 7, 19),
	(0b0001000, 7, 20),
	(0b0010111, 7, 21),
	(0b0000011, 7, 22),
	(0b0000100, 7, 23),
	(0b0101000, 7, 24),
	(0b0101011, 7, 25),
	(0b0010011, 7, 26),
	(0b0100100, 7, 27),
	(0b0011000, 7, 28),
	(0b00000010, 8, 29),
	(0b00000011, 8, 30),
	(0b00011010, 8, 31),
	(0b00011011, 8, 32),
	(0b00010010, 8, 33),
	(0b00010011, 8, 34),
	(0b00010100, 8, 35),
	(0b00010101, 8, 36),
	(0b00010110, 8, 37),
	(0b00010111, 8, 38),
	(0b00101000, 8, 39),
	(0b00101001, 8, 40),
	(0b00101010, 8, 41),
	(0b00101011, 8, 42),
	(0b00101100, 8, 43),
	(0b00101101, 8, 44),
	(0b00000100, 8, 45),
	(0b00000101, 8, 46),
	(0b00001010, 8, 47),
	(0b00001011, 8, 48),
	(0b01010010, 8, 49),
	(0b01010011, 8, 50),
	(0b01010100, 8, 51),
	(0b01010101, 8, 52),
	(0b00100100, 8, 53),
	(0b00100101, 8, 54),
	(0b01011000, 8, 55),
	(0b01011001, 8, 56),
	(0b01011010, 8, 57),
	(0b01011011, 8, 58),
	(0b01001010, 8, 59),
	(0b01001011, 8, 60),
	(0b00110010, 8, 61),
	(0b00110011, 8, 62),
	(0b00110100, 8, 63),
];

const WHITE_MAKEUP_CODES: [(u16, u8, u16); 27] = [
	(0b11011, 5, 64),
	(0b10010, 5, 128),
	(0b010111, 6, 192),
	(0b0110111, 7, 256),
	(0b00110110, 8, 320),
	(0b00110111, 8, 384),
	(0b01100100, 8, 448),
	(0b01100101, 8, 512),
	(0b01101000, 8, 576),
	(0b01100111, 8, 640),
	(0b011001100, 9, 704),
	(0b011001101, 9, 768),
	(0b011010010, 9, 832),
	(0b011010011, 9, 896),
	(0b011010100, 9, 960),
	(0b011010101, 9, 1024),
	(0b011010110, 9, 1088),
	(0b011010111, 9, 1152),
	(0b011011000, 9, 1216),
	(0b011011001, 9, 1280),
	(0b011011010, 9, 1344),
	(0b011011011, 9, 1408),
	(0b010011000, 9, 1472),
	(0b010011001, 9, 1536),
	(0b010011010, 9, 1600),
	(0b011000, 6, 1664),
	(0b010011011, 9, 1728),
];

const BLACK_TERM_CODES: [(u16, u8, u16); 64] = [
	(0b0000110111, 10, 0),
	(0b010, 3, 1),
	(0b11, 2, 2),
	(0b10, 2, 3),
	(0b011, 3, 4),
	(0b0011, 4, 5),
	(0b0010, 4, 6),
	(0b00011, 5, 7),
	(0b000101, 6, 8),
	(0b000100, 6, 9),
	(0b0000100, 7, 10),
	(0b0000101, 7, 11),
	(0b0000111, 7, 12),
	(0b00000100, 8, 13),
	(0b00000111, 8, 14),
	(0b000011000, 9, 15),
	(0b0000010111, 10, 16),
	(0b0000011000, 10, 17),
	(0b0000001000, 10, 18),
	(0b00001100111, 11, 19),
	(0b00001101000, 11, 20),
	(0b00001101100, 11, 21),
	(0b00000110111, 11, 22),
	(0b00000101000, 11, 23),
	(0b00000010111, 11, 24),
	(0b00000011000, 11, 25),
	(0b000011001010, 12, 26),
	(0b000011001011, 12, 27),
	(0b000011001100, 12, 28),
	(0b000011001101, 12, 29),
	(0b000001101000, 12, 30),
	(0b000001101001, 12, 31),
	(0b000001101010, 12, 32),
	(0b000001101011, 12, 33),
	(0b000011010010, 12, 34),
	(0b000011010011, 12, 35),
	(0b000011010100, 12, 36),
	(0b000011010101, 12, 37),
	(0b000011010110, 12, 38),
	(0b000011010111, 12, 39),
	(0b000001101100, 12, 40),
	(0b000001101101, 12, 41),
	(0b000011011010, 12, 42),
	(0b000011011011, 12, 43),
	(0b000001010100, 12, 44),
	(0b000001010101, 12, 45),
	(0b000001010110, 12, 46),
	(0b000001010111, 12, 47),
	(0b000001100100, 12, 48),
	(0b000001100101, 12, 49),
	(0b000001010010, 12, 50),
	(0b000001010011, 12, 51),
	(0b000000100100, 12, 52),
	(0b000000110111, 12, 53),
	(0b000000111000, 12, 54),
	(0b000000100111, 12, 55),
	(0b000000101000, 12, 56),
	(0b000001011000, 12, 57),
	(0b000001011001, 12, 58),
	(0b000000101011, 12, 59),
	(0b000000101100, 12, 60),
	(0b000001011010, 12, 61),
	(0b000001100110, 12, 62),
	(0b000001100111, 12, 63),
];

const BLACK_MAKEUP_CODES: [(u16, u8, u16); 27] = [
	(0b0000001111, 10, 64),
	(0b000011001000, 12, 128),
	(0b000011001001, 12, 192),
	(0b000001011011, 12, 256),
	(0b000000110011, 12, 320),
	(0b000000110100, 12, 384),
	(0b000000110101, 12, 448),
	(0b0000001101100, 13, 512),
	(0b0000001101101, 13, 576),
	(0b0000001001010, 13, 640),
	(0b0000001001011, 13, 704),
	(0b0000001001100, 13, 768),
	(0b0000001001101, 13, 832),
	(0b0000001110010, 13, 896),
	(0b0000001110011, 13, 960),
	(0b0000001110100, 13, 1024),
	(0b0000001110101, 13, 1088),
	(0b0000001110110, 13, 1152),
	(0b0000001110111, 13, 1216),
	(0b0000001010010, 13, 1280),
	(0b0000001010011, 13, 1344),
	(0b0000001010100, 13, 1408),
	(0b0000001010101, 13, 1472),
	(0b0000001011010, 13, 1536),
	(0b0000001011011, 13, 1600),
	(0b0000001100100, 13, 1664),
	(0b0000001100101, 13, 1728),
];

const COMMON_EXT_MAKEUP_CODES: [(u16, u8, u16); 13] = [
	(0b00000001000, 11, 1792),
	(0b00000001100, 11, 1856),
	(0b00000001101, 11, 1920),
	(0b000000010010, 12, 1984),
	(0b000000010011, 12, 2048),
	(0b000000010100, 12, 2112),
	(0b000000010101, 12, 2176),
	(0b000000010110, 12, 2240),
	(0b000000010111, 12, 2304),
	(0b000000011100, 12, 2368),
	(0b000000011101, 12, 2432),
	(0b000000011110, 12, 2496),
	(0b000000011111, 12, 2560),
];

static WHITE_TREE: LazyLock<HuffTree<FaxRunSym>> = LazyLock::new(|| {
	let mut entries = Vec::with_capacity(105);
	for &(c, b, r) in &WHITE_TERM_CODES {
		entries.push((c, b, FaxRunSym::Run(r)));
	}
	for &(c, b, r) in &WHITE_MAKEUP_CODES {
		entries.push((c, b, FaxRunSym::Run(r)));
	}
	for &(c, b, r) in &COMMON_EXT_MAKEUP_CODES {
		entries.push((c, b, FaxRunSym::Run(r)));
	}
	entries.push((0b000000000001, 12, FaxRunSym::Eol));
	HuffTree::build(&entries)
});

static BLACK_TREE: LazyLock<HuffTree<FaxRunSym>> = LazyLock::new(|| {
	let mut entries = Vec::with_capacity(105);
	for &(c, b, r) in &BLACK_TERM_CODES {
		entries.push((c, b, FaxRunSym::Run(r)));
	}
	for &(c, b, r) in &BLACK_MAKEUP_CODES {
		entries.push((c, b, FaxRunSym::Run(r)));
	}
	for &(c, b, r) in &COMMON_EXT_MAKEUP_CODES {
		entries.push((c, b, FaxRunSym::Run(r)));
	}
	entries.push((0b000000000001, 12, FaxRunSym::Eol));
	HuffTree::build(&entries)
});

static MODE_2D_TREE: LazyLock<HuffTree<Mode2D>> = LazyLock::new(|| {
	HuffTree::build(&[
		(0b0001, 4, Mode2D::Pass),
		(0b001, 3, Mode2D::Horizontal),
		(0b1, 1, Mode2D::Vertical(0)),
		(0b011, 3, Mode2D::Vertical(1)),
		(0b000011, 6, Mode2D::Vertical(2)),
		(0b0000011, 7, Mode2D::Vertical(3)),
		(0b010, 3, Mode2D::Vertical(-1)),
		(0b000010, 6, Mode2D::Vertical(-2)),
		(0b0000010, 7, Mode2D::Vertical(-3)),
		(0b000000000001, 12, Mode2D::Eol),
	])
});

enum FaxRunResult {
	Run(usize),
	Eol,
	Eof,
}

/// Decodes a single white (`color == 0`) or black (`color == 1`) run length.
fn read_fax_run(reader: &mut BitReader<'_>, color: u8) -> FaxRunResult {
	let tree = if color == 0 {
		&*WHITE_TREE
	} else {
		&*BLACK_TREE
	};
	let mut total = 0usize;
	loop {
		let Some(sym) = tree.decode(reader) else {
			return FaxRunResult::Eof;
		};
		match sym {
			FaxRunSym::Eol => {
				return if total == 0 {
					FaxRunResult::Eol
				} else {
					FaxRunResult::Run(total)
				};
			},
			FaxRunSym::Run(r) => {
				total = total.saturating_add(usize::from(r));
				if r < 64 {
					return FaxRunResult::Run(total);
				}
			},
		}
	}
}

/// Appends a changing element at `pos`, maintaining strictly increasing
/// transitions.
#[inline]
fn push_change(changes: &mut Vec<usize>, pos: usize) {
	if changes.last() == Some(&pos) {
		changes.pop();
	} else {
		changes.push(pos);
	}
}

/// Finds `(b1, b2)` on `ref_changes` relative to `a0` and current `color` (`0`
/// = white, `1` = black).
fn find_b1_b2(ref_changes: &[usize], a0: isize, color: u8, columns: usize) -> (usize, usize) {
	let target_parity = usize::from(color);
	for (idx, &pos) in ref_changes.iter().enumerate() {
		if (pos as isize) > a0 && (idx & 1) == target_parity {
			let b2 = ref_changes.get(idx + 1).copied().unwrap_or(columns);
			return (pos, b2);
		}
	}
	(columns, columns)
}

/// Consumes an optional Group 3 EOL (`>= 11` zero bits followed by a `1` bit).
/// Returns `true` if an EOL was consumed, `false` at EOF.
fn skip_g3_eol(reader: &mut BitReader<'_>) -> bool {
	let mut zeros = 0usize;
	while let Some(bit) = reader.read_bit() {
		if bit == 0 {
			zeros += 1;
		} else if zeros >= 11 {
			return true;
		} else {
			zeros = 0;
		}
	}
	false
}

enum FaxLineResult {
	Line { changes: Vec<usize>, hit_eol: bool },
	Eol,
	Eof,
}

/// Decodes a single 1D line into color-change positions.
fn decode_1d_line(reader: &mut BitReader<'_>, columns: usize) -> FaxLineResult {
	if reader.starts_with_eol() {
		let _ = skip_g3_eol(reader);
		return FaxLineResult::Eol;
	}

	let mut changes = Vec::new();
	let mut x = 0usize;
	let mut color = 0u8; // Always starts white.
	let mut hit_eol = false;

	while x < columns {
		let run = match read_fax_run(reader, color) {
			FaxRunResult::Run(r) => r,
			FaxRunResult::Eol => {
				if x == 0 {
					return FaxLineResult::Eol;
				}
				hit_eol = true;
				break;
			},
			FaxRunResult::Eof => return FaxLineResult::Eof,
		};
		x = x.saturating_add(run).min(columns);
		if x < columns {
			push_change(&mut changes, x);
		} else if color == 1 {
			push_change(&mut changes, columns);
		}
		color ^= 1;
	}

	FaxLineResult::Line { changes, hit_eol }
}

/// Decodes a single 2D line using `ref_changes`.
fn decode_2d_line(
	reader: &mut BitReader<'_>,
	ref_changes: &[usize],
	columns: usize,
) -> FaxLineResult {
	if reader.starts_with_eol() {
		let _ = skip_g3_eol(reader);
		return FaxLineResult::Eol;
	}

	let mut changes = Vec::new();
	let mut a0: isize = -1;
	let mut color = 0u8; // Virtual white pixel at -1.
	let mut hit_eol = false;

	while a0 < columns as isize {
		let Some(mode) = MODE_2D_TREE.decode(reader) else {
			return FaxLineResult::Eof;
		};
		match mode {
			Mode2D::Eol => {
				if a0 < 0 {
					return FaxLineResult::Eol;
				}
				hit_eol = true;
				break;
			},
			Mode2D::Pass => {
				let (_, b2) = find_b1_b2(ref_changes, a0, color, columns);
				if (b2 as isize) <= a0 {
					break;
				}
				a0 = b2 as isize;
				if b2 >= columns {
					break;
				}
			},
			Mode2D::Horizontal => {
				let start = if a0 < 0 { 0 } else { a0 as usize };
				let FaxRunResult::Run(run1) = read_fax_run(reader, color) else {
					return FaxLineResult::Eof;
				};
				let FaxRunResult::Run(run2) = read_fax_run(reader, color ^ 1) else {
					return FaxLineResult::Eof;
				};
				let a1 = start.saturating_add(run1).min(columns);
				if a1 < columns || color == 1 {
					push_change(&mut changes, a1);
				}
				let a2 = a1.saturating_add(run2).min(columns);
				if a1 < columns && (a2 < columns || color == 0) {
					push_change(&mut changes, a2);
				}
				a0 = a2 as isize;
			},
			Mode2D::Vertical(delta) => {
				let (b1, _) = find_b1_b2(ref_changes, a0, color, columns);
				let min_a1 = if a0 < 0 { 0 } else { a0 };
				let a1 = (b1 as isize + isize::from(delta)).clamp(min_a1, columns as isize) as usize;
				if a1 < columns || color == 1 {
					push_change(&mut changes, a1);
				}
				a0 = a1 as isize;
				color ^= 1;
			},
		}
	}

	// Ensure trailing changes never exceed `columns`.
	while changes.last().is_some_and(|&c| c > columns) {
		changes.pop();
	}
	FaxLineResult::Line { changes, hit_eol }
}

/// Packs color-change column indices into a 1-bit-per-pixel output row
/// (MSB-first within each byte, padded to whole bytes).
fn pack_fax_row(changes: &[usize], columns: usize, black_is_1: bool, out: &mut Vec<u8>) {
	let row_bytes = columns.div_ceil(8);
	let start_len = out.len();
	let white_fill = if black_is_1 { 0x00u8 } else { 0xffu8 };
	out.resize(start_len + row_bytes, white_fill);
	let row = &mut out[start_len..];

	let mut idx = 0;
	while idx < changes.len() {
		let black_start = changes[idx].min(columns);
		let black_end = changes
			.get(idx + 1)
			.copied()
			.unwrap_or(columns)
			.min(columns);
		for x in black_start..black_end {
			let byte = &mut row[x >> 3];
			let bit_mask = 0x80u8 >> (x & 7);
			if black_is_1 {
				*byte |= bit_mask;
			} else {
				*byte &= !bit_mask;
			}
		}
		idx += 2;
	}
}

/// Hard cap on decoded CCITT output bytes (64 MiB) to prevent capacity
/// overflow panics and OOMs from crafted `rows`/`columns` parameters.
const MAX_CCITT_OUTPUT_BYTES: usize = 64 << 20;

/// Decodes a CCITT Group 3 (1D/2D, Modified Huffman) or Group 4 (2D) bilevel
/// bitstream into packed 1-bit-per-pixel rows (MSB-first, byte-aligned rows).
///
/// Decoded output is capped at [`MAX_CCITT_OUTPUT_BYTES`] (64 MiB). If a single
/// row exceeds that limit, an empty buffer is returned. When `params.rows > 0`,
/// `rows` is clamped to the number of full rows that fit within the cap and the
/// returned buffer has exactly `clamped_rows * params.columns.div_ceil(8)`
/// bytes, padding any missing trailing rows with white. When `params.rows ==
/// 0`, decoding stops once the row budget (or 100,000 rows) is reached.
pub fn decode_ccitt(data: &[u8], params: CcittParams) -> Vec<u8> {
	if params.columns == 0 {
		return Vec::new();
	}
	let columns = params.columns;
	let row_bytes = columns.div_ceil(8);
	let row_budget = MAX_CCITT_OUTPUT_BYTES / row_bytes;
	if row_budget == 0 {
		return Vec::new();
	}
	let rows = params.rows.min(row_budget);
	let max_rows = if rows > 0 {
		rows
	} else {
		row_budget.min(100_000)
	};
	let initial_cap = if rows > 0 {
		(rows * row_bytes).min(16 << 20)
	} else {
		data.len().saturating_mul(4).min(16 << 20)
	};
	let mut out = Vec::with_capacity(initial_cap);
	let mut reader = BitReader::new(data, params.lsb_first);
	let mut ref_changes: Vec<usize> = Vec::new();
	let mut decoded_rows = 0usize;
	let mut damaged = 0u32;

	if params.k < 0 {
		// Group 4 (pure 2D, ITU-T T.6).
		while decoded_rows < max_rows && !reader.is_eof() {
			if params.encoded_byte_align && decoded_rows > 0 {
				reader.align_to_byte();
			}
			match decode_2d_line(&mut reader, &ref_changes, columns) {
				FaxLineResult::Line { changes, .. } => {
					pack_fax_row(&changes, columns, params.black_is_1, &mut out);
					ref_changes = changes;
					decoded_rows += 1;
				},
				FaxLineResult::Eol => break,
				FaxLineResult::Eof => {
					if damaged < params.damaged_rows_before_error && !reader.is_eof() {
						damaged += 1;
						pack_fax_row(&ref_changes, columns, params.black_is_1, &mut out);
						decoded_rows += 1;
						continue;
					}
					break;
				},
			}
		}
	} else {
		// Group 3: K == 0 (pure 1D / Modified Huffman) or K > 0 (mixed 1D/2D).
		// Per ITU-T T.4 §4.2, Group 3 2D (`K > 0`) precedes each scan line with
		// an EOL (`000000000001`, possibly zero-filled) plus a 1-bit tag
		// (`1` = 1D, `0` = 2D) even when `/EndOfLine` is omitted/false.
		let g3_uses_eol = params.end_of_line || (params.k > 0 && reader.starts_with_eol());
		let mut prev_hit_eol = false;

		while decoded_rows < max_rows && !reader.is_eof() {
			let is_1d = if g3_uses_eol {
				if decoded_rows == 0 {
					// Accept both leading-EOL streams (standard T.4) and
					// trailing-EOL-only streams (some TIFF compression 3 writers).
					if reader.starts_with_eol() {
						let _ = skip_g3_eol(&mut reader);
						if params.k > 0 {
							let Some(tag) = reader.read_bit() else {
								break;
							};
							tag == 1
						} else {
							true
						}
					} else {
						true
					}
				} else {
					if !prev_hit_eol && !skip_g3_eol(&mut reader) {
						break;
					}
					if params.k > 0 {
						let Some(tag) = reader.read_bit() else {
							break;
						};
						tag == 1
					} else {
						true
					}
				}
			} else {
				if params.encoded_byte_align && decoded_rows > 0 {
					reader.align_to_byte();
				}
				if params.k > 0 {
					if prev_hit_eol {
						let Some(tag) = reader.read_bit() else {
							break;
						};
						tag == 1
					} else if reader.starts_with_eol() {
						let _ = skip_g3_eol(&mut reader);
						let Some(tag) = reader.read_bit() else {
							break;
						};
						tag == 1
					} else {
						decoded_rows == 0 || reader.read_bit() == Some(1)
					}
				} else {
					true
				}
			};

			let line = if is_1d {
				decode_1d_line(&mut reader, columns)
			} else {
				decode_2d_line(&mut reader, &ref_changes, columns)
			};

			match line {
				FaxLineResult::Line { changes, hit_eol } => {
					prev_hit_eol = hit_eol;
					pack_fax_row(&changes, columns, params.black_is_1, &mut out);
					ref_changes = changes;
					decoded_rows += 1;
				},
				FaxLineResult::Eol => {
					// Consecutive EOL (RTC) terminates the block.
					if params.end_of_block || decoded_rows > 0 {
						break;
					}
					prev_hit_eol = true;
				},
				FaxLineResult::Eof => {
					if damaged < params.damaged_rows_before_error && !reader.is_eof() {
						damaged += 1;
						prev_hit_eol = false;
						pack_fax_row(&ref_changes, columns, params.black_is_1, &mut out);
						decoded_rows += 1;
						continue;
					}
					break;
				},
			}
		}
	}

	// If `rows` was explicitly specified, pad any remaining rows with white.
	if decoded_rows < rows {
		let white_fill = if params.black_is_1 { 0x00u8 } else { 0xffu8 };
		out.resize(rows * row_bytes, white_fill);
	}

	out
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Helper to pack variable-length bit codes MSB-first.
	struct BitWriter {
		buf:   Vec<u8>,
		acc:   u64,
		nbits: u8,
	}

	impl BitWriter {
		fn new() -> Self {
			Self { buf: Vec::new(), acc: 0, nbits: 0 }
		}

		fn push(&mut self, val: u16, len: u8) {
			self.acc = (self.acc << len) | u64::from(val);
			self.nbits += len;
			while self.nbits >= 8 {
				self.nbits -= 8;
				self.buf.push(((self.acc >> self.nbits) & 0xff) as u8);
			}
		}

		fn align(&mut self) {
			if self.nbits > 0 {
				self.buf.push(((self.acc << (8 - self.nbits)) & 0xff) as u8);
				self.acc = 0;
				self.nbits = 0;
			}
		}

		fn finish(mut self) -> Vec<u8> {
			self.align();
			self.buf
		}
	}

	#[test]
	fn huffman_trees_build_and_decode_group4() {
		assert!(!WHITE_TREE.nodes.is_empty());
		assert!(!BLACK_TREE.nodes.is_empty());
		assert!(!MODE_2D_TREE.nodes.is_empty());

		// Group 4 row of 8 pixels: 3 white, 2 black, 3 white -> H(3w, 2b) + V(0)
		// + EOFB.
		let mut w = BitWriter::new();
		w.push(0b001, 3); // Horizontal
		w.push(0b1000, 4); // 3 white
		w.push(0b11, 2); // 2 black
		w.push(0b1, 1); // V(0) -> col 8
		w.push(0b0000_0000_0001, 12); // EOL
		w.push(0b0000_0000_0001, 12); // EOL (EOFB)
		let stream = w.finish();

		let decoded = decode_ccitt(&stream, CcittParams::tiff_group4(8, 1, false));
		assert_eq!(decoded, vec![0b0001_1000]);

		// BlackIs1 = false inverts output polarity.
		let mut inv = CcittParams::tiff_group4(8, 1, false);
		inv.black_is_1 = false;
		assert_eq!(decode_ccitt(&stream, inv), vec![!0b0001_1000]);

		// FillOrder = 2 (LSB-first): bit-reversed input bytes decode identically.
		let lsb_stream: Vec<u8> = stream.iter().map(|b| b.reverse_bits()).collect();
		assert_eq!(decode_ccitt(&lsb_stream, CcittParams::tiff_group4(8, 1, true)), vec![
			0b0001_1000
		]);
	}

	#[test]
	fn group3_1d_modified_huffman_and_eol_forms() {
		// Modified Huffman (TIFF compression 2): byte-aligned 1D rows, no EOL.
		// Row 0: 2 white (0111), 4 black (011), 2 white (0111) -> 0b0011_1100
		// Row 1: 0 white (00110101), 3 black (10), 5 white (1100) -> 0b1110_0000
		let mut w = BitWriter::new();
		w.push(0b0111, 4);
		w.push(0b011, 3);
		w.push(0b0111, 4);
		w.align();
		w.push(0b0011_0101, 8);
		w.push(0b10, 2);
		w.push(0b1100, 4);
		let rle = w.finish();
		assert_eq!(decode_ccitt(&rle, CcittParams::tiff_rle(8, 2, false)), vec![
			0b0011_1100,
			0b1110_0000
		]);

		// Group 3 1D with leading EOLs and fill zeros (TIFF compression 3,
		// T4Options = 4).
		let mut w = BitWriter::new();
		w.push(0, 4); // fill zeros so EOL ends on byte boundary
		w.push(0b0000_0000_0001, 12);
		w.push(0b0111, 4); // 2 white
		w.push(0b011, 3); // 4 black
		w.push(0b0111, 4); // 2 white
		w.push(0, 5); // fill zeros
		w.push(0b0000_0000_0001, 12);
		w.push(0b0011_0101, 8); // 0 white
		w.push(0b10, 2); // 3 black
		w.push(0b1100, 4); // 5 white
		let g3_1d = w.finish();
		assert_eq!(decode_ccitt(&g3_1d, CcittParams::tiff_group3(8, 2, 4, false)), vec![
			0b0011_1100,
			0b1110_0000
		]);
	}

	#[test]
	fn group3_2d_mixed_rows_and_truncated_input() {
		let mut w = BitWriter::new();
		// Row 0 (1D): EOL + tag(1) + 2w + 4b + 2w -> 0b0011_1100
		w.push(0b0000_0000_0001, 12);
		w.push(1, 1);
		w.push(0b0111, 4);
		w.push(0b011, 3);
		w.push(0b0111, 4);
		// Row 1 (2D): fill + EOL + tag(0) + V(0) + VR(1) + V(0) -> 0b0011_1110
		w.push(0, 4);
		w.push(0b0000_0000_0001, 12);
		w.push(0, 1);
		w.push(0b1, 1);
		w.push(0b011, 3);
		w.push(0b1, 1);
		let stream = w.finish();
		assert_eq!(decode_ccitt(&stream, CcittParams::tiff_group3(8, 2, 1, false)), vec![
			0b0011_1100,
			0b0011_1110
		]);

		// Truncated prefixes and zero columns never panic.
		for cut in 0..=stream.len() {
			let out = decode_ccitt(&stream[..cut], CcittParams::tiff_group3(8, 2, 1, false));
			assert_eq!(out.len(), 2);
		}
		assert!(decode_ccitt(&stream, CcittParams::tiff_group4(0, 2, false)).is_empty());
	}

	#[test]
	fn decode_ccitt_caps_excessive_output_dimensions() {
		let row_bytes = 1728usize.div_ceil(8);
		let max_fax_len = (MAX_CCITT_OUTPUT_BYTES / row_bytes) * row_bytes;
		assert_eq!(
			decode_ccitt(b"", CcittParams {
				columns: 1728,
				rows: 50_000_000_000_000_000,
				..Default::default()
			})
			.len(),
			max_fax_len
		);
		assert_eq!(
			decode_ccitt(b"", CcittParams { columns: 1728, rows: 50_000_000, ..Default::default() })
				.len(),
			max_fax_len
		);
		assert!(
			decode_ccitt(b"", CcittParams { columns: 1_000_000_000, rows: 0, ..Default::default() })
				.is_empty()
		);
		// Group 4 V(0) (`1` bit) repeats full white rows: 16 MiB/row clamps to 4
		// rows (64 MiB).
		let out =
			decode_ccitt(&[0xff], CcittParams { k: -1, columns: 128 << 20, ..Default::default() });
		assert_eq!(out.len(), MAX_CCITT_OUTPUT_BYTES);
		assert_eq!(
			decode_ccitt(b"", CcittParams { columns: 8, rows: 3, ..Default::default() }),
			vec![0xff, 0xff, 0xff]
		);
	}
}
