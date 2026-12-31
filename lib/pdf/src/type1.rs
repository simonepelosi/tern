//! PostScript Type 1 font parser and `CharString` interpreter (Adobe Type 1
//! Font Format).
//!
//! Supports both PFB (binary segmented `0x80` headers) and PFA / raw PDF
//! `/FontFile` streams, eexec decryption (key 55665), `CharString` decryption
//! (key 4330), `/Encoding`, `/FontMatrix`, `/Subrs`, `/CharStrings`, Flex
//! (`callothersubr` 0/1/2), and `seac`.

use std::sync::Arc;

use stencil_hash::HashMap;
use stencil_math::{Affine2, Vec2};
use stencil_path::{Path, PathBuilder};

use crate::encoding::FontEncoding;

/// Initial key for Type 1 `eexec` decryption.
const EEXEC_KEY: u16 = 55665;
/// Initial key for Type 1 `CharString` decryption.
const CHARSTRING_KEY: u16 = 4330;
/// Maximum subroutine call depth to prevent infinite recursion on malformed
/// fonts.
const MAX_SUBR_DEPTH: usize = 64;
/// Operand and operator steps shared by a glyph, its subroutines and accents.
const MAX_GLYPH_STEPS: usize = 65_536;
/// Maximum `seac` composite recursion depth.
const MAX_SEAC_DEPTH: usize = 4;

/// A parsed PostScript Type 1 font program with decrypted subroutines and
/// `CharStrings`.
#[derive(Clone, Debug)]
pub struct Type1Font {
	font_matrix: Affine2,
	encoding:    [Option<Arc<str>>; 256],
	subrs:       Vec<Vec<u8>>,
	charstrings: HashMap<Arc<str>, Vec<u8>>,
}

impl Type1Font {
	/// Parses a Type 1 font from PFB (binary segmented), PFA (ASCII hex), or raw
	/// PDF `/FontFile` bytes.
	///
	/// Returns `None` if the input does not contain valid decrypted
	/// `/CharStrings`.
	pub fn parse(bytes: &[u8]) -> Option<Self> {
		if bytes.len() < 16 {
			return None;
		}

		let (header, eexec_cipher) = split_type1_segments(bytes)?;
		let font_matrix = parse_font_matrix(&header)
			.unwrap_or_else(|| Affine2::from_cols_array(&[0.001, 0.0, 0.0, 0.001, 0.0, 0.0]));
		let encoding = parse_encoding(&header);

		if eexec_cipher.len() <= 4 {
			return None;
		}
		let decrypted = type1_decrypt(&eexec_cipher, EEXEC_KEY, 4);
		let len_iv = parse_len_iv(&decrypted).unwrap_or(4);
		let subrs = parse_subrs(&decrypted, len_iv);
		let charstrings = parse_charstrings(&decrypted, len_iv);

		if charstrings.is_empty() {
			return None;
		}

		Some(Self { font_matrix, encoding, subrs, charstrings })
	}

	/// Extracts the vector outline for the glyph named `name` in Type 1
	/// character space (before applying [`Self::font_matrix`]).
	pub fn glyph_outline(&self, name: &str) -> Option<Path> {
		let cs = self.charstrings.get(name)?;
		let mut interp = CharStringInterp::new(self);
		interp.execute(cs, 0, 0);
		interp.builder.finish()
	}

	/// Extracts the vector outline for the glyph at single-byte character code
	/// `code` in this font's built-in `/Encoding`.
	pub fn glyph_outline_by_code(&self, code: u8) -> Option<Path> {
		let name = self.glyph_name_for_code(code)?;
		self.glyph_outline(name)
	}

	/// Returns the PostScript glyph name assigned to `code` in the font's
	/// built-in `/Encoding`.
	pub fn glyph_name_for_code(&self, code: u8) -> Option<&str> {
		self.encoding[code as usize].as_deref()
	}

	/// Returns the font's `/FontMatrix` mapping Type 1 character space to 1-em
	/// glyph space (typically `0.001` scale).
	pub const fn font_matrix(&self) -> Affine2 {
		self.font_matrix
	}
}

