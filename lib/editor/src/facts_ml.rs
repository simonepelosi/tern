//! Metadata-card fact extraction and content sniffing for ML and scientific
//! data formats: `Safetensors`, `NumPy` arrays (`.npy`) and archives (`.npz`),
//! `ONNX` models (`.onnx`), `GGUF` weights (`.gguf`), and safe non-executing
//! static inspection of Python pickle (`.pkl`/`.pickle`) and `PyTorch`
//! checkpoints (`.pt`/`.pth`).
//!
//! Every parser operates strictly on untrusted byte slices with explicit bounds
//! checks, overflow-checked arithmetic, and hard allocation/iteration caps so
//! truncated, corrupt, or adversarial inputs never panic or spin.

use std::{borrow::Cow, cmp::Reverse, fmt::Write as _, path::Path};

use stencil_archive::{Archive, EntryKind, Format, Limits};
use stencil_hash::{HashMap, HashSet};

use crate::facts::{FactProvider, FactRow, FactSheet};

/// Registered [`FactProvider`] for ML and scientific data formats.
pub const PROVIDER: FactProvider = FactProvider { name: "ml", extract };

/// Maximum `Safetensors` JSON header byte length (16 MiB).
const MAX_SAFETENSORS_HEADER: usize = 16 * 1024 * 1024;
/// Maximum `Safetensors` tensor entries collected.
const MAX_SAFETENSORS_TENSORS: usize = 100_000;
/// Maximum `Safetensors` tensors rendered in the preview table.
const MAX_SAFETENSORS_PREVIEW: usize = 40;
/// Maximum `__metadata__` rows appended to a `Safetensors` card.
const MAX_SAFETENSORS_META_ROWS: usize = 4;
/// Maximum JSON recursion depth for `Safetensors` headers.
const MAX_JSON_DEPTH: usize = 16;
/// Maximum JSON values parsed from a `Safetensors` header.
const MAX_JSON_NODES: usize = 500_000;

/// Maximum `NumPy` `.npy` header byte length (1 MiB).
const MAX_NPY_HEADER: usize = 1024 * 1024;
/// Maximum elements decoded for a 1-D or flat `.npy` value preview.
const MAX_NPY_PREVIEW_ELEMS: usize = 64;
/// Maximum rows decoded for a 2-D `.npy` value preview.
const MAX_NPY_PREVIEW_ROWS: usize = 8;
/// Maximum columns decoded per row in a 2-D `.npy` value preview.
const MAX_NPY_PREVIEW_COLS: usize = 8;
/// Maximum sample elements decoded per array in an `.npz` preview.
const MAX_NPZ_SAMPLE_ELEMS: usize = 6;
/// Maximum `.npy` entries inspected inside an `.npz` archive.
const MAX_NPZ_ENTRIES: usize = 4096;
/// Maximum `.npy` arrays listed in an `.npz` preview.
const MAX_NPZ_PREVIEW: usize = 40;
/// Maximum uncompressed size of a single `.npy` entry decompressed from `.npz`
/// for previewing (16 MiB).
const MAX_NPZ_READ_ENTRY: u64 = 16 << 20;

/// Maximum protobuf fields walked in an `ONNX` `ModelProto` or `GraphProto`.
const MAX_ONNX_FIELDS: usize = 250_000;
/// Maximum `ONNX` inputs or outputs collected.
const MAX_ONNX_IO: usize = 2048;
/// Maximum `ONNX` inputs or outputs shown in preview.
const MAX_ONNX_PREVIEW_IO: usize = 32;
/// Maximum `ONNX` operator histogram entries shown in preview.
const MAX_ONNX_TOP_OPS: usize = 20;
/// Maximum dimensions decoded for a single `ONNX` tensor shape.
const MAX_ONNX_DIMS: usize = 32;

/// Maximum `GGUF` KV metadata entries walked.
const MAX_GGUF_KV: u64 = 65_536;
/// Maximum `GGUF` tensor headers walked.
const MAX_GGUF_TENSORS: u64 = 100_000;
/// Maximum `GGUF` string length accepted (1 MiB).
const MAX_GGUF_STR_LEN: usize = 1024 * 1024;
/// Maximum bytes kept for a stored `GGUF` string value.
const MAX_GGUF_STORED_STR: usize = 512;
/// Maximum elements skipped inside a variable-length `GGUF` array.
const MAX_GGUF_ARRAY_SKIP: u64 = 1_000_000;
/// Maximum nested `GGUF` array depth.
const MAX_GGUF_ARRAY_DEPTH: usize = 4;
/// Maximum dimensions accepted for a `GGUF` tensor.
const MAX_GGUF_DIMS: u32 = 16;
/// Maximum KV entries printed in a `GGUF` preview.
const MAX_GGUF_PREVIEW_KV: usize = 20;
/// Maximum tensor lines printed in a `GGUF` preview.
const MAX_GGUF_PREVIEW_TENSORS: usize = 30;

/// Maximum pickle opcodes scanned in a single stream.
const MAX_PICKLE_OPS: usize = 500_000;
/// Maximum symbolic stack depth tracked by the pickle scanner.
const MAX_PICKLE_STACK: usize = 4096;
/// Maximum memo entries tracked by the pickle scanner.
const MAX_PICKLE_MEMO: usize = 4096;
/// Maximum distinct `(module, name)` globals collected from a pickle stream.
const MAX_PICKLE_GLOBALS: usize = 1024;
/// Maximum globals printed in a pickle/`PyTorch` preview.
const MAX_PICKLE_PREVIEW_GLOBALS: usize = 40;
/// Maximum archive files listed in a `PyTorch` ZIP preview.
const MAX_PT_PREVIEW_FILES: usize = 30;
/// Maximum `data.pkl` byte size decompressed from a `PyTorch` ZIP (8 MiB).
const MAX_PT_PKL_BYTES: u64 = 8 << 20;
/// Maximum string bytes pushed onto the symbolic pickle stack.
const MAX_PICKLE_STR_KEEP: usize = 256;

/// `Limits` for opening an `.npz` ZIP archive (central directory only).
const NPZ_OPEN_LIMITS: Limits = Limits {
	max_entries:    MAX_NPZ_ENTRIES,
	max_entry_size: 512 << 20,
	max_total_size: 2 << 30,
	max_ratio:      100,
};

/// `Limits` for decompressing one `.npy` entry from an `.npz` archive.
const NPZ_READ_LIMITS: Limits = Limits {
	max_entries:    MAX_NPZ_ENTRIES,
	max_entry_size: MAX_NPZ_READ_ENTRY,
	max_total_size: MAX_NPZ_READ_ENTRY * 2,
	max_ratio:      100,
};

/// `Limits` for opening a `PyTorch` `.pt`/`.pth` ZIP checkpoint.
const PT_OPEN_LIMITS: Limits = Limits {
	max_entries:    16_384,
	max_entry_size: 4 << 30,
	max_total_size: 16 << 30,
	max_ratio:      100,
};

/// `Limits` for decompressing `data.pkl` from a `PyTorch` ZIP checkpoint.
const PT_PKL_READ_LIMITS: Limits = Limits {
	max_entries:    16_384,
	max_entry_size: MAX_PT_PKL_BYTES,
	max_total_size: MAX_PT_PKL_BYTES * 2,
	max_ratio:      100,
};

/// Probes `path` and leading `head` bytes for ML and scientific data formats
/// (`NumPy` `.npy`/`.npz`, `GGUF`, `Safetensors`, `ONNX`, Python pickle, and
/// `PyTorch` checkpoints).
pub fn sniff_magic(path: &Path, head: &[u8]) -> bool {
	if head.is_empty() {
		return false;
	}
	if is_npy_magic(head) || is_gguf_magic(head) {
		return true;
	}
	let Some(ext) = extension_lower(path) else {
		return false;
	};
	match ext.as_str() {
		"safetensors" => is_safetensors_head(head),
		"npz" => is_zip_magic(head),
		"onnx" => is_onnx_head(head),
		"pt" | "pth" => is_zip_magic(head) || is_pickle_head(head),
		"pkl" | "pickle" => is_pickle_head(head),
		_ => false,
	}
}

/// Extracts a [`FactSheet`] for supported ML and scientific formats from
/// `bytes` at `path`.
pub fn extract(path: &Path, bytes: &[u8]) -> Option<FactSheet> {
	if bytes.is_empty() {
		return None;
	}
	if is_npy_magic(bytes) {
		return parse_npy(bytes);
	}
	if is_gguf_magic(bytes) {
		return parse_gguf(bytes);
	}
	let ext = extension_lower(path)?;
	match ext.as_str() {
		"safetensors" => parse_safetensors(bytes),
		"npz" => parse_npz(bytes),
		"onnx" => parse_onnx(bytes),
		"pt" | "pth" => parse_pytorch(bytes),
		"pkl" | "pickle" => parse_pickle(bytes, "Python Pickle"),
		_ => None,
	}
}

// ---------------------------------------------------------------------------
// Shared magic checks & binary / formatting helpers
// ---------------------------------------------------------------------------

/// Lowercased UTF-8 extension of `path`, if any.
fn extension_lower(path: &Path) -> Option<String> {
	path.extension()?.to_str().map(str::to_ascii_lowercase)
}

/// Whether `head` begins with the ZIP local-file or empty-archive signature.
fn is_zip_magic(head: &[u8]) -> bool {
	head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06")
}

/// Whether `head` starts with a `NumPy` `.npy` magic and supported version.
fn is_npy_magic(head: &[u8]) -> bool {
	head.len() >= 10 && head.starts_with(b"\x93NUMPY") && matches!(head[6], 1..=3) && head[7] == 0
}

/// Whether `head` starts with the `GGUF` magic and version 2 or 3.
fn is_gguf_magic(head: &[u8]) -> bool {
	head.len() >= 8 && head.starts_with(b"GGUF") && matches!(read_u32_le(head, 4), Some(2 | 3))
}

/// Whether `head` looks like a valid `Safetensors` header prefix.
fn is_safetensors_head(head: &[u8]) -> bool {
	let Some(header_len) = read_u64_le(head, 0).and_then(|n| usize::try_from(n).ok()) else {
		return false;
	};
	if !(2..=MAX_SAFETENSORS_HEADER).contains(&header_len) {
		return false;
	}
	let avail = head.len().saturating_sub(8);
	if avail == 0 {
		return false;
	}
	let sample = &head[8..8 + avail.min(header_len)];
	if sample.contains(&0) || sample.trim_ascii_start().first() != Some(&b'{') {
		return false;
	}
	if avail >= header_len {
		std::str::from_utf8(sample).is_ok_and(|text| text.trim_ascii_end().ends_with('}'))
	} else {
		valid_utf8_prefix(sample)
	}
}

/// Returns `true` if `bytes` is valid UTF-8 except possibly an incomplete final
/// multi-byte code point (up to 3 bytes).
pub(crate) const fn valid_utf8_prefix(bytes: &[u8]) -> bool {
	match std::str::from_utf8(bytes) {
		Ok(_) => true,
		Err(err) => err.error_len().is_none() && bytes.len() - err.valid_up_to() < 4,
	}
}

/// Pushes a non-empty [`FactRow`] onto `rows`.
fn push_row(rows: &mut Vec<FactRow>, label: &str, value: impl Into<String>) {
	let value = value.into();
	if !value.is_empty() {
		rows.push(FactRow { label: label.to_owned(), value });
	}
}

/// Returns a bounded subslice `bytes[off..off + len]`.
fn slice(bytes: &[u8], off: usize, len: usize) -> Option<&[u8]> {
	let end = off.checked_add(len)?;
	bytes.get(off..end)
}

/// Reads a `u8` at `off`.
fn read_u8(bytes: &[u8], off: usize) -> Option<u8> {
	bytes.get(off).copied()
}

/// Reads a little-endian `u16` at `off`.
fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
	let arr: [u8; 2] = slice(bytes, off, 2)?.try_into().ok()?;
	Some(u16::from_le_bytes(arr))
}

/// Reads a big-endian `u16` at `off`.
fn read_u16_be(bytes: &[u8], off: usize) -> Option<u16> {
	let arr: [u8; 2] = slice(bytes, off, 2)?.try_into().ok()?;
	Some(u16::from_be_bytes(arr))
}

/// Reads a little-endian `u32` at `off`.
fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
	let arr: [u8; 4] = slice(bytes, off, 4)?.try_into().ok()?;
	Some(u32::from_le_bytes(arr))
}

/// Reads a big-endian `u32` at `off`.
fn read_u32_be(bytes: &[u8], off: usize) -> Option<u32> {
	let arr: [u8; 4] = slice(bytes, off, 4)?.try_into().ok()?;
	Some(u32::from_be_bytes(arr))
}

/// Reads a little-endian `u64` at `off`.
fn read_u64_le(bytes: &[u8], off: usize) -> Option<u64> {
	let arr: [u8; 8] = slice(bytes, off, 8)?.try_into().ok()?;
	Some(u64::from_le_bytes(arr))
}

/// Reads a big-endian `u64` at `off`.
fn read_u64_be(bytes: &[u8], off: usize) -> Option<u64> {
	let arr: [u8; 8] = slice(bytes, off, 8)?.try_into().ok()?;
	Some(u64::from_be_bytes(arr))
}

/// Formats an integer with ASCII comma thousands separators (`4096` → `4,096`).
fn format_int_commas(n: u128) -> String {
	let raw = n.to_string();
	let len = raw.len();
	if len <= 3 {
		return raw;
	}
	let mut out = String::with_capacity(len + len / 3);
	for (i, ch) in raw.chars().enumerate() {
		if i > 0 && (len - i).is_multiple_of(3) {
			out.push(',');
		}
		out.push(ch);
	}
	out
}

/// Formats a parameter count concisely (`7.24B`, `125.4M`, or `4,096`).
fn format_params(n: u128) -> String {
	if n >= 1_000_000_000_000 {
		format!("{:.2}T", n as f64 / 1e12)
	} else if n >= 1_000_000_000 {
		format!("{:.2}B", n as f64 / 1e9)
	} else if n >= 1_000_000 {
		format!("{:.1}M", n as f64 / 1e6)
	} else {
		format_int_commas(n)
	}
}

/// Computes the checked element count for a tensor `shape` (1 for a 0-D
/// scalar).
fn shape_elements(shape: &[u64]) -> Option<u128> {
	let mut total = 1u128;
	for &dim in shape {
		total = total.checked_mul(u128::from(dim))?;
	}
	Some(total)
}

/// Formats a tensor shape as `[d0, d1, …]`.
fn format_bracket_shape(shape: &[u64]) -> String {
	let mut out = String::from("[");
	for (i, dim) in shape.iter().enumerate() {
		if i > 0 {
			out.push_str(", ");
		}
		let _ = write!(out, "{dim}");
	}
	out.push(']');
	out
}

/// Formats a `NumPy` array shape for a metadata row (`1024 × 768`, `(10,)`, or
/// `()`).
fn format_npy_shape(shape: &[u64]) -> String {
	match shape {
		[] => String::from("()"),
		[only] => format!("({only},)"),
		many => {
			let mut out = String::new();
			for (i, dim) in many.iter().enumerate() {
				if i > 0 {
					out.push_str(" × ");
				}
				let _ = write!(out, "{dim}");
			}
			out
		},
	}
}

/// Formats a histogram `counts` as `"K1 ×N1, K2 ×N2"` sorted by descending
/// count then ascending key.
fn format_histogram(counts: &HashMap<String, usize>, max_items: usize) -> String {
	if counts.is_empty() {
		return String::new();
	}
	let mut entries: Vec<(&str, usize)> = counts.iter().map(|(k, &v)| (k.as_str(), v)).collect();
	entries.sort_by(|(ka, va), (kb, vb)| Reverse(*va).cmp(&Reverse(*vb)).then_with(|| ka.cmp(kb)));
	let mut out = String::new();
	let shown = entries.len().min(max_items);
	for (i, &(k, v)) in entries.iter().take(shown).enumerate() {
		if i > 0 {
			out.push_str(", ");
		}
		let _ = write!(out, "{k} ×{v}");
	}
	if entries.len() > shown {
		let _ = write!(out, ", … (+{})", entries.len() - shown);
	}
	out
}

/// Converts IEEE 754 binary16 bits to `f32`.
const fn f16_to_f32(bits: u16) -> f32 {
	let sign = ((bits & 0x8000) as u32) << 16;
	let exp = ((bits >> 10) & 0x1f) as u32;
	let frac = (bits & 0x03ff) as u32;
	let f32_bits = if exp == 0 {
		if frac == 0 {
			sign
		} else {
			let mut mant = frac;
			let mut shift_exp = 127u32 - 14;
			while (mant & 0x0400) == 0 {
				mant <<= 1;
				shift_exp -= 1;
			}
			mant &= 0x03ff;
			sign | (shift_exp << 23) | (mant << 13)
		}
	} else if exp == 0x1f {
		sign | 0x7f80_0000 | (frac << 13)
	} else {
		sign | ((exp + (127 - 15)) << 23) | (frac << 13)
	};
	f32::from_bits(f32_bits)
}

/// Formats a floating-point scalar concisely for previews.
fn format_float(v: f64) -> String {
	if v.is_nan() {
		return String::from("NaN");
	}
	if v.is_infinite() {
		return if v.is_sign_positive() {
			String::from("inf")
		} else {
			String::from("-inf")
		};
	}
	let v = if v == 0.0 { 0.0 } else { v };
	let abs = v.abs();
	if abs != 0.0 && !(1e-4..1e7).contains(&abs) {
		return format!("{v:.4e}");
	}
	let raw = format!("{v:.6}");
	let trimmed = raw.trim_end_matches('0');
	if let Some(whole) = trimmed.strip_suffix('.') {
		format!("{whole}.0")
	} else {
		trimmed.to_owned()
	}
}

/// Truncates `text` to at most `max_chars` Unicode scalar values, appending `…`
/// when truncated.
fn truncate_chars(text: &str, max_chars: usize) -> String {
	if max_chars == 0 {
		return String::new();
	}
	let mut iter = text.char_indices();
	if let Some((idx, _)) = iter.nth(max_chars) {
		let cut = text[..idx]
			.char_indices()
			.next_back()
			.map_or(0, |(pos, _)| pos);
		let mut out = String::with_capacity(cut + 3);
		out.push_str(&text[..cut]);
		out.push('…');
		out
	} else {
		text.to_owned()
	}
}

