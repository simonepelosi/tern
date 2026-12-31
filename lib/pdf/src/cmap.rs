//! PostScript `CMap` parser for PDF `/ToUnicode` and Type 0 `/Encoding` streams
//! (ISO 32000-1 §9.7.5 and §9.10.3).

use stencil_hash::HashMap;

use crate::agl::glyph_name_to_unicode;

/// One allowance across `bfchar` and both forms of `bfrange`.
const MAX_UNICODE_MAPPINGS: u32 = 65_536;
const MAX_TARGET_BYTES: usize = 512;
const MAX_UNICODE_BYTES: usize = 4 << 20;

/// Count attempts, not distinct keys: overlapping ranges still cost work.
struct MappingBudget {
	entries: u32,
	bytes:   usize,
}

impl MappingBudget {
	fn insert(&mut self, cmap: &mut CMap, code: u32, value: String) {
		if self.entries == 0 || value.is_empty() {
			return;
		}
		self.entries -= 1;
		if let Some(left) = self.bytes.checked_sub(value.len()) {
			self.bytes = left;
			cmap.bf_map.insert(code, value);
		}
	}

	fn hex(&mut self, cmap: &mut CMap, code: u32, target: &[u8]) {
		if self.entries != 0 && target.len() <= MAX_TARGET_BYTES {
			self.insert(cmap, code, decode_utf16be_target(target));
		}
	}
}

/// A single codespace range defining valid multi-byte character codes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CodespaceRange {
	/// Byte length of codes in this range (`1..=4`).
	len:  usize,
	/// Lower bound for each byte position.
	low:  [u8; 4],
	/// Upper bound for each byte position.
	high: [u8; 4],
}

impl CodespaceRange {
	/// Returns `true` if `slice` (length >= `self.len`) falls within every
	/// per-byte bound.
	fn matches(&self, slice: &[u8]) -> bool {
		if slice.len() < self.len {
			return false;
		}
		for i in 0..self.len {
			let b = slice[i];
			if b < self.low[i] || b > self.high[i] {
				return false;
			}
		}
		true
	}
}

/// A contiguous mapping from character code range `low..=high` to sequential
/// CIDs.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CidRange {
	low:       u32,
	high:      u32,
	cid_start: u32,
}

/// A parsed PDF `CMap` mapping raw content-stream byte sequences to character
/// codes, CIDs, and Unicode strings.
#[derive(Clone, Debug, Default)]
pub struct CMap {
	codespaces:    Vec<CodespaceRange>,
	bf_map:        HashMap<u32, String>,
	cid_chars:     HashMap<u32, u32>,
	cid_ranges:    Vec<CidRange>,
	vertical:      bool,
	identity:      bool,
	default_bytes: usize,
}