/// Splits a PFB, PFA, or raw PDF Type 1 stream into `(clear_text_header,
/// binary_eexec_ciphertext)`.
fn split_type1_segments(bytes: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
	// PFB binary format starts with 0x80 followed by segment type 1 (ASCII) or 2
	// (binary).
	if bytes.len() >= 6 && bytes[0] == 0x80 && (bytes[1] == 1 || bytes[1] == 2) {
		let mut header = Vec::new();
		let mut eexec = Vec::new();
		let mut pos = 0;
		let mut saw_eexec = false;
		while pos + 2 <= bytes.len() && bytes[pos] == 0x80 {
			let seg_type = bytes[pos + 1];
			if seg_type == 3 {
				break;
			}
			if pos + 6 > bytes.len() {
				break;
			}
			let seg_len =
				u32::from_le_bytes([bytes[pos + 2], bytes[pos + 3], bytes[pos + 4], bytes[pos + 5]])
					as usize;
			pos += 6;
			let end = pos.saturating_add(seg_len).min(bytes.len());
			let chunk = &bytes[pos..end];
			if seg_type == 1 && !saw_eexec {
				header.extend_from_slice(chunk);
			} else if seg_type == 2 {
				saw_eexec = true;
				eexec.extend_from_slice(chunk);
			}
			pos = end;
		}
		if !eexec.is_empty() {
			return Some((header, eexec));
		}
	}

	// PFA or raw PDF `/FontFile` stream: find the `eexec` operator.
	let eexec_pos = find_subslice(bytes, b"eexec")?;
	let header = bytes[..eexec_pos].to_vec();
	let mut after = eexec_pos + b"eexec".len();
	if after >= bytes.len() {
		return None;
	}

	// Determine whether the eexec payload is ASCII hex (PFA) or raw binary (PDF
	// FontFile). Skip leading whitespace only for the hex probe; in raw binary,
	// skip only the single delimiter (CRLF counts as one delimiter).
	let mut probe = after;
	while probe < bytes.len() && matches!(bytes[probe], b' ' | b'\t' | b'\r' | b'\n') {
		probe += 1;
	}
	let is_ascii_hex = bytes.len().saturating_sub(probe) >= 8
		&& bytes[probe..]
			.iter()
			.filter(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
			.take(8)
			.all(u8::is_ascii_hexdigit);

	let eexec = if is_ascii_hex {
		decode_hex_bytes(&bytes[probe..])
	} else {
		// Skip the single whitespace delimiter after `eexec` (CR+LF counts as
		// one).
		if bytes[after] == b'\r' && after + 1 < bytes.len() && bytes[after + 1] == b'\n' {
			after += 2;
		} else if matches!(bytes[after], b' ' | b'\t' | b'\r' | b'\n') {
			after += 1;
		}
		bytes[after..].to_vec()
	};

	Some((header, eexec))
}

/// Decodes ASCII hexadecimal bytes, ignoring whitespace and stopping at non-hex
/// characters.
fn decode_hex_bytes(src: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(src.len() / 2);
	let mut high: Option<u8> = None;
	for &b in src {
		if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
			continue;
		}
		let nibble = match b {
			b'0'..=b'9' => b - b'0',
			b'a'..=b'f' => b - b'a' + 10,
			b'A'..=b'F' => b - b'A' + 10,
			_ => break,
		};
		if let Some(hi) = high.take() {
			out.push((hi << 4) | nibble);
		} else {
			high = Some(nibble);
		}
	}
	out
}

/// Decrypts a Type 1 eexec or `CharString` byte slice with initial key `key`
/// and skips `skip` IV bytes.
fn type1_decrypt(cipher: &[u8], key: u16, skip: usize) -> Vec<u8> {
	let mut r = key;
	let mut out = Vec::with_capacity(cipher.len().saturating_sub(skip));
	for (idx, &c) in cipher.iter().enumerate() {
		let plain = c ^ ((r >> 8) as u8);
		r = u16::from(c)
			.wrapping_add(r)
			.wrapping_mul(52845)
			.wrapping_add(22719);
		if idx >= skip {
			out.push(plain);
		}
	}
	out
}