/// ASCII case-insensitive `ends_with`.
fn has_ascii_suffix(s: &str, suffix: &str) -> bool {
	strip_ascii_suffix(s, suffix).is_some()
}

/// ASCII case-insensitive `strip_suffix`.
fn strip_ascii_suffix<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
	let at = s.len().checked_sub(suffix.len())?;
	let (prefix, tail) = s.split_at_checked(at)?;
	tail.eq_ignore_ascii_case(suffix).then_some(prefix)
}

// ---------------------------------------------------------------------------
// Minimal bounded RFC 8259 JSON parser (for Safetensors headers)
// ---------------------------------------------------------------------------

/// A parsed JSON value with bounded structure.
#[derive(Debug)]
enum JsonVal {
	Null,
	Bool(bool),
	Uint(u64),
	RawNum(String),
	Str(String),
	Array(Vec<Self>),
	Object(Vec<(String, Self)>),
}

impl JsonVal {
	/// Returns the string slice if this is [`Self::Str`].
	const fn as_str(&self) -> Option<&str> {
		match self {
			Self::Str(s) => Some(s.as_str()),
			_ => None,
		}
	}

	/// Returns the unsigned integer if this is [`Self::Uint`].
	const fn as_u64(&self) -> Option<u64> {
		match self {
			Self::Uint(n) => Some(*n),
			_ => None,
		}
	}

	/// Returns the array elements if this is [`Self::Array`].
	const fn as_array(&self) -> Option<&[Self]> {
		match self {
			Self::Array(items) => Some(items.as_slice()),
			_ => None,
		}
	}

	/// Returns the object entries if this is [`Self::Object`].
	const fn as_object(&self) -> Option<&[(String, Self)]> {
		match self {
			Self::Object(pairs) => Some(pairs.as_slice()),
			_ => None,
		}
	}

	/// Formats scalar values as a string for `__metadata__` display.
	fn to_meta_string(&self) -> Option<String> {
		match self {
			Self::Str(s) => Some(s.clone()),
			Self::Uint(n) => Some(n.to_string()),
			Self::RawNum(s) => Some(s.clone()),
			Self::Bool(b) => Some(b.to_string()),
			Self::Null | Self::Array(_) | Self::Object(_) => None,
		}
	}
}

/// Recursive-descent RFC 8259 JSON parser with strict depth and node budgets.
struct JsonParser<'a> {
	src:   &'a [u8],
	pos:   usize,
	nodes: usize,
}

impl<'a> JsonParser<'a> {
	/// Parses `text` into a single [`JsonVal`], rejecting trailing tokens.
	fn parse(text: &'a str) -> Option<JsonVal> {
		let mut p = Self { src: text.as_bytes(), pos: 0, nodes: 0 };
		let val = p.parse_value(0)?;
		p.skip_ws();
		(p.pos == p.src.len()).then_some(val)
	}

	/// Advances past JSON whitespace (` `, `\t`, `\r`, `\n`).
	fn skip_ws(&mut self) {
		while let Some(&b) = self.src.get(self.pos) {
			if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
				self.pos += 1;
			} else {
				break;
			}
		}
	}

	/// Parses any JSON value within depth/node limits.
	fn parse_value(&mut self, depth: usize) -> Option<JsonVal> {
		if depth > MAX_JSON_DEPTH || self.nodes >= MAX_JSON_NODES {
			return None;
		}
		self.nodes += 1;
		self.skip_ws();
		let b = *self.src.get(self.pos)?;
		match b {
			b'{' => self.parse_object(depth + 1),
			b'[' => self.parse_array(depth + 1),
			b'"' => self.parse_string().map(JsonVal::Str),
			b't' => self.consume_lit(b"true").then_some(JsonVal::Bool(true)),
			b'f' => self.consume_lit(b"false").then_some(JsonVal::Bool(false)),
			b'n' => self.consume_lit(b"null").then_some(JsonVal::Null),
			b'-' | b'0'..=b'9' => self.parse_number(),
			_ => None,
		}
	}

	/// Consumes `lit` at the current cursor position.
	fn consume_lit(&mut self, lit: &[u8]) -> bool {
		if self
			.src
			.get(self.pos..)
			.is_some_and(|rest| rest.starts_with(lit))
		{
			self.pos += lit.len();
			true
		} else {
			false
		}
	}

	/// Parses a JSON object `{ "k": v, … }`.
	fn parse_object(&mut self, depth: usize) -> Option<JsonVal> {
		self.pos += 1;
		self.skip_ws();
		let mut pairs = Vec::new();
		if self.src.get(self.pos) == Some(&b'}') {
			self.pos += 1;
			return Some(JsonVal::Object(pairs));
		}
		loop {
			self.skip_ws();
			if self.src.get(self.pos) != Some(&b'"') {
				return None;
			}
			let key = self.parse_string()?;
			self.skip_ws();
			if self.src.get(self.pos) != Some(&b':') {
				return None;
			}
			self.pos += 1;
			let val = self.parse_value(depth)?;
			pairs.push((key, val));
			self.skip_ws();
			match self.src.get(self.pos)? {
				b',' => self.pos += 1,
				b'}' => {
					self.pos += 1;
					return Some(JsonVal::Object(pairs));
				},
				_ => return None,
			}
		}
	}

	/// Parses a JSON array `[ v0, v1, … ]`.
	fn parse_array(&mut self, depth: usize) -> Option<JsonVal> {
		self.pos += 1;
		self.skip_ws();
		let mut items = Vec::new();
		if self.src.get(self.pos) == Some(&b']') {
			self.pos += 1;
			return Some(JsonVal::Array(items));
		}
		loop {
			let val = self.parse_value(depth)?;
			items.push(val);
			self.skip_ws();
			match self.src.get(self.pos)? {
				b',' => self.pos += 1,
				b']' => {
					self.pos += 1;
					return Some(JsonVal::Array(items));
				},
				_ => return None,
			}
		}
	}

	/// Parses a JSON string including standard and `\uXXXX` escapes.
	fn parse_string(&mut self) -> Option<String> {
		self.pos += 1;
		let mut out = String::new();
		let mut run_start = self.pos;
		while let Some(&b) = self.src.get(self.pos) {
			match b {
				b'"' => {
					if run_start < self.pos {
						out.push_str(std::str::from_utf8(&self.src[run_start..self.pos]).ok()?);
					}
					self.pos += 1;
					return Some(out);
				},
				b'\\' => {
					if run_start < self.pos {
						out.push_str(std::str::from_utf8(&self.src[run_start..self.pos]).ok()?);
					}
					self.pos += 1;
					out.push(self.parse_escape()?);
					run_start = self.pos;
				},
				0x00..=0x1f => return None,
				_ => self.pos += 1,
			}
		}
		None
	}

	/// Parses one backslash escape sequence inside a JSON string.
	fn parse_escape(&mut self) -> Option<char> {
		let esc = *self.src.get(self.pos)?;
		self.pos += 1;
		match esc {
			b'"' => Some('"'),
			b'\\' => Some('\\'),
			b'/' => Some('/'),
			b'b' => Some('\u{0008}'),
			b'f' => Some('\u{000c}'),
			b'n' => Some('\n'),
			b'r' => Some('\r'),
			b't' => Some('\t'),
			b'u' => self.parse_unicode_escape(),
			_ => None,
		}
	}

	/// Parses a `\uXXXX` escape (joining UTF-16 surrogate pairs when present).
	fn parse_unicode_escape(&mut self) -> Option<char> {
		let code = self.parse_hex4()?;
		if (0xd800..=0xdbff).contains(&code) {
			if slice(self.src, self.pos, 2) != Some(b"\\u") {
				return None;
			}
			self.pos += 2;
			let low = self.parse_hex4()?;
			if !(0xdc00..=0xdfff).contains(&low) {
				return None;
			}
			let combined = 0x1_0000 + ((u32::from(code) - 0xd800) << 10) + (u32::from(low) - 0xdc00);
			char::from_u32(combined)
		} else if (0xdc00..=0xdfff).contains(&code) {
			None
		} else {
			char::from_u32(u32::from(code))
		}
	}

	/// Parses 4 hex digits for a `\uXXXX` escape.
	fn parse_hex4(&mut self) -> Option<u16> {
		let hex = std::str::from_utf8(slice(self.src, self.pos, 4)?).ok()?;
		self.pos += 4;
		u16::from_str_radix(hex, 16).ok()
	}

	/// Advances past one or more ASCII digits.
	fn eat_digits(&mut self) -> bool {
		let start = self.pos;
		while self.src.get(self.pos).is_some_and(u8::is_ascii_digit) {
			self.pos += 1;
		}
		self.pos > start
	}

	/// Parses a JSON number into `Uint` (for non-negative integers) or `RawNum`.
	fn parse_number(&mut self) -> Option<JsonVal> {
		let start = self.pos;
		let mut is_plain_uint = true;
		if self.src.get(self.pos) == Some(&b'-') {
			is_plain_uint = false;
			self.pos += 1;
		}
		match self.src.get(self.pos)? {
			b'0' => self.pos += 1,
			b'1'..=b'9' => {
				self.eat_digits();
			},
			_ => return None,
		}
		if self.src.get(self.pos) == Some(&b'.') {
			is_plain_uint = false;
			self.pos += 1;
			if !self.eat_digits() {
				return None;
			}
		}
		if matches!(self.src.get(self.pos), Some(b'e' | b'E')) {
			is_plain_uint = false;
			self.pos += 1;
			if matches!(self.src.get(self.pos), Some(b'+' | b'-')) {
				self.pos += 1;
			}
			if !self.eat_digits() {
				return None;
			}
		}
		let raw = std::str::from_utf8(&self.src[start..self.pos]).ok()?;
		if is_plain_uint && let Ok(n) = raw.parse::<u64>() {
			return Some(JsonVal::Uint(n));
		}
		Some(JsonVal::RawNum(raw.to_owned()))
	}
}

// ---------------------------------------------------------------------------
// 1. Safetensors (`.safetensors`)
// ---------------------------------------------------------------------------

/// One tensor entry parsed from a `Safetensors` JSON header.
struct SafetensorEntry {
	name:  String,
	dtype: String,
	shape: Vec<u64>,
	bytes: u64,
}

/// Parses one tensor object `{dtype, shape, data_offsets}` from a `Safetensors`
/// JSON header.
fn parse_safetensor_entry(name: &str, val: &JsonVal) -> Option<(SafetensorEntry, u128)> {
	let fields = val.as_object()?;
	let mut dtype: Option<&str> = None;
	let mut shape: Option<Vec<u64>> = None;
	let mut offsets: Option<(u64, u64)> = None;
	for (fk, fv) in fields {
		match fk.as_str() {
			"dtype" => dtype = fv.as_str(),
			"shape" => {
				let arr = fv.as_array()?;
				let mut dims = Vec::with_capacity(arr.len().min(32));
				for d in arr {
					dims.push(d.as_u64()?);
				}
				shape = Some(dims);
			},
			"data_offsets" => {
				let arr = fv.as_array()?;
				if arr.len() != 2 {
					return None;
				}
				offsets = Some((arr[0].as_u64()?, arr[1].as_u64()?));
			},
			_ => {},
		}
	}
	let dtype = dtype?.to_owned();
	let shape = shape?;
	let (start, end) = offsets?;
	if end < start {
		return None;
	}
	let elems = shape_elements(&shape)?;
	Some((SafetensorEntry { name: name.to_owned(), dtype, shape, bytes: end - start }, elems))
}

/// Appends up to [`MAX_SAFETENSORS_META_ROWS`] `__metadata__` entries onto
/// `rows`, prioritizing well-known keys.
fn append_safetensors_meta_rows(rows: &mut Vec<FactRow>, metadata: &[(String, String)]) {
	const PRIORITY: &[&str] = &["format", "framework", "pt_version", "architecture", "license"];
	let mut added = 0usize;
	let mut used: HashSet<&str> = HashSet::default();

	for &pk in PRIORITY {
		if added >= MAX_SAFETENSORS_META_ROWS {
			return;
		}
		if let Some((k, v)) = metadata.iter().find(|(k, _)| k.eq_ignore_ascii_case(pk)) {
			push_row(rows, &format_safetensors_meta_label(k), truncate_chars(v, 120));
			used.insert(k.as_str());
			added += 1;
		}
	}
	let mut rest: Vec<(&str, &str)> = metadata
		.iter()
		.filter(|(k, _)| !used.contains(k.as_str()))
		.map(|(k, v)| (k.as_str(), v.as_str()))
		.collect();
	rest.sort_by_key(|(k, _)| *k);
	for (k, v) in rest.into_iter().take(MAX_SAFETENSORS_META_ROWS - added) {
		push_row(rows, &format_safetensors_meta_label(k), truncate_chars(v, 120));
	}
}

/// Extracts metadata and an aligned tensor table from a `.safetensors` file.
fn parse_safetensors(bytes: &[u8]) -> Option<FactSheet> {
	let header_len = usize::try_from(read_u64_le(bytes, 0)?).ok()?;
	if !(2..=MAX_SAFETENSORS_HEADER).contains(&header_len) {
		return None;
	}
	let header_str = std::str::from_utf8(slice(bytes, 8, header_len)?).ok()?;
	let root = JsonParser::parse(header_str)?;
	let obj = root.as_object()?;

	let mut tensors = Vec::new();
	let mut metadata: Vec<(String, String)> = Vec::new();
	let mut dtypes: HashMap<String, usize> = HashMap::default();
	let mut total_params = 0u128;

	for (key, val) in obj {
		if key == "__metadata__" {
			if let Some(meta_pairs) = val.as_object() {
				for (mk, mv) in meta_pairs {
					if let Some(s) = mv.to_meta_string()
						&& !s.is_empty()
					{
						metadata.push((mk.clone(), s));
					}
				}
			}
			continue;
		}
		if tensors.len() >= MAX_SAFETENSORS_TENSORS {
			continue;
		}
		let (entry, elems) = parse_safetensor_entry(key, val)?;
		total_params = total_params.saturating_add(elems);
		*dtypes.entry(entry.dtype.clone()).or_insert(0) += 1;
		tensors.push(entry);
	}

	tensors.sort_by(|a, b| a.name.cmp(&b.name));

	let mut rows = Vec::new();
	push_row(&mut rows, "Tensors", format_int_commas(tensors.len() as u128));
	push_row(&mut rows, "Parameters", format_params(total_params));
	if !dtypes.is_empty() {
		let summary = if dtypes.len() == 1 {
			dtypes.keys().next().cloned().unwrap_or_default()
		} else {
			format_histogram(&dtypes, 6)
		};
		push_row(&mut rows, "Dtypes", summary);
	}
	append_safetensors_meta_rows(&mut rows, &metadata);

	let text_preview = format_safetensors_preview(&tensors);
	Some(FactSheet {
		kind: Some(String::from("Safetensors")),
		rows,
		text_preview,
		..FactSheet::default()
	})
}

/// Formats a `Safetensors` `__metadata__` key into a clean card row label.
fn format_safetensors_meta_label(key: &str) -> String {
	match key.to_ascii_lowercase().as_str() {
		"format" => String::from("Format"),
		"framework" => String::from("Framework"),
		"tensors" | "parameters" | "dtypes" | "kind" | "size" | "modified" => {
			format!("Metadata ({key})")
		},
		_ => {
			let mut out = String::with_capacity(key.len());
			for (i, ch) in key.chars().enumerate() {
				if ch == '_' {
					out.push(' ');
				} else if i == 0 {
					out.extend(ch.to_uppercase());
				} else {
					out.push(ch);
				}
			}
			out
		},
	}
}

/// Builds an aligned tensor table preview for up to [`MAX_SAFETENSORS_PREVIEW`]
/// tensors.
fn format_safetensors_preview(tensors: &[SafetensorEntry]) -> Option<String> {
	if tensors.is_empty() {
		return None;
	}
	let shown = tensors.len().min(MAX_SAFETENSORS_PREVIEW);
	let rows: Vec<(String, &str, String, String)> = tensors[..shown]
		.iter()
		.map(|t| {
			(
				truncate_chars(&t.name, 48),
				t.dtype.as_str(),
				format_bracket_shape(&t.shape),
				crate::human_size(t.bytes),
			)
		})
		.collect();

	let name_w = rows
		.iter()
		.map(|(n, ..)| n.chars().count())
		.max()
		.unwrap_or(4)
		.max(4);
	let dtype_w = rows
		.iter()
		.map(|(_, d, ..)| d.len())
		.max()
		.unwrap_or(5)
		.max(5);
	let shape_w = rows
		.iter()
		.map(|(_, _, s, _)| s.len())
		.max()
		.unwrap_or(5)
		.max(5);

	let mut out = String::new();
	let _ = writeln!(out, "{:<name_w$}  {:<dtype_w$}  {:<shape_w$}  Size", "Name", "Dtype", "Shape");
	for (name, dtype, shape, size) in &rows {
		let pad = " ".repeat(name_w.saturating_sub(name.chars().count()));
		let _ = writeln!(out, "{name}{pad}  {dtype:<dtype_w$}  {shape:<shape_w$}  {size}");
	}
	if tensors.len() > shown {
		let rem = tensors.len() - shown;
		let noun = if rem == 1 { "tensor" } else { "tensors" };
		let _ = write!(out, "… and {rem} more {noun}");
	} else if out.ends_with('\n') {
		out.pop();
	}
	Some(out)
}

// ---------------------------------------------------------------------------
// 2. NumPy array (`.npy`)
// ---------------------------------------------------------------------------

/// Byte order encoded in a `NumPy` dtype descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NpyEndian {
	Little,
	Big,
}

/// Scalar `NumPy` numeric/boolean dtypes that can be previewed safely.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NpyScalar {
	Bool,
	I8,
	I16(NpyEndian),
	I32(NpyEndian),
	I64(NpyEndian),
	U8,
	U16(NpyEndian),
	U32(NpyEndian),
	U64(NpyEndian),
	F16(NpyEndian),
	F32(NpyEndian),
	F64(NpyEndian),
}