impl CMap {
	/// Parses a PostScript `CMap` stream (`begincodespacerange`, `beginbfchar`,
	/// `beginbfrange`, `begincidchar`, `begincidrange`, `/WMode`).
	pub fn parse(bytes: &[u8]) -> Self {
		let mut cmap = Self::default();
		let mut budget = MappingBudget { entries: MAX_UNICODE_MAPPINGS, bytes: MAX_UNICODE_BYTES };
		let tokens = tokenize_cmap(bytes);
		let mut i = 0;

		while i < tokens.len() {
			match &tokens[i] {
				CMapToken::Name(name) if name == "WMode" => {
					if let Some(CMapToken::Int(mode)) = tokens.get(i + 1) {
						cmap.vertical = *mode == 1;
						i += 2;
						continue;
					}
				},
				CMapToken::Keyword(kw) if kw == "begincodespacerange" => {
					i += 1;
					while i < tokens.len() {
						if matches!(&tokens[i], CMapToken::Keyword(k) if k == "endcodespacerange") {
							break;
						}
						if let (Some(CMapToken::Hex(lo)), Some(CMapToken::Hex(hi))) =
							(tokens.get(i), tokens.get(i + 1))
						{
							if !lo.is_empty() && lo.len() == hi.len() && lo.len() <= 4 {
								let mut low = [0u8; 4];
								let mut high = [0u8; 4];
								low[..lo.len()].copy_from_slice(lo);
								high[..hi.len()].copy_from_slice(hi);
								cmap
									.codespaces
									.push(CodespaceRange { len: lo.len(), low, high });
							}
							i += 2;
						} else {
							i += 1;
						}
					}
				},
				CMapToken::Keyword(kw) if kw == "beginbfchar" => {
					i += 1;
					while i < tokens.len() {
						if matches!(&tokens[i], CMapToken::Keyword(k) if k == "endbfchar") {
							break;
						}
						if let Some(CMapToken::Hex(src)) = tokens.get(i) {
							if cmap.default_bytes == 0 && !src.is_empty() && src.len() <= 4 {
								cmap.default_bytes = src.len();
							}
							let code = bytes_to_u32(src);
							match tokens.get(i + 1) {
								Some(CMapToken::Hex(dst)) => {
									budget.hex(&mut cmap, code, dst);
									i += 2;
								},
								Some(CMapToken::Name(name)) => {
									if let Some(s) = glyph_name_to_unicode(name) {
										budget.insert(&mut cmap, code, s);
									}
									i += 2;
								},
								_ => {
									i += 1;
								},
							}
						} else {
							i += 1;
						}
					}
				},
				CMapToken::Keyword(kw) if kw == "beginbfrange" => {
					i += 1;
					while i < tokens.len() {
						if matches!(&tokens[i], CMapToken::Keyword(k) if k == "endbfrange") {
							break;
						}
						if let (Some(CMapToken::Hex(lo_b)), Some(CMapToken::Hex(hi_b))) =
							(tokens.get(i), tokens.get(i + 1))
						{
							if cmap.default_bytes == 0 && !lo_b.is_empty() && lo_b.len() <= 4 {
								cmap.default_bytes = lo_b.len();
							}
							let lo = bytes_to_u32(lo_b);
							let hi = bytes_to_u32(hi_b);
							match tokens.get(i + 2) {
								Some(CMapToken::Hex(dst_start)) => {
									if lo <= hi
										&& (1..=MAX_TARGET_BYTES).contains(&dst_start.len())
										&& budget.entries != 0
									{
										let count = (hi - lo).min(budget.entries - 1);
										let mut cur_bytes = dst_start.clone();
										for offset in 0..=count {
											budget.hex(&mut cmap, lo + offset, &cur_bytes);
											increment_utf16be_bytes(&mut cur_bytes);
										}
									}
									i += 3;
								},
								Some(CMapToken::ArrayStart) => {
									i += 3;
									let mut code = lo;
									while i < tokens.len() {
										match &tokens[i] {
											CMapToken::ArrayEnd => {
												i += 1;
												break;
											},
											CMapToken::Hex(dst) => {
												if code <= hi {
													budget.hex(&mut cmap, code, dst);
													code = code.saturating_add(1);
												}
												i += 1;
											},
											CMapToken::Name(name) => {
												if code <= hi {
													if let Some(s) = glyph_name_to_unicode(name) {
														budget.insert(&mut cmap, code, s);
													}
													code = code.saturating_add(1);
												}
												i += 1;
											},
											_ => {
												i += 1;
											},
										}
									}
								},
								_ => {
									i += 2;
								},
							}
						} else {
							i += 1;
						}
					}
				},
				CMapToken::Keyword(kw) if kw == "begincidchar" => {
					i += 1;
					while i < tokens.len() {
						if matches!(&tokens[i], CMapToken::Keyword(k) if k == "endcidchar") {
							break;
						}
						if let (Some(CMapToken::Hex(src)), Some(CMapToken::Int(cid))) =
							(tokens.get(i), tokens.get(i + 1))
						{
							if cmap.default_bytes == 0 && !src.is_empty() && src.len() <= 4 {
								cmap.default_bytes = src.len();
							}
							if *cid >= 0 {
								cmap.cid_chars.insert(bytes_to_u32(src), *cid as u32);
							}
							i += 2;
						} else {
							i += 1;
						}
					}
				},
				CMapToken::Keyword(kw) if kw == "begincidrange" => {
					i += 1;
					while i < tokens.len() {
						if matches!(&tokens[i], CMapToken::Keyword(k) if k == "endcidrange") {
							break;
						}
						if let (
							Some(CMapToken::Hex(lo_b)),
							Some(CMapToken::Hex(hi_b)),
							Some(CMapToken::Int(cid_start)),
						) = (tokens.get(i), tokens.get(i + 1), tokens.get(i + 2))
						{
							if cmap.default_bytes == 0 && !lo_b.is_empty() && lo_b.len() <= 4 {
								cmap.default_bytes = lo_b.len();
							}
							let lo = bytes_to_u32(lo_b);
							let hi = bytes_to_u32(hi_b);
							if lo <= hi && *cid_start >= 0 {
								cmap.cid_ranges.push(CidRange {
									low:       lo,
									high:      hi,
									cid_start: *cid_start as u32,
								});
							}
							i += 3;
						} else {
							i += 1;
						}
					}
				},
				_ => {},
			}
			i += 1;
		}

		// Sort codespace ranges by ascending byte length so shorter prefixes are
		// checked first.
		cmap.codespaces.sort_by_key(|r| r.len);
		cmap
	}