/// Parses `/FontMatrix [ a b c d e f ]` (or `{ a b c d e f }`) from the
/// clear-text header.
fn parse_font_matrix(header: &[u8]) -> Option<Affine2> {
	let pos = find_subslice(header, b"/FontMatrix")?;
	let rest = &header[pos + b"/FontMatrix".len()..];
	let open = rest.iter().position(|&b| b == b'[' || b == b'{')?;
	let close = rest[open + 1..]
		.iter()
		.position(|&b| b == b']' || b == b'}')?;
	let body = std::str::from_utf8(&rest[open + 1..open + 1 + close]).ok()?;
	let nums: Vec<f32> = body
		.split_whitespace()
		.filter_map(|s| s.parse::<f32>().ok())
		.collect();
	if nums.len() >= 6 {
		Some(Affine2::from_cols_array(&[nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]]))
	} else {
		None
	}
}

/// Parses `/Encoding` from the Type 1 clear-text header.
fn parse_encoding(header: &[u8]) -> [Option<Arc<str>>; 256] {
	let mut enc: [Option<Arc<str>>; 256] = std::array::from_fn(|_| None);

	let Some(pos) = find_subslice(header, b"/Encoding") else {
		return standard_encoding_array();
	};
	let rest = &header[pos + b"/Encoding".len()..];

	// Check for `StandardEncoding`.
	let trimmed = skip_ps_ws(rest);
	if trimmed.starts_with(b"StandardEncoding") {
		return standard_encoding_array();
	}

	// Custom encoding array: scan `dup <code> /<name> put` entries until `def`
	// or `readonly`.
	let text = String::from_utf8_lossy(rest);
	let mut tokens = text.split_whitespace();
	while let Some(tok) = tokens.next() {
		if tok == "def" || tok == "readonly" {
			break;
		}
		if tok == "dup"
			&& let (Some(code_s), Some(name_s)) = (tokens.next(), tokens.next())
			&& let Ok(code) = code_s.parse::<usize>()
			&& code < 256
			&& let Some(name) = name_s.strip_prefix('/')
			&& !name.is_empty()
		{
			enc[code] = Some(Arc::from(name));
		}
	}

	enc
}

fn standard_encoding_array() -> [Option<Arc<str>>; 256] {
	std::array::from_fn(|i| FontEncoding::Standard.glyph_name(i as u8).map(Arc::from))
}

/// Parses `/lenIV <int>` from the decrypted Private dictionary.
fn parse_len_iv(data: &[u8]) -> Option<i32> {
	let pos = find_subslice(data, b"/lenIV")?;
	let rest = skip_ps_ws(&data[pos + b"/lenIV".len()..]);
	let (val, _) = parse_ascii_i32(rest)?;
	Some(val)
}

/// Parses `/Subrs` array from the decrypted eexec section.
fn parse_subrs(data: &[u8], len_iv: i32) -> Vec<Vec<u8>> {
	let mut subrs = Vec::new();
	let Some(pos) = find_subslice(data, b"/Subrs") else {
		return subrs;
	};
	let mut i = pos + b"/Subrs".len();
	let limit = find_subslice(&data[i..], b"/CharStrings").map_or(data.len(), |off| i + off);

	while i < limit {
		// Look for `dup <idx> <len> RD <bytes>` or `dup <idx> <len> -| <bytes>`.
		if data[i..limit].starts_with(b"dup")
			&& (i == 0 || is_ps_ws(data[i - 1]))
			&& i + 3 < limit
			&& is_ps_ws(data[i + 3])
		{
			let mut p = skip_ws_idx(data, i + 3, limit);
			if let Some((idx, next_p)) = parse_ascii_usize_at(data, p, limit) {
				p = skip_ws_idx(data, next_p, limit);
				if let Some((byte_len, next_p2)) = parse_ascii_usize_at(data, p, limit) {
					p = skip_ws_idx(data, next_p2, limit);
					if let Some(after_rd) = consume_rd_token(data, p, limit) {
						// Exactly one whitespace byte separates RD / -| from the
						// binary bytes.
						let bin_start = if after_rd < limit && is_ps_ws(data[after_rd]) {
							after_rd + 1
						} else {
							after_rd
						};
						let bin_end = bin_start.saturating_add(byte_len).min(limit);
						let raw = &data[bin_start..bin_end];
						let decoded = if len_iv < 0 {
							raw.to_vec()
						} else {
							type1_decrypt(raw, CHARSTRING_KEY, len_iv as usize)
						};
						if idx < 65_536 {
							if subrs.len() <= idx {
								subrs.resize_with(idx + 1, Vec::new);
							}
							subrs[idx] = decoded;
						}
						i = bin_end;
						continue;
					}
				}
			}
		}
		i += 1;
	}

	subrs
}

