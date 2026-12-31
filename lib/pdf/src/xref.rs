//! PDF cross-reference table, cross-reference stream, object stream, and lazy
//! object resolver (ISO 32000-1 §7.5).

use std::{
	borrow::Cow,
	fmt::Write as _,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use parking_lot::RwLock;
use stencil_hash::{HashMap, HashSet};

use crate::{
	crypto::{Permissions, SecurityHandler},
	error::{PdfError, Result},
	filter::{self, ImageStreamEncoding},
	lexer::{Lexer, Token, is_delimiter, is_whitespace},
	object::{Dict, ObjRef, Object, Stream},
	parser::Parser,
};

/// Maximum indirect reference chain length before reporting
/// [`PdfError::ObjectLoop`].
const MAX_RESOLVE_DEPTH: usize = 32;

/// A single cross-reference entry describing where an indirect object resides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum XRefEntry {
	/// Free (deleted) object slot.
	Free,
	/// Uncompressed indirect object stored at byte `offset` in the file.
	Uncompressed {
		/// Absolute byte offset in the source buffer.
		offset:     usize,
		/// Generation number.
		generation: u16,
	},
	/// Compressed object stored inside an `/ObjStm` stream.
	Compressed {
		/// Object number of the containing object stream.
		obj_stm: u32,
		/// Zero-based index within the object stream.
		index:   usize,
	},
}

type ObjStmEntries = Arc<Vec<(u32, Object)>>;

/// Thread-safe PDF cross-reference table, object cache, and decryption
/// coordinator.
#[derive(Debug)]
pub struct XRef {
	data:            Arc<[u8]>,
	version:         String,
	header_offset:   usize,
	trailer:         Dict,
	entries:         RwLock<HashMap<u32, XRefEntry>>,
	cache:           RwLock<HashMap<ObjRef, Arc<Object>>>,
	obj_stm_cache:   RwLock<HashMap<u32, ObjStmEntries>>,
	security:        Option<SecurityHandler>,
	encrypt_ref:     Option<ObjRef>,
	file_ids:        [Option<String>; 2],
	bruteforce_done: AtomicBool,
}

impl XRef {
	/// Parses the PDF header, cross-reference tables/streams, trailer chain, and
	/// optional `/Encrypt` security handler from `data`.
	pub fn parse(data: Arc<[u8]>, password: &str) -> Result<Self> {
		let (header_offset, version) = parse_header(&data)?;

		let mut entries = HashMap::default();
		let mut trailer = Dict::new();
		let mut bruteforce_done = false;

		let parsed_ok = match find_startxref(&data) {
			Some(raw_offset) => {
				let adjusted = raw_offset.saturating_add(header_offset);
				let start_off = if adjusted < data.len() {
					adjusted
				} else {
					raw_offset
				};
				let mut visited = HashSet::default();
				parse_xref_chain(
					&data,
					header_offset,
					start_off,
					&mut entries,
					&mut trailer,
					&mut visited,
				)
				.is_ok()
			},
			None => false,
		};

		if !parsed_ok || entries.is_empty() || !trailer.contains_key("Root") {
			index_objects(&data, header_offset, &mut entries, &mut trailer, true);
			bruteforce_done = true;
		}

		let mut xref = Self {
			data,
			version,
			header_offset,
			trailer,
			entries: RwLock::new(entries),
			cache: RwLock::new(HashMap::default()),
			obj_stm_cache: RwLock::new(HashMap::default()),
			security: None,
			encrypt_ref: None,
			file_ids: [None, None],
			bruteforce_done: AtomicBool::new(bruteforce_done),
		};

		// Extract `/ID` byte strings (resolving indirect references if needed).
		let id_bytes = xref.extract_id_bytes();
		xref.file_ids =
			[id_bytes[0].as_deref().map(bytes_to_hex), id_bytes[1].as_deref().map(bytes_to_hex)];

		// Initialize security handler if `/Encrypt` is present in the trailer.
		if let Some(enc_entry) = xref.trailer.get("Encrypt").cloned() {
			xref.encrypt_ref = enc_entry.as_ref();
			if let Some(enc_dict) = xref.resolve_dict(&enc_entry)? {
				let id0 = id_bytes[0].as_deref().unwrap_or(&[]);
				let handler = SecurityHandler::from_encrypt_dict(&enc_dict, id0, password)?;
				xref.security = Some(handler);
			}
		}

		Ok(xref)
	}

	/// Returns the PDF version string parsed from `%PDF-X.Y` (e.g. `"1.7"`).
	pub fn version(&self) -> &str {
		&self.version
	}

	/// Returns the merged document trailer dictionary.
	pub const fn trailer(&self) -> &Dict {
		&self.trailer
	}

	/// Returns `true` if the document is encrypted.
	pub fn is_encrypted(&self) -> bool {
		self
			.security
			.as_ref()
			.is_some_and(SecurityHandler::is_encrypted)
	}

