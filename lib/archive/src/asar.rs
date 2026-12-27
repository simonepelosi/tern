//! Electron ASAR archive reader with zero-dependency strict JSON header
//! parsing, SHA-256 integrity verification, and resource [`Limits`].

use std::borrow::Cow;

use sha2::{Digest, Sha256};

use crate::{
	Entry, EntryKind, Error, Limits, Method, normalize_path,
	util::{check_entry_count, check_entry_size, check_total_size, u32_le},
};

/// Size of the outer pickle header (4-byte payload length + 4-byte header
/// size).
const PICKLE_PREFIX_SIZE: usize = 8;
/// Size of the inner pickle header (4-byte payload length + 4-byte JSON
/// length).
const INNER_PREFIX_SIZE: usize = 8;
/// Byte offset where the UTF-8 JSON header begins.
const JSON_OFFSET: usize = PICKLE_PREFIX_SIZE + INNER_PREFIX_SIZE;
/// Maximum JSON recursion depth to prevent stack overflow on hostile inputs.
const MAX_JSON_DEPTH: usize = 128;

/// Aligns `size` up to a 4-byte boundary.
const fn align4(size: u64) -> u64 {
	let rem = size & 3;
	if rem == 0 { size } else { size + (4 - rem) }
}

/// Returns whether `bytes` starts with a structurally valid Electron ASAR
/// pickle header.
pub fn sniff(bytes: &[u8]) -> bool {
	if bytes.len() < JSON_OFFSET + 1 {
		return false;
	}
	let Some(outer_payload) = u32_le(bytes, 0) else {
		return false;
	};
	let Some(header_size) = u32_le(bytes, 4) else {
		return false;
	};
	let Some(inner_payload) = u32_le(bytes, 8) else {
		return false;
	};
	let Some(json_size) = u32_le(bytes, 12) else {
		return false;
	};
	outer_payload == 4
		&& header_size as usize >= INNER_PREFIX_SIZE
		&& u64::from(header_size) == u64::from(inner_payload) + 4
		&& u64::from(inner_payload) == 4 + align4(u64::from(json_size))
		&& json_size > 0
		&& bytes[JSON_OFFSET] == b'{'
}

/// Stored metadata for one ASAR entry.
#[derive(Clone, Debug)]
struct AsarRecord {
	path:     String,
	kind:     EntryKind,
	offset:   usize,
	size:     u64,
	unpacked: bool,
	sha256:   Option<[u8; 32]>,
}

/// Opened Electron ASAR archive.
pub struct AsarArchive<'a> {
	bytes:   &'a [u8],
	records: Vec<AsarRecord>,
}