/// Parses `/CharStrings` dictionary from the decrypted eexec section.
fn parse_charstrings(data: &[u8], len_iv: i32) -> HashMap<Arc<str>, Vec<u8>> {
	let mut map = HashMap::default();
	let Some(pos) = find_subslice(data, b"/CharStrings") else {
		return map;
	};
	let mut i = pos + b"/CharStrings".len();
	let len = data.len();

	// Advance past `begin` if present right after `/CharStrings <n> dict dup
	// begin`.
	if let Some(begin_off) = find_subslice(&data[i..len.min(i + 128)], b"begin") {
		i += begin_off + b"begin".len();
	}

	while i < len {
		i = skip_ws_idx(data, i, len);
		if i >= len {
			break;
		}
		if data[i..].starts_with(b"end")
			&& (i + 3 >= len || is_ps_ws(data[i + 3]) || data[i + 3] == b'/')
		{
			break;
		}
		if data[i] != b'/' {
			i += 1;
			continue;
		}
		let name_start = i + 1;
		let mut p = name_start;
		while p < len && !is_ps_ws(data[p]) && data[p] != b'/' {
			p += 1;
		}
		let name_bytes = &data[name_start..p];
		p = skip_ws_idx(data, p, len);
		let Some((byte_len, next_p)) = parse_ascii_usize_at(data, p, len) else {
			i = p;
			continue;
		};
		p = skip_ws_idx(data, next_p, len);
		let Some(after_rd) = consume_rd_token(data, p, len) else {
			i = p;
			continue;
		};
		let bin_start = if after_rd < len && is_ps_ws(data[after_rd]) {
			after_rd + 1
		} else {
			after_rd
		};
		let bin_end = bin_start.saturating_add(byte_len).min(len);
		let raw = &data[bin_start..bin_end];
		let decoded = if len_iv < 0 {
			raw.to_vec()
		} else {
			type1_decrypt(raw, CHARSTRING_KEY, len_iv as usize)
		};
		if let Ok(name) = std::str::from_utf8(name_bytes)
			&& !name.is_empty()
		{
			map.insert(Arc::from(name), decoded);
		}
		i = bin_end;
	}

	map
}

/// Consumes an `RD` or `-|` binary-length introducer token (or any short
/// identifier followed by whitespace in non-standard Type 1 fonts) and returns
/// the byte index right after it.
fn consume_rd_token(data: &[u8], pos: usize, limit: usize) -> Option<usize> {
	if pos + 2 <= limit && (&data[pos..pos + 2] == b"RD" || &data[pos..pos + 2] == b"-|") {
		return Some(pos + 2);
	}
	None
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
	if needle.is_empty() || haystack.len() < needle.len() {
		return None;
	}
	haystack.windows(needle.len()).position(|w| w == needle)
}

const fn is_ps_ws(b: u8) -> bool {
	matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c | 0x00)
}

fn skip_ps_ws(mut s: &[u8]) -> &[u8] {
	while let Some(&b) = s.first() {
		if is_ps_ws(b) {
			s = &s[1..];
		} else {
			break;
		}
	}
	s
}