	/// Creates the predefined `Identity-H` horizontal 2-byte identity `CMap`.
	pub fn identity_h() -> Self {
		Self {
			codespaces:    vec![CodespaceRange {
				len:  2,
				low:  [0x00, 0x00, 0, 0],
				high: [0xff, 0xff, 0, 0],
			}],
			bf_map:        HashMap::default(),
			cid_chars:     HashMap::default(),
			cid_ranges:    vec![CidRange { low: 0, high: 0xffff, cid_start: 0 }],
			vertical:      false,
			identity:      true,
			default_bytes: 2,
		}
	}

	/// Creates the predefined `Identity-V` vertical 2-byte identity `CMap`.
	pub fn identity_v() -> Self {
		let mut cmap = Self::identity_h();
		cmap.vertical = true;
		cmap
	}

	/// Creates a fixed 4-byte horizontal identity `CMap` for predefined
	/// UTF-32BE `CMap`s (`Uni*-UTF32-H`).
	pub(crate) fn utf32_h() -> Self {
		Self {
			codespaces:    vec![CodespaceRange {
				len:  4,
				low:  [0x00, 0x00, 0x00, 0x00],
				high: [0xff, 0xff, 0xff, 0xff],
			}],
			bf_map:        HashMap::default(),
			cid_chars:     HashMap::default(),
			cid_ranges:    Vec::new(),
			vertical:      false,
			identity:      true,
			default_bytes: 4,
		}
	}

	/// Creates a predefined horizontal codespace-only `CMap` for variable-length
	/// CJK encodings (GBK/GB18030, Big5, Shift-JIS, EUC-JP, EUC-KR/UHC).
	/// Entries outside `1..=4` bytes are ignored.
	pub(crate) fn predefined_codespace_h(ranges: &[(usize, [u8; 4], [u8; 4])]) -> Self {
		let mut codespaces: Vec<CodespaceRange> = ranges
			.iter()
			.filter(|&&(len, ..)| (1..=4).contains(&len))
			.map(|&(len, low, high)| CodespaceRange { len, low, high })
			.collect();
		codespaces.sort_by_key(|r| r.len);
		let default_bytes = codespaces.first().map_or(1, |r| r.len);
		Self {
			codespaces,
			bf_map: HashMap::default(),
			cid_chars: HashMap::default(),
			cid_ranges: Vec::new(),
			vertical: false,
			identity: true,
			default_bytes,
		}
	}