	/// Returns the document's user access [`Permissions`].
	pub fn permissions(&self) -> Permissions {
		self
			.security
			.as_ref()
			.map_or_else(Permissions::all, SecurityHandler::permissions)
	}

	/// Returns the document's `/ID` file identifiers encoded as lowercase hex
	/// strings.
	pub fn file_ids(&self) -> [Option<String>; 2] {
		self.file_ids.clone()
	}

	/// Fetches and caches an indirect object by [`ObjRef`].
	///
	/// Non-existent or free objects evaluate to `Object::Null` per ISO 32000-1
	/// §7.3.10.
	pub fn get_object(&self, obj_ref: ObjRef) -> Result<Arc<Object>> {
		self.get_object_inner(obj_ref, 0)
	}

	/// Follows any chain of indirect [`Object::Reference`]s and returns the
	/// resolved object.
	pub fn resolve(&self, obj: &Object) -> Result<Arc<Object>> {
		let Some(mut cur_ref) = obj.as_ref() else {
			return Ok(Arc::new(obj.clone()));
		};
		for _ in 0..MAX_RESOLVE_DEPTH {
			let resolved = self.get_object(cur_ref)?;
			if let Some(next_ref) = (*resolved).as_ref() {
				cur_ref = next_ref;
			} else {
				return Ok(resolved);
			}
		}
		Err(PdfError::ObjectLoop(cur_ref.num, cur_ref.generation))
	}

	/// Resolves `obj` and returns a cloned [`Dict`] if it resolves to a
	/// dictionary or stream.
	pub fn resolve_dict(&self, obj: &Object) -> Result<Option<Dict>> {
		let resolved = self.resolve(obj)?;
		Ok(resolved.as_dict().cloned())
	}

	/// Looks up `key` inside a direct or indirect dictionary (or stream
	/// dictionary) without cloning the enclosing [`Dict`].
	pub fn lookup_in_dict(&self, dict_obj: &Object, key: &str) -> Result<Option<Object>> {
		match dict_obj {
			Object::Dict(d) => Ok(d.get(key).cloned()),
			Object::Stream(s) => Ok(s.dict.get(key).cloned()),
			Object::Reference(_) => {
				let resolved = self.resolve(dict_obj)?;
				Ok(resolved.as_dict().and_then(|d| d.get(key).cloned()))
			},
			_ => Ok(None),
		}
	}

	/// Resolves `obj` and returns a cloned array if it resolves to an
	/// [`Object::Array`].
	pub fn resolve_array(&self, obj: &Object) -> Result<Option<Vec<Object>>> {
		let resolved = self.resolve(obj)?;
		Ok(resolved.as_array().map(<[Object]>::to_vec))
	}

	/// Decrypts (if applicable) and decodes all stream filters on `stream`.
	pub fn resolve_stream_bytes(&self, stream: &Stream, obj_ref: Option<ObjRef>) -> Result<Vec<u8>> {
		let raw = self.prepare_stream_bytes(stream, obj_ref);
		filter::decode_stream(&raw, &stream.dict, &|o| self.resolve_owned(o))
	}

	/// Decrypts (if applicable) and decodes outer filters on an image `stream`,
	/// stopping before any terminal `DCTDecode`, `JPXDecode`, or `JBIG2Decode`
	/// filter.
	pub fn resolve_image_stream(
		&self,
		stream: &Stream,
		obj_ref: Option<ObjRef>,
	) -> Result<(Vec<u8>, ImageStreamEncoding)> {
		let raw = self.prepare_stream_bytes(stream, obj_ref);
		filter::decode_stream_for_image(&raw, &stream.dict, &|o| self.resolve_owned(o))
	}

	/// Resolves an object into an owned value, returning `Object::Null` on
	/// error.
	fn resolve_owned(&self, obj: &Object) -> Object {
		self.resolve(obj).map_or(Object::Null, |a| (*a).clone())
	}

	/// Extracts raw `/ID` byte strings from the trailer.
	fn extract_id_bytes(&self) -> [Option<Vec<u8>>; 2] {
		let Some(id_obj) = self.trailer.get("ID") else {
			return [None, None];
		};
		let Ok(Some(arr)) = self.resolve_array(id_obj) else {
			return [None, None];
		};
		let first = arr
			.first()
			.and_then(|o| self.resolve_owned(o).as_bytes().map(<[u8]>::to_vec));
		let second = arr
			.get(1)
			.and_then(|o| self.resolve_owned(o).as_bytes().map(<[u8]>::to_vec));
		[first, second]
	}