impl NpyScalar {
	/// Element byte width.
	const fn byte_size(self) -> usize {
		match self {
			Self::Bool | Self::I8 | Self::U8 => 1,
			Self::I16(_) | Self::U16(_) | Self::F16(_) => 2,
			Self::I32(_) | Self::U32(_) | Self::F32(_) => 4,
			Self::I64(_) | Self::U64(_) | Self::F64(_) => 8,
		}
	}

	/// Reads a 16-bit word in `endian` byte order.
	fn u16_at(data: &[u8], off: usize, endian: NpyEndian) -> Option<u16> {
		match endian {
			NpyEndian::Little => read_u16_le(data, off),
			NpyEndian::Big => read_u16_be(data, off),
		}
	}

	/// Reads a 32-bit word in `endian` byte order.
	fn u32_at(data: &[u8], off: usize, endian: NpyEndian) -> Option<u32> {
		match endian {
			NpyEndian::Little => read_u32_le(data, off),
			NpyEndian::Big => read_u32_be(data, off),
		}
	}

	/// Reads a 64-bit word in `endian` byte order.
	fn u64_at(data: &[u8], off: usize, endian: NpyEndian) -> Option<u64> {
		match endian {
			NpyEndian::Little => read_u64_le(data, off),
			NpyEndian::Big => read_u64_be(data, off),
		}
	}

	/// Decodes one element at byte offset `off` inside `data`.
	fn decode_at(self, data: &[u8], off: usize) -> Option<String> {
		match self {
			Self::Bool => Some(if read_u8(data, off)? != 0 {
				String::from("True")
			} else {
				String::from("False")
			}),
			Self::I8 => Some((read_u8(data, off)? as i8).to_string()),
			Self::U8 => Some(read_u8(data, off)?.to_string()),
			Self::I16(e) => Some((Self::u16_at(data, off, e)? as i16).to_string()),
			Self::U16(e) => Some(Self::u16_at(data, off, e)?.to_string()),
			Self::I32(e) => Some((Self::u32_at(data, off, e)? as i32).to_string()),
			Self::U32(e) => Some(Self::u32_at(data, off, e)?.to_string()),
			Self::I64(e) => Some((Self::u64_at(data, off, e)? as i64).to_string()),
			Self::U64(e) => Some(Self::u64_at(data, off, e)?.to_string()),
			Self::F16(e) => Some(format_float(f64::from(f16_to_f32(Self::u16_at(data, off, e)?)))),
			Self::F32(e) => Some(format_float(f64::from(f32::from_bits(Self::u32_at(data, off, e)?)))),
			Self::F64(e) => Some(format_float(f64::from_bits(Self::u64_at(data, off, e)?))),
		}
	}
}

/// Parsed `.npy` header metadata.
struct NpyHeader {
	major:         u8,
	minor:         u8,
	descr:         String,
	friendly_type: String,
	scalar:        Option<NpyScalar>,
	fortran_order: bool,
	shape:         Vec<u64>,
	data_offset:   usize,
}

/// Parses a `NumPy` `.npy` binary header without allocating the array payload.
fn parse_npy_header(bytes: &[u8]) -> Option<NpyHeader> {
	if !is_npy_magic(bytes) {
		return None;
	}
	let major = bytes[6];
	let minor = bytes[7];
	let (header_start, header_len) = match major {
		1 => (10usize, usize::from(read_u16_le(bytes, 8)?)),
		2 | 3 => (12usize, usize::try_from(read_u32_le(bytes, 8)?).ok()?),
		_ => return None,
	};
	if header_len == 0 || header_len > MAX_NPY_HEADER {
		return None;
	}
	let header_bytes = slice(bytes, header_start, header_len)?;
	let header_str: Cow<'_, str> = match std::str::from_utf8(header_bytes) {
		Ok(s) => Cow::Borrowed(s),
		Err(_) if major < 3 => Cow::Owned(header_bytes.iter().map(|&b| char::from(b)).collect()),
		Err(_) => return None,
	};
	let (descr, fortran_order, shape) = parse_npy_dict(&header_str)?;
	let (friendly_type, scalar) = interpret_npy_descr(&descr);
	let data_offset = header_start.checked_add(header_len)?;
	Some(NpyHeader { major, minor, descr, friendly_type, scalar, fortran_order, shape, data_offset })
}

/// Parses the Python dict literal stored in an `.npy` header (`{'descr': ...,
/// 'fortran_order': ..., 'shape': ...}`).
fn parse_npy_dict(header: &str) -> Option<(String, bool, Vec<u64>)> {
	let inner = header.trim().strip_prefix('{')?.strip_suffix('}')?.trim();

	let mut descr: Option<String> = None;
	let mut fortran_order: Option<bool> = None;
	let mut shape: Option<Vec<u64>> = None;

	for entry in split_py_top_level(inner, b',') {
		let entry = entry.trim();
		if entry.is_empty() {
			continue;
		}
		let (raw_key, raw_val) = split_py_key_val(entry)?;
		let key = unquote_py_str(raw_key.trim())?;
		let val = raw_val.trim();
		match key.as_str() {
			"descr" => {
				if let Some(s) = unquote_py_str(val) {
					descr = Some(s);
				} else if val.starts_with('[') && val.ends_with(']') {
					descr = Some(val.to_owned());
				} else {
					return None;
				}
			},
			"fortran_order" => match val {
				"True" => fortran_order = Some(true),
				"False" => fortran_order = Some(false),
				_ => return None,
			},
			"shape" => shape = Some(parse_py_shape(val)?),
			_ => {},
		}
	}

	Some((descr?, fortran_order?, shape?))
}

/// Splits a Python literal slice on `delim` only at nesting depth 0 outside
/// quotes.
fn split_py_top_level(s: &str, delim: u8) -> Vec<&str> {
	let mut parts = Vec::new();
	let mut start = 0usize;
	let mut depth = 0usize;
	let mut quote: Option<u8> = None;
	let mut escaped = false;
	for (i, &b) in s.as_bytes().iter().enumerate() {
		if let Some(q) = quote {
			if escaped {
				escaped = false;
			} else if b == b'\\' {
				escaped = true;
			} else if b == q {
				quote = None;
			}
			continue;
		}
		match b {
			b'\'' | b'"' => quote = Some(b),
			b'(' | b'[' | b'{' => depth += 1,
			b')' | b']' | b'}' => depth = depth.saturating_sub(1),
			_ if b == delim && depth == 0 => {
				parts.push(&s[start..i]);
				start = i + 1;
			},
			_ => {},
		}
	}
	parts.push(&s[start..]);
	parts
}

/// Splits a single top-level `key: value` entry in a Python dict literal.
fn split_py_key_val(entry: &str) -> Option<(&str, &str)> {
	let mut quote: Option<u8> = None;
	let mut escaped = false;
	for (i, &b) in entry.as_bytes().iter().enumerate() {
		if let Some(q) = quote {
			if escaped {
				escaped = false;
			} else if b == b'\\' {
				escaped = true;
			} else if b == q {
				quote = None;
			}
			continue;
		}
		match b {
			b'\'' | b'"' => quote = Some(b),
			b':' => return Some((&entry[..i], &entry[i + 1..])),
			_ => {},
		}
	}
	None
}

/// Unquotes a single- or double-quoted Python string literal.
fn unquote_py_str(raw: &str) -> Option<String> {
	let quote = raw.as_bytes().first().copied()?;
	if !matches!(quote, b'\'' | b'"') || raw.len() < 2 || raw.as_bytes().last() != Some(&quote) {
		return None;
	}
	let inner = &raw[1..raw.len() - 1];
	let mut out = String::with_capacity(inner.len());
	let mut chars = inner.chars();
	while let Some(c) = chars.next() {
		if c == '\\' {
			match chars.next()? {
				'n' => out.push('\n'),
				'r' => out.push('\r'),
				't' => out.push('\t'),
				'\\' => out.push('\\'),
				'\'' => out.push('\''),
				'"' => out.push('"'),
				other => out.push(other),
			}
		} else {
			out.push(c);
		}
	}
	Some(out)
}

/// Parses a Python shape tuple such as `()`, `(10,)`, or `(1024, 768)`.
fn parse_py_shape(raw: &str) -> Option<Vec<u64>> {
	let inner = raw.strip_prefix('(')?.strip_suffix(')')?.trim();
	if inner.is_empty() {
		return Some(Vec::new());
	}
	let mut dims = Vec::new();
	for part in inner.split(',') {
		let p = part.trim();
		if p.is_empty() {
			continue;
		}
		if dims.len() >= 64 {
			return None;
		}
		let clean = p.trim_end_matches(['L', 'l']);
		dims.push(clean.parse::<u64>().ok()?);
	}
	Some(dims)
}

/// Maps a `NumPy` `descr` string (e.g. `"<f4"`, `"|b1"`) to a human-readable
/// dtype label and an optional previewable [`NpyScalar`].
fn interpret_npy_descr(descr: &str) -> (String, Option<NpyScalar>) {
	if descr.starts_with('[') {
		return (String::from("structured"), None);
	}
	let (endian, rest) = match descr.as_bytes().first().copied() {
		Some(b'>') => (NpyEndian::Big, &descr[1..]),
		Some(b'<' | b'|' | b'=') => (NpyEndian::Little, &descr[1..]),
		_ => (NpyEndian::Little, descr),
	};
	match rest {
		"b1" => (String::from("bool"), Some(NpyScalar::Bool)),
		"i1" => (String::from("int8"), Some(NpyScalar::I8)),
		"i2" => (String::from("int16"), Some(NpyScalar::I16(endian))),
		"i4" => (String::from("int32"), Some(NpyScalar::I32(endian))),
		"i8" => (String::from("int64"), Some(NpyScalar::I64(endian))),
		"u1" => (String::from("uint8"), Some(NpyScalar::U8)),
		"u2" => (String::from("uint16"), Some(NpyScalar::U16(endian))),
		"u4" => (String::from("uint32"), Some(NpyScalar::U32(endian))),
		"u8" => (String::from("uint64"), Some(NpyScalar::U64(endian))),
		"f2" => (String::from("float16"), Some(NpyScalar::F16(endian))),
		"f4" => (String::from("float32"), Some(NpyScalar::F32(endian))),
		"f8" => (String::from("float64"), Some(NpyScalar::F64(endian))),
		"c8" => (String::from("complex64"), None),
		"c16" => (String::from("complex128"), None),
		"O" => (String::from("object"), None),
		_ => {
			if let Some(n) = rest.strip_prefix('S') {
				(format!("bytes{n}"), None)
			} else if let Some(n) = rest.strip_prefix('U') {
				(format!("str{n}"), None)
			} else if let Some(u) = rest.strip_prefix("M8") {
				(format!("datetime64{u}"), None)
			} else if let Some(u) = rest.strip_prefix("m8") {
				(format!("timedelta64{u}"), None)
			} else if let Some(n) = rest.strip_prefix('V') {
				(format!("void{n}"), None)
			} else {
				(descr.to_owned(), None)
			}
		},
	}
}

/// Decodes a bounded value preview directly from an `.npy` payload without
/// allocating the full array.
fn format_npy_preview(header: &NpyHeader, bytes: &[u8]) -> Option<String> {
	let scalar = header.scalar?;
	let data = bytes.get(header.data_offset..)?;
	let total = shape_elements(&header.shape)?;
	if total == 0 {
		return Some(String::from("[]"));
	}
	match header.shape.as_slice() {
		[] => scalar.decode_at(data, 0),
		[_] => format_npy_flat_preview(scalar, data, total, None),
		[nrows, ncols] => format_npy_2d_preview(scalar, data, *nrows, *ncols, header.fortran_order),
		_ => {
			let order = if header.fortran_order {
				"Fortran-order"
			} else {
				"C-order"
			};
			format_npy_flat_preview(scalar, data, total, Some(order))
		},
	}
}

/// Formats a 1-D or higher-D flat leading-values sample.
fn format_npy_flat_preview(
	scalar: NpyScalar,
	data: &[u8],
	total: u128,
	order_label: Option<&str>,
) -> Option<String> {
	let n =
		usize::try_from(total.min(MAX_NPY_PREVIEW_ELEMS as u128)).unwrap_or(MAX_NPY_PREVIEW_ELEMS);
	let (vals, hit_eof) = decode_flat_sample(scalar, data, scalar.byte_size(), n);
	if vals.is_empty() {
		return None;
	}
	let mut out = match order_label {
		Some(order) => format!("Leading values ({order}): ["),
		None => String::from("["),
	};
	out.push_str(&vals.join(", "));
	if u128::from(vals.len() as u64) < total || hit_eof {
		out.push_str(", …");
	}
	out.push(']');
	Some(out)
}

/// Formats up to [`MAX_NPY_PREVIEW_ROWS`] × [`MAX_NPY_PREVIEW_COLS`] of a 2-D
/// `.npy` array in C or Fortran order.
fn format_npy_2d_preview(
	scalar: NpyScalar,
	data: &[u8],
	nrows: u64,
	ncols: u64,
	fortran_order: bool,
) -> Option<String> {
	let elem_size = scalar.byte_size() as u128;
	let show_rows = usize::try_from(nrows)
		.unwrap_or(MAX_NPY_PREVIEW_ROWS)
		.min(MAX_NPY_PREVIEW_ROWS);
	let show_cols = usize::try_from(ncols)
		.unwrap_or(MAX_NPY_PREVIEW_COLS)
		.min(MAX_NPY_PREVIEW_COLS);
	let mut out = String::from("[");
	let mut decoded_rows = 0usize;
	let mut truncated_rows = false;

	for r in 0..show_rows {
		let (row_vals, row_hit_eof) =
			decode_2d_row(scalar, data, elem_size, r, nrows, ncols, show_cols, fortran_order);
		if row_vals.is_empty() {
			truncated_rows = true;
			break;
		}
		if decoded_rows > 0 {
			out.push_str(",\n ");
		}
		decoded_rows += 1;
		out.push('[');
		out.push_str(&row_vals.join(", "));
		if (row_vals.len() as u64) < ncols || row_hit_eof {
			out.push_str(", …");
		}
		out.push(']');
	}
	if decoded_rows == 0 {
		return None;
	}
	if (decoded_rows as u64) < nrows || truncated_rows {
		out.push_str(",\n …");
	}
	out.push(']');
	Some(out)
}

/// Decodes up to `show_cols` elements of row `r` in a 2-D `.npy` array.
fn decode_2d_row(
	scalar: NpyScalar,
	data: &[u8],
	elem_size: u128,
	r: usize,
	nrows: u64,
	ncols: u64,
	show_cols: usize,
	fortran_order: bool,
) -> (Vec<String>, bool) {
	let mut row_vals = Vec::with_capacity(show_cols);
	for c in 0..show_cols {
		let linear = if fortran_order {
			(c as u128)
				.checked_mul(u128::from(nrows))
				.and_then(|v| v.checked_add(r as u128))
		} else {
			(r as u128)
				.checked_mul(u128::from(ncols))
				.and_then(|v| v.checked_add(c as u128))
		};
		let Some(byte_off) = linear
			.and_then(|l| l.checked_mul(elem_size))
			.and_then(|o| usize::try_from(o).ok())
		else {
			return (row_vals, true);
		};
		if let Some(val) = scalar.decode_at(data, byte_off) {
			row_vals.push(val);
		} else {
			return (row_vals, true);
		}
	}
	(row_vals, false)
}

/// Decodes up to `count` sequential elements from `data`, returning the decoded
/// strings and whether EOF was reached early.
fn decode_flat_sample(
	scalar: NpyScalar,
	data: &[u8],
	elem_size: usize,
	count: usize,
) -> (Vec<String>, bool) {
	let mut vals = Vec::with_capacity(count);
	for i in 0..count {
		let Some(off) = i.checked_mul(elem_size) else {
			return (vals, true);
		};
		if let Some(v) = scalar.decode_at(data, off) {
			vals.push(v);
		} else {
			return (vals, true);
		}
	}
	(vals, false)
}

/// Formats a compact inline sample `[v0, v1, …]` for an `.npz` array entry.
fn format_npy_inline_sample(header: &NpyHeader, bytes: &[u8], max_elems: usize) -> Option<String> {
	let scalar = header.scalar?;
	let data = bytes.get(header.data_offset..)?;
	let total = shape_elements(&header.shape)?;
	if total == 0 {
		return Some(String::from("[]"));
	}
	let n = usize::try_from(total.min(max_elems as u128)).unwrap_or(max_elems);
	let (vals, hit_eof) = decode_flat_sample(scalar, data, scalar.byte_size(), n);
	if vals.is_empty() {
		return None;
	}
	let mut out = String::from("[");
	out.push_str(&vals.join(", "));
	if u128::from(vals.len() as u64) < total || hit_eof {
		out.push_str(", …");
	}
	out.push(']');
	Some(out)
}

/// Extracts metadata and leading values from a `NumPy` `.npy` file.
fn parse_npy(bytes: &[u8]) -> Option<FactSheet> {
	let header = parse_npy_header(bytes)?;
	let elems = shape_elements(&header.shape)?;

	let dtype_display = if header.friendly_type == header.descr {
		header.descr.clone()
	} else {
		format!("{} ({})", header.friendly_type, header.descr)
	};

	let mut rows = Vec::new();
	push_row(&mut rows, "Format", format!("NPY v{}.{}", header.major, header.minor));
	push_row(&mut rows, "Shape", format_npy_shape(&header.shape));
	push_row(&mut rows, "Dtype", dtype_display);
	push_row(&mut rows, "Elements", format_int_commas(elems));
	push_row(&mut rows, "Order", if header.fortran_order { "Fortran" } else { "C" });

	let text_preview = format_npy_preview(&header, bytes);
	Some(FactSheet {
		kind: Some(String::from("NumPy Array")),
		rows,
		text_preview,
		..FactSheet::default()
	})
}

// ---------------------------------------------------------------------------
// 3. NumPy ZIP archive (`.npz`)
// ---------------------------------------------------------------------------