const fn skip_ws_idx(data: &[u8], mut i: usize, limit: usize) -> usize {
	while i < limit && is_ps_ws(data[i]) {
		i += 1;
	}
	i
}

fn parse_ascii_i32(bytes: &[u8]) -> Option<(i32, usize)> {
	let mut i = 0;
	let mut neg = false;
	if i < bytes.len() && bytes[i] == b'-' {
		neg = true;
		i += 1;
	} else if i < bytes.len() && bytes[i] == b'+' {
		i += 1;
	}
	let start = i;
	let mut val: i32 = 0;
	while i < bytes.len() && bytes[i].is_ascii_digit() {
		val = val
			.saturating_mul(10)
			.saturating_add(i32::from(bytes[i] - b'0'));
		i += 1;
	}
	if i == start {
		return None;
	}
	Some((if neg { -val } else { val }, i))
}

fn parse_ascii_usize_at(data: &[u8], start: usize, limit: usize) -> Option<(usize, usize)> {
	let mut i = start;
	let mut val: usize = 0;
	while i < limit && data[i].is_ascii_digit() {
		val = val
			.checked_mul(10)?
			.checked_add(usize::from(data[i] - b'0'))?;
		i += 1;
	}
	if i == start { None } else { Some((val, i)) }
}

/// Stateful Type 1 `CharString` interpreter producing a [`Path`].
struct CharStringInterp<'a> {
	font:         &'a Type1Font,
	builder:      PathBuilder,
	stack:        Vec<f32>,
	ps_stack:     Vec<f32>,
	cur:          Vec2,
	offset:       Vec2,
	sbx:          f32,
	in_flex:      bool,
	flex_pts:     Vec<Vec2>,
	subpath_open: bool,
	done:         bool,
	remaining:    usize,
}

impl<'a> CharStringInterp<'a> {
	fn new(font: &'a Type1Font) -> Self {
		Self {
			font,
			builder: PathBuilder::default(),
			stack: Vec::with_capacity(48),
			ps_stack: Vec::with_capacity(16),
			cur: Vec2::ZERO,
			offset: Vec2::ZERO,
			sbx: 0.0,
			in_flex: false,
			flex_pts: Vec::with_capacity(8),
			subpath_open: false,
			done: false,
			remaining: MAX_GLYPH_STEPS,
		}
	}

	fn move_to_rel(&mut self, dx: f32, dy: f32) {
		self.cur += Vec2::new(dx, dy);
		if self.in_flex {
			self.flex_pts.push(self.cur + self.offset);
		} else {
			self.builder.move_to(self.cur + self.offset);
			self.subpath_open = true;
		}
	}

	fn line_to_rel(&mut self, dx: f32, dy: f32) {
		self.cur += Vec2::new(dx, dy);
		self.builder.line_to(self.cur + self.offset);
		self.subpath_open = true;
	}

	fn curve_to_rel(&mut self, dx1: f32, dy1: f32, dx2: f32, dy2: f32, dx3: f32, dy3: f32) {
		let c1 = self.cur + Vec2::new(dx1, dy1);
		let c2 = c1 + Vec2::new(dx2, dy2);
		let end = c2 + Vec2::new(dx3, dy3);
		self.cur = end;
		self
			.builder
			.cubic_to(c1 + self.offset, c2 + self.offset, end + self.offset);
		self.subpath_open = true;
	}