	/// Internal recursive object loader with depth limit against cyclic object
	/// streams.
	fn get_object_inner(&self, obj_ref: ObjRef, depth: usize) -> Result<Arc<Object>> {
		if depth > MAX_RESOLVE_DEPTH {
			return Err(PdfError::ObjectLoop(obj_ref.num, obj_ref.generation));
		}

		if let Some(cached) = self.cache.read().get(&obj_ref) {
			return Ok(Arc::clone(cached));
		}

		let mut entry = self.entries.read().get(&obj_ref.num).copied();

		// Lazily fall back to a full-file object scan if the entry is missing.
		if entry.is_none() {
			self.ensure_bruteforce_indexed();
			entry = self.entries.read().get(&obj_ref.num).copied();
		}

		let obj = match entry {
			None | Some(XRefEntry::Free) => Object::Null,
			Some(XRefEntry::Uncompressed { offset, .. }) => {
				if let Some(parsed) = self.parse_uncompressed_at(offset, obj_ref)? {
					parsed
				} else {
					// Corrupt offset in xref: trigger brute-force scan and retry
					// once.
					self.ensure_bruteforce_indexed();
					let retry_entry = self.entries.read().get(&obj_ref.num).copied();
					match retry_entry {
						Some(XRefEntry::Uncompressed { offset: retry_off, .. })
							if retry_off != offset =>
						{
							self
								.parse_uncompressed_at(retry_off, obj_ref)?
								.unwrap_or(Object::Null)
						},
						_ => Object::Null,
					}
				}
			},
			Some(XRefEntry::Compressed { obj_stm, index }) => {
				if obj_stm == obj_ref.num {
					return Err(PdfError::ObjectLoop(obj_ref.num, obj_ref.generation));
				}
				let stm_objs = self.load_obj_stm(obj_stm, depth + 1)?;
				// Prefer the indexed slot when its object number matches; otherwise
				// search by number.
				if let Some((num, obj)) = stm_objs.get(index)
					&& *num == obj_ref.num
				{
					obj.clone()
				} else if let Some((_, obj)) = stm_objs.iter().find(|(num, _)| *num == obj_ref.num) {
					obj.clone()
				} else {
					Object::Null
				}
			},
		};

		let arc = Arc::new(obj);
		self.cache.write().insert(obj_ref, Arc::clone(&arc));
		Ok(arc)
	}

	/// Parses an uncompressed indirect object at `offset` and decrypts its
	/// nested strings.
	fn parse_uncompressed_at(&self, offset: usize, expected: ObjRef) -> Result<Option<Object>> {
		if offset >= self.data.len() {
			return Ok(None);
		}
		let mut parser = Parser::new(&self.data, offset);
		let Some((parsed_ref, obj)) = parser.parse_indirect_object(&self.data)? else {
			return Ok(None);
		};
		if parsed_ref.num != expected.num {
			return Ok(None);
		}
		Ok(Some(self.maybe_decrypt_object(obj, parsed_ref)))
	}

	/// Decodes and caches all objects stored inside an `/ObjStm` object stream.
	fn load_obj_stm(&self, stm_num: u32, depth: usize) -> Result<Arc<Vec<(u32, Object)>>> {
		if let Some(cached) = self.obj_stm_cache.read().get(&stm_num) {
			return Ok(Arc::clone(cached));
		}

		let stm_ref = ObjRef::new(stm_num, 0);
		let stm_obj = self.get_object_inner(stm_ref, depth + 1)?;
		let Some(stream) = stm_obj.as_stream() else {
			return Err(PdfError::CorruptXref(format!("object stream {stm_num} 0 R is not a stream")));
		};

		let n = stream.dict.get_i64("N").unwrap_or(0).max(0) as usize;
		let first = stream.dict.get_i64("First").unwrap_or(0).max(0) as usize;

		let decoded = self.resolve_stream_bytes(stream, Some(stm_ref))?;
		let decoded_arc: Arc<[u8]> = Arc::from(decoded);

		let header_end = first.min(decoded_arc.len());
		let mut header_lexer = Lexer::new(&decoded_arc[..header_end], 0);
		// /N can overstate the number of pairs. Each needs two numbers
		// and separators; let the lexer decide how many are actually there.
		let mut pairs = Vec::with_capacity(n.min(header_end / 4));
		for _ in 0..n {
			let Some(Token::Int(num)) = header_lexer.next_token() else {
				break;
			};
			let Some(Token::Int(rel_off)) = header_lexer.next_token() else {
				break;
			};
			if num >= 0 && rel_off >= 0 {
				pairs.push((num as u32, rel_off as usize));
			}
		}

		let mut objects = Vec::with_capacity(pairs.len());
		for (num, rel_off) in pairs {
			let pos = first.saturating_add(rel_off);
			if pos >= decoded_arc.len() {
				objects.push((num, Object::Null));
				continue;
			}
			let mut parser = Parser::new(&decoded_arc, pos);
			let parsed = parser.parse_object(&decoded_arc)?.unwrap_or(Object::Null);
			objects.push((num, parsed));
		}

		let arc = Arc::new(objects);
		self.obj_stm_cache.write().insert(stm_num, Arc::clone(&arc));
		Ok(arc)
	}