/// Extracts per-array metadata and samples from a `NumPy` `.npz` ZIP archive.
fn parse_npz(bytes: &[u8]) -> Option<FactSheet> {
	let archive = Archive::open(bytes, Format::Zip, NPZ_OPEN_LIMITS).ok()?;
	let file_entries: Vec<_> = archive
		.entries()
		.iter()
		.filter(|e| e.kind == EntryKind::File)
		.collect();

	let npy_entries: Vec<_> = file_entries
		.iter()
		.copied()
		.filter(|e| has_ascii_suffix(&e.path, ".npy"))
		.collect();
	if !file_entries.is_empty() && npy_entries.is_empty() {
		return None;
	}

	let mut total_uncompressed = 0u64;
	let mut total_elements = 0u128;
	let mut parsed_any_elems = false;
	let mut preview_lines = Vec::new();

	for entry in npy_entries.iter().take(MAX_NPZ_ENTRIES) {
		total_uncompressed = total_uncompressed.saturating_add(entry.size);
		let name = strip_ascii_suffix(&entry.path, ".npy").unwrap_or(&entry.path);
		let want_preview = preview_lines.len() < MAX_NPZ_PREVIEW;

		if entry.size <= MAX_NPZ_READ_ENTRY
			&& let Ok(raw) = archive.read_entry(entry, NPZ_READ_LIMITS)
			&& let Some(hdr) = parse_npy_header(&raw)
		{
			if let Some(elems) = shape_elements(&hdr.shape) {
				total_elements = total_elements.saturating_add(elems);
				parsed_any_elems = true;
			}
			if want_preview {
				let shape = format_bracket_shape(&hdr.shape);
				let mut line = format!("{name}: {} {shape}", hdr.friendly_type);
				if let Some(s) = format_npy_inline_sample(&hdr, &raw, MAX_NPZ_SAMPLE_ELEMS) {
					let _ = write!(line, "  sample={s}");
				}
				preview_lines.push(line);
			}
		} else if want_preview {
			preview_lines.push(format!("{name}: ({})", crate::human_size(entry.size)));
		}
	}

	let mut rows = Vec::new();
	push_row(&mut rows, "Arrays", format_int_commas(npy_entries.len() as u128));
	if parsed_any_elems || npy_entries.is_empty() {
		push_row(&mut rows, "Total Elements", format_int_commas(total_elements));
	}
	push_row(&mut rows, "Uncompressed Size", crate::human_size(total_uncompressed));

	let text_preview = if preview_lines.is_empty() {
		None
	} else {
		let mut out = preview_lines.join("\n");
		if npy_entries.len() > preview_lines.len() {
			let rem = npy_entries.len() - preview_lines.len();
			let noun = if rem == 1 { "array" } else { "arrays" };
			let _ = write!(out, "\n… and {rem} more {noun}");
		}
		Some(out)
	};

	Some(FactSheet {
		kind: Some(String::from("NumPy Archive")),
		rows,
		text_preview,
		..FactSheet::default()
	})
}

// ---------------------------------------------------------------------------
// 4. ONNX model protobuf (`.onnx`)
// ---------------------------------------------------------------------------

/// Cursor over a protobuf wire-format byte slice.
struct PbReader<'a> {
	buf: &'a [u8],
	pos: usize,
}

impl<'a> PbReader<'a> {
	/// Creates a new protobuf reader over `buf`.
	const fn new(buf: &'a [u8]) -> Self {
		Self { buf, pos: 0 }
	}

	/// Whether all bytes have been consumed.
	const fn is_eof(&self) -> bool {
		self.pos >= self.buf.len()
	}

	/// Reads a base-128 protobuf varint (up to 10 bytes).
	fn read_varint(&mut self) -> Option<u64> {
		let mut result = 0u64;
		let mut shift = 0u32;
		for _ in 0..10 {
			let byte = *self.buf.get(self.pos)?;
			self.pos += 1;
			let low = u64::from(byte & 0x7f);
			if shift == 63 && low > 1 {
				return None;
			}
			result |= low << shift;
			if byte & 0x80 == 0 {
				return Some(result);
			}
			shift += 7;
		}
		None
	}

	/// Reads the next `(field_number, wire_type)` tag.
	fn read_tag(&mut self) -> Option<(u32, u8)> {
		let tag = self.read_varint()?;
		let wire = (tag & 0x07) as u8;
		let field = u32::try_from(tag >> 3).ok()?;
		(field != 0 && wire <= 5).then_some((field, wire))
	}

	/// Reads a length-delimited byte slice.
	fn read_bytes(&mut self) -> Option<&'a [u8]> {
		let len = usize::try_from(self.read_varint()?).ok()?;
		let end = self.pos.checked_add(len)?;
		let out = self.buf.get(self.pos..end)?;
		self.pos = end;
		Some(out)
	}

	/// Reads a length-delimited byte slice, clamping to EOF when
	/// `allow_truncated` is true (for sampled multi-megabyte `GraphProto`
	/// payloads).
	fn read_bytes_or_truncated(&mut self, allow_truncated: bool) -> Option<&'a [u8]> {
		let len = usize::try_from(self.read_varint()?).ok()?;
		if let Some(end) = self.pos.checked_add(len)
			&& end <= self.buf.len()
		{
			let out = &self.buf[self.pos..end];
			self.pos = end;
			return Some(out);
		}
		if allow_truncated {
			let out = &self.buf[self.pos..];
			self.pos = self.buf.len();
			return Some(out);
		}
		None
	}

	/// Skips a field value of `wire_type`.
	fn skip_field(&mut self, wire_type: u8) -> Option<()> {
		let skip_len = match wire_type {
			0 => {
				self.read_varint()?;
				return Some(());
			},
			1 => 8,
			2 => usize::try_from(self.read_varint()?).ok()?,
			5 => 4,
			_ => return None,
		};
		let end = self.pos.checked_add(skip_len)?;
		if end > self.buf.len() {
			return None;
		}
		self.pos = end;
		Some(())
	}
}

/// Returns whether `head` begins with a plausible `ONNX` `ModelProto` protobuf
/// field tag and value prefix.
fn is_onnx_head(head: &[u8]) -> bool {
	let mut r = PbReader::new(head);
	let Some((field, wire)) = r.read_tag() else {
		return false;
	};
	match (field, wire) {
		(1, 0) => r.read_varint().is_some_and(|v| (1..=100).contains(&v)),
		(5, 0) | (2..=4 | 6..=8 | 14 | 20 | 25, 2) => r.read_varint().is_some(),
		_ => false,
	}
}

/// Maps an `ONNX` `TensorProto.DataType` integer to its dtype name.
const fn onnx_dtype_name(dt: i32) -> &'static str {
	match dt {
		1 => "float32",
		2 => "uint8",
		3 => "int8",
		4 => "uint16",
		5 => "int16",
		6 => "int32",
		7 => "int64",
		8 => "string",
		9 => "bool",
		10 => "float16",
		11 => "float64",
		12 => "uint32",
		13 => "uint64",
		14 => "complex64",
		15 => "complex128",
		16 => "bfloat16",
		17 => "float8e4m3fn",
		18 => "float8e4m3fnuz",
		19 => "float8e5m2",
		20 => "float8e5m2fnuz",
		21 => "uint4",
		22 => "int4",
		23 => "float4e2m1",
		_ => "unknown",
	}
}

/// Parsed `ONNX` `ValueInfoProto` summary for graph inputs and outputs.
struct OnnxIo {
	name:      String,
	elem_type: i32,
	dims:      Vec<String>,
}

impl OnnxIo {
	/// Formats this input or output as `name: dtype[d0, d1]`.
	fn format_line(&self) -> String {
		let dtype = onnx_dtype_name(self.elem_type);
		if self.dims.is_empty() {
			format!("{}: {dtype}", self.name)
		} else {
			format!("{}: {dtype}[{}]", self.name, self.dims.join(", "))
		}
	}
}

/// Aggregated metadata parsed from an `ONNX` `GraphProto`.
#[derive(Default)]
struct OnnxGraph {
	name:         String,
	nodes:        usize,
	ops:          HashMap<String, usize>,
	initializers: usize,
	total_params: u128,
	inputs:       Vec<OnnxIo>,
	outputs:      Vec<OnnxIo>,
}

/// Aggregated top-level fields parsed from an `ONNX` `ModelProto`.
#[derive(Default)]
struct OnnxModel {
	ir_version:       Option<u64>,
	producer_name:    String,
	producer_version: String,
	domain:           String,
	model_version:    Option<u64>,
	opsets:           Vec<(String, u64)>,
	graph:            Option<OnnxGraph>,
}

/// Extracts metadata and preview from an `ONNX` `ModelProto` protobuf stream.
fn parse_onnx(bytes: &[u8]) -> Option<FactSheet> {
	let model = decode_onnx_model(bytes)?;
	let mut rows = Vec::new();
	if let Some(ir) = model.ir_version {
		push_row(&mut rows, "IR Version", ir.to_string());
	}
	let producer = match (model.producer_name.is_empty(), model.producer_version.is_empty()) {
		(false, false) => format!("{} {}", model.producer_name, model.producer_version),
		(false, true) => model.producer_name,
		(true, false) => model.producer_version,
		(true, true) => String::new(),
	};
	push_row(&mut rows, "Producer", producer);
	if !model.opsets.is_empty() {
		let opset_str = model
			.opsets
			.iter()
			.map(|(dom, ver)| {
				if dom.is_empty() || dom == "ai.onnx" {
					ver.to_string()
				} else {
					format!("{dom} v{ver}")
				}
			})
			.collect::<Vec<_>>()
			.join(", ");
		push_row(&mut rows, "Opset", opset_str);
	}
	push_row(&mut rows, "Domain", model.domain);
	if let Some(mv) = model.model_version
		&& mv != 0
	{
		push_row(&mut rows, "Model Version", mv.to_string());
	}

	let text_preview = model.graph.as_ref().and_then(|g| {
		append_onnx_graph_rows(&mut rows, g);
		format_onnx_preview(g)
	});

	Some(FactSheet {
		kind: Some(String::from("ONNX Model")),
		rows,
		text_preview,
		..FactSheet::default()
	})
}

/// Decodes top-level `ModelProto` fields from `bytes`.
fn decode_onnx_model(bytes: &[u8]) -> Option<OnnxModel> {
	let mut r = PbReader::new(bytes);
	let mut model = OnnxModel::default();
	let mut fields_seen = 0usize;

	while !r.is_eof() && fields_seen < MAX_ONNX_FIELDS {
		let Some((field, wire)) = r.read_tag() else {
			break;
		};
		fields_seen += 1;
		match (field, wire) {
			(1, 0) => {
				let v = r.read_varint()?;
				if !(1..=100).contains(&v) {
					return None;
				}
				model.ir_version = Some(v);
			},
			(2, 2) => {
				if let Ok(s) = std::str::from_utf8(r.read_bytes()?) {
					model.producer_name = truncate_chars(s.trim(), 120);
				}
			},
			(3, 2) => {
				if let Ok(s) = std::str::from_utf8(r.read_bytes()?) {
					model.producer_version = truncate_chars(s.trim(), 80);
				}
			},
			(4, 2) => {
				if let Ok(s) = std::str::from_utf8(r.read_bytes()?) {
					model.domain = truncate_chars(s.trim(), 120);
				}
			},
			(5, 0) => model.model_version = Some(r.read_varint()?),
			(6, 2) => {
				let _ = r.read_bytes()?;
			},
			(7, 2) => {
				let allow_trunc = model.ir_version.is_some() || !model.producer_name.is_empty();
				let Some(gbytes) = r.read_bytes_or_truncated(allow_trunc) else {
					break;
				};
				model.graph = Some(parse_onnx_graph(gbytes));
			},
			(8, 2) => {
				let Some(obytes) = r.read_bytes() else {
					break;
				};
				if model.opsets.len() < 16
					&& let Some(opset) = parse_onnx_opset(obytes)
				{
					model.opsets.push(opset);
				}
			},
			_ => {
				if r.skip_field(wire).is_none() {
					break;
				}
			},
		}
	}

	if model.ir_version.is_none() && model.graph.is_none() && model.opsets.is_empty() {
		return None;
	}
	Some(model)
}

/// Appends graph-level metadata rows for `g`.
fn append_onnx_graph_rows(rows: &mut Vec<FactRow>, g: &OnnxGraph) {
	push_row(rows, "Graph Name", g.name.as_str());
	push_row(rows, "Nodes", format_int_commas(g.nodes as u128));
	push_row(rows, "Initializers", format_int_commas(g.initializers as u128));
	if g.total_params > 0 {
		push_row(rows, "Parameters", format_params(g.total_params));
	}
	push_row(rows, "Inputs", g.inputs.len().to_string());
	push_row(rows, "Outputs", g.outputs.len().to_string());
}

/// Formats Inputs, Outputs, and Top Operators for an `ONNX` graph preview.
fn format_onnx_preview(g: &OnnxGraph) -> Option<String> {
	let mut preview = String::new();
	append_onnx_io_section(&mut preview, "Inputs", &g.inputs);
	append_onnx_io_section(&mut preview, "Outputs", &g.outputs);
	if !g.ops.is_empty() {
		if !preview.is_empty() {
			preview.push('\n');
		}
		let _ = write!(preview, "Operators:\n  {}", format_histogram(&g.ops, MAX_ONNX_TOP_OPS));
	}
	(!preview.is_empty()).then(|| preview.trim_end().to_owned())
}

/// Appends one `Inputs:` or `Outputs:` section to `preview`.
fn append_onnx_io_section(preview: &mut String, heading: &str, items: &[OnnxIo]) {
	if items.is_empty() {
		return;
	}
	if !preview.is_empty() {
		preview.push('\n');
	}
	let _ = writeln!(preview, "{heading}:");
	for io in items.iter().take(MAX_ONNX_PREVIEW_IO) {
		let _ = writeln!(preview, "  {}", io.format_line());
	}
	if items.len() > MAX_ONNX_PREVIEW_IO {
		let _ = writeln!(preview, "  … and {} more", items.len() - MAX_ONNX_PREVIEW_IO);
	}
}

/// Parses an `ONNX` `OperatorSetIdProto` message.
fn parse_onnx_opset(bytes: &[u8]) -> Option<(String, u64)> {
	let mut r = PbReader::new(bytes);
	let mut domain = String::new();
	let mut version: Option<u64> = None;
	while !r.is_eof() {
		let (field, wire) = r.read_tag()?;
		match (field, wire) {
			(1, 2) => {
				if let Ok(s) = std::str::from_utf8(r.read_bytes()?) {
					domain = truncate_chars(s, 80);
				}
			},
			(2, 0) => version = Some(r.read_varint()?),
			_ => r.skip_field(wire)?,
		}
	}
	Some((domain, version?))
}

/// Parses an `ONNX` `GraphProto` message.
fn parse_onnx_graph(bytes: &[u8]) -> OnnxGraph {
	let mut r = PbReader::new(bytes);
	let mut graph = OnnxGraph::default();
	let mut fields_seen = 0usize;

	while !r.is_eof() && fields_seen < MAX_ONNX_FIELDS {
		let Some((field, wire)) = r.read_tag() else {
			break;
		};
		fields_seen += 1;
		match (field, wire) {
			(1, 2) => {
				let Some(nbytes) = r.read_bytes() else {
					break;
				};
				graph.nodes += 1;
				if let Some(op_type) = parse_onnx_node_op(nbytes) {
					*graph.ops.entry(op_type).or_insert(0) += 1;
				}
			},
			(2, 2) => {
				let Some(sbytes) = r.read_bytes() else {
					break;
				};
				if let Ok(s) = std::str::from_utf8(sbytes) {
					graph.name = truncate_chars(s.trim(), 120);
				}
			},
			(5, 2) => {
				let Some(tbytes) = r.read_bytes() else {
					break;
				};
				graph.initializers += 1;
				if let Some(elems) = parse_onnx_tensor_params(tbytes) {
					graph.total_params = graph.total_params.saturating_add(elems);
				}
			},
			(11, 2) => {
				let Some(vbytes) = r.read_bytes() else {
					break;
				};
				if graph.inputs.len() < MAX_ONNX_IO
					&& let Some(io) = parse_onnx_value_info(vbytes)
				{
					graph.inputs.push(io);
				}
			},
			(12, 2) => {
				let Some(vbytes) = r.read_bytes() else {
					break;
				};
				if graph.outputs.len() < MAX_ONNX_IO
					&& let Some(io) = parse_onnx_value_info(vbytes)
				{
					graph.outputs.push(io);
				}
			},
			_ => {
				if r.skip_field(wire).is_none() {
					break;
				}
			},
		}
	}
	graph
}

/// Extracts `op_type` (field 4) from an `ONNX` `NodeProto`.
fn parse_onnx_node_op(bytes: &[u8]) -> Option<String> {
	let mut r = PbReader::new(bytes);
	let mut steps = 0usize;
	while !r.is_eof() && steps < 1024 {
		let (field, wire) = r.read_tag()?;
		steps += 1;
		if field == 4 && wire == 2 {
			let s = std::str::from_utf8(r.read_bytes()?).ok()?;
			return (!s.is_empty()).then(|| truncate_chars(s, 80));
		}
		r.skip_field(wire)?;
	}
	None
}

/// Extracts element count from an `ONNX` `TensorProto` initializer (`dims`
/// field 1, supporting both packed and unpacked encodings).
fn parse_onnx_tensor_params(bytes: &[u8]) -> Option<u128> {
	let mut r = PbReader::new(bytes);
	let mut dims = Vec::new();
	let mut saw_type = false;
	let mut steps = 0usize;
	while !r.is_eof() && steps < 256 {
		let (field, wire) = r.read_tag()?;
		steps += 1;
		match (field, wire) {
			(1, 0) => {
				let d = r.read_varint()?;
				if dims.len() < MAX_ONNX_DIMS {
					dims.push(d);
				}
			},
			(1, 2) => {
				let packed = r.read_bytes()?;
				let mut pr = PbReader::new(packed);
				while !pr.is_eof() && dims.len() < MAX_ONNX_DIMS {
					dims.push(pr.read_varint()?);
				}
			},
			(2, 0) => {
				let _ = r.read_varint()?;
				saw_type = true;
			},
			_ => r.skip_field(wire)?,
		}
	}
	if dims.is_empty() && !saw_type {
		return None;
	}
	shape_elements(&dims)
}