	fn execute(&mut self, cs: &[u8], depth: usize, seac_depth: usize) {
		if depth > MAX_SUBR_DEPTH || self.done {
			return;
		}
		let mut i = 0;
		while i < cs.len() && !self.done {
			if self.remaining == 0 {
				self.done = true;
				return;
			}
			self.remaining -= 1;
			let b = cs[i];
			i += 1;

			// Operand bytes (>= 32).
			if b >= 32 {
				let val = if b <= 246 {
					f32::from(b as i16 - 139)
				} else if b <= 250 {
					let Some(&b1) = cs.get(i) else { break };
					i += 1;
					((i32::from(b) - 247) * 256 + i32::from(b1) + 108) as f32
				} else if b <= 254 {
					let Some(&b1) = cs.get(i) else { break };
					i += 1;
					(-((i32::from(b) - 251) * 256) - i32::from(b1) - 108) as f32
				} else {
					if i + 4 > cs.len() {
						break;
					}
					let n = i32::from_be_bytes([cs[i], cs[i + 1], cs[i + 2], cs[i + 3]]);
					i += 4;
					n as f32
				};
				self.stack.push(val);
				continue;
			}

			match b {
				// hstem / vstem
				1 | 3 => self.stack.clear(),
				// vmoveto
				4 => {
					if let Some(&dy) = self.stack.last() {
						self.move_to_rel(0.0, dy);
					}
					self.stack.clear();
				},
				// rlineto
				5 => {
					if self.stack.len() >= 2 {
						let n = self.stack.len();
						let dx = self.stack[n - 2];
						let dy = self.stack[n - 1];
						self.line_to_rel(dx, dy);
					}
					self.stack.clear();
				},
				// hlineto
				6 => {
					if let Some(&dx) = self.stack.last() {
						self.line_to_rel(dx, 0.0);
					}
					self.stack.clear();
				},
				// vlineto
				7 => {
					if let Some(&dy) = self.stack.last() {
						self.line_to_rel(0.0, dy);
					}
					self.stack.clear();
				},
				// rrcurveto
				8 => {
					if self.stack.len() >= 6 {
						let n = self.stack.len();
						self.curve_to_rel(
							self.stack[n - 6],
							self.stack[n - 5],
							self.stack[n - 4],
							self.stack[n - 3],
							self.stack[n - 2],
							self.stack[n - 1],
						);
					}
					self.stack.clear();
				},
				// closepath
				9 => {
					if self.subpath_open {
						self.builder.close();
						self.subpath_open = false;
					}
					self.stack.clear();
				},
				// callsubr
				10 => {
					if let Some(subr_f) = self.stack.pop() {
						let idx = subr_f as i32;
						if idx >= 0
							&& let Some(subr) = self.font.subrs.get(idx as usize)
						{
							self.execute(subr, depth + 1, seac_depth);
						}
					}
				},
				// return
				11 => return,
				// Two-byte escape commands.
				12 => {
					let Some(&op2) = cs.get(i) else { break };
					i += 1;
					self.exec_escape(op2, seac_depth);
				},
				// hsbw: sbx wx
				13 => {
					if self.stack.len() >= 2 {
						let sbx = self.stack[0];
						self.sbx = sbx;
						self.cur = Vec2::new(sbx, 0.0);
					}
					self.stack.clear();
				},
				// endchar
				14 => {
					self.done = true;
					self.stack.clear();
					return;
				},
				// rmoveto
				21 => {
					if self.stack.len() >= 2 {
						let n = self.stack.len();
						let dx = self.stack[n - 2];
						let dy = self.stack[n - 1];
						self.move_to_rel(dx, dy);
					}
					self.stack.clear();
				},
				// hmoveto
				22 => {
					if let Some(&dx) = self.stack.last() {
						self.move_to_rel(dx, 0.0);
					}
					self.stack.clear();
				},
				// vhcurveto: dy1 dx2 dy2 dx3
				30 => {
					if self.stack.len() >= 4 {
						let n = self.stack.len();
						self.curve_to_rel(
							0.0,
							self.stack[n - 4],
							self.stack[n - 3],
							self.stack[n - 2],
							self.stack[n - 1],
							0.0,
						);
					}
					self.stack.clear();
				},
				// hvcurveto: dx1 dx2 dy2 dy3
				31 => {
					if self.stack.len() >= 4 {
						let n = self.stack.len();
						self.curve_to_rel(
							self.stack[n - 4],
							0.0,
							self.stack[n - 3],
							self.stack[n - 2],
							0.0,
							self.stack[n - 1],
						);
					}
					self.stack.clear();
				},
				_ => self.stack.clear(),
			}
		}
	}