	/// Attaches explicit `(low, high, cid_start)` CID ranges to this `CMap`
	/// (disabling the identity short-circuit so `lookup_cid` returns the mapped
	/// CID for covered codes and `None` otherwise).
	pub(crate) fn with_cid_ranges(mut self, ranges: &[(u32, u32, u32)]) -> Self {
		if !ranges.is_empty() {
			self.identity = false;
			self.cid_ranges = ranges
				.iter()
				.map(|&(low, high, cid_start)| CidRange { low, high, cid_start })
				.collect();
		}
		self
	}

	/// Returns `true` if this `CMap` uses vertical writing mode (`/WMode 1`).
	pub const fn is_vertical(&self) -> bool {
		self.vertical
	}

	/// Decodes raw string bytes into `(character_code, byte_len)` pairs using
	/// the `CMap`'s codespace ranges (supporting 1-, 2-, 3-, and 4-byte codes).
	pub fn decode_codes(&self, bytes: &[u8]) -> Vec<(u32, usize)> {
		self
			.decode_codes_checked(bytes)
			.into_iter()
			.map(|entry| (entry.code, entry.len))
			.collect()
	}

	/// Decodes raw string bytes into [`DecodedCode`] entries, distinguishing
	/// codespace matches from ISO 32000-1 §9.7.6.3 error-recovery sequences so
	/// callers do not pass truncated or out-of-codespace bytes to glyph lookup.
	pub(crate) fn decode_codes_checked(&self, bytes: &[u8]) -> Vec<DecodedCode> {
		let mut out = Vec::new();
		let mut pos = 0;

		if self.codespaces.is_empty() {
			let step = if self.default_bytes > 0 {
				self.default_bytes
			} else {
				1
			};
			while pos < bytes.len() {
				let take = step.min(bytes.len() - pos);
				let code = bytes_to_u32(&bytes[pos..pos + take]);
				out.push(DecodedCode { code, len: take, valid: take == step });
				pos += take;
			}
			return out;
		}

		while pos < bytes.len() {
			let rem = &bytes[pos..];
			let mut matched = None;
			for range in &self.codespaces {
				if range.matches(rem) {
					matched = Some(range.len);
					break;
				}
			}
			if let Some(len) = matched {
				let code = bytes_to_u32(&rem[..len]);
				out.push(DecodedCode { code, len, valid: true });
				pos += len;
			} else {
				// Fallback per ISO 32000-1 §9.7.6.3: find the codespace range(s)
				// with the longest partial byte-prefix match and consume the
				// shortest such range's length (or the shortest codespace length
				// when no prefix byte matches).
				let mut best_prefix = 0usize;
				let mut fallback_len = self.codespaces.first().map_or(1, |r| r.len);
				for range in &self.codespaces {
					let mut prefix = 0;
					let max_check = range.len.min(rem.len());
					while prefix < max_check
						&& rem[prefix] >= range.low[prefix]
						&& rem[prefix] <= range.high[prefix]
					{
						prefix += 1;
					}
					if prefix > best_prefix
						|| (prefix == best_prefix && prefix > 0 && range.len < fallback_len)
					{
						best_prefix = prefix;
						fallback_len = range.len;
					}
				}
				let take = fallback_len.min(rem.len()).max(1);
				let code = bytes_to_u32(&rem[..take]);
				out.push(DecodedCode { code, len: take, valid: false });
				pos += take;
			}
		}

		out
	}

	/// Looks up the Unicode string mapped from `code` (from `beginbfchar` /
	/// `beginbfrange`).
	pub fn lookup_unicode(&self, code: u32) -> Option<&str> {
		self.bf_map.get(&code).map(String::as_str)
	}