	/// Decrypts string objects inside `obj` when the document is encrypted and
	/// the object is eligible.
	fn maybe_decrypt_object(&self, obj: Object, obj_ref: ObjRef) -> Object {
		let Some(ref sec) = self.security else {
			return obj;
		};
		if !sec.is_encrypted() || Some(obj_ref) == self.encrypt_ref {
			return obj;
		}
		if let Object::Stream(ref stream) = obj {
			let stream_type = stream.dict.get_name("Type");
			if stream_type == Some("XRef") {
				return obj;
			}
			if stream_type == Some("Metadata") && !sec.encrypt_metadata() {
				return obj;
			}
		}
		decrypt_object_strings(obj, sec, obj_ref)
	}

	/// Returns stream bytes decrypted for `obj_ref` when applicable, or borrowed
	/// raw bytes otherwise.
	fn prepare_stream_bytes<'a>(
		&self,
		stream: &'a Stream,
		obj_ref: Option<ObjRef>,
	) -> Cow<'a, [u8]> {
		let raw = stream.raw_bytes();
		let (Some(sec), Some(r)) = (&self.security, obj_ref) else {
			return Cow::Borrowed(raw);
		};
		if !sec.is_encrypted() || Some(r) == self.encrypt_ref {
			return Cow::Borrowed(raw);
		}
		let stream_type = stream.dict.get_name("Type");
		if stream_type == Some("XRef") || (stream_type == Some("Metadata") && !sec.encrypt_metadata())
		{
			return Cow::Borrowed(raw);
		}
		if self.has_identity_crypt_filter(&stream.dict) {
			return Cow::Borrowed(raw);
		}
		Cow::Owned(sec.decrypt_stream(r, raw))
	}

	/// Returns `true` if `dict` specifies `/Filter /Crypt` with `/Name
	/// /Identity` (unencrypted).
	fn has_identity_crypt_filter(&self, dict: &Dict) -> bool {
		let Some(filter_obj) = dict.get("Filter") else {
			return false;
		};
		let resolved = self.resolve_owned(filter_obj);
		let is_crypt = match &resolved {
			Object::Name(n) => n.as_ref() == "Crypt",
			Object::Array(arr) => arr
				.first()
				.is_some_and(|f| self.resolve_owned(f).as_name() == Some("Crypt")),
			_ => false,
		};
		if !is_crypt {
			return false;
		}
		let parms = dict.get("DecodeParms").map(|o| self.resolve_owned(o));
		let first_parm = match parms {
			Some(Object::Dict(d)) => Some(d),
			Some(Object::Array(arr)) => arr
				.first()
				.and_then(|o| self.resolve_owned(o).as_dict().cloned()),
			_ => None,
		};
		match first_parm.and_then(|d| d.get_name("Name").map(str::to_string)) {
			None => true,
			Some(name) => name == "Identity",
		}
	}

	/// Runs the brute-force object scanner at most once to recover corrupt or
	/// missing xref entries.
	fn ensure_bruteforce_indexed(&self) {
		if self.bruteforce_done.swap(true, Ordering::AcqRel) {
			return;
		}
		let mut entries = self.entries.write();
		let mut dummy_trailer = Dict::new();
		index_objects(&self.data, self.header_offset, &mut entries, &mut dummy_trailer, false);
	}
}

/// Recursively decrypts all [`Object::String`] values inside `obj` (leaving
/// stream payloads intact).
fn decrypt_object_strings(obj: Object, sec: &SecurityHandler, obj_ref: ObjRef) -> Object {
	match obj {
		Object::String(bytes) => Object::String(sec.decrypt_string(obj_ref, &bytes)),
		Object::Array(items) => Object::Array(
			items
				.into_iter()
				.map(|item| decrypt_object_strings(item, sec, obj_ref))
				.collect(),
		),
		Object::Dict(dict) => Object::Dict(decrypt_dict_strings(&dict, sec, obj_ref)),
		Object::Stream(stream) => {
			let dict = decrypt_dict_strings(&stream.dict, sec, obj_ref);
			Object::Stream(Stream { dict, ..stream })
		},
		other => other,
	}
}

/// Decrypts all string values inside a dictionary.
fn decrypt_dict_strings(dict: &Dict, sec: &SecurityHandler, obj_ref: ObjRef) -> Dict {
	let mut out = Dict::with_capacity(dict.len());
	for (k, v) in dict.iter() {
		out.insert(k, decrypt_object_strings(v.clone(), sec, obj_ref));
	}
	out
}

/// Finds `%PDF-X.Y` within the first 1024 bytes and returns `(header_offset,
/// version)`.
fn parse_header(data: &[u8]) -> Result<(usize, String)> {
	let search_len = data.len().min(1024);
	let prefix = &data[..search_len];
	let needle = b"%PDF-";

	let offset = prefix
		.windows(needle.len())
		.position(|w| w == needle)
		.ok_or_else(|| PdfError::InvalidPdf("missing %PDF- header".to_string()))?;

	let ver_start = offset + needle.len();
	let mut ver_end = ver_start;
	while ver_end < data.len() && ver_end < ver_start + 16 {
		let b = data[ver_end];
		if b.is_ascii_digit() || b == b'.' {
			ver_end += 1;
		} else {
			break;
		}
	}

	let version = if ver_end > ver_start {
		String::from_utf8_lossy(&data[ver_start..ver_end]).into_owned()
	} else {
		"1.4".to_string()
	};

	Ok((offset, version))
}