impl<'a> AsarArchive<'a> {
	/// Parses an ASAR archive from `bytes`, enforcing `limits`.
	pub(crate) fn open(bytes: &'a [u8], limits: Limits) -> Result<(Self, Vec<Entry>), Error> {
		if bytes.len() < JSON_OFFSET {
			return Err(Error::Malformed("truncated ASAR header".into()));
		}
		if u32_le(bytes, 0) != Some(4) {
			return Err(Error::Malformed("invalid ASAR size pickle".into()));
		}
		let header_size = u64::from(u32_le(bytes, 4).unwrap_or(0));
		if header_size < INNER_PREFIX_SIZE as u64 {
			return Err(Error::Malformed("ASAR header too small".into()));
		}
		let data_offset_u64 = (PICKLE_PREFIX_SIZE as u64)
			.checked_add(header_size)
			.ok_or_else(|| Error::Malformed("ASAR header overflow".into()))?;
		let data_offset = usize::try_from(data_offset_u64)
			.map_err(|_| Error::Malformed("ASAR header too large".into()))?;
		if data_offset > bytes.len() {
			return Err(Error::Malformed("ASAR header extends beyond archive".into()));
		}

		let inner_payload = u64::from(u32_le(bytes, 8).unwrap_or(0));
		let json_size = u64::from(u32_le(bytes, 12).unwrap_or(0));
		if inner_payload + 4 != header_size || inner_payload != 4 + align4(json_size) {
			return Err(Error::Malformed("inconsistent ASAR pickle lengths".into()));
		}
		let json_end = JSON_OFFSET
			.checked_add(
				usize::try_from(json_size)
					.map_err(|_| Error::Malformed("ASAR JSON size overflow".into()))?,
			)
			.ok_or_else(|| Error::Malformed("ASAR JSON offset overflow".into()))?;
		if json_end > data_offset {
			return Err(Error::Malformed("ASAR JSON extends past header".into()));
		}
		if bytes[json_end..data_offset].iter().any(|&b| b != 0) {
			return Err(Error::Malformed("non-zero ASAR pickle padding".into()));
		}

		let json_text = std::str::from_utf8(&bytes[JSON_OFFSET..json_end])
			.map_err(|_| Error::Malformed("ASAR header is not valid UTF-8".into()))?;
		let root = parse_json(json_text)?;
		let JsonValue::Object(root_map) = root else {
			return Err(Error::Malformed("ASAR root must be a JSON object".into()));
		};
		let Some(JsonValue::Object(root_files)) = get_field(&root_map, "files") else {
			return Err(Error::Malformed("ASAR root missing 'files' object".into()));
		};

		let mut records = Vec::new();
		let mut entries = Vec::new();
		let mut total_size = 0u64;

		let mut stack: Vec<(String, &[(String, JsonValue)])> = vec![(String::new(), root_files)];
		while let Some((parent, children)) = stack.pop() {
			// Push in reverse so output preserves declaration order.
			let mut subdirs: Vec<(String, &[(String, JsonValue)])> = Vec::new();
			for (name, node) in children {
				if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
					return Err(Error::Malformed(format!("invalid ASAR entry name '{name}'")));
				}
				let JsonValue::Object(fields) = node else {
					return Err(Error::Malformed(format!("ASAR entry '{name}' must be an object")));
				};
				let raw_path = if parent.is_empty() {
					name.clone()
				} else {
					format!("{parent}/{name}")
				};
				let path = normalize_path(&raw_path);
				if path.is_empty() {
					continue;
				}

				if let Some(link_val) = get_field(fields, "link") {
					let JsonValue::String(target) = link_val else {
						return Err(Error::Malformed(format!(
							"ASAR link '{path}' has non-string target"
						)));
					};
					if target.is_empty() {
						return Err(Error::Malformed(format!("ASAR link '{path}' has empty target")));
					}
					check_entry_count(entries.len() + 1, limits)?;
					let index = records.len();
					records.push(AsarRecord {
						path:     path.clone(),
						kind:     EntryKind::Symlink,
						offset:   0,
						size:     0,
						unpacked: false,
						sha256:   None,
					});
					entries.push(Entry::new(
						path,
						EntryKind::Symlink,
						0,
						None,
						Method::Stored,
						false,
						None,
						Some(target.clone()),
						index,
					));
					continue;
				}

				if let Some(files_val) = get_field(fields, "files") {
					let JsonValue::Object(dir_files) = files_val else {
						return Err(Error::Malformed(format!(
							"ASAR directory '{path}' has invalid 'files'"
						)));
					};
					check_entry_count(entries.len() + 1, limits)?;
					let index = records.len();
					records.push(AsarRecord {
						path:     path.clone(),
						kind:     EntryKind::Directory,
						offset:   0,
						size:     0,
						unpacked: false,
						sha256:   None,
					});
					entries.push(Entry::new(
						path.clone(),
						EntryKind::Directory,
						0,
						None,
						Method::Stored,
						false,
						None,
						None,
						index,
					));
					subdirs.push((path, dir_files));
					continue;
				}

				let size = match get_field(fields, "size") {
					Some(JsonValue::Number(n)) => *n,
					_ => {
						return Err(Error::Malformed(format!("ASAR file '{path}' missing numeric size")));
					},
				};
				let unpacked = match get_field(fields, "unpacked") {
					Some(JsonValue::Bool(b)) => *b,
					None => false,
					_ => {
						return Err(Error::Malformed(format!(
							"ASAR file '{path}' has non-boolean unpacked flag"
						)));
					},
				};
				let sha256 = parse_integrity(get_field(fields, "integrity"), &path)?;

				let member_offset = if unpacked {
					0
				} else {
					let Some(JsonValue::String(off_str)) = get_field(fields, "offset") else {
						return Err(Error::Malformed(format!(
							"ASAR file '{path}' missing string offset"
						)));
					};
					let rel: u64 = off_str.parse().map_err(|_| {
						Error::Malformed(format!("ASAR file '{path}' has invalid offset"))
					})?;
					let abs = data_offset_u64
						.checked_add(rel)
						.ok_or_else(|| Error::Malformed("ASAR offset overflow".into()))?;
					let end = abs
						.checked_add(size)
						.ok_or_else(|| Error::Malformed("ASAR size overflow".into()))?;
					if end > bytes.len() as u64 {
						return Err(Error::Malformed(format!(
							"ASAR file '{path}' extends beyond archive"
						)));
					}
					usize::try_from(abs)
						.map_err(|_| Error::Malformed("ASAR offset out of range".into()))?
				};

				check_entry_count(entries.len() + 1, limits)?;
				total_size = total_size.saturating_add(size);
				check_total_size(total_size, limits)?;

				let index = records.len();
				records.push(AsarRecord {
					path: path.clone(),
					kind: EntryKind::File,
					offset: member_offset,
					size,
					unpacked,
					sha256,
				});
				entries.push(Entry::new(
					path,
					EntryKind::File,
					size,
					Some(size),
					Method::Stored,
					false,
					None,
					None,
					index,
				));
			}
			for subdir in subdirs.into_iter().rev() {
				stack.push(subdir);
			}
		}