	/// Looks up the CID mapped from `code` (from `begincidchar`,
	/// `begincidrange`, or Identity).
	pub fn lookup_cid(&self, code: u32) -> Option<u32> {
		if self.identity {
			return Some(code);
		}
		if let Some(&cid) = self.cid_chars.get(&code) {
			return Some(cid);
		}
		for range in &self.cid_ranges {
			if code >= range.low && code <= range.high {
				return Some(range.cid_start + (code - range.low));
			}
		}
		None
	}
}

/// One character code extracted by [`CMap::decode_codes_checked`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DecodedCode {
	/// Raw big-endian bytes packed into a `u32`.
	pub code:  u32,
	/// Number of input bytes consumed (`1..=4`).
	pub len:   usize,
	/// `true` when the bytes matched a codespace range; `false` when consumed
	/// by ISO 32000-1 §9.7.6.3 error recovery.
	pub valid: bool,
}
/// Converts a 1..=4-byte big-endian slice into a `u32`.
fn bytes_to_u32(bytes: &[u8]) -> u32 {
	let mut v = 0u32;
	for &b in bytes.iter().take(4) {
		v = (v << 8) | u32::from(b);
	}
	v
}

/// Decodes a `CMap` `<...>` hex byte sequence into a Unicode string.
///
/// Interprets 2+ byte targets as UTF-16BE (properly decoding surrogate pairs),
/// and 1-byte targets as Latin-1 / single BMP code points.
fn decode_utf16be_target(bytes: &[u8]) -> String {
	if bytes.is_empty() {
		return String::new();
	}
	if bytes.len() == 1 {
		return (bytes[0] as char).to_string();
	}
	let mut units = Vec::with_capacity(bytes.len().div_ceil(2));
	let mut i = if bytes.len().is_multiple_of(2) {
		0
	} else {
		units.push(u16::from(bytes[0]));
		1
	};
	while i + 1 < bytes.len() {
		units.push(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
		i += 2;
	}
	String::from_utf16_lossy(&units)
}

/// Increments a UTF-16BE byte sequence in-place for `beginbfrange` range
/// expansion.
///
/// Per ISO 32000-1 §9.10.3, the last byte carries into the previous byte within
/// the final UTF-16 code unit (and across a surrogate pair if the trailing 4
/// bytes are a valid surrogate pair).
fn increment_utf16be_bytes(bytes: &mut [u8]) {
	let len = bytes.len();
	if len == 0 {
		return;
	}
	// If the last 4 bytes form a valid UTF-16BE surrogate pair, increment the
	// scalar value.
	if len >= 4 {
		let hi = u16::from_be_bytes([bytes[len - 4], bytes[len - 3]]);
		let lo = u16::from_be_bytes([bytes[len - 2], bytes[len - 1]]);
		if (0xd800..=0xdbff).contains(&hi) && (0xdc00..=0xdfff).contains(&lo) {
			let cp = 0x1_0000 + (u32::from(hi - 0xd800) << 10) + u32::from(lo - 0xdc00);
			if let Some(next_ch) = char::from_u32(cp + 1) {
				let mut buf = [0u16; 2];
				let enc = next_ch.encode_utf16(&mut buf);
				if enc.len() == 2 {
					let hi_b = enc[0].to_be_bytes();
					let lo_b = enc[1].to_be_bytes();
					bytes[len - 4] = hi_b[0];
					bytes[len - 3] = hi_b[1];
					bytes[len - 2] = lo_b[0];
					bytes[len - 1] = lo_b[1];
					return;
				}
			}
		}
	}
	// Otherwise increment the trailing 16-bit (or 8-bit) code unit in big-endian
	// order.
	let start = len.saturating_sub(2);
	for b in bytes[start..].iter_mut().rev() {
		let (next, carry) = b.overflowing_add(1);
		*b = next;
		if !carry {
			break;
		}
	}
}

/// Token emitted by the minimal PostScript `CMap` lexer.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CMapToken {
	Hex(Vec<u8>),
	Name(String),
	Int(i64),
	Keyword(String),
	ArrayStart,
	ArrayEnd,
}