/// Scans backward from the end of the file for `startxref <offset>`.
fn find_startxref(data: &[u8]) -> Option<usize> {
	let needle = b"startxref";
	if data.len() < needle.len() {
		return None;
	}
	let search_start = data.len().saturating_sub(65_536);
	let window = &data[search_start..];

	for i in (0..=window.len() - needle.len()).rev() {
		if &window[i..i + needle.len()] != needle {
			continue;
		}
		let abs = search_start + i;
		let before_ok = abs == 0 || is_whitespace(data[abs - 1]) || is_delimiter(data[abs - 1]);
		let after = abs + needle.len();
		let after_ok = after < data.len() && is_whitespace(data[after]);
		if !before_ok || !after_ok {
			continue;
		}
		let mut lexer = Lexer::new(data, after);
		if let Some(Token::Int(off)) = lexer.next_token()
			&& off >= 0
		{
			return Some(off as usize);
		}
	}
	None
}

/// Parses a chain of xref tables and/or xref streams following `/XRefStm` and
/// `/Prev` links.
fn parse_xref_chain(
	data: &Arc<[u8]>,
	header_offset: usize,
	start_offset: usize,
	entries: &mut HashMap<u32, XRefEntry>,
	trailer: &mut Dict,
	visited: &mut HashSet<usize>,
) -> Result<()> {
	let mut next_offset = Some(start_offset);

	while let Some(offset) = next_offset {
		if offset >= data.len() || !visited.insert(offset) {
			break;
		}

		let mut lexer = Lexer::new(data, offset);
		lexer.skip_whitespace_and_comments();
		let section_pos = lexer.pos();

		let section_trailer = if matches!(lexer.next_token(), Some(Token::Keyword(ref kw)) if kw == "xref")
		{
			let t = parse_xref_table(data, header_offset, lexer.pos(), entries)?;
			// Hybrid-reference PDF: also read the companion `/XRefStm` stream if
			// present.
			if let Some(stm_off) = t.get_i64("XRefStm")
				&& stm_off >= 0
			{
				let adj = (stm_off as usize).saturating_add(header_offset);
				if adj < data.len() && visited.insert(adj) {
					let _ = parse_xref_stream(data, header_offset, adj, entries);
				}
			}
			t
		} else {
			parse_xref_stream(data, header_offset, section_pos, entries)?
		};

		// Merge keys from older trailers only when absent from newer trailers.
		for (k, v) in section_trailer.iter() {
			if !trailer.contains_key(k) {
				trailer.insert(k, v.clone());
			}
		}

		next_offset = section_trailer.get_i64("Prev").and_then(|p| {
			if p >= 0 {
				let adj = (p as usize).saturating_add(header_offset);
				if adj < data.len() {
					Some(adj)
				} else {
					Some(p as usize)
				}
			} else {
				None
			}
		});
	}

	Ok(())
}

/// Parses a classic ASCII `xref` table (after the `xref` keyword) and its
/// trailing `trailer` dict.
fn parse_xref_table(
	data: &Arc<[u8]>,
	header_offset: usize,
	pos: usize,
	entries: &mut HashMap<u32, XRefEntry>,
) -> Result<Dict> {
	let mut lexer = Lexer::new(data, pos);

	loop {
		let before = lexer.pos();
		match lexer.next_token() {
			Some(Token::Keyword(kw)) if kw == "trailer" => break,
			Some(Token::Int(first_obj)) if first_obj >= 0 => {
				let Some(Token::Int(count)) = lexer.next_token() else {
					return Err(PdfError::CorruptXref("missing subsection count".to_string()));
				};
				if count < 0 {
					return Err(PdfError::CorruptXref("negative subsection count".to_string()));
				}
				let mut start_num = first_obj as u32;
				let count = count as usize;

				for i in 0..count {
					let Some(Token::Int(off)) = lexer.next_token() else {
						return Err(PdfError::CorruptXref("truncated xref entry offset".to_string()));
					};
					let Some(Token::Int(generation)) = lexer.next_token() else {
						return Err(PdfError::CorruptXref("truncated xref entry generation".to_string()));
					};
					let Some(Token::Keyword(flag)) = lexer.next_token() else {
						return Err(PdfError::CorruptXref("truncated xref entry flag".to_string()));
					};

					// Work around classic off-by-one generators that start at 1 with
					// `0 65535 f`.
					if i == 0 && start_num == 1 && off == 0 && generation == 65535 && flag == "f" {
						start_num = 0;
					}

					let obj_num = start_num.saturating_add(i as u32);
					let entry = if flag == "n" && off >= 0 {
						XRefEntry::Uncompressed {
							offset:     (off as usize).saturating_add(header_offset),
							generation: generation.clamp(0, i64::from(u16::MAX)) as u16,
						}
					} else {
						XRefEntry::Free
					};
					entries.entry(obj_num).or_insert(entry);
				}
			},
			_ => {
				lexer.set_pos(before);
				return Err(PdfError::CorruptXref(
					"unexpected token inside classic xref table".to_string(),
				));
			},
		}
	}

	let mut parser = Parser::new(data, lexer.pos());
	let Some(Object::Dict(trailer)) = parser.parse_object(data)? else {
		return Err(PdfError::CorruptXref("missing trailer dictionary after xref".to_string()));
	};
	Ok(trailer)
}