/// Parses an `ONNX` `ValueInfoProto` (`name`, `elem_type`, and shape dims).
fn parse_onnx_value_info(bytes: &[u8]) -> Option<OnnxIo> {
	let mut r = PbReader::new(bytes);
	let mut name = String::new();
	let mut elem_type = 0i32;
	let mut dims = Vec::new();
	let mut steps = 0usize;

	while !r.is_eof() && steps < 64 {
		let (field, wire) = r.read_tag()?;
		steps += 1;
		match (field, wire) {
			(1, 2) => {
				if let Ok(s) = std::str::from_utf8(r.read_bytes()?) {
					name = truncate_chars(s, 120);
				}
			},
			(2, 2) => {
				if let Some((et, ds)) = parse_onnx_type_proto(r.read_bytes()?) {
					elem_type = et;
					dims = ds;
				}
			},
			_ => r.skip_field(wire)?,
		}
	}
	(!name.is_empty()).then_some(OnnxIo { name, elem_type, dims })
}

/// Parses `TypeProto` → `tensor_type` (`TensorTypeProto`, field 1).
fn parse_onnx_type_proto(bytes: &[u8]) -> Option<(i32, Vec<String>)> {
	let mut r = PbReader::new(bytes);
	while !r.is_eof() {
		let (field, wire) = r.read_tag()?;
		if field == 1 && wire == 2 {
			return parse_onnx_tensor_type(r.read_bytes()?);
		}
		r.skip_field(wire)?;
	}
	None
}

/// Parses `TensorTypeProto` (`elem_type` field 1, `shape` field 2).
fn parse_onnx_tensor_type(bytes: &[u8]) -> Option<(i32, Vec<String>)> {
	let mut r = PbReader::new(bytes);
	let mut elem_type = 0i32;
	let mut dims = Vec::new();
	while !r.is_eof() {
		let (field, wire) = r.read_tag()?;
		match (field, wire) {
			(1, 0) => elem_type = r.read_varint()? as i32,
			(2, 2) => dims = parse_onnx_tensor_shape(r.read_bytes()?),
			_ => r.skip_field(wire)?,
		}
	}
	Some((elem_type, dims))
}

/// Parses `TensorShapeProto` (`dim` repeated field 1).
fn parse_onnx_tensor_shape(bytes: &[u8]) -> Vec<String> {
	let mut r = PbReader::new(bytes);
	let mut dims = Vec::new();
	while !r.is_eof() && dims.len() < MAX_ONNX_DIMS {
		let Some((field, wire)) = r.read_tag() else {
			break;
		};
		if field == 1 && wire == 2 {
			let Some(dbytes) = r.read_bytes() else {
				break;
			};
			dims.push(parse_onnx_dimension(dbytes));
		} else if r.skip_field(wire).is_none() {
			break;
		}
	}
	dims
}

/// Parses one `TensorShapeProto.Dimension` (`dim_value` field 1 or `dim_param`
/// field 2).
fn parse_onnx_dimension(bytes: &[u8]) -> String {
	let mut r = PbReader::new(bytes);
	while !r.is_eof() {
		let Some((field, wire)) = r.read_tag() else {
			break;
		};
		match (field, wire) {
			(1, 0) => {
				if let Some(v) = r.read_varint() {
					return v.to_string();
				}
				break;
			},
			(2, 2) => {
				if let Some(sbytes) = r.read_bytes()
					&& let Ok(s) = std::str::from_utf8(sbytes)
					&& !s.is_empty()
				{
					return truncate_chars(s, 32);
				}
				break;
			},
			_ => {
				if r.skip_field(wire).is_none() {
					break;
				}
			},
		}
	}
	String::from("?")
}

// ---------------------------------------------------------------------------
// 5. GGUF LLM weights (`.gguf`)
// ---------------------------------------------------------------------------

/// Cursor over a `GGUF` little-endian binary stream.
struct GgufReader<'a> {
	buf: &'a [u8],
	pos: usize,
}

impl<'a> GgufReader<'a> {
	/// Creates a new `GGUF` reader starting at offset `pos`.
	const fn new(buf: &'a [u8], pos: usize) -> Self {
		Self { buf, pos }
	}

	/// Reads a `u8`.
	fn read_u8(&mut self) -> Option<u8> {
		let v = read_u8(self.buf, self.pos)?;
		self.pos += 1;
		Some(v)
	}

	/// Reads a little-endian `u16`.
	fn read_u16(&mut self) -> Option<u16> {
		let v = read_u16_le(self.buf, self.pos)?;
		self.pos += 2;
		Some(v)
	}

	/// Reads a little-endian `u32`.
	fn read_u32(&mut self) -> Option<u32> {
		let v = read_u32_le(self.buf, self.pos)?;
		self.pos += 4;
		Some(v)
	}

	/// Reads a little-endian `u64`.
	fn read_u64(&mut self) -> Option<u64> {
		let v = read_u64_le(self.buf, self.pos)?;
		self.pos += 8;
		Some(v)
	}

	/// Advances the cursor by `len` bytes if in bounds.
	fn skip(&mut self, len: usize) -> Option<()> {
		let end = self.pos.checked_add(len)?;
		if end > self.buf.len() {
			return None;
		}
		self.pos = end;
		Some(())
	}

	/// Reads a `GGUF` length-prefixed string (`u64` len + UTF-8 bytes),
	/// truncating stored strings to [`MAX_GGUF_STORED_STR`].
	fn read_string(&mut self) -> Option<String> {
		let len = usize::try_from(self.read_u64()?).ok()?;
		if len > MAX_GGUF_STR_LEN {
			return None;
		}
		let raw = slice(self.buf, self.pos, len)?;
		self.pos += len;
		let keep = raw.len().min(MAX_GGUF_STORED_STR);
		let mut s = String::from_utf8_lossy(&raw[..keep]).into_owned();
		if raw.len() > keep {
			s.push('…');
		}
		Some(s)
	}

	/// Skips a `GGUF` length-prefixed string without allocating.
	fn skip_string(&mut self) -> Option<()> {
		let len = usize::try_from(self.read_u64()?).ok()?;
		if len > MAX_GGUF_STR_LEN {
			return None;
		}
		self.skip(len)
	}

	/// Skips a `GGUF` array value and returns its element count.
	fn skip_array(&mut self, depth: usize) -> Option<u64> {
		if depth >= MAX_GGUF_ARRAY_DEPTH {
			return None;
		}
		let elem_type = self.read_u32()?;
		let count = self.read_u64()?;
		if let Some(elem_size) = gguf_scalar_size(elem_type) {
			let total = count
				.checked_mul(elem_size as u64)
				.and_then(|n| usize::try_from(n).ok())?;
			self.skip(total)?;
		} else if elem_type == 8 {
			if count > MAX_GGUF_ARRAY_SKIP {
				return None;
			}
			for _ in 0..count {
				self.skip_string()?;
			}
		} else if elem_type == 9 {
			if count > 4096 {
				return None;
			}
			for _ in 0..count {
				self.skip_array(depth + 1)?;
			}
		} else {
			return None;
		}
		Some(count)
	}

	/// Reads a `GGUF` typed value, returning a display summary and optional
	/// `u64` numeric value.
	fn read_value(&mut self, val_type: u32) -> Option<(String, Option<u64>)> {
		match val_type {
			0 => {
				let v = u64::from(self.read_u8()?);
				Some((v.to_string(), Some(v)))
			},
			1 => {
				let v = self.read_u8()? as i8;
				Some((v.to_string(), u64::try_from(v).ok()))
			},
			2 => {
				let v = u64::from(self.read_u16()?);
				Some((v.to_string(), Some(v)))
			},
			3 => {
				let v = self.read_u16()? as i16;
				Some((v.to_string(), u64::try_from(v).ok()))
			},
			4 => {
				let v = u64::from(self.read_u32()?);
				Some((v.to_string(), Some(v)))
			},
			5 => {
				let v = self.read_u32()? as i32;
				Some((v.to_string(), u64::try_from(v).ok()))
			},
			6 => Some((format_float(f64::from(f32::from_bits(self.read_u32()?))), None)),
			7 => Some(((self.read_u8()? != 0).to_string(), None)),
			8 => Some((self.read_string()?, None)),
			9 => {
				let count = self.skip_array(0)?;
				Some((format!("[{} items]", format_int_commas(u128::from(count))), None))
			},
			10 => {
				let v = self.read_u64()?;
				Some((v.to_string(), Some(v)))
			},
			11 => {
				let v = self.read_u64()? as i64;
				Some((v.to_string(), u64::try_from(v).ok()))
			},
			12 => Some((format_float(f64::from_bits(self.read_u64()?)), None)),
			_ => None,
		}
	}
}

/// Fixed byte width of scalar `GGUF` value types (`0..=7`, `10..=12`).
const fn gguf_scalar_size(val_type: u32) -> Option<usize> {
	match val_type {
		0 | 1 | 7 => Some(1),
		2 | 3 => Some(2),
		4..=6 => Some(4),
		10..=12 => Some(8),
		_ => None,
	}
}

/// Maps a `GGUF` `general.file_type` code to its human-readable quantization
/// label.
const fn gguf_file_type_name(ft: u32) -> Option<&'static str> {
	match ft {
		0 => Some("F32"),
		1 => Some("F16"),
		2 => Some("Q4_0"),
		3 => Some("Q4_1"),
		7 => Some("Q8_0"),
		8 => Some("Q5_0"),
		9 => Some("Q5_1"),
		10 => Some("Q2_K"),
		11 => Some("Q3_K_S"),
		12 => Some("Q3_K_M"),
		13 => Some("Q3_K_L"),
		14 => Some("Q4_K_S"),
		15 => Some("Q4_K_M"),
		16 => Some("Q5_K_S"),
		17 => Some("Q5_K_M"),
		18 => Some("Q6_K"),
		19 => Some("IQ2_XXS"),
		20 => Some("IQ2_XS"),
		21 => Some("Q2_K_S"),
		22 => Some("IQ3_XS"),
		23 => Some("IQ3_XXS"),
		24 => Some("IQ1_S"),
		25 => Some("IQ4_NL"),
		26 => Some("IQ3_S"),
		27 => Some("IQ3_M"),
		28 => Some("IQ2_S"),
		29 => Some("IQ2_M"),
		30 => Some("IQ4_XS"),
		31 => Some("IQ1_M"),
		32 => Some("BF16"),
		36 => Some("TQ1_0"),
		37 => Some("TQ2_0"),
		_ => None,
	}
}

/// Maps a `GGML` tensor element type code to its label.
const fn ggml_type_name(t: u32) -> Option<&'static str> {
	match t {
		0 => Some("F32"),
		1 => Some("F16"),
		2 => Some("Q4_0"),
		3 => Some("Q4_1"),
		6 => Some("Q5_0"),
		7 => Some("Q5_1"),
		8 => Some("Q8_0"),
		9 => Some("Q8_1"),
		10 => Some("Q2_K"),
		11 => Some("Q3_K"),
		12 => Some("Q4_K"),
		13 => Some("Q5_K"),
		14 => Some("Q6_K"),
		15 => Some("Q8_K"),
		16 => Some("IQ2_XXS"),
		17 => Some("IQ2_XS"),
		18 => Some("IQ3_XXS"),
		19 => Some("IQ1_S"),
		20 => Some("IQ4_NL"),
		21 => Some("IQ3_S"),
		22 => Some("IQ2_S"),
		23 => Some("IQ4_XS"),
		24 => Some("I8"),
		25 => Some("I16"),
		26 => Some("I32"),
		27 => Some("I64"),
		28 => Some("F64"),
		29 => Some("IQ1_M"),
		30 => Some("BF16"),
		34 => Some("TQ1_0"),
		35 => Some("TQ2_0"),
		_ => None,
	}
}

/// One parsed `GGUF` tensor header for previewing.
struct GgufTensor {
	name:      String,
	type_name: String,
	dims:      Vec<u64>,
}

/// Aggregated tensor header statistics parsed from a `GGUF` file.
#[derive(Default)]
struct GgufTensorSummary {
	preview:      Vec<GgufTensor>,
	quant_counts: HashMap<String, usize>,
	total_params: u128,
	parsed_count: u64,
}

/// Parses one `GGUF` tensor info entry from `r`.
fn read_gguf_tensor_entry(r: &mut GgufReader<'_>) -> Option<(GgufTensor, u128)> {
	let name = r.read_string()?;
	let n_dims = r.read_u32()?;
	if n_dims > MAX_GGUF_DIMS {
		return None;
	}
	let mut dims = Vec::with_capacity(n_dims as usize);
	for _ in 0..n_dims {
		dims.push(r.read_u64()?);
	}
	let ggml_type = r.read_u32()?;
	let _offset = r.read_u64()?;
	let elems = shape_elements(&dims).unwrap_or(0);
	let type_name =
		ggml_type_name(ggml_type).map_or_else(|| format!("type({ggml_type})"), str::to_owned);
	Some((GgufTensor { name, type_name, dims }, elems))
}

/// Walks up to `tensor_count` `GGUF` tensor info headers from `r`.
fn read_gguf_tensors(r: &mut GgufReader<'_>, tensor_count: u64) -> GgufTensorSummary {
	let mut out = GgufTensorSummary::default();
	for _ in 0..tensor_count {
		let Some((tensor, elems)) = read_gguf_tensor_entry(r) else {
			break;
		};
		out.parsed_count += 1;
		out.total_params = out.total_params.saturating_add(elems);
		*out
			.quant_counts
			.entry(tensor.type_name.clone())
			.or_insert(0) += 1;
		if out.preview.len() < MAX_GGUF_PREVIEW_TENSORS {
			out.preview.push(tensor);
		}
	}
	out
}

/// Formats the KV metadata, quantization summary, and tensor list for a `GGUF`
/// preview.
fn format_gguf_preview(
	kv_preview: &[(String, String)],
	tensors: &GgufTensorSummary,
	tensor_count: u64,
) -> Option<String> {
	let mut preview = String::new();
	if !kv_preview.is_empty() {
		preview.push_str("Metadata:\n");
		for (k, v) in kv_preview {
			let _ = writeln!(preview, "  {k} = {v}");
		}
	}
	if !tensors.quant_counts.is_empty() {
		if !preview.is_empty() {
			preview.push('\n');
		}
		let _ = writeln!(preview, "Quantization: {}", format_histogram(&tensors.quant_counts, 8));
	}
	if !tensors.preview.is_empty() {
		if !preview.is_empty() {
			preview.push('\n');
		}
		preview.push_str("Tensors:\n");
		for t in &tensors.preview {
			let shape = format_bracket_shape(&t.dims);
			let _ = writeln!(preview, "  {}: {} {shape}", t.name, t.type_name);
		}
		if tensor_count > tensors.preview.len() as u64 {
			let rem = tensor_count - tensors.preview.len() as u64;
			let noun = if rem == 1 { "tensor" } else { "tensors" };
			let _ = write!(preview, "  … and {rem} more {noun}");
		}
	}
	(!preview.is_empty()).then(|| preview.trim_end().to_owned())
}

/// Extracts metadata, KV summary, and tensor headers from a `.gguf` file.
fn parse_gguf(bytes: &[u8]) -> Option<FactSheet> {
	if !is_gguf_magic(bytes) || bytes.len() < 24 {
		return None;
	}
	let version = read_u32_le(bytes, 4)?;
	let tensor_count = read_u64_le(bytes, 8)?;
	let kv_count = read_u64_le(bytes, 16)?;
	if kv_count > MAX_GGUF_KV || tensor_count > MAX_GGUF_TENSORS {
		return None;
	}

	let mut r = GgufReader::new(bytes, 24);
	let mut kv_map: HashMap<String, (String, Option<u64>)> = HashMap::default();
	let mut kv_preview: Vec<(String, String)> = Vec::new();
	let mut kv_complete = true;

	for _ in 0..kv_count {
		let Some(key) = r.read_string() else {
			kv_complete = false;
			break;
		};
		let Some(val_type) = r.read_u32() else {
			kv_complete = false;
			break;
		};
		let Some((display, num)) = r.read_value(val_type) else {
			kv_complete = false;
			break;
		};
		if kv_preview.len() < MAX_GGUF_PREVIEW_KV && val_type != 9 {
			kv_preview.push((key.clone(), truncate_chars(&display, 100)));
		}
		if kv_map.len() < 4096 {
			kv_map.insert(key, (display, num));
		}
	}

	let tensors = if kv_complete {
		read_gguf_tensors(&mut r, tensor_count)
	} else {
		GgufTensorSummary::default()
	};

	let arch = kv_map.get("general.architecture").map(|(s, _)| s.as_str());
	let name = kv_map.get("general.name").map(|(s, _)| s.as_str());
	let file_type = kv_map
		.get("general.file_type")
		.and_then(|(_, n)| *n)
		.and_then(|v| u32::try_from(v).ok())
		.map(|ft| gguf_file_type_name(ft).map_or_else(|| format!("Type {ft}"), str::to_owned));

	let mut rows = Vec::new();
	push_row(&mut rows, "Version", format!("GGUF v{version}"));
	if let Some(a) = arch {
		push_row(&mut rows, "Architecture", a);
	}
	if let Some(n) = name {
		push_row(&mut rows, "Name", n);
	}
	if let Some(ft) = file_type {
		push_row(&mut rows, "Quantization", ft);
	} else if !tensors.quant_counts.is_empty() {
		push_row(&mut rows, "Quantization", format_histogram(&tensors.quant_counts, 4));
	}
	if tensors.parsed_count > 0 {
		push_row(&mut rows, "Parameters", format_params(tensors.total_params));
	}
	push_row(&mut rows, "Tensors", format_int_commas(u128::from(tensor_count)));
	if let Some(a) = arch {
		append_gguf_arch_rows(&mut rows, &kv_map, a);
	}

	let text_preview = format_gguf_preview(&kv_preview, &tensors, tensor_count);
	Some(FactSheet {
		kind: Some(String::from("GGUF Model")),
		rows,
		text_preview,
		..FactSheet::default()
	})
}