		Ok((Self { bytes, records }, entries))
	}

	/// Reads the entry at `index` under `limits`, borrowing directly from the
	/// archive slice and verifying SHA-256 integrity when present.
	pub(crate) fn read_entry(&self, index: usize, limits: Limits) -> Result<Cow<'a, [u8]>, Error> {
		let rec = self
			.records
			.get(index)
			.ok_or_else(|| Error::Malformed("invalid ASAR entry index".into()))?;
		if rec.kind == EntryKind::Directory {
			return Ok(Cow::Borrowed(&[]));
		}
		if rec.unpacked {
			return Err(Error::Unsupported(format!("unpacked external ASAR file '{}'", rec.path)));
		}
		check_entry_size(rec.size, limits, &rec.path)?;
		let len = usize::try_from(rec.size).map_err(|_| {
			Error::TooLarge(stencil_i18n::tr!(
				"error.entry_exceeds_size_limit",
				name = rec.path.as_str()
			))
		})?;
		let end = rec
			.offset
			.checked_add(len)
			.ok_or_else(|| Error::Malformed("ASAR member overflow".into()))?;
		let slice = self
			.bytes
			.get(rec.offset..end)
			.ok_or_else(|| Error::Malformed(format!("truncated ASAR member '{}'", rec.path)))?;
		if let Some(expected) = rec.sha256 {
			let digest = Sha256::digest(slice);
			if digest.as_slice() != expected {
				return Err(Error::Malformed(format!(
					"ASAR member '{}' failed SHA-256 integrity check",
					rec.path
				)));
			}
		}
		Ok(Cow::Borrowed(slice))
	}
}

/// Parses an optional ASAR `integrity` object (`algorithm: "SHA256"`, `hash`).
fn parse_integrity(value: Option<&JsonValue>, path: &str) -> Result<Option<[u8; 32]>, Error> {
	let Some(value) = value else {
		return Ok(None);
	};
	let JsonValue::Object(fields) = value else {
		return Err(Error::Malformed(format!("ASAR file '{path}' has invalid integrity record")));
	};
	match get_field(fields, "algorithm") {
		Some(JsonValue::String(alg)) if alg == "SHA256" => {},
		_ => {
			return Err(Error::Malformed(format!(
				"ASAR file '{path}' has unsupported integrity algorithm"
			)));
		},
	}
	let Some(JsonValue::String(hex)) = get_field(fields, "hash") else {
		return Err(Error::Malformed(format!("ASAR file '{path}' has invalid integrity hash")));
	};
	let bytes = decode_hex_32(hex).ok_or_else(|| {
		Error::Malformed(format!("ASAR file '{path}' has invalid SHA-256 hex hash"))
	})?;
	Ok(Some(bytes))
}

/// Decodes a 64-character hex string into 32 bytes.
fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
	let raw = hex.as_bytes();
	if raw.len() != 64 {
		return None;
	}
	let mut out = [0u8; 32];
	for i in 0..32 {
		let hi = hex_nibble(raw[i * 2])?;
		let lo = hex_nibble(raw[i * 2 + 1])?;
		out[i] = (hi << 4) | lo;
	}
	Some(out)
}

/// Converts one ASCII hex digit to `0..=15`.
const fn hex_nibble(b: u8) -> Option<u8> {
	match b {
		b'0'..=b'9' => Some(b - b'0'),
		b'a'..=b'f' => Some(b - b'a' + 10),
		b'A'..=b'F' => Some(b - b'A' + 10),
		_ => None,
	}
}

/// Minimal JSON value tree for ASAR headers.
enum JsonValue {
	Null,
	Bool(bool),
	Number(u64),
	String(String),
	#[expect(dead_code, reason = "retains parsed JSON array values for structural validation")]
	Array(Vec<Self>),
	Object(Vec<(String, Self)>),
}