/// Tokenizes a PostScript `CMap` byte stream.
fn tokenize_cmap(bytes: &[u8]) -> Vec<CMapToken> {
	let mut tokens = Vec::new();
	let mut i = 0;
	let len = bytes.len();

	while i < len {
		let b = bytes[i];
		// Skip whitespace.
		if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c | 0x00) {
			i += 1;
			continue;
		}
		// Skip `%` comment until end of line.
		if b == b'%' {
			while i < len && bytes[i] != b'\n' && bytes[i] != b'\r' {
				i += 1;
			}
			continue;
		}
		// Dictionary delimiters `<<` / `>>` — skip cleanly.
		if b == b'<' && i + 1 < len && bytes[i + 1] == b'<' {
			i += 2;
			continue;
		}
		if b == b'>' && i + 1 < len && bytes[i + 1] == b'>' {
			i += 2;
			continue;
		}
		// Hex string `<...>`.
		if b == b'<' {
			i += 1;
			let mut nibbles = Vec::new();
			while i < len && bytes[i] != b'>' {
				if let Some(v) = hex_nibble(bytes[i]) {
					nibbles.push(v);
				}
				i += 1;
			}
			if i < len && bytes[i] == b'>' {
				i += 1;
			}
			let mut out = Vec::with_capacity(nibbles.len().div_ceil(2));
			let mut j = 0;
			while j < nibbles.len() {
				let hi = nibbles[j];
				let lo = if j + 1 < nibbles.len() {
					nibbles[j + 1]
				} else {
					0
				};
				out.push((hi << 4) | lo);
				j += 2;
			}
			tokens.push(CMapToken::Hex(out));
			continue;
		}
		// Literal string `(...)` — skip balanced parens.
		if b == b'(' {
			i += 1;
			let mut depth = 1usize;
			while i < len && depth > 0 {
				if bytes[i] == b'\\' {
					i = (i + 2).min(len);
					continue;
				}
				if bytes[i] == b'(' {
					depth += 1;
				} else if bytes[i] == b')' {
					depth -= 1;
				}
				i += 1;
			}
			continue;
		}
		if b == b'[' {
			tokens.push(CMapToken::ArrayStart);
			i += 1;
			continue;
		}
		if b == b']' {
			tokens.push(CMapToken::ArrayEnd);
			i += 1;
			continue;
		}
		// Name `/...`.
		if b == b'/' {
			i += 1;
			let start = i;
			while i < len && !is_cmap_delim(bytes[i]) {
				i += 1;
			}
			let name = String::from_utf8_lossy(&bytes[start..i]).into_owned();
			tokens.push(CMapToken::Name(name));
			continue;
		}
		// Skip stray closing angle bracket or braces.
		if matches!(b, b'>' | b'{' | b'}') {
			i += 1;
			continue;
		}
		// Number or keyword.
		let start = i;
		while i < len && !is_cmap_delim(bytes[i]) {
			i += 1;
		}
		let word = String::from_utf8_lossy(&bytes[start..i]);
		if let Ok(n) = word.parse::<i64>() {
			tokens.push(CMapToken::Int(n));
		} else {
			tokens.push(CMapToken::Keyword(word.into_owned()));
		}
	}

	tokens
}

const fn is_cmap_delim(b: u8) -> bool {
	matches!(
		b,
		b' '
			| b'\t'
			| b'\r'
			| b'\n'
			| 0x0c
			| 0x00
			| b'<'
			| b'>'
			| b'['
			| b']'
			| b'('
			| b')'
			| b'{'
			| b'}'
			| b'/'
			| b'%'
	)
}