/// Parses a PDF 1.5+ cross-reference stream (`/Type /XRef`) at `offset`.
fn parse_xref_stream(
	data: &Arc<[u8]>,
	header_offset: usize,
	offset: usize,
	entries: &mut HashMap<u32, XRefEntry>,
) -> Result<Dict> {
	let mut parser = Parser::new(data, offset);
	let Some((_, Object::Stream(stream))) = parser.parse_indirect_object(data)? else {
		return Err(PdfError::CorruptXref(format!(
			"expected cross-reference stream object at offset {offset}"
		)));
	};
	if stream.dict.get_name("Type") != Some("XRef") {
		return Err(PdfError::CorruptXref(format!(
			"stream at offset {offset} does not have /Type /XRef"
		)));
	}

	let w_arr = stream
		.dict
		.get_array("W")
		.ok_or_else(|| PdfError::CorruptXref("missing /W array in XRef stream".to_string()))?;
	if w_arr.len() < 3 {
		return Err(PdfError::CorruptXref("/W array in XRef stream has fewer than 3 entries".into()));
	}
	// Each field is decoded into a u64. Validate before narrowing to usize.
	let width = |field: &Object| match field.as_i64() {
		Some(n @ 0..=8) => Ok(n as usize),
		_ => Err(PdfError::CorruptXref("invalid /W field width".into())),
	};
	let (w0, w1, w2) = (width(&w_arr[0])?, width(&w_arr[1])?, width(&w_arr[2])?);
	let entry_width = w0 + w1 + w2;
	if entry_width == 0 {
		return Err(PdfError::CorruptXref("zero-width /W entry in XRef stream".to_string()));
	}

	let size = stream.dict.get_i64("Size").unwrap_or(0).max(0) as u32;
	let index_pairs: Vec<(u32, usize)> = if let Some(idx_arr) = stream.dict.get_array("Index") {
		idx_arr
			.as_chunks::<2>()
			.0
			.iter()
			.filter_map(|pair| {
				let start = pair[0].as_i64()?;
				let count = pair[1].as_i64()?;
				if start >= 0 && count >= 0 {
					Some((start as u32, count as usize))
				} else {
					None
				}
			})
			.collect()
	} else {
		vec![(0, size as usize)]
	};

	let decoded = filter::decode_stream(stream.raw_bytes(), &stream.dict, &Clone::clone)?;
	let mut rows = decoded.chunks_exact(entry_width);

	for (start_num, count) in index_pairs {
		for (i, row) in rows.by_ref().take(count).enumerate() {
			let entry_type = if w0 == 0 { 1 } else { read_be_u64(&row[..w0]) };
			let f1 = read_be_u64(&row[w0..w0 + w1]);
			let f2 = read_be_u64(&row[w0 + w1..]);

			let obj_num = start_num.saturating_add(i as u32);
			let entry = match entry_type {
				0 => XRefEntry::Free,
				1 => XRefEntry::Uncompressed {
					offset:     (f1 as usize).saturating_add(header_offset),
					generation: f2.min(u64::from(u16::MAX)) as u16,
				},
				2 => XRefEntry::Compressed { obj_stm: f1 as u32, index: f2 as usize },
				_ => continue,
			};
			entries.entry(obj_num).or_insert(entry);
		}
	}

	Ok(stream.dict)
}

/// Reads a big-endian unsigned integer of `bytes.len()` bytes (up to 8).
fn read_be_u64(bytes: &[u8]) -> u64 {
	let mut acc = 0u64;
	for &b in bytes {
		acc = (acc << 8) | u64::from(b);
	}
	acc
}