/// Looks up a field in a JSON object's key-value list.
fn get_field<'a>(fields: &'a [(String, JsonValue)], key: &str) -> Option<&'a JsonValue> {
	fields.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

/// Strict RFC 8259 JSON parser with nesting depth limit.
fn parse_json(input: &str) -> Result<JsonValue, Error> {
	let mut parser = JsonParser { bytes: input.as_bytes(), pos: 0 };
	let val = parser.parse_value(0)?;
	parser.skip_ws();
	if parser.pos != parser.bytes.len() {
		return Err(Error::Malformed("trailing data in ASAR JSON header".into()));
	}
	Ok(val)
}

struct JsonParser<'a> {
	bytes: &'a [u8],
	pos:   usize,
}

impl JsonParser<'_> {
	fn skip_ws(&mut self) {
		while let Some(&b) = self.bytes.get(self.pos) {
			if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
				self.pos += 1;
			} else {
				break;
			}
		}
	}

	fn peek(&self) -> Option<u8> {
		self.bytes.get(self.pos).copied()
	}

	fn parse_value(&mut self, depth: usize) -> Result<JsonValue, Error> {
		if depth > MAX_JSON_DEPTH {
			return Err(Error::Malformed("ASAR JSON header exceeds nesting limit".into()));
		}
		self.skip_ws();
		match self.peek() {
			Some(b'{') => self.parse_object(depth + 1),
			Some(b'[') => self.parse_array(depth + 1),
			Some(b'"') => self.parse_string().map(JsonValue::String),
			Some(b't') => self.expect_literal(b"true", JsonValue::Bool(true)),
			Some(b'f') => self.expect_literal(b"false", JsonValue::Bool(false)),
			Some(b'n') => self.expect_literal(b"null", JsonValue::Null),
			Some(b'0'..=b'9' | b'-') => self.parse_number(),
			_ => Err(Error::Malformed("invalid ASAR JSON value".into())),
		}
	}

	fn expect_literal(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, Error> {
		if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
			self.pos += lit.len();
			Ok(val)
		} else {
			Err(Error::Malformed("invalid ASAR JSON literal".into()))
		}
	}

	fn parse_object(&mut self, depth: usize) -> Result<JsonValue, Error> {
		self.pos += 1; // '{'
		self.skip_ws();
		let mut entries = Vec::new();
		if self.peek() == Some(b'}') {
			self.pos += 1;
			return Ok(JsonValue::Object(entries));
		}
		loop {
			self.skip_ws();
			if self.peek() != Some(b'"') {
				return Err(Error::Malformed("expected string key in ASAR JSON".into()));
			}
			let key = self.parse_string()?;
			self.skip_ws();
			if self.peek() != Some(b':') {
				return Err(Error::Malformed("expected ':' in ASAR JSON".into()));
			}
			self.pos += 1;
			let val = self.parse_value(depth)?;
			entries.push((key, val));
			self.skip_ws();
			match self.peek() {
				Some(b',') => self.pos += 1,
				Some(b'}') => {
					self.pos += 1;
					return Ok(JsonValue::Object(entries));
				},
				_ => return Err(Error::Malformed("unterminated ASAR JSON object".into())),
			}
		}
	}

	fn parse_array(&mut self, depth: usize) -> Result<JsonValue, Error> {
		self.pos += 1; // '['
		self.skip_ws();
		let mut items = Vec::new();
		if self.peek() == Some(b']') {
			self.pos += 1;
			return Ok(JsonValue::Array(items));
		}
		loop {
			items.push(self.parse_value(depth)?);
			self.skip_ws();
			match self.peek() {
				Some(b',') => self.pos += 1,
				Some(b']') => {
					self.pos += 1;
					return Ok(JsonValue::Array(items));
				},
				_ => return Err(Error::Malformed("unterminated ASAR JSON array".into())),
			}
		}
	}

	fn parse_string(&mut self) -> Result<String, Error> {
		self.pos += 1; // '"'
		let mut out = String::new();
		while let Some(&b) = self.bytes.get(self.pos) {
			self.pos += 1;
			match b {
				b'"' => return Ok(out),
				b'\\' => {
					let esc = *self
						.bytes
						.get(self.pos)
						.ok_or_else(|| Error::Malformed("truncated ASAR JSON escape".into()))?;
					self.pos += 1;
					match esc {
						b'"' => out.push('"'),
						b'\\' => out.push('\\'),
						b'/' => out.push('/'),
						b'b' => out.push('\u{0008}'),
						b'f' => out.push('\u{000c}'),
						b'n' => out.push('\n'),
						b'r' => out.push('\r'),
						b't' => out.push('\t'),
						b'u' => {
							let code = self.parse_hex4()?;
							if (0xd800..=0xdbff).contains(&code) {
								if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
									return Err(Error::Malformed(
										"unpaired UTF-16 surrogate in ASAR JSON".into(),
									));
								}
								self.pos += 2;
								let low = self.parse_hex4()?;
								if !(0xdc00..=0xdfff).contains(&low) {
									return Err(Error::Malformed(
										"invalid UTF-16 low surrogate in ASAR JSON".into(),
									));
								}
								let scalar =
									0x10000 + ((u32::from(code) - 0xd800) << 10) + (u32::from(low) - 0xdc00);
								let ch = char::from_u32(scalar).ok_or_else(|| {
									Error::Malformed("invalid Unicode scalar in ASAR JSON".into())
								})?;
								out.push(ch);
							} else {
								let ch = char::from_u32(u32::from(code)).ok_or_else(|| {
									Error::Malformed("invalid Unicode escape in ASAR JSON".into())
								})?;
								out.push(ch);
							}
						},
						_ => return Err(Error::Malformed("invalid ASAR JSON escape".into())),
					}
				},
				0..0x20 => {
					return Err(Error::Malformed("unescaped control char in ASAR JSON".into()));
				},
				0x20..0x80 => out.push(char::from(b)),
				_ => {
					// Decode one UTF-8 scalar in O(1) using a bounded 4-byte window
					// instead of re-validating the entire remaining buffer to EOF.
					let start = self.pos - 1;
					let window = &self.bytes[start..(start + 4).min(self.bytes.len())];
					let valid = match std::str::from_utf8(window) {
						Ok(s) => s,
						Err(e) if e.valid_up_to() > 0 => std::str::from_utf8(&window[..e.valid_up_to()])
							.map_err(|_| Error::Malformed("invalid UTF-8 in ASAR JSON".into()))?,
						Err(_) => {
							return Err(Error::Malformed("invalid UTF-8 in ASAR JSON".into()));
						},
					};
					let ch = valid
						.chars()
						.next()
						.ok_or_else(|| Error::Malformed("invalid UTF-8 in ASAR JSON".into()))?;
					out.push(ch);
					self.pos = start + ch.len_utf8();
				},
			}
		}
		Err(Error::Malformed("unterminated ASAR JSON string".into()))
	}

	fn parse_hex4(&mut self) -> Result<u16, Error> {
		let slice = self
			.bytes
			.get(self.pos..self.pos + 4)
			.ok_or_else(|| Error::Malformed("truncated \\u escape in ASAR JSON".into()))?;
		self.pos += 4;
		let mut value = 0u16;
		for &b in slice {
			let nib = hex_nibble(b)
				.ok_or_else(|| Error::Malformed("invalid hex digit in ASAR JSON".into()))?;
			value = (value << 4) | u16::from(nib);
		}
		Ok(value)
	}

	fn parse_number(&mut self) -> Result<JsonValue, Error> {
		let start = self.pos;
		if self.peek() == Some(b'-') {
			self.pos += 1;
		}
		let digits_start = self.pos;
		while let Some(&b) = self.bytes.get(self.pos) {
			if b.is_ascii_digit() {
				self.pos += 1;
			} else {
				break;
			}
		}
		if self.pos == digits_start {
			return Err(Error::Malformed("invalid ASAR JSON number".into()));
		}
		let mut is_float = false;
		if self.peek() == Some(b'.') {
			is_float = true;
			self.pos += 1;
			while let Some(&b) = self.bytes.get(self.pos) {
				if b.is_ascii_digit() {
					self.pos += 1;
				} else {
					break;
				}
			}
		}
		if matches!(self.peek(), Some(b'e' | b'E')) {
			is_float = true;
			self.pos += 1;
			if matches!(self.peek(), Some(b'+' | b'-')) {
				self.pos += 1;
			}
			while let Some(&b) = self.bytes.get(self.pos) {
				if b.is_ascii_digit() {
					self.pos += 1;
				} else {
					break;
				}
			}
		}
		let text = std::str::from_utf8(&self.bytes[start..self.pos])
			.map_err(|_| Error::Malformed("invalid ASAR JSON number".into()))?;
		if is_float || text.starts_with('-') {
			Ok(JsonValue::Number(0))
		} else {
			let val = text
				.parse::<u64>()
				.map_err(|_| Error::Malformed("ASAR JSON integer overflow".into()))?;
			Ok(JsonValue::Number(val))
		}
	}
}