const fn hex_nibble(b: u8) -> Option<u8> {
	match b {
		b'0'..=b'9' => Some(b - b'0'),
		b'a'..=b'f' => Some(b - b'a' + 10),
		b'A'..=b'F' => Some(b - b'A' + 10),
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn oversized_unicode_targets_do_not_shift_following_mappings() {
		let long = "0041".repeat(MAX_TARGET_BYTES / 2 + 1);
		let src = format!(
			"1 beginbfchar <01> <{long}> endbfchar
			2 beginbfrange <02> <03> <{long}> <04> <05> [<{long}> <0042>] endbfrange"
		);
		let cmap = CMap::parse(src.as_bytes());
		assert_eq!(cmap.bf_map.len(), 1);
		assert_eq!(cmap.lookup_unicode(5), Some("B"));
	}

	#[test]
	fn unicode_mapping_limits_apply_across_overwrites_and_ligatures() {
		let mut cmap = CMap::default();
		let mut budget = MappingBudget { entries: 4, bytes: 4 };
		budget.hex(&mut cmap, 1, b"\0A");
		budget.hex(&mut cmap, 1, b"\0B");
		budget.hex(&mut cmap, 2, b"\0f\0f\0i");
		budget.hex(&mut cmap, 3, b"\0C");
		budget.hex(&mut cmap, 4, b"\0D");
		assert_eq!(cmap.lookup_unicode(1), Some("B"));
		assert_eq!(cmap.lookup_unicode(2), None);
		assert_eq!(cmap.lookup_unicode(3), Some("C"));
		assert_eq!(cmap.lookup_unicode(4), None);
	}

	#[test]
	fn parse_tounicode_bfchar_bfrange_and_surrogates() {
		let src = br"
			/CIDInit /ProcSet findresource begin
			12 dict begin
			begincmap
			/WMode 0 def
			2 begincodespacerange
			<00> <7F>
			<8000> <FFFF>
			endcodespacerange
			2 beginbfchar
			<01> <0041>
			<02> <D83DDE00>
			endbfchar
			2 beginbfrange
			<10> <12> <0061>
			<20> <21> [<00660069> <0066006C>]
			endbfrange
			endcmap
		";
		let cmap = CMap::parse(src);
		assert!(!cmap.is_vertical());
		assert_eq!(cmap.lookup_unicode(0x01), Some("A"));
		assert_eq!(cmap.lookup_unicode(0x02), Some("\u{1F600}"));
		assert_eq!(cmap.lookup_unicode(0x10), Some("a"));
		assert_eq!(cmap.lookup_unicode(0x11), Some("b"));
		assert_eq!(cmap.lookup_unicode(0x12), Some("c"));
		assert_eq!(cmap.lookup_unicode(0x20), Some("fi"));
		assert_eq!(cmap.lookup_unicode(0x21), Some("fl"));

		let decoded = cmap.decode_codes(&[0x01, 0x80, 0x05, 0x10]);
		assert_eq!(decoded, vec![(0x01, 1), (0x8005, 2), (0x10, 1)]);
	}

	#[test]
	fn parse_cid_ranges_and_identity() {
		let src = br"
			/WMode 1 def
			1 begincodespacerange
			<0000> <FFFF>
			endcodespacerange
			1 begincidchar
			<0001> 42
			endcidchar
			1 begincidrange
			<0010> <0015> 100
			endcidrange
		";
		let cmap = CMap::parse(src);
		assert!(cmap.is_vertical());
		assert_eq!(cmap.lookup_cid(0x0001), Some(42));
		assert_eq!(cmap.lookup_cid(0x0010), Some(100));
		assert_eq!(cmap.lookup_cid(0x0015), Some(105));
		assert_eq!(cmap.lookup_cid(0x0016), None);

		let id_h = CMap::identity_h();
		assert!(!id_h.is_vertical());
		assert_eq!(id_h.decode_codes(&[0x00, 0x41, 0x12, 0x34]), vec![(0x0041, 2), (0x1234, 2)]);
		assert_eq!(id_h.lookup_cid(0x1234), Some(0x1234));

		let id_v = CMap::identity_v();
		assert!(id_v.is_vertical());
	}
}