/// Brute-force fallback scanner that indexes `N G obj` definitions and
/// `trailer` dictionaries directly from the file bytes when the xref table is
/// missing or corrupt.
fn index_objects(
	data: &Arc<[u8]>,
	header_offset: usize,
	entries: &mut HashMap<u32, XRefEntry>,
	trailer: &mut Dict,
	overwrite_existing: bool,
) {
	let len = data.len();
	let mut pos = header_offset;
	let mut catalog_ref: Option<ObjRef> = None;

	while pos < len {
		let at_boundary =
			pos == header_offset || is_whitespace(data[pos - 1]) || is_delimiter(data[pos - 1]);
		if at_boundary {
			if data[pos].is_ascii_digit()
				&& let Some((obj_ref, after_obj_kw)) = match_indirect_obj_header(data, pos)
			{
				let entry = XRefEntry::Uncompressed { offset: pos, generation: obj_ref.generation };
				if overwrite_existing {
					entries.insert(obj_ref.num, entry);
				} else {
					entries.entry(obj_ref.num).or_insert(entry);
				}

				// Inspect object dictionary for `/Type /Catalog` or `/Type /XRef`
				// when rebuilding trailer.
				if overwrite_existing && !trailer.contains_key("Root") {
					let mut p = Parser::new(data, pos);
					if let Ok(Some((_, obj))) = p.parse_indirect_object(data) {
						if let Some(d) = obj.as_dict() {
							if d.get_name("Type") == Some("Catalog") {
								catalog_ref = Some(obj_ref);
							} else if d.get_name("Type") == Some("XRef") {
								for (k, v) in d.iter() {
									trailer.insert(k, v.clone());
								}
							}
						}
						if p.pos() > pos {
							pos = p.pos();
							continue;
						}
					}
				}
				pos = after_obj_kw;
				continue;
			} else if overwrite_existing && data[pos..].starts_with(b"trailer") {
				let after = pos + b"trailer".len();
				if after < len && (is_whitespace(data[after]) || is_delimiter(data[after])) {
					let mut p = Parser::new(data, after);
					if let Ok(Some(Object::Dict(d))) = p.parse_object(data) {
						for (k, v) in d.iter() {
							trailer.insert(k, v.clone());
						}
						pos = p.pos();
						continue;
					}
				}
			}
		}
		pos += 1;
	}

	if !trailer.contains_key("Root")
		&& let Some(cat) = catalog_ref
	{
		trailer.insert("Root", Object::Reference(cat));
	}
}

/// Fast non-allocating check for `<num> <gen> obj` starting at `pos`.
fn match_indirect_obj_header(data: &[u8], pos: usize) -> Option<(ObjRef, usize)> {
	let len = data.len();
	let mut i = pos;

	// Read object number digits.
	let num_start = i;
	while i < len && data[i].is_ascii_digit() {
		i += 1;
	}
	if i == num_start || i - num_start > 10 || i >= len || !is_whitespace(data[i]) {
		return None;
	}
	let num = std::str::from_utf8(&data[num_start..i])
		.ok()?
		.parse::<u32>()
		.ok()?;

	while i < len && is_whitespace(data[i]) {
		i += 1;
	}

	// Read generation number digits.
	let gen_start = i;
	while i < len && data[i].is_ascii_digit() {
		i += 1;
	}
	if i == gen_start || i - gen_start > 5 || i >= len || !is_whitespace(data[i]) {
		return None;
	}
	let generation = std::str::from_utf8(&data[gen_start..i])
		.ok()?
		.parse::<u16>()
		.ok()?;

	while i < len && is_whitespace(data[i]) {
		i += 1;
	}

	if !data[i..].starts_with(b"obj") {
		return None;
	}
	let after = i + 3;
	if after < len && !is_whitespace(data[after]) && !is_delimiter(data[after]) {
		return None;
	}

	Some((ObjRef::new(num, generation), after))
}

/// Formats raw bytes as lowercase hexadecimal.
fn bytes_to_hex(bytes: &[u8]) -> String {
	let mut s = String::with_capacity(bytes.len() * 2);
	for b in bytes {
		let _ = write!(s, "{b:02x}");
	}
	s
}

#[cfg(test)]
mod tests {
	use super::*;

	const _: fn() = || {
		fn assert_send_sync<T: Send + Sync>() {}
		assert_send_sync::<XRef>();
	};

	fn build_minimal_pdf() -> Vec<u8> {
		let mut out = Vec::new();
		out.extend_from_slice(b"%PDF-1.7\n");

		let off1 = out.len();
		out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

		let off2 = out.len();
		out.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");

		let content = miniz_oxide::deflate::compress_to_vec_zlib(b"BT (Hello) Tj ET", 6);
		let off3 = out.len();
		let header3 =
			format!("3 0 obj\n<< /Filter /FlateDecode /Length {} >>\nstream\n", content.len());
		out.extend_from_slice(header3.as_bytes());
		out.extend_from_slice(&content);
		out.extend_from_slice(b"\nendstream\nendobj\n");

		let xref_off = out.len();
		let xref_sec = format!(
			"xref\n0 4\n0000000000 65535 f \n{off1:010} 00000 n \n{off2:010} 00000 n \n{off3:010} \
			 00000 n \ntrailer\n<< /Size 4 /Root 1 0 R /ID [<deadbeef> <cafebabe>] \
			 >>\nstartxref\n{xref_off}\n%%EOF\n"
		);
		out.extend_from_slice(xref_sec.as_bytes());
		out
	}