/// Appends `<arch>.context_length`, `<arch>.block_count`, and
/// `<arch>.embedding_length` rows when present in `kv_map`.
fn append_gguf_arch_rows(
	rows: &mut Vec<FactRow>,
	kv_map: &HashMap<String, (String, Option<u64>)>,
	arch: &str,
) {
	for (suffix, label) in [
		("context_length", "Context Length"),
		("block_count", "Layers"),
		("embedding_length", "Embedding"),
	] {
		let key = format!("{arch}.{suffix}");
		if let Some((_, Some(val))) = kv_map.get(&key) {
			push_row(rows, label, format_int_commas(u128::from(*val)));
		}
	}
}

// ---------------------------------------------------------------------------
// 6. Python Pickle (`.pkl`/`.pickle`) & PyTorch checkpoints (`.pt`/`.pth`)
// ---------------------------------------------------------------------------

/// Lightweight symbolic value tracked on the pickle scanner's stack and memo so
/// protocol 4 `STACK_GLOBAL` resolves referenced `(module, name)` pairs safely
/// without executing anything.
#[derive(Clone, Debug)]
enum PickleVal {
	Mark,
	Str(String),
	Other,
}

/// Result of statically scanning a Python pickle opcode stream.
struct PickleScan {
	protocol: u8,
	globals:  Vec<(String, String)>,
	unsafe_g: Vec<String>,
}

/// Control-flow outcome of executing one static pickle opcode step.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanStep {
	Continue,
	Stop,
	Eof,
	Invalid,
}

/// Checks whether `head` starts with a plausible Python pickle stream.
fn is_pickle_head(head: &[u8]) -> bool {
	if head.len() >= 2 && head[0] == 0x80 && (2..=5).contains(&head[1]) {
		return true;
	}
	let Some(&first) = head.first() else {
		return false;
	};
	if !matches!(
		first,
		b'('
			| b']'
			| b'}'
			| b'c'
			| b'i'
			| b'I'
			| b'F'
			| b'L'
			| b'S'
			| b'V'
			| b'N'
			| b'K'
			| b'J'
			| b'M'
			| b'G'
			| b'U'
			| b'X'
			| b'T'
			| b'B'
			| b'C'
	) {
		return false;
	}
	scan_pickle_stream(head).is_some()
}

/// Returns whether `(module, name)` is a potentially unsafe callable to invoke
/// during unpickling.
fn is_unsafe_global(module: &str, name: &str) -> bool {
	matches!(module, "os" | "posix" | "nt" | "subprocess" | "shutil" | "socket" | "commands" | "pty")
		|| (matches!(module, "builtins" | "__builtin__")
			&& matches!(name, "eval" | "exec" | "__import__" | "compile" | "open"))
}

/// Non-executing static scanner over a Python pickle opcode stream (protocols
/// 0–5).
struct PickleScanner<'a> {
	bytes:        &'a [u8],
	pos:          usize,
	protocol:     u8,
	saw_proto:    bool,
	next_memo:    u32,
	stack:        Vec<PickleVal>,
	memo:         HashMap<u32, PickleVal>,
	seen_globals: HashSet<String>,
	globals:      Vec<(String, String)>,
	unsafe_g:     Vec<String>,
}

impl<'a> PickleScanner<'a> {
	/// Creates a new scanner over `bytes`.
	fn new(bytes: &'a [u8]) -> Self {
		Self {
			bytes,
			pos: 0,
			protocol: 0,
			saw_proto: false,
			next_memo: 0,
			stack: Vec::new(),
			memo: HashMap::default(),
			seen_globals: HashSet::default(),
			globals: Vec::new(),
			unsafe_g: Vec::new(),
		}
	}

	/// Pushes `val` onto the symbolic stack while enforcing
	/// [`MAX_PICKLE_STACK`].
	fn push(&mut self, val: PickleVal) {
		if self.stack.len() < MAX_PICKLE_STACK {
			self.stack.push(val);
		}
	}

	/// Pops `n` entries from the symbolic stack.
	fn pop_n(&mut self, n: usize) {
		for _ in 0..n {
			let _ = self.stack.pop();
		}
	}

	/// Pops back through the most recent [`PickleVal::Mark`].
	fn pop_to_mark(&mut self) {
		while let Some(v) = self.stack.pop() {
			if matches!(v, PickleVal::Mark) {
				break;
			}
		}
	}

	/// Stores the top of stack into `memo[key]` within [`MAX_PICKLE_MEMO`].
	fn memo_put(&mut self, key: u32) {
		if let Some(top) = self.stack.last().cloned()
			&& self.memo.len() < MAX_PICKLE_MEMO
		{
			self.memo.insert(key, top);
		}
	}

	/// Pushes `memo[key]` (or `Other`) onto the symbolic stack.
	fn memo_get(&mut self, key: u32) {
		let val = self.memo.get(&key).cloned().unwrap_or(PickleVal::Other);
		self.push(val);
	}

	/// Pushes a short UTF-8 string slice onto the stack (or `Other`).
	fn push_str_bytes(&mut self, raw: &[u8]) {
		if raw.len() <= MAX_PICKLE_STR_KEEP
			&& let Ok(s) = std::str::from_utf8(raw)
		{
			self.push(PickleVal::Str(s.to_owned()));
		} else {
			self.push(PickleVal::Other);
		}
	}

	/// Records a referenced `(module, name)` global into the deduplicated lists.
	fn record_global(&mut self, module: String, name: String) {
		let full = format!("{module}.{name}");
		if !self.seen_globals.insert(full.clone()) {
			return;
		}
		if is_unsafe_global(&module, &name) {
			self.unsafe_g.push(full);
		}
		if self.globals.len() < MAX_PICKLE_GLOBALS {
			self.globals.push((module, name));
		}
	}

	/// Reads a newline-terminated ASCII/UTF-8 line, advancing `self.pos`.
	fn read_line(&mut self) -> Option<&'a str> {
		let rest = self.bytes.get(self.pos..)?;
		let rel = memchr::memchr(b'\n', rest)?;
		let line = &rest[..rel];
		self.pos += rel + 1;
		let line = line.strip_suffix(b"\r").unwrap_or(line);
		std::str::from_utf8(line).ok()
	}

	/// Skips `n` fixed operand bytes, pushing `Other` when `push_val` is set.
	fn skip_fixed(&mut self, n: usize, min_proto: u8, push_val: bool) -> ScanStep {
		self.protocol = self.protocol.max(min_proto);
		if slice(self.bytes, self.pos, n).is_none() {
			return ScanStep::Eof;
		}
		self.pos += n;
		if push_val {
			self.push(PickleVal::Other);
		}
		ScanStep::Continue
	}

	/// Reads a length-prefixed payload (1, 4, or 8 byte length prefix) and
	/// pushes either `Str` or `Other`.
	fn read_len_prefixed(
		&mut self,
		width: usize,
		signed: bool,
		as_str: bool,
		min_proto: u8,
	) -> ScanStep {
		self.protocol = self.protocol.max(min_proto);
		let len = match width {
			1 => {
				let Some(v) = read_u8(self.bytes, self.pos) else {
					return ScanStep::Eof;
				};
				self.pos += 1;
				usize::from(v)
			},
			4 => {
				let Some(v) = read_u32_le(self.bytes, self.pos) else {
					return ScanStep::Eof;
				};
				self.pos += 4;
				if signed {
					let Ok(n) = usize::try_from(v as i32) else {
						return ScanStep::Invalid;
					};
					n
				} else {
					let Ok(n) = usize::try_from(v) else {
						return ScanStep::Eof;
					};
					n
				}
			},
			8 => {
				let Some(v) = read_u64_le(self.bytes, self.pos) else {
					return ScanStep::Eof;
				};
				self.pos += 8;
				let Ok(n) = usize::try_from(v) else {
					return ScanStep::Eof;
				};
				n
			},
			_ => return ScanStep::Invalid,
		};
		let Some(raw) = slice(self.bytes, self.pos, len) else {
			return ScanStep::Eof;
		};
		self.pos += len;
		if as_str {
			self.push_str_bytes(raw);
		} else {
			self.push(PickleVal::Other);
		}
		ScanStep::Continue
	}

	/// Dispatches one opcode byte.
	fn step(&mut self, op: u8) -> ScanStep {
		match op {
			0x80 => {
				let Some(ver) = read_u8(self.bytes, self.pos) else {
					return ScanStep::Invalid;
				};
				self.pos += 1;
				if ver > 5 {
					return ScanStep::Invalid;
				}
				self.protocol = ver;
				self.saw_proto = true;
				ScanStep::Continue
			},
			0x95 => self.skip_fixed(8, 4, false),
			b'.' => ScanStep::Stop,
			b'('
			| b'0'..=b'2'
			| b'N'
			| b')'
			| b']'
			| b'}'
			| b't'
			| b'l'
			| b'd'
			| b'o'
			| b'e'
			| b'u'
			| b'a'
			| b'b'
			| b's'
			| b'R'
			| b'Q'
			| 0x81
			| 0x85..=0x89
			| 0x8f..=0x94
			| 0x97
			| 0x98 => {
				self.step_zero_arg(op);
				ScanStep::Continue
			},
			b'K'
			| b'M'
			| b'J'
			| b'G'
			| 0x82..=0x84
			| b'h'
			| b'j'
			| b'q'
			| b'r'
			| 0x8a..=0x8e
			| 0x96
			| b'U'
			| b'T'
			| b'X'
			| b'C'
			| b'B' => self.step_binary(op),
			b'c' | b'i' | b'I' | b'L' | b'F' | b'P' | b'S' | b'V' | b'g' | b'p' => self.step_text(op),
			_ => ScanStep::Invalid,
		}
	}

	/// Executes one zero-operand stack/container opcode.
	fn step_zero_arg(&mut self, op: u8) {
		match op {
			b'(' => self.push(PickleVal::Mark),
			b'0' | b'a' | b'b' => self.pop_n(1),
			b'1' => self.pop_to_mark(),
			b'2' => {
				if let Some(top) = self.stack.last().cloned() {
					self.push(top);
				}
			},
			b'N' | b')' => self.push(PickleVal::Other),
			b']' | b'}' => {
				self.protocol = self.protocol.max(1);
				self.push(PickleVal::Other);
			},
			0x88 | 0x89 => {
				self.protocol = self.protocol.max(2);
				self.push(PickleVal::Other);
			},
			0x8f => {
				self.protocol = self.protocol.max(4);
				self.push(PickleVal::Other);
			},
			b't' | b'l' | b'd' | b'o' | 0x91 => {
				if op == b'o' {
					self.protocol = self.protocol.max(1);
				} else if op == 0x91 {
					self.protocol = self.protocol.max(4);
				}
				self.pop_to_mark();
				self.push(PickleVal::Other);
			},
			b'e' | b'u' | 0x90 => {
				self.protocol = self.protocol.max(if op == 0x90 { 4 } else { 1 });
				self.pop_to_mark();
			},
			b's' => self.pop_n(2),
			b'R' | 0x81 | 0x86 => {
				if op != b'R' {
					self.protocol = self.protocol.max(2);
				}
				self.pop_n(2);
				self.push(PickleVal::Other);
			},
			b'Q' | 0x85 => {
				self.protocol = self.protocol.max(if op == 0x85 { 2 } else { 1 });
				self.pop_n(1);
				self.push(PickleVal::Other);
			},
			0x87 | 0x92 => {
				self.protocol = self.protocol.max(if op == 0x92 { 4 } else { 2 });
				self.pop_n(3);
				self.push(PickleVal::Other);
			},
			0x93 => {
				self.protocol = self.protocol.max(4);
				let name = self.stack.pop();
				let module = self.stack.pop();
				if let (Some(PickleVal::Str(m)), Some(PickleVal::Str(n))) = (module, name) {
					self.record_global(m, n);
				}
				self.push(PickleVal::Other);
			},
			0x94 => {
				self.protocol = self.protocol.max(4);
				self.memo_put(self.next_memo);
				self.next_memo = self.next_memo.saturating_add(1);
			},
			0x97 => {
				self.protocol = self.protocol.max(5);
				self.push(PickleVal::Other);
			},
			0x98 => self.protocol = self.protocol.max(5),
			_ => {},
		}
	}

	/// Executes one binary fixed- or length-prefixed opcode.
	fn step_binary(&mut self, op: u8) -> ScanStep {
		match op {
			b'K' => self.skip_fixed(1, 1, true),
			b'M' => self.skip_fixed(2, 1, true),
			b'J' => self.skip_fixed(4, 1, true),
			b'G' => self.skip_fixed(8, 1, true),
			0x82 => self.skip_fixed(1, 2, true),
			0x83 => self.skip_fixed(2, 2, true),
			0x84 => self.skip_fixed(4, 2, true),
			b'h' => {
				self.protocol = self.protocol.max(1);
				let Some(idx) = read_u8(self.bytes, self.pos) else {
					return ScanStep::Eof;
				};
				self.pos += 1;
				self.memo_get(u32::from(idx));
				ScanStep::Continue
			},
			b'j' => {
				self.protocol = self.protocol.max(1);
				let Some(idx) = read_u32_le(self.bytes, self.pos) else {
					return ScanStep::Eof;
				};
				self.pos += 4;
				self.memo_get(idx);
				ScanStep::Continue
			},
			b'q' => {
				self.protocol = self.protocol.max(1);
				let Some(idx) = read_u8(self.bytes, self.pos) else {
					return ScanStep::Eof;
				};
				self.pos += 1;
				self.memo_put(u32::from(idx));
				ScanStep::Continue
			},
			b'r' => {
				self.protocol = self.protocol.max(1);
				let Some(idx) = read_u32_le(self.bytes, self.pos) else {
					return ScanStep::Eof;
				};
				self.pos += 4;
				self.memo_put(idx);
				ScanStep::Continue
			},
			0x8a => self.read_len_prefixed(1, false, false, 2),
			0x8b => self.read_len_prefixed(4, true, false, 2),
			b'U' => self.read_len_prefixed(1, false, true, 1),
			0x8c => self.read_len_prefixed(1, false, true, 4),
			b'T' => self.read_len_prefixed(4, true, true, 1),
			b'X' => self.read_len_prefixed(4, false, true, 1),
			0x8d => self.read_len_prefixed(8, false, true, 4),
			b'C' => self.read_len_prefixed(1, false, false, 3),
			b'B' => self.read_len_prefixed(4, false, false, 3),
			0x8e => self.read_len_prefixed(8, false, false, 4),
			0x96 => self.read_len_prefixed(8, false, false, 5),
			_ => ScanStep::Invalid,
		}
	}

	/// Executes one newline-terminated protocol 0 text opcode.
	fn step_text(&mut self, op: u8) -> ScanStep {
		match op {
			b'c' | b'i' => {
				let Some(module) = self.read_line() else {
					return ScanStep::Eof;
				};
				let Some(name) = self.read_line() else {
					return ScanStep::Eof;
				};
				if !module.is_empty() && !name.is_empty() {
					self.record_global(
						truncate_chars(module, MAX_PICKLE_STR_KEEP),
						truncate_chars(name, MAX_PICKLE_STR_KEEP),
					);
				}
				if op == b'i' {
					self.pop_to_mark();
				}
				self.push(PickleVal::Other);
				ScanStep::Continue
			},
			b'I' | b'L' | b'F' | b'P' => {
				if self.read_line().is_none() {
					return ScanStep::Eof;
				}
				self.push(PickleVal::Other);
				ScanStep::Continue
			},
			b'S' => {
				let Some(line) = self.read_line() else {
					return ScanStep::Eof;
				};
				let val = unquote_py_str(line.trim()).map_or(PickleVal::Other, |s| {
					if s.len() <= MAX_PICKLE_STR_KEEP {
						PickleVal::Str(s)
					} else {
						PickleVal::Other
					}
				});
				self.push(val);
				ScanStep::Continue
			},
			b'V' => {
				let Some(line) = self.read_line() else {
					return ScanStep::Eof;
				};
				let val = if line.len() <= MAX_PICKLE_STR_KEEP {
					PickleVal::Str(line.to_owned())
				} else {
					PickleVal::Other
				};
				self.push(val);
				ScanStep::Continue
			},
			b'g' => {
				let Some(line) = self.read_line() else {
					return ScanStep::Eof;
				};
				if let Ok(k) = line.trim().parse::<u32>() {
					self.memo_get(k);
				} else {
					self.push(PickleVal::Other);
				}
				ScanStep::Continue
			},
			b'p' => {
				let Some(line) = self.read_line() else {
					return ScanStep::Eof;
				};
				if let Ok(k) = line.trim().parse::<u32>() {
					self.memo_put(k);
				}
				ScanStep::Continue
			},
			_ => ScanStep::Invalid,
		}
	}
}

/// Walks Python pickle opcodes (protocols 0–5) without executing anything,
/// extracting protocol version, referenced globals, and unsafe callables.
fn scan_pickle_stream(bytes: &[u8]) -> Option<PickleScan> {
	if bytes.is_empty() {
		return None;
	}
	let mut scanner = PickleScanner::new(bytes);
	let mut saw_stop = false;
	let mut hit_invalid = false;
	let mut op_count = 0usize;

	while scanner.pos < scanner.bytes.len() && op_count < MAX_PICKLE_OPS {
		let op = scanner.bytes[scanner.pos];
		scanner.pos += 1;
		op_count += 1;
		match scanner.step(op) {
			ScanStep::Continue => {},
			ScanStep::Stop => {
				saw_stop = true;
				break;
			},
			ScanStep::Eof => break,
			ScanStep::Invalid => {
				hit_invalid = true;
				break;
			},
		}
	}

	let valid = if scanner.saw_proto {
		saw_stop || (!hit_invalid && op_count >= 2)
	} else {
		saw_stop && !hit_invalid
	};
	valid.then_some(PickleScan {
		protocol: scanner.protocol,
		globals:  scanner.globals,
		unsafe_g: scanner.unsafe_g,
	})
}