	fn exec_escape(&mut self, op2: u8, seac_depth: usize) {
		match op2 {
			// dotsection / vstem3 / hstem3
			0..=2 => self.stack.clear(),
			// seac: asb adx ady bchar achar
			6 => {
				if self.stack.len() >= 5 && seac_depth < MAX_SEAC_DEPTH {
					let n = self.stack.len();
					let asb = self.stack[n - 5];
					let adx = self.stack[n - 4];
					let ady = self.stack[n - 3];
					let bchar = self.stack[n - 2] as u8;
					let achar = self.stack[n - 1] as u8;
					let base_sbx = self.sbx;
					self.stack.clear();

					let prev_offset = self.offset;
					if let Some(bname) = FontEncoding::Standard.glyph_name(bchar)
						&& let Some(bcs) = self.font.charstrings.get(bname)
					{
						self.cur = Vec2::ZERO;
						self.done = false;
						self.execute(bcs, 0, seac_depth + 1);
					}
					if let Some(aname) = FontEncoding::Standard.glyph_name(achar)
						&& let Some(acs) = self.font.charstrings.get(aname)
					{
						self.offset = prev_offset + Vec2::new(adx - asb + base_sbx, ady);
						self.cur = Vec2::ZERO;
						self.done = false;
						self.execute(acs, 0, seac_depth + 1);
					}
					self.offset = prev_offset;
				} else {
					self.stack.clear();
				}
				self.done = true;
			},
			// sbw: sbx sby wx wy
			7 => {
				if self.stack.len() >= 4 {
					self.sbx = self.stack[0];
					self.cur = Vec2::new(self.stack[0], self.stack[1]);
				}
				self.stack.clear();
			},
			// div: num1 num2 -> num1/num2
			12 => {
				if self.stack.len() >= 2 {
					let num2 = self.stack.pop().unwrap_or(1.0);
					let num1 = self.stack.pop().unwrap_or(0.0);
					self.stack.push(if num2 == 0.0 { 0.0 } else { num1 / num2 });
				}
			},
			// callothersubr: arg1 .. argN n othersubr_num
			16 => {
				if self.stack.len() >= 2 {
					let othersubr = self.stack.pop().unwrap_or(-1.0) as i32;
					let n = (self.stack.pop().unwrap_or(0.0) as i32).max(0) as usize;
					let avail = n.min(self.stack.len());
					let args: Vec<f32> = self.stack.drain(self.stack.len() - avail..).collect();
					match othersubr {
						// Flex end: args = [fd, x, y]
						0 => {
							if self.in_flex && self.flex_pts.len() >= 7 {
								// flex_pts[0] is the reference point; [1..7] are the
								// two cubics.
								self
									.builder
									.cubic_to(self.flex_pts[1], self.flex_pts[2], self.flex_pts[3]);
								self
									.builder
									.cubic_to(self.flex_pts[4], self.flex_pts[5], self.flex_pts[6]);
								self.subpath_open = true;
							}
							self.in_flex = false;
							self.flex_pts.clear();
							if args.len() >= 3 {
								// Followed by `pop pop setcurrentpoint` expecting x
								// then y.
								self.ps_stack.push(args[2]);
								self.ps_stack.push(args[1]);
							}
						},
						// Flex start.
						1 => {
							self.in_flex = true;
							self.flex_pts.clear();
						},
						// Flex point checkpoint (points already collected in
						// move_to_rel).
						2 => {},
						// Hint replacement: pass argument back for `pop callsubr`.
						3 => {
							if let Some(&v) = args.first() {
								self.ps_stack.push(v);
							}
						},
						_ => {
							for v in args.into_iter().rev() {
								self.ps_stack.push(v);
							}
						},
					}
				}
			},
			// pop
			17 => {
				if let Some(v) = self.ps_stack.pop() {
					self.stack.push(v);
				}
			},
			// setcurrentpoint: x y
			33 => {
				if self.stack.len() >= 2 {
					let n = self.stack.len();
					self.cur = Vec2::new(self.stack[n - 2], self.stack[n - 1]);
				}
				self.stack.clear();
			},
			_ => self.stack.clear(),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn type1_encrypt(plain: &[u8], key: u16, iv_len: usize) -> Vec<u8> {
		let mut r = key;
		let mut out = Vec::with_capacity(iv_len + plain.len());
		for &p in std::iter::repeat_n(&0x55u8, iv_len).chain(plain.iter()) {
			let c = p ^ ((r >> 8) as u8);
			r = u16::from(c)
				.wrapping_add(r)
				.wrapping_mul(52845)
				.wrapping_add(22719);
			out.push(c);
		}
		out
	}

	#[test]
	fn glyph_subroutines_spend_the_callers_remaining_steps() {
		let font = Type1Font {
			font_matrix: Affine2::IDENTITY,
			encoding:    standard_encoding_array(),
			subrs:       vec![vec![149, 6, 11]], // move ten units horizontally, then return
			charstrings: HashMap::default(),
		};
		let mut interp = CharStringInterp::new(&font);
		interp.remaining = 8;
		interp.execute(&[139, 10, 139, 10], 0, 0);
		assert_eq!(interp.cur.x, 10.0);
		let mut next = CharStringInterp::new(&font);
		next.execute(&[139, 10, 139, 10], 0, 0);
		assert_eq!(next.cur.x, 20.0);
	}

	#[test]
	fn parse_synthetic_type1_pfa_and_outline_glyph() {
		// Build a minimal valid CharString for "A":
		// hsbw 0 500 -> 139, 248, 136, 13
		// rmoveto 0 0 -> 139, 139, 21
		// hlineto 100 -> 239, 6
		// vlineto 100 -> 239, 7
		// hlineto -100 -> 39, 6
		// closepath -> 9
		// endchar -> 14
		let cs_plain: Vec<u8> = vec![
			139, 248, 136, 13, // hsbw 0 500
			139, 139, 21, // rmoveto 0 0
			239, 6, // hlineto 100
			239, 7, // vlineto 100
			39, 6,  // hlineto -100
			9,  // closepath
			14, // endchar
		];
		let cs_enc = type1_encrypt(&cs_plain, CHARSTRING_KEY, 4);

		let mut eexec_plain = Vec::new();
		eexec_plain.extend_from_slice(b"dup /Private 4 dict dup begin\n/lenIV 4 def\nend\n");
		eexec_plain.extend_from_slice(
			format!("2 index /CharStrings 1 dict dup begin\n/A {} RD ", cs_enc.len()).as_bytes(),
		);
		eexec_plain.extend_from_slice(&cs_enc);
		eexec_plain.extend_from_slice(b" ND\nend\n");

		let eexec_enc = type1_encrypt(&eexec_plain, EEXEC_KEY, 4);
		let mut pfb = Vec::new();
		let header = b"%!PS-AdobeFont-1.0: Test 1.0\n/FontMatrix [0.001 0 0 0.001 0 0] def\n/Encoding StandardEncoding def\ncurrentfile eexec\n";
		// PFB ASCII segment.
		pfb.extend_from_slice(&[0x80, 0x01]);
		pfb.extend_from_slice(&(header.len() as u32).to_le_bytes());
		pfb.extend_from_slice(header);
		// PFB binary segment.
		pfb.extend_from_slice(&[0x80, 0x02]);
		pfb.extend_from_slice(&(eexec_enc.len() as u32).to_le_bytes());
		pfb.extend_from_slice(&eexec_enc);
		// PFB EOF segment.
		pfb.extend_from_slice(&[0x80, 0x03]);

		let font = Type1Font::parse(&pfb).expect("should parse synthetic Type 1 PFB");
		assert_eq!(font.glyph_name_for_code(b'A'), Some("A"));
		let path = font.glyph_outline("A").expect("should outline glyph A");
		let bounds = path.bounds();
		assert!((bounds.x - 0.0).abs() < 1e-3);
		assert!((bounds.y - 0.0).abs() < 1e-3);
		assert!((bounds.w - 100.0).abs() < 1e-3);
		assert!((bounds.h - 100.0).abs() < 1e-3);
	}
}