	#[test]
	fn parse_classic_xref_and_decode_stream() {
		let pdf = Arc::from(build_minimal_pdf());
		let xref = XRef::parse(pdf, "").unwrap();
		assert_eq!(xref.version(), "1.7");
		assert!(!xref.is_encrypted());
		assert!(xref.permissions().can_print());
		assert_eq!(xref.file_ids(), [Some("deadbeef".to_string()), Some("cafebabe".to_string())]);

		let root = xref
			.resolve_dict(xref.trailer().get("Root").unwrap())
			.unwrap()
			.unwrap();
		assert_eq!(root.get_name("Type"), Some("Catalog"));

		let stm_obj = xref.get_object(ObjRef::new(3, 0)).unwrap();
		let stm = stm_obj.as_stream().unwrap();
		let decoded = xref
			.resolve_stream_bytes(stm, Some(ObjRef::new(3, 0)))
			.unwrap();
		assert_eq!(decoded, b"BT (Hello) Tj ET");
	}

	#[test]
	fn xref_field_widths_must_fit_the_decoder() {
		for widths in ["9 1 0", "1 -1 0", "1 2 9223372036854775807"] {
			let raw = format!(
				"1 0 obj\n<< /Type /XRef /Size 1 /W [{widths}] /Length 1 \
				 >>\nstream\nx\nendstream\nendobj"
			);
			let result =
				parse_xref_stream(&Arc::from(raw.into_bytes()), 0, 0, &mut HashMap::default());
			assert!(matches!(result, Err(PdfError::CorruptXref(_))), "{widths}");
		}
	}

	#[test]
	fn parse_xref_stream_and_objstm() {
		for count in [2, i64::MAX] {
			check_object_stream(count);
		}
	}

	fn check_object_stream(count: i64) {
		let mut out = Vec::new();
		out.extend_from_slice(b"%PDF-1.5\n");

		// Object 1 (ObjStm) containing object 2 (Catalog) and object 3 (string).
		let objstm_payload = b"2 0 3 33 << /Type /Catalog /Note 3 0 R >> (Compressed)";
		let objstm_compressed = miniz_oxide::deflate::compress_to_vec_zlib(objstm_payload, 6);
		let off1 = out.len();
		let h1 = format!(
			"1 0 obj\n<< /Type /ObjStm /N {count} /First 9 /Filter /FlateDecode /Length {} \
			 >>\nstream\n",
			objstm_compressed.len()
		);
		out.extend_from_slice(h1.as_bytes());
		out.extend_from_slice(&objstm_compressed);
		out.extend_from_slice(b"\nendstream\nendobj\n");

		// Object 4 (XRef stream): /W [1 2 1] for objects 0..=4.
		let off4 = out.len();
		let mut xref_data = Vec::new();
		// obj 0: free
		xref_data.extend_from_slice(&[0, 0, 0, 0]);
		// obj 1: uncompressed at off1
		xref_data.push(1);
		xref_data.extend_from_slice(&(off1 as u16).to_be_bytes());
		xref_data.push(0);
		// obj 2: compressed in objstm 1, index 0
		xref_data.extend_from_slice(&[2, 0, 1, 0]);
		// obj 3: compressed in objstm 1, index 1
		xref_data.extend_from_slice(&[2, 0, 1, 1]);
		// obj 4: uncompressed at off4
		xref_data.push(1);
		xref_data.extend_from_slice(&(off4 as u16).to_be_bytes());
		xref_data.push(0);

		let h4 = format!(
			"4 0 obj\n<< /Type /XRef /Size 5 /W [1 2 1] /Root 2 0 R /Length {} >>\nstream\n",
			xref_data.len()
		);
		out.extend_from_slice(h4.as_bytes());
		out.extend_from_slice(&xref_data);
		out.extend_from_slice(b"\nendstream\nendobj\n");
		out.extend_from_slice(format!("startxref\n{off4}\n%%EOF\n").as_bytes());

		let xref = XRef::parse(Arc::from(out), "").unwrap();
		let root = xref
			.resolve_dict(xref.trailer().get("Root").unwrap())
			.unwrap()
			.unwrap();
		assert_eq!(root.get_name("Type"), Some("Catalog"));
		let note = xref.resolve(root.get("Note").unwrap()).unwrap();
		assert_eq!(note.as_bytes(), Some(b"Compressed".as_slice()));
	}

	#[test]
	fn fallback_bruteforce_recovers_missing_startxref() {
		let corrupt = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog /Title (Recovered) >>\nendobj\n%%EOF\n";
		let xref = XRef::parse(Arc::from(corrupt.as_slice()), "").unwrap();
		let root = xref
			.resolve_dict(xref.trailer().get("Root").unwrap())
			.unwrap()
			.unwrap();
		assert_eq!(root.get_bytes("Title"), Some(b"Recovered".as_slice()));
	}
}