/// Formats the `Safety` row value from the list of flagged unsafe callables.
fn format_pickle_safety(unsafe_g: &[String]) -> String {
	if unsafe_g.is_empty() {
		return String::from("No unsafe globals detected");
	}
	let shown = unsafe_g.len().min(8);
	let mut out = format!("Warning: executes {}", unsafe_g[..shown].join(", "));
	if unsafe_g.len() > shown {
		let _ = write!(out, ", … (+{})", unsafe_g.len() - shown);
	}
	out
}

/// Formats the referenced globals section of a pickle/`PyTorch` preview.
fn format_pickle_globals_preview(scan: &PickleScan) -> String {
	if scan.globals.is_empty() {
		return String::from("No globals referenced.");
	}
	let mut out = String::from("Referenced Globals:\n");
	let shown = scan.globals.len().min(MAX_PICKLE_PREVIEW_GLOBALS);
	for (module, name) in &scan.globals[..shown] {
		let mark = if is_unsafe_global(module, name) {
			" [unsafe]"
		} else {
			""
		};
		let _ = writeln!(out, "  {module}.{name}{mark}");
	}
	if scan.globals.len() > shown {
		let rem = scan.globals.len() - shown;
		let _ = write!(out, "  … and {rem} more");
	} else if out.ends_with('\n') {
		out.pop();
	}
	out
}

/// Extracts metadata and safety summary from a standalone pickle stream.
fn parse_pickle(bytes: &[u8], kind: &str) -> Option<FactSheet> {
	let scan = scan_pickle_stream(bytes)?;
	let mut rows = Vec::new();
	push_row(&mut rows, "Protocol", format!("Pickle v{}", scan.protocol));
	push_row(&mut rows, "Globals Referenced", scan.globals.len().to_string());
	push_row(&mut rows, "Safety", format_pickle_safety(&scan.unsafe_g));

	let text_preview = Some(format_pickle_globals_preview(&scan));
	Some(FactSheet { kind: Some(kind.to_owned()), rows, text_preview, ..FactSheet::default() })
}

/// Extracts metadata, tensor storage count, and safe pickle scan results from a
/// `PyTorch` `.pt`/`.pth` checkpoint (ZIP archive or legacy pickle).
fn parse_pytorch(bytes: &[u8]) -> Option<FactSheet> {
	if !is_zip_magic(bytes) {
		return parse_pickle(bytes, "PyTorch Checkpoint");
	}
	let archive = Archive::open(bytes, Format::Zip, PT_OPEN_LIMITS).ok()?;
	let files: Vec<_> = archive
		.entries()
		.iter()
		.filter(|e| e.kind == EntryKind::File)
		.collect();

	let pkl_entry = files
		.iter()
		.copied()
		.find(|e| e.path.eq_ignore_ascii_case("data.pkl") || has_ascii_suffix(&e.path, "/data.pkl"))
		.or_else(|| {
			files
				.iter()
				.copied()
				.find(|e| has_ascii_suffix(&e.path, ".pkl"))
		});

	let storage_tensors = files
		.iter()
		.filter(|e| is_pytorch_storage_path(&e.path))
		.count();

	let scan = pkl_entry.and_then(|entry| {
		let raw = archive.read_entry(entry, PT_PKL_READ_LIMITS).ok()?;
		scan_pickle_stream(&raw)
	});

	let mut rows = Vec::new();
	if let Some(s) = &scan {
		push_row(&mut rows, "Protocol", format!("Pickle v{}", s.protocol));
	}
	push_row(&mut rows, "Archive Entries", format_int_commas(files.len() as u128));
	if storage_tensors > 0 {
		push_row(&mut rows, "Storage Tensors", format_int_commas(storage_tensors as u128));
	}
	if let Some(s) = &scan {
		push_row(&mut rows, "Globals Referenced", s.globals.len().to_string());
		push_row(&mut rows, "Safety", format_pickle_safety(&s.unsafe_g));
	}

	let mut preview = String::new();
	if let Some(s) = &scan {
		preview.push_str(&format_pickle_globals_preview(s));
	}
	if !files.is_empty() {
		if !preview.is_empty() {
			preview.push_str("\n\n");
		}
		preview.push_str("Archive Files:\n");
		let shown = files.len().min(MAX_PT_PREVIEW_FILES);
		for entry in &files[..shown] {
			let _ = writeln!(preview, "  {}  ({})", entry.path, crate::human_size(entry.size));
		}
		if files.len() > shown {
			let rem = files.len() - shown;
			let noun = if rem == 1 { "file" } else { "files" };
			let _ = write!(preview, "  … and {rem} more {noun}");
		}
	}

	let text_preview = (!preview.is_empty()).then(|| preview.trim_end().to_owned());
	Some(FactSheet {
		kind: Some(String::from("PyTorch Checkpoint")),
		rows,
		text_preview,
		..FactSheet::default()
	})
}

/// Whether `path` inside a `PyTorch` ZIP archive is a tensor storage blob
/// (`data/*` or `<prefix>/data/*`, excluding `.pkl` files).
fn is_pytorch_storage_path(path: &str) -> bool {
	if has_ascii_suffix(path, ".pkl") {
		return false;
	}
	path.starts_with("data/") || path.contains("/data/")
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
	use stencil_archive::zip::Builder as ZipBuilder;

	use super::*;

	/// Looks up a [`FactRow`] value by label.
	fn row_val<'a>(sheet: &'a FactSheet, label: &str) -> Option<&'a str> {
		sheet
			.rows
			.iter()
			.find(|r| r.label == label)
			.map(|r| r.value.as_str())
	}

	/// Builds a synthetic `.safetensors` buffer from a JSON header string and
	/// trailing payload length.
	fn make_safetensors(header_json: &str, payload_len: usize) -> Vec<u8> {
		let hdr = header_json.as_bytes();
		let mut out = Vec::with_capacity(8 + hdr.len() + payload_len);
		out.extend_from_slice(&(hdr.len() as u64).to_le_bytes());
		out.extend_from_slice(hdr);
		out.resize(out.len() + payload_len, 0);
		out
	}

	/// Builds a synthetic `.npy` buffer (v1.0, v2.0, or v3.0).
	fn make_npy(major: u8, dict: &str, data: &[u8]) -> Vec<u8> {
		let mut hdr = dict.as_bytes().to_vec();
		hdr.push(b'\n');
		let mut out = Vec::new();
		out.extend_from_slice(b"\x93NUMPY");
		out.push(major);
		out.push(0);
		if major == 1 {
			out.extend_from_slice(&(hdr.len() as u16).to_le_bytes());
		} else {
			out.extend_from_slice(&(hdr.len() as u32).to_le_bytes());
		}
		out.extend_from_slice(&hdr);
		out.extend_from_slice(data);
		out
	}

	/// Appends a protobuf varint to `out`.
	fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
		loop {
			let mut byte = (v & 0x7f) as u8;
			v >>= 7;
			if v != 0 {
				byte |= 0x80;
			}
			out.push(byte);
			if v == 0 {
				break;
			}
		}
	}

	/// Appends a protobuf varint field `(field, val)` to `out`.
	fn pb_field_varint(out: &mut Vec<u8>, field: u32, val: u64) {
		pb_varint(out, u64::from(field) << 3);
		pb_varint(out, val);
	}

	/// Appends a protobuf length-delimited field `(field, data)` to `out`.
	fn pb_field_bytes(out: &mut Vec<u8>, field: u32, data: &[u8]) {
		pb_varint(out, (u64::from(field) << 3) | 2);
		pb_varint(out, data.len() as u64);
		out.extend_from_slice(data);
	}

	/// Appends a `GGUF` length-prefixed string.
	fn gguf_str(out: &mut Vec<u8>, s: &str) {
		out.extend_from_slice(&(s.len() as u64).to_le_bytes());
		out.extend_from_slice(s.as_bytes());
	}

	/// Encodes a protocol 4 `SHORT_BINUNICODE` sequence.
	fn pkl_short_unicode(out: &mut Vec<u8>, s: &str) {
		out.push(0x8c);
		out.push(s.len() as u8);
		out.extend_from_slice(s.as_bytes());
	}

	// --- Safetensors ---

	#[test]
	fn safetensors_parses_metadata_params_and_table() {
		let json = concat!(
			r#"{"__metadata__":{"format":"pt","framework":"pytorch","license":"mit"},"#,
			r#""model.embed.weight":{"dtype":"BF16","shape":[1000,128],"data_offsets":[0,256000]},"#,
			r#""model.norm.weight":{"dtype":"F32","shape":[128],"data_offsets":[256000,256512]}}"#,
		);
		let buf = make_safetensors(json, 0);
		let path = Path::new("model.safetensors");
		assert!(sniff_magic(path, &buf));

		let sheet = extract(path, &buf).expect("safetensors parsed");
		assert_eq!(sheet.kind.as_deref(), Some("Safetensors"));
		assert_eq!(row_val(&sheet, "Tensors"), Some("2"));
		assert_eq!(row_val(&sheet, "Parameters"), Some("128,128"));
		assert_eq!(row_val(&sheet, "Dtypes"), Some("BF16 ×1, F32 ×1"));
		assert_eq!(row_val(&sheet, "Format"), Some("pt"));
		assert_eq!(row_val(&sheet, "Framework"), Some("pytorch"));
		assert_eq!(row_val(&sheet, "License"), Some("mit"));

		let prev = sheet.text_preview.as_deref().expect("preview present");
		assert!(prev.contains("model.embed.weight"));
		assert!(prev.contains("BF16"));
		assert!(prev.contains("[1000, 128]"));
		assert!(prev.contains("model.norm.weight"));
	}

	#[test]
	fn safetensors_truncates_preview_over_40_tensors_and_formats_billions() {
		let mut json = String::from("{");
		for i in 0..45 {
			if i > 0 {
				json.push(',');
			}
			let _ = write!(
				json,
				"\"layer.{i:02}.w\":{{\"dtype\":\"F16\",\"shape\":[4096,4096],\"data_offsets\":[0,\
				 33554432]}}"
			);
		}
		json.push('}');
		let buf = make_safetensors(&json, 0);
		let sheet = extract(Path::new("big.safetensors"), &buf).expect("parsed");
		assert_eq!(row_val(&sheet, "Tensors"), Some("45"));
		assert_eq!(row_val(&sheet, "Dtypes"), Some("F16"));
		// 45 * 4096 * 4096 = 754_974_720 => 755.0M
		assert_eq!(row_val(&sheet, "Parameters"), Some("755.0M"));
		let prev = sheet.text_preview.as_deref().expect("preview");
		assert!(prev.contains("… and 5 more tensors"));
		assert_eq!(format_params(7_241_732_096), "7.24B");
		assert_eq!(format_params(125_400_000), "125.4M");
		assert_eq!(format_params(4_096), "4,096");
	}

	#[test]
	fn safetensors_rejects_oversized_and_corrupt_headers() {
		let mut huge = Vec::new();
		huge.extend_from_slice(&((MAX_SAFETENSORS_HEADER as u64) + 1).to_le_bytes());
		huge.extend_from_slice(b"{}");
		assert!(!sniff_magic(Path::new("x.safetensors"), &huge));
		assert!(extract(Path::new("x.safetensors"), &huge).is_none());

		let bad = make_safetensors("{not valid json", 0);
		assert!(extract(Path::new("bad.safetensors"), &bad).is_none());

		let raw = make_safetensors(r#"{"a":{"dtype":"F32","shape":[2],"data_offsets":[0,8]}}"#, 0);
		assert!(extract(Path::new("trunc.safetensors"), &raw[..15]).is_none());
	}

	// --- NumPy .npy ---

	#[test]
	fn npy_v1_1d_float32_and_2d_fortran_order() {
		let mut data = Vec::new();
		for v in [1.5f32, -2.25, 0.0, 42.0] {
			data.extend_from_slice(&v.to_le_bytes());
		}
		let buf = make_npy(1, "{'descr': '<f4', 'fortran_order': False, 'shape': (4,), }", &data);
		assert!(sniff_magic(Path::new("no_ext"), &buf));

		let sheet = extract(Path::new("vec.npy"), &buf).expect("npy v1");
		assert_eq!(sheet.kind.as_deref(), Some("NumPy Array"));
		assert_eq!(row_val(&sheet, "Format"), Some("NPY v1.0"));
		assert_eq!(row_val(&sheet, "Shape"), Some("(4,)"));
		assert_eq!(row_val(&sheet, "Dtype"), Some("float32 (<f4)"));
		assert_eq!(row_val(&sheet, "Elements"), Some("4"));
		assert_eq!(row_val(&sheet, "Order"), Some("C"));
		assert_eq!(sheet.text_preview.as_deref(), Some("[1.5, -2.25, 0.0, 42.0]"));

		// 2D Fortran-order 2x3: column-major [1, 4, 2, 5, 3, 6] => [[1, 2, 3],
		// [4, 5, 6]]
		let mut fdata = Vec::new();
		for v in [1i64, 4, 2, 5, 3, 6] {
			fdata.extend_from_slice(&v.to_le_bytes());
		}
		let fbuf = make_npy(2, "{'descr': '<i8', 'fortran_order': True, 'shape': (2, 3), }", &fdata);
		let fsheet = extract(Path::new("mat.npy"), &fbuf).expect("npy v2");
		assert_eq!(row_val(&fsheet, "Format"), Some("NPY v2.0"));
		assert_eq!(row_val(&fsheet, "Shape"), Some("2 × 3"));
		assert_eq!(row_val(&fsheet, "Dtype"), Some("int64 (<i8)"));
		assert_eq!(row_val(&fsheet, "Order"), Some("Fortran"));
		assert_eq!(fsheet.text_preview.as_deref(), Some("[[1, 2, 3],\n [4, 5, 6]]"));
	}

	#[test]
	fn npy_v3_f16_bool_and_big_endian() {
		// f16 bits: 1.0 = 0x3c00, -2.0 = 0xc000, 0.5 = 0x3800
		let mut f16_data = Vec::new();
		for bits in [0x3c00u16, 0xc000, 0x3800] {
			f16_data.extend_from_slice(&bits.to_le_bytes());
		}
		let f16_buf =
			make_npy(3, "{'descr': '<f2', 'fortran_order': False, 'shape': (3,), }", &f16_data);
		let sheet = extract(Path::new("half.npy"), &f16_buf).expect("npy f16");
		assert_eq!(row_val(&sheet, "Format"), Some("NPY v3.0"));
		assert_eq!(row_val(&sheet, "Dtype"), Some("float16 (<f2)"));
		assert_eq!(sheet.text_preview.as_deref(), Some("[1.0, -2.0, 0.5]"));

		let bool_buf =
			make_npy(1, "{'descr': '|b1', 'fortran_order': False, 'shape': (3,), }", &[1, 0, 1]);
		let bsheet = extract(Path::new("mask.npy"), &bool_buf).expect("npy bool");
		assert_eq!(row_val(&bsheet, "Dtype"), Some("bool (|b1)"));
		assert_eq!(bsheet.text_preview.as_deref(), Some("[True, False, True]"));

		let be_buf = make_npy(
			1,
			"{'descr': '>f8', 'fortran_order': False, 'shape': (), }",
			&3.5f64.to_be_bytes(),
		);
		let besheet = extract(Path::new("scalar.npy"), &be_buf).expect("npy scalar");
		assert_eq!(row_val(&besheet, "Shape"), Some("()"));
		assert_eq!(row_val(&besheet, "Elements"), Some("1"));
		assert_eq!(besheet.text_preview.as_deref(), Some("3.5"));
	}

	#[test]
	fn npy_handles_truncated_and_oversized_headers() {
		// Oversized v2 header (> 1 MiB)
		let mut huge = b"\x93NUMPY\x02\x00".to_vec();
		huge.extend_from_slice(&((MAX_NPY_HEADER as u32) + 16).to_le_bytes());
		assert!(extract(Path::new("huge.npy"), &huge).is_none());

		// Header claiming 1_000_000 elements with only 2 elements present:
		// must not allocate or panic; decodes leading 2 values with ellipsis.
		let mut partial_data = Vec::new();
		partial_data.extend_from_slice(&7u32.to_le_bytes());
		partial_data.extend_from_slice(&9u32.to_le_bytes());
		let buf = make_npy(
			1,
			"{'descr': '<u4', 'fortran_order': False, 'shape': (1000000,), }",
			&partial_data,
		);
		let sheet = extract(Path::new("partial.npy"), &buf).expect("partial npy");
		assert_eq!(row_val(&sheet, "Elements"), Some("1,000,000"));
		assert_eq!(sheet.text_preview.as_deref(), Some("[7, 9, …]"));
	}

	// --- NumPy .npz ---

	#[test]
	fn npz_reads_stored_and_deflated_arrays() {
		let floats: Vec<u8> = [1.0f32, 2.0, 3.0]
			.into_iter()
			.flat_map(f32::to_le_bytes)
			.collect();
		let a = make_npy(1, "{'descr': '<f4', 'fortran_order': False, 'shape': (3,), }", &floats);
		let b = make_npy(1, "{'descr': '|u1', 'fortran_order': False, 'shape': (2, 2), }", &[
			10, 20, 30, 40,
		]);
		let npz = ZipBuilder::new()
			.stored("weights.npy", &a)
			.deflated("labels.npy", &b)
			.finish(&[]);

		let path = Path::new("dataset.npz");
		assert!(sniff_magic(path, &npz));

		let sheet = extract(path, &npz).expect("npz parsed");
		assert_eq!(sheet.kind.as_deref(), Some("NumPy Archive"));
		assert_eq!(row_val(&sheet, "Arrays"), Some("2"));
		assert_eq!(row_val(&sheet, "Total Elements"), Some("7"));
		assert!(row_val(&sheet, "Uncompressed Size").is_some());

		let prev = sheet.text_preview.as_deref().expect("npz preview");
		assert!(prev.contains("weights: float32 [3]  sample=[1.0, 2.0, 3.0]"));
		assert!(prev.contains("labels: uint8 [2, 2]  sample=[10, 20, 30, 40]"));
	}

	#[test]
	fn npz_ignores_non_array_unicode_names_and_keeps_array_names() {
		let npy = make_npy(1, "{'descr': '|u1', 'fortran_order': False, 'shape': (1,), }", &[42]);
		let npz = ZipBuilder::new()
			.stored("😀a", b"")
			.stored("日本語.NPY", &npy)
			.finish(&[]);
		let sheet = crate::facts::extract(Path::new("dataset.npz"), &npz).expect("npz parsed");
		assert_eq!(row_val(&sheet, "Arrays"), Some("1"));
		assert_eq!(row_val(&sheet, "Total Elements"), Some("1"));
		assert_eq!(sheet.text_preview.as_deref(), Some("日本語: uint8 [1]  sample=[42]"));
		let unrelated = ZipBuilder::new().stored("😀a", b"").finish(&[]);
		assert!(extract(Path::new("dataset.npz"), &unrelated).is_none());
	}

	// --- ONNX .onnx ---

	#[test]
	fn onnx_parses_model_graph_io_initializers_and_ops() {
		let make_io = |name: &str, elem_type: u64, dims: &[Option<u64>], sym: Option<&str>| {
			let mut shape = Vec::new();
			for d in dims {
				let mut dim_msg = Vec::new();
				if let Some(v) = d {
					pb_field_varint(&mut dim_msg, 1, *v);
				} else if let Some(s) = sym {
					pb_field_bytes(&mut dim_msg, 2, s.as_bytes());
				}
				pb_field_bytes(&mut shape, 1, &dim_msg);
			}
			let mut ttype = Vec::new();
			pb_field_varint(&mut ttype, 1, elem_type);
			pb_field_bytes(&mut ttype, 2, &shape);
			let mut ty = Vec::new();
			pb_field_bytes(&mut ty, 1, &ttype);
			let mut vi = Vec::new();
			pb_field_bytes(&mut vi, 1, name.as_bytes());
			pb_field_bytes(&mut vi, 2, &ty);
			vi
		};

		let mut graph = Vec::new();
		pb_field_bytes(&mut graph, 2, b"resnet_block");

		for op in ["Conv", "Conv", "Relu"] {
			let mut node = Vec::new();
			pb_field_bytes(&mut node, 4, op.as_bytes());
			pb_field_bytes(&mut graph, 1, &node);
		}

		// Initializer 1: packed dims [64, 3, 3, 3] = 1728 params
		let mut init1 = Vec::new();
		let mut packed_dims = Vec::new();
		for d in [64u64, 3, 3, 3] {
			pb_varint(&mut packed_dims, d);
		}
		pb_field_bytes(&mut init1, 1, &packed_dims);
		pb_field_varint(&mut init1, 2, 1);
		pb_field_bytes(&mut graph, 5, &init1);

		// Initializer 2: unpacked dims [64] = 64 params
		let mut init2 = Vec::new();
		pb_field_varint(&mut init2, 1, 64);
		pb_field_varint(&mut init2, 2, 1);
		pb_field_bytes(&mut graph, 5, &init2);

		let input = make_io("images", 1, &[None, Some(3), Some(224), Some(224)], Some("batch"));
		let output = make_io("logits", 1, &[None, Some(1000)], Some("batch"));
		pb_field_bytes(&mut graph, 11, &input);
		pb_field_bytes(&mut graph, 12, &output);

		let mut opset = Vec::new();
		pb_field_bytes(&mut opset, 1, b"");
		pb_field_varint(&mut opset, 2, 17);

		let mut model = Vec::new();
		pb_field_varint(&mut model, 1, 9);
		pb_field_bytes(&mut model, 2, b"pytorch");
		pb_field_bytes(&mut model, 3, b"2.3.0");
		pb_field_bytes(&mut model, 7, &graph);
		pb_field_bytes(&mut model, 8, &opset);

		let path = Path::new("resnet.onnx");
		assert!(sniff_magic(path, &model));

		let sheet = extract(path, &model).expect("onnx parsed");
		assert_eq!(sheet.kind.as_deref(), Some("ONNX Model"));
		assert_eq!(row_val(&sheet, "IR Version"), Some("9"));
		assert_eq!(row_val(&sheet, "Producer"), Some("pytorch 2.3.0"));
		assert_eq!(row_val(&sheet, "Opset"), Some("17"));
		assert_eq!(row_val(&sheet, "Graph Name"), Some("resnet_block"));
		assert_eq!(row_val(&sheet, "Nodes"), Some("3"));
		assert_eq!(row_val(&sheet, "Initializers"), Some("2"));
		assert_eq!(row_val(&sheet, "Parameters"), Some("1,792"));
		assert_eq!(row_val(&sheet, "Inputs"), Some("1"));
		assert_eq!(row_val(&sheet, "Outputs"), Some("1"));

		let prev = sheet.text_preview.as_deref().expect("onnx preview");
		assert!(prev.contains("images: float32[batch, 3, 224, 224]"));
		assert!(prev.contains("logits: float32[batch, 1000]"));
		assert!(prev.contains("Conv ×2, Relu ×1"));
	}

	// --- GGUF .gguf ---

	#[test]
	fn gguf_v3_parses_kv_arrays_and_tensors() {
		let mut buf = Vec::new();
		buf.extend_from_slice(b"GGUF");
		buf.extend_from_slice(&3u32.to_le_bytes());
		buf.extend_from_slice(&2u64.to_le_bytes());
		buf.extend_from_slice(&8u64.to_le_bytes());

		// KV 1: general.architecture = "llama"
		gguf_str(&mut buf, "general.architecture");
		buf.extend_from_slice(&8u32.to_le_bytes());
		gguf_str(&mut buf, "llama");

		// KV 2: general.name = "TinyLlama-1.1B"
		gguf_str(&mut buf, "general.name");
		buf.extend_from_slice(&8u32.to_le_bytes());
		gguf_str(&mut buf, "TinyLlama-1.1B");

		// KV 3: general.file_type = 15 (Q4_K_M)
		gguf_str(&mut buf, "general.file_type");
		buf.extend_from_slice(&4u32.to_le_bytes());
		buf.extend_from_slice(&15u32.to_le_bytes());

		// KV 4: llama.context_length = 4096
		gguf_str(&mut buf, "llama.context_length");
		buf.extend_from_slice(&4u32.to_le_bytes());
		buf.extend_from_slice(&4096u32.to_le_bytes());

		// KV 5: llama.block_count = 22
		gguf_str(&mut buf, "llama.block_count");
		buf.extend_from_slice(&4u32.to_le_bytes());
		buf.extend_from_slice(&22u32.to_le_bytes());

		// KV 6: llama.embedding_length = 2048
		gguf_str(&mut buf, "llama.embedding_length");
		buf.extend_from_slice(&4u32.to_le_bytes());
		buf.extend_from_slice(&2048u32.to_le_bytes());

		// KV 7: tokenizer.ggml.tokens = string array of 2 items
		gguf_str(&mut buf, "tokenizer.ggml.tokens");
		buf.extend_from_slice(&9u32.to_le_bytes());
		buf.extend_from_slice(&8u32.to_le_bytes());
		buf.extend_from_slice(&2u64.to_le_bytes());
		gguf_str(&mut buf, "<unk>");
		gguf_str(&mut buf, "<s>");

		// KV 8: tokenizer.ggml.scores = f32 array of 2 items (O(1) scalar skip)
		gguf_str(&mut buf, "tokenizer.ggml.scores");
		buf.extend_from_slice(&9u32.to_le_bytes());
		buf.extend_from_slice(&6u32.to_le_bytes());
		buf.extend_from_slice(&2u64.to_le_bytes());
		buf.extend_from_slice(&0.0f32.to_le_bytes());
		buf.extend_from_slice(&1.0f32.to_le_bytes());

		// Tensor 1: token_embd.weight [2048, 32000] Q4_K (12)
		gguf_str(&mut buf, "token_embd.weight");
		buf.extend_from_slice(&2u32.to_le_bytes());
		buf.extend_from_slice(&2048u64.to_le_bytes());
		buf.extend_from_slice(&32_000u64.to_le_bytes());
		buf.extend_from_slice(&12u32.to_le_bytes());
		buf.extend_from_slice(&0u64.to_le_bytes());

		// Tensor 2: output_norm.weight [2048] F32 (0)
		gguf_str(&mut buf, "output_norm.weight");
		buf.extend_from_slice(&1u32.to_le_bytes());
		buf.extend_from_slice(&2048u64.to_le_bytes());
		buf.extend_from_slice(&0u32.to_le_bytes());
		buf.extend_from_slice(&1024u64.to_le_bytes());

		assert!(sniff_magic(Path::new("weights.bin"), &buf));
		let sheet = extract(Path::new("tiny.gguf"), &buf).expect("gguf parsed");
		assert_eq!(sheet.kind.as_deref(), Some("GGUF Model"));
		assert_eq!(row_val(&sheet, "Version"), Some("GGUF v3"));
		assert_eq!(row_val(&sheet, "Architecture"), Some("llama"));
		assert_eq!(row_val(&sheet, "Name"), Some("TinyLlama-1.1B"));
		assert_eq!(row_val(&sheet, "Quantization"), Some("Q4_K_M"));
		assert_eq!(row_val(&sheet, "Parameters"), Some("65.5M"));
		assert_eq!(row_val(&sheet, "Tensors"), Some("2"));
		assert_eq!(row_val(&sheet, "Context Length"), Some("4,096"));
		assert_eq!(row_val(&sheet, "Layers"), Some("22"));
		assert_eq!(row_val(&sheet, "Embedding"), Some("2,048"));

		let prev = sheet.text_preview.as_deref().expect("gguf preview");
		assert!(prev.contains("token_embd.weight: Q4_K [2048, 32000]"));
		assert!(prev.contains("output_norm.weight: F32 [2048]"));
	}

	// --- Pickle & PyTorch ---

	#[test]
	fn pickle_safe_protocol4_and_protocol5_with_memoized_stack_global() {
		let mut pkl = vec![0x80, 0x04, 0x95];
		pkl.extend_from_slice(&40u64.to_le_bytes());
		pkl_short_unicode(&mut pkl, "collections");
		pkl.push(0x94);
		pkl_short_unicode(&mut pkl, "OrderedDict");
		pkl.push(0x94);
		pkl.push(0x93);
		pkl.push(b')');
		pkl.push(b'R');
		pkl_short_unicode(&mut pkl, "torch");
		pkl.push(0x94);
		pkl_short_unicode(&mut pkl, "FloatStorage");
		pkl.push(0x93);
		pkl.push(b'h');
		pkl.push(2);
		pkl_short_unicode(&mut pkl, "Size");
		pkl.push(0x93);
		pkl.push(b'.');

		let path = Path::new("state.pkl");
		assert!(sniff_magic(path, &pkl));
		let sheet = extract(path, &pkl).expect("pickle parsed");
		assert_eq!(sheet.kind.as_deref(), Some("Python Pickle"));
		assert_eq!(row_val(&sheet, "Protocol"), Some("Pickle v4"));
		assert_eq!(row_val(&sheet, "Globals Referenced"), Some("3"));
		assert_eq!(row_val(&sheet, "Safety"), Some("No unsafe globals detected"));
		let prev = sheet.text_preview.as_deref().expect("preview");
		assert!(prev.contains("collections.OrderedDict"));
		assert!(prev.contains("torch.FloatStorage"));
		assert!(prev.contains("torch.Size"));

		// Protocol 5 with BYTEARRAY8 + NEXT_BUFFER + READONLY_BUFFER
		let mut p5 = vec![0x80, 0x05, 0x96];
		p5.extend_from_slice(&3u64.to_le_bytes());
		p5.extend_from_slice(b"abc");
		p5.push(0x97);
		p5.push(0x98);
		p5.push(b'.');
		let s5 = extract(Path::new("buf.pkl"), &p5).expect("p5 parsed");
		assert_eq!(row_val(&s5, "Protocol"), Some("Pickle v5"));
		assert_eq!(row_val(&s5, "Safety"), Some("No unsafe globals detected"));
	}

	#[test]
	fn pickle_flags_dangerous_callables_without_executing() {
		// Protocol 0 exploit: os.system('id')
		let p0 = b"cos\nsystem\n(S'id'\ntR.";
		assert!(sniff_magic(Path::new("exploit.pickle"), p0));
		let s0 = extract(Path::new("exploit.pickle"), p0).expect("p0 parsed");
		assert_eq!(row_val(&s0, "Protocol"), Some("Pickle v0"));
		assert_eq!(row_val(&s0, "Safety"), Some("Warning: executes os.system"));
		assert!(
			s0.text_preview
				.as_deref()
				.expect("prev")
				.contains("os.system [unsafe]")
		);

		// Protocol 0 INST opcode: posix.system
		let inst = b"(S'whoami'\niposix\nsystem\n.";
		let si = extract(Path::new("inst.pkl"), inst).expect("inst parsed");
		assert_eq!(row_val(&si, "Safety"), Some("Warning: executes posix.system"));

		// Protocol 4 exploit: subprocess.Popen + builtins.eval
		let mut p4 = vec![0x80, 0x04];
		pkl_short_unicode(&mut p4, "subprocess");
		pkl_short_unicode(&mut p4, "Popen");
		p4.push(0x93);
		pkl_short_unicode(&mut p4, "builtins");
		pkl_short_unicode(&mut p4, "eval");
		p4.push(0x93);
		p4.push(b'.');

		let s4 = extract(Path::new("evil.pkl"), &p4).expect("p4 parsed");
		assert_eq!(row_val(&s4, "Safety"), Some("Warning: executes subprocess.Popen, builtins.eval"),);
	}

	#[test]
	fn pytorch_zip_and_legacy_checkpoint_inspection() {
		let mut data_pkl = vec![0x80, 0x02];
		data_pkl.extend_from_slice(b"ctorch._utils\n_rebuild_tensor_v2\n");
		data_pkl.extend_from_slice(b"cbuiltins\n__import__\n");
		data_pkl.push(b'.');

		let pt = ZipBuilder::new()
			.stored("archive/data.pkl", &data_pkl)
			.stored("archive/version", b"3\n")
			.stored("archive/data/0", &[0u8; 64])
			.stored("archive/data/1", &[0u8; 128])
			.finish(&[]);

		let path = Path::new("checkpoint.pt");
		assert!(sniff_magic(path, &pt));

		let sheet = extract(path, &pt).expect("pt parsed");
		assert_eq!(sheet.kind.as_deref(), Some("PyTorch Checkpoint"));
		assert_eq!(row_val(&sheet, "Protocol"), Some("Pickle v2"));
		assert_eq!(row_val(&sheet, "Archive Entries"), Some("4"));
		assert_eq!(row_val(&sheet, "Storage Tensors"), Some("2"));
		assert_eq!(row_val(&sheet, "Globals Referenced"), Some("2"));
		assert_eq!(row_val(&sheet, "Safety"), Some("Warning: executes builtins.__import__"));

		let prev = sheet.text_preview.as_deref().expect("pt preview");
		assert!(prev.contains("torch._utils._rebuild_tensor_v2"));
		assert!(prev.contains("builtins.__import__ [unsafe]"));
		assert!(prev.contains("archive/data/0"));

		// Legacy raw pickle `.pth`
		let legacy = b"\x80\x02ctorch\nFloatStorage\n.";
		assert!(sniff_magic(Path::new("legacy.pth"), legacy));
		let lsheet = extract(Path::new("legacy.pth"), legacy).expect("legacy pth");
		assert_eq!(lsheet.kind.as_deref(), Some("PyTorch Checkpoint"));
		assert_eq!(row_val(&lsheet, "Safety"), Some("No unsafe globals detected"));
	}

	#[test]
	fn pytorch_zip_handles_unicode_names_when_matching_pickle_suffixes() {
		let pt = ZipBuilder::new()
			.stored("😀abcdef", b"")
			.stored("😀a", b"")
			.stored("模型.PKL", b"\x80\x02ctorch\nFloatStorage\n.")
			.stored("archive/data/😀a", &[0; 4])
			.stored("archive/data/模型.PKL", b"")
			.finish(&[]);
		for path in ["checkpoint.pt", "checkpoint.pth"] {
			let sheet = crate::facts::extract(Path::new(path), &pt).expect("checkpoint parsed");
			assert_eq!(sheet.kind.as_deref(), Some("PyTorch Checkpoint"));
			assert_eq!(row_val(&sheet, "Archive Entries"), Some("5"));
			assert_eq!(row_val(&sheet, "Storage Tensors"), Some("1"));
			assert_eq!(row_val(&sheet, "Protocol"), Some("Pickle v2"));
			assert_eq!(row_val(&sheet, "Safety"), Some("No unsafe globals detected"));
		}
	}

	#[test]
	fn adversarial_and_corrupt_inputs_never_panic() {
		let bad_gguf =
			[&b"GGUF"[..], &3u32.to_le_bytes(), &u64::MAX.to_le_bytes(), &1u64.to_le_bytes()].concat();
		let cases: &[(&str, &[u8])] = &[
			("empty.safetensors", b""),
			("empty.npy", b""),
			("empty.npz", b""),
			("empty.onnx", b""),
			("empty.gguf", b""),
			("empty.pkl", b""),
			("empty.pt", b""),
			("junk.safetensors", b"\xff\xff\xff\xff\xff\xff\xff\xff{{{"),
			("junk.npy", b"\x93NUMPY\x01\x00\xff\xff"),
			("junk.npz", b"PK\x03\x04corrupt"),
			("junk.onnx", b"\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff"),
			("junk.gguf", &bad_gguf),
			("text.pkl", b"hello world not a pickle"),
			("trunc.pkl", b"\x80\x04\x8c\xffshort"),
			("badver.pkl", b"\x80\x99."),
			("plain.onnx", b"plain text not protobuf"),
			("plain.npz", b"plain text not zip"),
		];
		for (name, data) in cases {
			let p = Path::new(name);
			let _ = sniff_magic(p, data);
			let _ = extract(p, data);
		}
		assert!(!sniff_magic(Path::new("text.pkl"), b"hello world not a pickle"));
		assert!(!sniff_magic(Path::new("plain.npz"), b"plain text not zip"));
		assert!(!sniff_magic(Path::new("plain.onnx"), b"plain text not protobuf"));
		assert!(extract(Path::new("text.pkl"), b"hello world not a pickle").is_none());
		assert!(extract(Path::new("badver.pkl"), b"\x80\x99.").is_none());
	}
}
