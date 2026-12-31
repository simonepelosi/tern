//! Instant Tier-0 pure-Rust binary sniffing and static metadata/strings/hex
//! analysis.
//!
//! Runs in a few milliseconds without external crates or backend processes so
//! Tern can render segments, functions, imports, exports, strings, a navigation
//! band, and raw linear rows immediately while IDA Pro, Ghidra, or Binary Ninja
//! boots in the background.
//!
//! Every parser operates on untrusted byte slices with bounds-checked reads,
//! checked arithmetic, and explicit iteration caps so truncated or malformed
//! inputs never panic or spin.

use std::{fmt::Write as _, path::Path};

use stencil_hash::HashMap;

use crate::{
	error::{DisasmError, Result},
	types::{
		BackendCapabilities, BackendId, BinaryCounts, BinaryMeta, DisasmLine, EvalExprResult,
		ExportInfo, FatSelection, FindNextKind, FunctionInfo, ImportInfo, LinearMetrics,
		LinearRowKind, LinearSegmentSpan, LinearSlice, ListSort, MachOSlice, NameInfo, NavBand,
		NavBandBucket, NavBandKind, PagedList, SegmentInfo, StringInfo, Token, TokenKind,
	},
};

/// Maximum leading bytes needed to sniff executable headers (full 64-byte DOS
/// header).
const DOS_HEADER_SIZE: usize = 64;
/// Maximum `nfat_arch` accepted for a universal Mach-O (Java `.class` carries
/// version `>= 45`).
const MAX_FAT_ARCHS: u32 = 30;
/// Maximum ELF program headers scanned.
const MAX_ELF_PHDRS: usize = 1024;
/// Maximum ELF section headers scanned.
const MAX_ELF_SECTIONS: usize = 4096;
/// Maximum ELF or Mach-O symbols scanned.
const MAX_SYMBOLS: usize = 131_072;
/// Maximum Mach-O load commands scanned.
const MAX_MACHO_CMDS: usize = 4096;
/// Maximum Mach-O sections per segment scanned.
const MAX_MACHO_SECTS: usize = 1024;
/// Maximum PE/COFF sections scanned.
const MAX_PE_SECTIONS: usize = 256;
/// Maximum PE import DLL descriptors scanned.
const MAX_PE_IMPORT_DLLS: usize = 512;
/// Maximum PE import thunks scanned per DLL.
const MAX_PE_THUNKS_PER_DLL: usize = 4096;
/// Maximum PE export entries scanned.
const MAX_PE_EXPORTS: usize = 65_536;
/// Maximum WebAssembly sections scanned.
const MAX_WASM_SECTIONS: usize = 4096;
/// Maximum WebAssembly import/export entries decoded.
const MAX_WASM_ENTRIES: usize = 16_384;
/// Maximum printable ASCII strings extracted during static fallback.
const MAX_STRINGS: usize = 10_000;
/// Minimum ASCII string run length.
const MIN_STRING_LEN: usize = 4;
/// Maximum characters kept per extracted string preview.
const MAX_STRING_PREVIEW: usize = 256;
/// Maximum C-string bytes read from string tables.
const MAX_CSTR_LEN: usize = 512;
/// Bytes per row in the Tier-0 linear view.
const BYTES_PER_ROW: u64 = 16;
/// Default Navigation Band bucket count.
const NAV_BAND_BUCKETS: usize = 512;

/// Byte order of a binary header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Endian {
	Little,
	Big,
}

impl Endian {
	const fn label(self) -> &'static str {
		match self {
			Self::Little => "little",
			Self::Big => "big",
		}
	}
}

/// Complete Tier-0 static analysis snapshot produced before a disassembler
/// worker is ready.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StaticSnapshot {
	/// High-level binary metadata and item counts.
	pub meta:           BinaryMeta,
	/// Precomputed horizontal navigation band.
	pub nav_band:       NavBand,
	/// Discovered segments / sections.
	pub segments:       Vec<SegmentInfo>,
	/// Discovered function symbols.
	pub functions:      Vec<FunctionInfo>,
	/// Extracted printable ASCII strings.
	pub strings:        Vec<StringInfo>,
	/// Discovered imported symbols.
	pub imports:        Vec<ImportInfo>,
	/// Discovered exported symbols / entry points.
	pub exports:        Vec<ExportInfo>,
	/// Virtual row mapping for [`static_linear_slice`].
	pub linear_metrics: LinearMetrics,
	/// Total byte length of the analyzed file.
	pub bytes_len:      u64,
}

/// Returns `true` when `head` begins with a recognized executable header.
///
/// Recognizes ELF, thin Mach-O, fat Mach-O (`1..=30` slices), PE (`MZ` with
/// valid `e_lfanew >= 64`, plus `PE\0\0` when the offset falls within `head`),
/// and WebAssembly (`\0asm\x01\0\0\0`).
pub fn is_executable_header(head: &[u8]) -> bool {
	if is_elf_magic(head) || is_thin_macho_magic(head) || is_wasm_magic(head) {
		return true;
	}
	if is_fat_macho_magic(head) {
		return true;
	}
	is_pe_header(head)
}

/// Returns `true` when `path` / `head` names a supported executable, COFF
/// object (`.o`/`.obj`), or disassembler database (`.i64`/`.idb`/`.bndb`).
pub fn is_supported_binary(path: &Path, head: &[u8]) -> bool {
	if BackendId::database_owner(path).is_some() || is_executable_header(head) {
		return true;
	}
	has_coff_extension(path) && is_coff_object(head)
}

/// Analyze a binary file on disk using the fast pure-Rust Tier-0 parser.
pub fn analyze_static(path: &Path, slice_arch: Option<&str>) -> Result<StaticSnapshot> {
	let module = path
		.file_name()
		.and_then(|n| n.to_str())
		.unwrap_or("binary")
		.to_owned();

	if let Some(owner) = BackendId::database_owner(path) {
		let bytes_len = std::fs::metadata(path).map_or(0, |m| m.len());
		let meta = BinaryMeta {
			backend: None,
			backend_label: String::from("Static"),
			module,
			format: format!("{} Database", owner.label()),
			arch: String::from("unknown"),
			bitness: 64,
			endian: String::from("little"),
			db_path: Some(path.display().to_string()),
			capabilities: BackendCapabilities::default(),
			..BinaryMeta::default()
		};
		return Ok(StaticSnapshot { meta, bytes_len, ..StaticSnapshot::default() });
	}

	let bytes = std::fs::read(path)?;
	analyze_static_bytes(&module, path, &bytes, slice_arch)
}

/// Analyze an in-memory binary buffer using the fast pure-Rust Tier-0 parser.
pub fn analyze_static_bytes(
	module: &str,
	path: &Path,
	bytes: &[u8],
	slice_arch: Option<&str>,
) -> Result<StaticSnapshot> {
	let mut snap = if is_elf_magic(bytes) {
		parse_elf(module, bytes)?
	} else if is_fat_macho_magic(bytes) {
		parse_fat_macho(module, bytes, slice_arch)?
	} else if is_thin_macho_magic(bytes) {
		parse_thin_macho(module, bytes, 0, None)?
	} else if is_pe_header(bytes) {
		parse_pe(module, bytes)?
	} else if is_wasm_magic(bytes) {
		parse_wasm(module, bytes)
	} else if has_coff_extension(path) && is_coff_object(bytes) {
		parse_coff(module, bytes)?
	} else {
		return Err(DisasmError::UnsupportedFormat(path.to_path_buf()));
	};

	snap.bytes_len = bytes.len() as u64;
	finalize_snapshot(&mut snap, bytes);
	Ok(snap)
}

/// Format a window of raw linear rows from a [`StaticSnapshot`] and the backing
/// file bytes so infinite-scroll linear disassembly works before a backend
/// worker finishes booting.
pub fn static_linear_slice(
	snap: &StaticSnapshot,
	bytes: &[u8],
	start_row: u64,
	count: usize,
) -> LinearSlice {
	let total_rows = snap.linear_metrics.total_rows;
	if count == 0 || start_row >= total_rows || snap.linear_metrics.segments.is_empty() {
		return LinearSlice { start_row, total_rows, rows: Vec::new() };
	}

	let segs = &snap.linear_metrics.segments;
	let mut rows = Vec::with_capacity(count.min((total_rows - start_row) as usize));
	let mut cur_row = start_row;
	let end_row = start_row.saturating_add(count as u64).min(total_rows);

	// Locate first segment span containing `cur_row`.
	let mut seg_idx = segs.partition_point(|s| s.start_row.saturating_add(s.row_count) <= cur_row);

	while cur_row < end_row && seg_idx < segs.len() {
		let span = &segs[seg_idx];
		let span_end = span.start_row.saturating_add(span.row_count);
		if cur_row < span.start_row {
			cur_row = span.start_row;
		}
		if cur_row >= span_end {
			seg_idx += 1;
			continue;
		}

		let seg_info = snap.segments.get(seg_idx);
		let rel_row = cur_row - span.start_row;
		if rel_row == 0 {
			let perm = seg_info.map_or("r--", |s| s.perm.as_str());
			let header_text = format!(
				"; === {}  0x{:x}..0x{:x}  ({}) ===",
				span.name, span.start_ea, span.end_ea, perm
			);
			rows.push(DisasmLine {
				row_idx: cur_row,
				ea: span.start_ea,
				seg: span.name.clone(),
				kind: LinearRowKind::SegmentHeader,
				tokens: vec![Token {
					text: header_text,
					kind: TokenKind::Directive,
					..Token::default()
				}],
				..DisasmLine::default()
			});
		} else {
			let data_row = rel_row - 1;
			let byte_off = data_row.saturating_mul(BYTES_PER_ROW);
			let ea = span.start_ea.saturating_add(byte_off);
			let rem = span.end_ea.saturating_sub(ea).min(BYTES_PER_ROW);
			let row_len = rem as usize;

			let slice = seg_info
				.and_then(|s| s.file_offset)
				.and_then(|fo| fo.checked_add(byte_off))
				.and_then(|abs_off| {
					let start = usize::try_from(abs_off).ok()?;
					let end = start.checked_add(row_len)?;
					bytes.get(start..end)
				});

			let (hex_str, tokens, comment) = match slice {
				Some(chunk) if !chunk.is_empty() => format_data_row(chunk),
				_ => (
					String::new(),
					vec![
						Token {
							text: String::from("db"),
							kind: TokenKind::Directive,
							..Token::default()
						},
						Token {
							text: format!(" {row_len} dup(?)"),
							kind: TokenKind::Immediate,
							..Token::default()
						},
					],
					Some(String::from("uninitialized")),
				),
			};

			rows.push(DisasmLine {
				row_idx: cur_row,
				ea,
				seg: span.name.clone(),
				kind: LinearRowKind::Data,
				bytes: hex_str,
				size: row_len as u32,
				tokens,
				comment,
				..DisasmLine::default()
			});
		}

		cur_row += 1;
		if cur_row >= span_end {
			seg_idx += 1;
		}
	}

	LinearSlice { start_row, total_rows, rows }
}

/// Format a raw byte chunk into lowercase hex, tokenized `db` operands, and an
/// ASCII preview.
fn format_data_row(chunk: &[u8]) -> (String, Vec<Token>, Option<String>) {
	let mut hex_col = String::with_capacity(chunk.len() * 3);
	let mut operands = String::with_capacity(chunk.len() * 4);
	let mut ascii = String::with_capacity(chunk.len());

	for (i, &b) in chunk.iter().enumerate() {
		if i > 0 {
			hex_col.push(' ');
			operands.push_str(", ");
		}
		let _ = write!(hex_col, "{b:02x}");
		let _ = write!(operands, "{b:02x}h");
		if (0x20..=0x7e).contains(&b) {
			ascii.push(char::from(b));
		} else {
			ascii.push('.');
		}
	}

	let tokens = vec![
		Token { text: String::from("db"), kind: TokenKind::Directive, ..Token::default() },
		Token { text: String::from(" "), kind: TokenKind::Plain, ..Token::default() },
		Token { text: operands, kind: TokenKind::Immediate, ..Token::default() },
	];
	(hex_col, tokens, Some(ascii))
}

// ---------------------------------------------------------------------------
// Tier-0 static fallback helpers (names, find_next, expression calculator)
// ---------------------------------------------------------------------------

/// Collect and deduplicate named symbols (functions, exports, imports) from a
/// [`StaticSnapshot`].
fn collect_static_names(snap: &StaticSnapshot) -> Vec<NameInfo> {
	let mut index_by_key: HashMap<(u64, String), usize> = HashMap::default();
	let mut names = Vec::with_capacity(
		snap
			.functions
			.len()
			.saturating_add(snap.exports.len())
			.saturating_add(snap.imports.len()),
	);

	for f in &snap.functions {
		let key = (f.ea, f.name.clone());
		if let std::collections::hash_map::Entry::Vacant(e) = index_by_key.entry(key) {
			e.insert(names.len());
			names.push(NameInfo {
				ea:        f.ea,
				name:      f.name.clone(),
				demangled: f.demangled.clone(),
				seg:       f.seg.clone(),
				kind:      String::from("func"),
				is_user:   false,
				is_public: false,
			});
		}
	}

	for e in &snap.exports {
		let key = (e.ea, e.name.clone());
		if let Some(&idx) = index_by_key.get(&key) {
			names[idx].is_public = true;
		} else {
			index_by_key.insert(key, names.len());
			names.push(NameInfo {
				ea:        e.ea,
				name:      e.name.clone(),
				demangled: None,
				seg:       segment_name_for_ea(&snap.segments, e.ea),
				kind:      String::from("export"),
				is_user:   false,
				is_public: true,
			});
		}
	}

	for imp in &snap.imports {
		let key = (imp.ea, imp.name.clone());
		if let std::collections::hash_map::Entry::Vacant(e) = index_by_key.entry(key) {
			e.insert(names.len());
			names.push(NameInfo {
				ea:        imp.ea,
				name:      imp.name.clone(),
				demangled: None,
				seg:       segment_name_for_ea(&snap.segments, imp.ea),
				kind:      String::from("import"),
				is_user:   false,
				is_public: false,
			});
		}
	}

	names
}

/// Paginated, filterable Names table built from Tier-0 static symbols
/// (functions, exports, imports).
pub fn static_list_names(
	snap: &StaticSnapshot,
	offset: u64,
	limit: u32,
	filter: Option<&str>,
	sort: ListSort,
) -> PagedList<NameInfo> {
	let mut names = collect_static_names(snap);

	if let Some(q) = filter.map(str::trim).filter(|q| !q.is_empty()) {
		let needle = q.to_ascii_lowercase();
		names.retain(|n| {
			n.name.to_ascii_lowercase().contains(&needle)
				|| n
					.demangled
					.as_deref()
					.is_some_and(|d| d.to_ascii_lowercase().contains(&needle))
				|| n.seg.to_ascii_lowercase().contains(&needle)
				|| n.kind.to_ascii_lowercase().contains(&needle)
				|| format!("0x{:x}", n.ea).contains(&needle)
		});
	}

	match sort {
		ListSort::Name => {
			names.sort_by(|a, b| {
				a.name
					.to_ascii_lowercase()
					.cmp(&b.name.to_ascii_lowercase())
					.then_with(|| a.ea.cmp(&b.ea))
			});
		},
		ListSort::Address | ListSort::SizeDesc | ListSort::XrefsDesc => {
			names.sort_by(|a, b| a.ea.cmp(&b.ea).then_with(|| a.name.cmp(&b.name)));
		},
	}

	let total = names.len() as u64;
	let start = usize::try_from(offset)
		.unwrap_or(usize::MAX)
		.min(names.len());
	let end = start.saturating_add(limit as usize).min(names.len());
	let items = names[start..end].to_vec();
	PagedList { total, offset, items }
}

/// Tier-0 static scan implementing `find_next` over segments, functions,
/// strings, imports, and exports.
///
/// Always advances strictly past `ea` (`> ea` when `!backward`, `< ea` when
/// `backward`).
pub fn static_find_next(
	snap: &StaticSnapshot,
	ea: u64,
	kind: FindNextKind,
	backward: bool,
) -> Option<u64> {
	let mut candidates: Vec<u64> = Vec::new();
	match kind {
		FindNextKind::Code => {
			candidates.extend(snap.functions.iter().map(|f| f.ea));
			candidates.extend(
				snap
					.segments
					.iter()
					.filter(|s| s.class == "CODE" || s.perm.contains('x'))
					.map(|s| s.start_ea),
			);
		},
		FindNextKind::Data => {
			candidates.extend(snap.strings.iter().map(|s| s.ea));
			candidates.extend(
				snap
					.segments
					.iter()
					.filter(|s| s.class == "DATA" || s.class == "CONST")
					.map(|s| s.start_ea),
			);
		},
		FindNextKind::Explored => {
			candidates.extend(snap.functions.iter().map(|f| f.ea));
			candidates.extend(snap.strings.iter().map(|s| s.ea));
			candidates.extend(snap.exports.iter().map(|e| e.ea));
			candidates.extend(snap.imports.iter().filter(|i| i.ea != 0).map(|i| i.ea));
		},
		FindNextKind::Unexplored => {
			candidates.extend(
				snap
					.segments
					.iter()
					.filter(|s| s.class == "BSS" || s.file_offset.is_none())
					.map(|s| s.start_ea),
			);
			// Also consider ends of known functions that fall inside a segment.
			for f in &snap.functions {
				if f.end_ea > f.ea
					&& snap
						.segments
						.iter()
						.any(|s| (s.start_ea..s.end_ea).contains(&f.end_ea))
					&& snap
						.functions
						.binary_search_by_key(&f.end_ea, |g| g.ea)
						.is_err()
				{
					candidates.push(f.end_ea);
				}
			}
		},
		FindNextKind::NotFunction => {
			for seg in &snap.segments {
				if (seg.class == "CODE" || seg.perm.contains('x'))
					&& snap
						.functions
						.binary_search_by_key(&seg.start_ea, |f| f.ea)
						.is_err()
				{
					candidates.push(seg.start_ea);
				}
			}
		},
		FindNextKind::Error | FindNextKind::Suspicious => return None,
	}

	candidates.sort_unstable();
	candidates.dedup();

	if backward {
		let idx = candidates.partition_point(|&c| c < ea);
		idx.checked_sub(1).map(|i| candidates[i])
	} else {
		let idx = candidates.partition_point(|&c| c <= ea);
		candidates.get(idx).copied()
	}
}

/// Evaluate a 64-bit integer/address/symbol expression in Tier-0 static mode
/// (`?` calculator).
///
/// Supports decimal, `0x`/`...h` hex, `0b` binary, `0o` octal, character
/// literals (`'A'`, `'ABCD'`), unary `+`/`-`/`~`/`!`, binary
/// `*`/`/`/`%`/`+`/`-`/`<<`/`>>`/`&`/`^`/`|`, parentheses, `$`/`.`/`here`
/// (resolved to `current_ea`), `min_ea`/`max_ea`/`base`/`imagebase`/`entry`,
/// and symbol lookup across static functions, exports, imports, and segments.
pub fn static_eval_expr(
	snap: &StaticSnapshot,
	expr: &str,
	current_ea: Option<u64>,
) -> EvalExprResult {
	let trimmed = expr.trim();
	if trimmed.is_empty() {
		return eval_error(expr, "empty expression");
	}
	let mut parser = ExprParser::new(trimmed, snap, current_ea);
	match parser.parse_expr() {
		Ok(val) => {
			parser.skip_ws();
			if parser.pos < parser.bytes.len() {
				return eval_error(expr, format!("unexpected trailing input at offset {}", parser.pos));
			}
			format_eval_ok(expr, snap, val)
		},
		Err(msg) => eval_error(expr, msg),
	}
}

fn eval_error(expr: &str, msg: impl Into<String>) -> EvalExprResult {
	EvalExprResult {
		expr: expr.to_owned(),
		ok: false,
		error: Some(msg.into()),
		..EvalExprResult::default()
	}
}

fn format_eval_ok(expr: &str, snap: &StaticSnapshot, val: u64) -> EvalExprResult {
	let ascii = format_u64_ascii(val);
	let symbol = resolve_ea_symbol(snap, val);
	EvalExprResult {
		expr: expr.to_owned(),
		ok: true,
		value: Some(val),
		signed: Some(val as i64),
		hex: format!("0x{val:x}"),
		dec: val.to_string(),
		bin: format!("0b{val:b}"),
		oct: format!("0o{val:o}"),
		ascii,
		symbol,
		error: None,
	}
}

fn format_u64_ascii(val: u64) -> String {
	if val == 0 {
		return String::new();
	}
	let bytes = val.to_le_bytes();
	let len = bytes
		.iter()
		.rposition(|&b| b != 0)
		.map_or(0, |last| last + 1);
	let mut out = String::with_capacity(len);
	for &b in &bytes[..len] {
		if (0x20..=0x7e).contains(&b) {
			out.push(char::from(b));
		} else {
			out.push('.');
		}
	}
	out
}

fn resolve_ea_symbol(snap: &StaticSnapshot, ea: u64) -> Option<String> {
	if let Ok(idx) = snap.functions.binary_search_by_key(&ea, |f| f.ea) {
		return Some(snap.functions[idx].name.clone());
	}
	if let Some(exp) = snap.exports.iter().find(|e| e.ea == ea) {
		return Some(exp.name.clone());
	}
	if ea != 0
		&& let Some(imp) = snap.imports.iter().find(|i| i.ea == ea)
	{
		return Some(imp.name.clone());
	}
	// Check if `ea` falls inside a function body (`func+0xoff`).
	let idx = snap.functions.partition_point(|f| f.ea <= ea);
	if let Some(prev) = idx.checked_sub(1).and_then(|i| snap.functions.get(i))
		&& ea > prev.ea
		&& prev.end_ea > prev.ea
		&& ea < prev.end_ea
	{
		return Some(format!("{}+0x{:x}", prev.name, ea - prev.ea));
	}
	if let Some(seg) = snap.segments.iter().find(|s| s.start_ea == ea) {
		return Some(seg.name.clone());
	}
	None
}

struct ExprParser<'a> {
	src:        &'a str,
	bytes:      &'a [u8],
	pos:        usize,
	snap:       &'a StaticSnapshot,
	current_ea: Option<u64>,
	depth:      u32,
}

impl<'a> ExprParser<'a> {
	const MAX_DEPTH: u32 = 64;

	const fn new(src: &'a str, snap: &'a StaticSnapshot, current_ea: Option<u64>) -> Self {
		Self { src, bytes: src.as_bytes(), pos: 0, snap, current_ea, depth: 0 }
	}

	fn skip_ws(&mut self) {
		while let Some(&b) = self.bytes.get(self.pos) {
			if b.is_ascii_whitespace() {
				self.pos += 1;
			} else {
				break;
			}
		}
	}

	fn peek(&self) -> Option<u8> {
		self.bytes.get(self.pos).copied()
	}

	fn parse_expr(&mut self) -> std::result::Result<u64, String> {
		self.depth += 1;
		if self.depth > Self::MAX_DEPTH {
			return Err(String::from("expression nesting too deep"));
		}
		let res = self.parse_bitor();
		self.depth -= 1;
		res
	}

	fn parse_bitor(&mut self) -> std::result::Result<u64, String> {
		let mut lhs = self.parse_bitxor()?;
		loop {
			self.skip_ws();
			if self.peek() == Some(b'|') && self.bytes.get(self.pos + 1) != Some(&b'|') {
				self.pos += 1;
				lhs |= self.parse_bitxor()?;
			} else {
				break;
			}
		}
		Ok(lhs)
	}

	fn parse_bitxor(&mut self) -> std::result::Result<u64, String> {
		let mut lhs = self.parse_bitand()?;
		loop {
			self.skip_ws();
			if self.peek() == Some(b'^') {
				self.pos += 1;
				lhs ^= self.parse_bitand()?;
			} else {
				break;
			}
		}
		Ok(lhs)
	}

	fn parse_bitand(&mut self) -> std::result::Result<u64, String> {
		let mut lhs = self.parse_shift()?;
		loop {
			self.skip_ws();
			if self.peek() == Some(b'&') && self.bytes.get(self.pos + 1) != Some(&b'&') {
				self.pos += 1;
				lhs &= self.parse_shift()?;
			} else {
				break;
			}
		}
		Ok(lhs)
	}

	fn parse_shift(&mut self) -> std::result::Result<u64, String> {
		let mut lhs = self.parse_add()?;
		loop {
			self.skip_ws();
			if self.bytes.get(self.pos..self.pos + 2) == Some(b"<<") {
				self.pos += 2;
				let rhs = self.parse_add()?;
				lhs = lhs.wrapping_shl((rhs & 63) as u32);
			} else if self.bytes.get(self.pos..self.pos + 2) == Some(b">>") {
				self.pos += 2;
				let rhs = self.parse_add()?;
				lhs = lhs.wrapping_shr((rhs & 63) as u32);
			} else {
				break;
			}
		}
		Ok(lhs)
	}

	fn parse_add(&mut self) -> std::result::Result<u64, String> {
		let mut lhs = self.parse_mul()?;
		loop {
			self.skip_ws();
			match self.peek() {
				Some(b'+') => {
					self.pos += 1;
					lhs = lhs.wrapping_add(self.parse_mul()?);
				},
				Some(b'-') => {
					self.pos += 1;
					lhs = lhs.wrapping_sub(self.parse_mul()?);
				},
				_ => break,
			}
		}
		Ok(lhs)
	}

	fn parse_mul(&mut self) -> std::result::Result<u64, String> {
		let mut lhs = self.parse_unary()?;
		loop {
			self.skip_ws();
			match self.peek() {
				Some(b'*') => {
					self.pos += 1;
					lhs = lhs.wrapping_mul(self.parse_unary()?);
				},
				Some(b'/') => {
					self.pos += 1;
					let rhs = self.parse_unary()?;
					if rhs == 0 {
						return Err(String::from("division by zero"));
					}
					lhs /= rhs;
				},
				Some(b'%') => {
					self.pos += 1;
					let rhs = self.parse_unary()?;
					if rhs == 0 {
						return Err(String::from("modulo by zero"));
					}
					lhs %= rhs;
				},
				_ => break,
			}
		}
		Ok(lhs)
	}

	fn parse_unary(&mut self) -> std::result::Result<u64, String> {
		self.skip_ws();
		let bytes = self.bytes;
		let start = self.pos;
		while matches!(self.peek(), Some(b'+' | b'-' | b'~' | b'!')) {
			self.pos += 1;
			self.skip_ws();
		}
		let operators = &bytes[start..self.pos];
		let value = self.parse_primary()?;
		// Applied here, not by recursion: a run of operators can be any length.
		Ok(operators
			.iter()
			.rev()
			.fold(value, |value, operator| match operator {
				b'-' => value.wrapping_neg(),
				b'~' => !value,
				b'!' => u64::from(value == 0),
				_ => value,
			}))
	}

	fn parse_primary(&mut self) -> std::result::Result<u64, String> {
		self.skip_ws();
		let Some(ch) = self.peek() else {
			return Err(String::from("unexpected end of expression"));
		};
		if ch == b'(' {
			self.pos += 1;
			let val = self.parse_expr()?;
			self.skip_ws();
			if self.peek() != Some(b')') {
				return Err(String::from("missing closing ')'"));
			}
			self.pos += 1;
			return Ok(val);
		}
		if ch == b'\'' {
			return self.parse_char_literal();
		}
		if ch.is_ascii_digit() {
			return self.parse_number();
		}
		if is_ident_start(ch) {
			return self.parse_symbol();
		}
		Err(format!("unexpected character '{}' at offset {}", char::from(ch), self.pos))
	}

	fn parse_char_literal(&mut self) -> std::result::Result<u64, String> {
		self.pos += 1; // opening '\''
		let mut val = 0u64;
		let mut count = 0usize;
		while let Some(&b) = self.bytes.get(self.pos) {
			self.pos += 1;
			if b == b'\'' {
				if count == 0 {
					return Err(String::from("empty character literal"));
				}
				return Ok(val);
			}
			let byte = if b == b'\\' {
				let Some(&esc) = self.bytes.get(self.pos) else {
					return Err(String::from("unterminated escape sequence"));
				};
				self.pos += 1;
				match esc {
					b'n' => b'\n',
					b'r' => b'\r',
					b't' => b'\t',
					b'0' => 0,
					b'\\' => b'\\',
					b'\'' => b'\'',
					other => other,
				}
			} else {
				b
			};
			if count >= 8 {
				return Err(String::from("character literal too wide (max 8 bytes)"));
			}
			val = (val << 8) | u64::from(byte);
			count += 1;
		}
		Err(String::from("unterminated character literal"))
	}

	fn parse_number(&mut self) -> std::result::Result<u64, String> {
		let start = self.pos;
		while let Some(&b) = self.bytes.get(self.pos) {
			if b.is_ascii_alphanumeric() || b == b'_' {
				self.pos += 1;
			} else {
				break;
			}
		}
		let raw = &self.src[start..self.pos];
		let clean: String = raw.chars().filter(|&c| c != '_').collect();
		let (radix, digits) = if let Some(rest) = clean
			.strip_prefix("0x")
			.or_else(|| clean.strip_prefix("0X"))
		{
			(16, rest)
		} else if let Some(rest) = clean
			.strip_prefix("0b")
			.or_else(|| clean.strip_prefix("0B"))
		{
			(2, rest)
		} else if let Some(rest) = clean
			.strip_prefix("0o")
			.or_else(|| clean.strip_prefix("0O"))
		{
			(8, rest)
		} else if let Some(rest) = clean.strip_suffix('h').or_else(|| clean.strip_suffix('H')) {
			(16, rest)
		} else {
			(10, clean.as_str())
		};
		if digits.is_empty() {
			return Err(format!("invalid numeric literal {raw:?}"));
		}
		u64::from_str_radix(digits, radix).map_err(|_| format!("invalid numeric literal {raw:?}"))
	}

	fn parse_symbol(&mut self) -> std::result::Result<u64, String> {
		let start = self.pos;
		while let Some(&b) = self.bytes.get(self.pos) {
			if is_ident_continue(b) {
				self.pos += 1;
			} else {
				break;
			}
		}
		let ident = &self.src[start..self.pos];
		self
			.lookup_symbol(ident)
			.ok_or_else(|| format!("unknown symbol {ident:?}"))
	}

	fn lookup_symbol(&self, ident: &str) -> Option<u64> {
		// Exact match against static symbols first.
		if let Some(f) = self
			.snap
			.functions
			.iter()
			.find(|f| f.name == ident || f.demangled.as_deref() == Some(ident))
		{
			return Some(f.ea);
		}
		if let Some(e) = self.snap.exports.iter().find(|e| e.name == ident) {
			return Some(e.ea);
		}
		if let Some(i) = self.snap.imports.iter().find(|i| i.name == ident) {
			return Some(i.ea);
		}
		if let Some(s) = self.snap.segments.iter().find(|s| s.name == ident) {
			return Some(s.start_ea);
		}

		// Built-in IDA-style pseudo-variables.
		match ident {
			"$" | "." => return Some(self.current_ea.unwrap_or(self.snap.meta.entry_ea)),
			_ => {},
		}
		if ident.eq_ignore_ascii_case("here") || ident.eq_ignore_ascii_case("ea") {
			return Some(self.current_ea.unwrap_or(self.snap.meta.entry_ea));
		}
		if ident.eq_ignore_ascii_case("min_ea") {
			return Some(self.snap.meta.min_ea);
		}
		if ident.eq_ignore_ascii_case("max_ea") {
			return Some(self.snap.meta.max_ea);
		}
		if ident.eq_ignore_ascii_case("base") || ident.eq_ignore_ascii_case("imagebase") {
			return Some(self.snap.meta.base_ea);
		}
		if ident.eq_ignore_ascii_case("entry") {
			return Some(self.snap.meta.entry_ea);
		}

		None
	}
}

const fn is_ident_start(b: u8) -> bool {
	b.is_ascii_alphabetic() || matches!(b, b'_' | b'.' | b'$' | b'@' | b'?')
}

const fn is_ident_continue(b: u8) -> bool {
	b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$' | b'@' | b'?' | b':')
}

// ---------------------------------------------------------------------------
// Magic sniffers
// ---------------------------------------------------------------------------

fn is_elf_magic(head: &[u8]) -> bool {
	head.starts_with(b"\x7fELF")
}

fn is_thin_macho_magic(head: &[u8]) -> bool {
	matches!(head.get(..4), Some([0xfe, 0xed, 0xfa, 0xce | 0xcf] | [0xce | 0xcf, 0xfa, 0xed, 0xfe]))
}

fn is_fat_macho_magic(head: &[u8]) -> bool {
	if head.len() < 8 {
		return false;
	}
	let magic = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
	if magic != 0xcafe_babe && magic != 0xcafe_babf {
		return false;
	}
	let nfat = u32::from_be_bytes([head[4], head[5], head[6], head[7]]);
	(1..=MAX_FAT_ARCHS).contains(&nfat)
}

fn is_pe_header(head: &[u8]) -> bool {
	if head.len() < DOS_HEADER_SIZE || head[0] != b'M' || head[1] != b'Z' {
		return false;
	}
	let Some(e_lfanew) = read_u32(head, 0x3c, Endian::Little) else {
		return false;
	};
	if (e_lfanew as usize) < DOS_HEADER_SIZE {
		return false;
	}
	let off = e_lfanew as usize;
	if let Some(sig) = head.get(off..off.saturating_add(4)) {
		return sig == b"PE\0\0";
	}
	// When only a 64-byte sniff prefix was supplied, valid `MZ` + `e_lfanew >=
	// 64` suffices.
	true
}

fn is_wasm_magic(head: &[u8]) -> bool {
	head.starts_with(b"\0asm\x01\0\0\0")
}

fn has_coff_extension(path: &Path) -> bool {
	path
		.extension()
		.and_then(|e| e.to_str())
		.is_some_and(|ext| ext.eq_ignore_ascii_case("o") || ext.eq_ignore_ascii_case("obj"))
}

const fn is_known_coff_machine(machine: u16) -> bool {
	matches!(
		machine,
		0x014c // x86
			| 0x8664 // x86_64
			| 0x01c0 // ARM
			| 0x01c4 // ARMv7 Thumb-2
			| 0xaa64 // ARM64
			| 0x5032 // RISC-V 32
			| 0x5064 // RISC-V 64
			| 0x0200 // IA64
	)
}

fn is_coff_object(head: &[u8]) -> bool {
	if head.len() < 12 {
		return false;
	}
	let window = head.get(..head.len().min(512)).unwrap_or(head);
	if !window.contains(&0) {
		return false;
	}
	let Some(machine) = read_u16(head, 0, Endian::Little) else {
		return false;
	};
	if !is_known_coff_machine(machine) {
		return false;
	}
	let Some(num_sections) = read_u16(head, 2, Endian::Little) else {
		return false;
	};
	if !(1..=96).contains(&num_sections) {
		return false;
	}
	if head.len() >= 20 {
		let Some(opt_size) = read_u16(head, 16, Endian::Little) else {
			return false;
		};
		if opt_size != 0
			&& (opt_size > 256 || 20usize.saturating_add(usize::from(opt_size)) > head.len())
		{
			return false;
		}
	}
	true
}

// ---------------------------------------------------------------------------
// Bounds-checked primitive readers
// ---------------------------------------------------------------------------

fn read_u16(buf: &[u8], off: usize, endian: Endian) -> Option<u16> {
	let b: [u8; 2] = buf.get(off..off.checked_add(2)?)?.try_into().ok()?;
	Some(match endian {
		Endian::Little => u16::from_le_bytes(b),
		Endian::Big => u16::from_be_bytes(b),
	})
}

fn read_u32(buf: &[u8], off: usize, endian: Endian) -> Option<u32> {
	let b: [u8; 4] = buf.get(off..off.checked_add(4)?)?.try_into().ok()?;
	Some(match endian {
		Endian::Little => u32::from_le_bytes(b),
		Endian::Big => u32::from_be_bytes(b),
	})
}

fn read_u64(buf: &[u8], off: usize, endian: Endian) -> Option<u64> {
	let b: [u8; 8] = buf.get(off..off.checked_add(8)?)?.try_into().ok()?;
	Some(match endian {
		Endian::Little => u64::from_le_bytes(b),
		Endian::Big => u64::from_be_bytes(b),
	})
}

fn read_cstr(buf: &[u8], off: usize) -> String {
	let Some(tail) = buf.get(off..) else {
		return String::new();
	};
	let limit = tail.len().min(MAX_CSTR_LEN);
	let len = tail[..limit].iter().position(|&b| b == 0).unwrap_or(limit);
	String::from_utf8_lossy(&tail[..len]).into_owned()
}

fn read_fixed_str(buf: &[u8], off: usize, max_len: usize) -> String {
	let Some(slice) = buf.get(off..off.saturating_add(max_len)) else {
		return String::new();
	};
	let len = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
	String::from_utf8_lossy(&slice[..len]).into_owned()
}

// ---------------------------------------------------------------------------
// ELF parser (32-bit and 64-bit, LE and BE)
// ---------------------------------------------------------------------------

const fn elf_arch_name(machine: u16, is_64: bool) -> &'static str {
	match machine {
		3 => "x86",
		62 => "x86_64",
		40 => "arm",
		183 => "arm64",
		243 => {
			if is_64 {
				"riscv64"
			} else {
				"riscv32"
			}
		},
		8 => {
			if is_64 {
				"mips64"
			} else {
				"mips"
			}
		},
		20 => "ppc",
		21 => "ppc64",
		22 => "s390x",
		258 => "loongarch64",
		_ => "unknown",
	}
}

fn parse_elf(module: &str, bytes: &[u8]) -> Result<StaticSnapshot> {
	if bytes.len() < 52 {
		return Err(DisasmError::InvalidArgument(String::from("truncated ELF header")));
	}
	let is_64 = match bytes[4] {
		1 => false,
		2 => true,
		_ => return Err(DisasmError::InvalidArgument(String::from("invalid ELF class"))),
	};
	let endian = match bytes[5] {
		1 => Endian::Little,
		2 => Endian::Big,
		_ => return Err(DisasmError::InvalidArgument(String::from("invalid ELF endianness"))),
	};
	if is_64 && bytes.len() < 64 {
		return Err(DisasmError::InvalidArgument(String::from("truncated ELF64 header")));
	}

	let machine = read_u16(bytes, 18, endian).unwrap_or(0);
	let bitness = if is_64 { 64 } else { 32 };
	let (entry_ea, phoff, shoff, phentsize, phnum, shentsize, shnum, shstrndx) = if is_64 {
		(
			read_u64(bytes, 24, endian).unwrap_or(0),
			read_u64(bytes, 32, endian).unwrap_or(0),
			read_u64(bytes, 40, endian).unwrap_or(0),
			read_u16(bytes, 54, endian).unwrap_or(0) as usize,
			read_u16(bytes, 56, endian).unwrap_or(0) as usize,
			read_u16(bytes, 58, endian).unwrap_or(0) as usize,
			read_u16(bytes, 60, endian).unwrap_or(0) as usize,
			read_u16(bytes, 62, endian).unwrap_or(0) as usize,
		)
	} else {
		(
			u64::from(read_u32(bytes, 24, endian).unwrap_or(0)),
			u64::from(read_u32(bytes, 28, endian).unwrap_or(0)),
			u64::from(read_u32(bytes, 32, endian).unwrap_or(0)),
			read_u16(bytes, 42, endian).unwrap_or(0) as usize,
			read_u16(bytes, 44, endian).unwrap_or(0) as usize,
			read_u16(bytes, 46, endian).unwrap_or(0) as usize,
			read_u16(bytes, 48, endian).unwrap_or(0) as usize,
			read_u16(bytes, 50, endian).unwrap_or(0) as usize,
		)
	};

	// Scan program headers for base_ea and fallback PT_LOAD segments.
	let mut base_ea = u64::MAX;
	let mut ph_segments = Vec::new();
	if phoff > 0 && phentsize >= (if is_64 { 56 } else { 32 }) {
		for i in 0..phnum.min(MAX_ELF_PHDRS) {
			let Some(off) = usize::try_from(phoff)
				.ok()
				.and_then(|base| base.checked_add(i.checked_mul(phentsize)?))
			else {
				break;
			};
			let Some(p_type) = read_u32(bytes, off, endian) else {
				break;
			};
			if p_type != 1 {
				continue; // PT_LOAD = 1
			}
			let (p_flags, p_offset, p_vaddr, p_filesz, p_memsz) = if is_64 {
				(
					read_u32(bytes, off + 4, endian).unwrap_or(0),
					read_u64(bytes, off + 8, endian).unwrap_or(0),
					read_u64(bytes, off + 16, endian).unwrap_or(0),
					read_u64(bytes, off + 32, endian).unwrap_or(0),
					read_u64(bytes, off + 40, endian).unwrap_or(0),
				)
			} else {
				(
					read_u32(bytes, off + 24, endian).unwrap_or(0),
					u64::from(read_u32(bytes, off + 4, endian).unwrap_or(0)),
					u64::from(read_u32(bytes, off + 8, endian).unwrap_or(0)),
					u64::from(read_u32(bytes, off + 16, endian).unwrap_or(0)),
					u64::from(read_u32(bytes, off + 20, endian).unwrap_or(0)),
				)
			};
			if p_memsz == 0 {
				continue;
			}
			base_ea = base_ea.min(p_vaddr);
			let perm = format!(
				"{}{}{}",
				if p_flags & 4 != 0 { 'r' } else { '-' },
				if p_flags & 2 != 0 { 'w' } else { '-' },
				if p_flags & 1 != 0 { 'x' } else { '-' },
			);
			let class = if p_flags & 1 != 0 {
				"CODE"
			} else if p_filesz == 0 {
				"BSS"
			} else if p_flags & 2 != 0 {
				"DATA"
			} else {
				"CONST"
			};
			ph_segments.push(SegmentInfo {
				name: format!("LOAD_{i}"),
				start_ea: p_vaddr,
				end_ea: p_vaddr.saturating_add(p_memsz),
				file_offset: (p_filesz > 0).then_some(p_offset),
				perm,
				class: String::from(class),
				bitness,
			});
		}
	}

	// Parse section headers.
	struct ElfSection {
		name_off: u32,
		sh_type:  u32,
		flags:    u64,
		addr:     u64,
		offset:   u64,
		size:     u64,
		link:     u32,
		entsize:  u64,
	}

	let mut sections = Vec::new();
	let min_sh_size = if is_64 { 64 } else { 40 };
	if shoff > 0 && shentsize >= min_sh_size {
		for i in 0..shnum.min(MAX_ELF_SECTIONS) {
			let Some(off) = usize::try_from(shoff)
				.ok()
				.and_then(|base| base.checked_add(i.checked_mul(shentsize)?))
			else {
				break;
			};
			let Some(name_off) = read_u32(bytes, off, endian) else {
				break;
			};
			let sh_type = read_u32(bytes, off + 4, endian).unwrap_or(0);
			let (flags, addr, offset, size, link, entsize) = if is_64 {
				(
					read_u64(bytes, off + 8, endian).unwrap_or(0),
					read_u64(bytes, off + 16, endian).unwrap_or(0),
					read_u64(bytes, off + 24, endian).unwrap_or(0),
					read_u64(bytes, off + 32, endian).unwrap_or(0),
					read_u32(bytes, off + 40, endian).unwrap_or(0),
					read_u64(bytes, off + 56, endian).unwrap_or(0),
				)
			} else {
				(
					u64::from(read_u32(bytes, off + 8, endian).unwrap_or(0)),
					u64::from(read_u32(bytes, off + 12, endian).unwrap_or(0)),
					u64::from(read_u32(bytes, off + 16, endian).unwrap_or(0)),
					u64::from(read_u32(bytes, off + 20, endian).unwrap_or(0)),
					read_u32(bytes, off + 24, endian).unwrap_or(0),
					u64::from(read_u32(bytes, off + 36, endian).unwrap_or(0)),
				)
			};
			sections.push(ElfSection { name_off, sh_type, flags, addr, offset, size, link, entsize });
		}
	}

	let shstrtab = sections
		.get(shstrndx)
		.and_then(|s| slice_range(bytes, s.offset, s.size))
		.unwrap_or(&[]);

	let mut segments = Vec::new();
	for sec in &sections {
		// SHF_ALLOC = 0x2
		if sec.flags & 0x2 == 0 || sec.size == 0 {
			continue;
		}
		let name = read_cstr(shstrtab, sec.name_off as usize);
		let is_bss = sec.sh_type == 8; // SHT_NOBITS
		let is_exec = sec.flags & 0x4 != 0;
		let is_write = sec.flags & 0x1 != 0;
		let perm =
			format!("r{}{}", if is_write { 'w' } else { '-' }, if is_exec { 'x' } else { '-' });
		let class = if is_exec {
			"CODE"
		} else if is_bss {
			"BSS"
		} else if is_write {
			"DATA"
		} else {
			"CONST"
		};
		segments.push(SegmentInfo {
			name: if name.is_empty() {
				format!("sec_{:x}", sec.addr)
			} else {
				name
			},
			start_ea: sec.addr,
			end_ea: sec.addr.saturating_add(sec.size),
			file_offset: (!is_bss).then_some(sec.offset),
			perm,
			class: String::from(class),
			bitness,
		});
	}
	if segments.is_empty() {
		segments = ph_segments;
	}
	segments.sort_by_key(|s| s.start_ea);

	// Parse .symtab (SHT_SYMTAB = 2) and .dynsym (SHT_DYNSYM = 11). ELF allows
	// one of each, so only the first non-empty one is read: headers may alias
	// the same table, which would multiply MAX_SYMBOLS by the section count.
	let mut functions = Vec::new();
	let mut imports = Vec::new();
	let mut exports = Vec::new();
	let mut seen_symtab = false;
	let mut seen_dynsym = false;
	for sec in &sections {
		let (is_dyn, seen) = match sec.sh_type {
			2 => (false, &mut seen_symtab),
			11 => (true, &mut seen_dynsym),
			_ => continue,
		};
		if *seen {
			continue;
		}
		let strtab = sections
			.get(sec.link as usize)
			.and_then(|s| slice_range(bytes, s.offset, s.size))
			.unwrap_or(&[]);
		let sym_size = if sec.entsize > 0 {
			sec.entsize as usize
		} else if is_64 {
			24
		} else {
			16
		};
		if sym_size < (if is_64 { 24 } else { 16 }) {
			continue;
		}
		let Some(table) = slice_range(bytes, sec.offset, sec.size) else {
			continue;
		};
		let count = (table.len() / sym_size).min(MAX_SYMBOLS);
		*seen = count > 0;
		for i in 0..count {
			let off = i * sym_size;
			let (st_name, st_info, st_shndx, st_value, st_size) = if is_64 {
				(
					read_u32(table, off, endian).unwrap_or(0),
					table[off + 4],
					read_u16(table, off + 6, endian).unwrap_or(0),
					read_u64(table, off + 8, endian).unwrap_or(0),
					read_u64(table, off + 16, endian).unwrap_or(0),
				)
			} else {
				(
					read_u32(table, off, endian).unwrap_or(0),
					table[off + 12],
					read_u16(table, off + 14, endian).unwrap_or(0),
					u64::from(read_u32(table, off + 4, endian).unwrap_or(0)),
					u64::from(read_u32(table, off + 8, endian).unwrap_or(0)),
				)
			};
			let name = read_cstr(strtab, st_name as usize);
			if name.is_empty() {
				continue;
			}
			let bind = st_info >> 4; // 1 = GLOBAL, 2 = WEAK
			let sym_type = st_info & 0xf; // 2 = FUNC
			if st_shndx == 0 {
				if is_dyn && (bind == 1 || bind == 2) {
					imports.push(ImportInfo {
						ea: st_value,
						module: String::from("extern"),
						name,
						ordinal: None,
						xrefs: 0,
					});
				}
				continue;
			}
			if sym_type == 2 && st_value != 0 {
				let seg = segment_name_for_ea(&segments, st_value);
				functions.push(FunctionInfo {
					ea: st_value,
					end_ea: st_value.saturating_add(st_size),
					name: name.clone(),
					demangled: None,
					size: st_size,
					seg,
					flags: Vec::new(),
					xrefs: 0,
					folder: None,
				});
			}
			if is_dyn && (bind == 1 || bind == 2) && st_value != 0 {
				exports.push(ExportInfo { ea: st_value, name, ordinal: None, forwarder: None });
			}
		}
	}

	if base_ea == u64::MAX {
		base_ea = segments.first().map_or(0, |s| s.start_ea);
	}

	let meta = BinaryMeta {
		backend: None,
		backend_label: String::from("Static"),
		module: module.to_owned(),
		format: if is_64 {
			String::from("ELF64")
		} else {
			String::from("ELF32")
		},
		arch: String::from(elf_arch_name(machine, is_64)),
		bitness,
		endian: String::from(endian.label()),
		base_ea,
		entry_ea,
		..BinaryMeta::default()
	};

	Ok(StaticSnapshot { meta, segments, functions, imports, exports, ..StaticSnapshot::default() })
}

// ---------------------------------------------------------------------------
// Mach-O & Universal (Fat) Mach-O parser
// ---------------------------------------------------------------------------

fn macho_arch_name(cpu_type: u32, cpu_subtype: u32) -> String {
	let sub = cpu_subtype & 0x00ff_ffff;
	match cpu_type {
		7 => String::from("i386"),
		0x0100_0007 => {
			if sub == 8 {
				String::from("x86_64h")
			} else {
				String::from("x86_64")
			}
		},
		12 => match sub {
			6 => String::from("armv6"),
			9 => String::from("armv7"),
			11 => String::from("armv7s"),
			12 => String::from("armv7k"),
			_ => String::from("arm"),
		},
		0x0100_000c => match sub {
			2 => String::from("arm64e"),
			1 => String::from("arm64v8"),
			_ => String::from("arm64"),
		},
		0x0200_000c => String::from("arm64_32"),
		18 => String::from("ppc"),
		0x0100_0012 => String::from("ppc64"),
		_ => format!("cpu{cpu_type}.{sub}"),
	}
}

fn parse_fat_macho(module: &str, bytes: &[u8], slice_arch: Option<&str>) -> Result<StaticSnapshot> {
	let magic = read_u32(bytes, 0, Endian::Big).unwrap_or(0);
	let is_64 = magic == 0xcafe_babf;
	let count = read_u32(bytes, 4, Endian::Big).unwrap_or(0);
	if count == 0 || count > MAX_FAT_ARCHS {
		return Err(DisasmError::InvalidArgument(String::from("invalid fat Mach-O slice count")));
	}
	let entry_size = if is_64 { 32 } else { 20 };
	let needed = 8usize.saturating_add((count as usize).saturating_mul(entry_size));
	if bytes.len() < needed {
		return Err(DisasmError::InvalidArgument(String::from("truncated fat Mach-O header")));
	}

	let mut slices = Vec::with_capacity(count as usize);
	for i in 0..(count as usize) {
		let at = 8 + i * entry_size;
		let cpu_type = read_u32(bytes, at, Endian::Big).unwrap_or(0);
		let cpu_subtype = read_u32(bytes, at + 4, Endian::Big).unwrap_or(0);
		let (offset, size) = if is_64 {
			(
				read_u64(bytes, at + 8, Endian::Big).unwrap_or(0),
				read_u64(bytes, at + 16, Endian::Big).unwrap_or(0),
			)
		} else {
			(
				u64::from(read_u32(bytes, at + 8, Endian::Big).unwrap_or(0)),
				u64::from(read_u32(bytes, at + 12, Endian::Big).unwrap_or(0)),
			)
		};
		slices.push(MachOSlice {
			arch: macho_arch_name(cpu_type, cpu_subtype),
			cpu_type,
			offset,
			size,
		});
	}

	let selected = if let Some(wanted) = slice_arch {
		slices
			.iter()
			.find(|s| s.arch == wanted)
			.cloned()
			.ok_or_else(|| DisasmError::UnknownSlice {
				arch:      wanted.to_owned(),
				available: slices
					.iter()
					.map(|s| s.arch.as_str())
					.collect::<Vec<_>>()
					.join(", "),
			})?
	} else {
		let host_cpu: Option<u32> = if cfg!(target_arch = "aarch64") {
			Some(0x0100_000c)
		} else if cfg!(target_arch = "x86_64") {
			Some(0x0100_0007)
		} else {
			None
		};
		host_cpu
			.and_then(|hc| slices.iter().find(|s| s.cpu_type == hc).cloned())
			.unwrap_or_else(|| slices[0].clone())
	};

	let slice_bytes = slice_range(bytes, selected.offset, selected.size).ok_or_else(|| {
		DisasmError::InvalidArgument(format!("fat Mach-O slice {} out of bounds", selected.arch))
	})?;
	let fat = FatSelection { slice: selected.clone(), slices };
	parse_thin_macho(module, slice_bytes, selected.offset, Some(fat))
}

fn parse_thin_macho(
	module: &str,
	bytes: &[u8],
	slice_file_base: u64,
	fat: Option<FatSelection>,
) -> Result<StaticSnapshot> {
	let Some(magic_bytes) = bytes.get(..4) else {
		return Err(DisasmError::InvalidArgument(String::from("truncated Mach-O header")));
	};
	let (is_64, endian) = match magic_bytes {
		[0xfe, 0xed, 0xfa, 0xce] => (false, Endian::Big),
		[0xce, 0xfa, 0xed, 0xfe] => (false, Endian::Little),
		[0xfe, 0xed, 0xfa, 0xcf] => (true, Endian::Big),
		[0xcf, 0xfa, 0xed, 0xfe] => (true, Endian::Little),
		_ => return Err(DisasmError::InvalidArgument(String::from("invalid Mach-O magic"))),
	};
	let header_size = if is_64 { 32 } else { 28 };
	if bytes.len() < header_size {
		return Err(DisasmError::InvalidArgument(String::from("truncated Mach-O header")));
	}

	let cpu_type = read_u32(bytes, 4, endian).unwrap_or(0);
	let cpu_subtype = read_u32(bytes, 8, endian).unwrap_or(0);
	let ncmds = read_u32(bytes, 16, endian).unwrap_or(0) as usize;
	let bitness = if is_64 { 64 } else { 32 };

	let mut segments = Vec::new();
	let mut functions = Vec::new();
	let mut imports = Vec::new();
	let mut exports = Vec::new();
	let mut dylibs = Vec::new();
	let mut base_ea = u64::MAX;
	let mut text_base: Option<u64> = None;
	let mut entry_off: Option<u64> = None;
	let mut symtab: Option<(u32, u32, u32, u32)> = None;

	let mut cursor = header_size;
	for _ in 0..ncmds.min(MAX_MACHO_CMDS) {
		let Some(cmd) = read_u32(bytes, cursor, endian) else {
			break;
		};
		let Some(cmdsize) = read_u32(bytes, cursor + 4, endian).map(|v| v as usize) else {
			break;
		};
		if cmdsize < 8 || cursor.saturating_add(cmdsize) > bytes.len() {
			break;
		}
		match cmd {
			// LC_SEGMENT_64 (0x19) / LC_SEGMENT (0x01)
			0x19 if cmdsize >= 72 => {
				let segname = read_fixed_str(bytes, cursor + 8, 16);
				let vmaddr = read_u64(bytes, cursor + 24, endian).unwrap_or(0);
				let vmsize = read_u64(bytes, cursor + 32, endian).unwrap_or(0);
				let fileoff = read_u64(bytes, cursor + 40, endian).unwrap_or(0);
				let filesize = read_u64(bytes, cursor + 48, endian).unwrap_or(0);
				let initprot = read_u32(bytes, cursor + 60, endian).unwrap_or(0);
				let nsects = read_u32(bytes, cursor + 64, endian).unwrap_or(0) as usize;
				if segname == "__TEXT" {
					text_base = Some(vmaddr);
				}
				if segname != "__PAGEZERO" && vmsize > 0 {
					base_ea = base_ea.min(vmaddr);
				}
				let perm = macho_prot(initprot);
				let mut sect_cur = cursor + 72;
				let mut added_sect = false;
				for _ in 0..nsects.min(MAX_MACHO_SECTS) {
					if sect_cur + 80 > cursor + cmdsize {
						break;
					}
					let sectname = read_fixed_str(bytes, sect_cur, 16);
					let addr = read_u64(bytes, sect_cur + 32, endian).unwrap_or(0);
					let size = read_u64(bytes, sect_cur + 40, endian).unwrap_or(0);
					let offset = u64::from(read_u32(bytes, sect_cur + 48, endian).unwrap_or(0));
					let flags = read_u32(bytes, sect_cur + 64, endian).unwrap_or(0);
					if size > 0 {
						let is_bss = (flags & 0xff) == 1; // S_ZEROFILL
						let class = macho_section_class(initprot, flags, is_bss);
						segments.push(SegmentInfo {
							name: format!("{segname},{sectname}"),
							start_ea: addr,
							end_ea: addr.saturating_add(size),
							file_offset: (!is_bss && offset > 0)
								.then(|| slice_file_base.saturating_add(offset)),
							perm: perm.clone(),
							class: String::from(class),
							bitness,
						});
						added_sect = true;
					}
					sect_cur += 80;
				}
				if !added_sect && segname != "__PAGEZERO" && vmsize > 0 {
					segments.push(SegmentInfo {
						name: segname,
						start_ea: vmaddr,
						end_ea: vmaddr.saturating_add(vmsize),
						file_offset: (filesize > 0).then(|| slice_file_base.saturating_add(fileoff)),
						perm,
						class: String::from(macho_section_class(initprot, 0, filesize == 0)),
						bitness,
					});
				}
			},
			0x01 if cmdsize >= 56 => {
				let segname = read_fixed_str(bytes, cursor + 8, 16);
				let vmaddr = u64::from(read_u32(bytes, cursor + 24, endian).unwrap_or(0));
				let vmsize = u64::from(read_u32(bytes, cursor + 28, endian).unwrap_or(0));
				let fileoff = u64::from(read_u32(bytes, cursor + 32, endian).unwrap_or(0));
				let filesize = u64::from(read_u32(bytes, cursor + 36, endian).unwrap_or(0));
				let initprot = read_u32(bytes, cursor + 44, endian).unwrap_or(0);
				let nsects = read_u32(bytes, cursor + 48, endian).unwrap_or(0) as usize;
				if segname == "__TEXT" {
					text_base = Some(vmaddr);
				}
				if segname != "__PAGEZERO" && vmsize > 0 {
					base_ea = base_ea.min(vmaddr);
				}
				let perm = macho_prot(initprot);
				let mut sect_cur = cursor + 56;
				let mut added_sect = false;
				for _ in 0..nsects.min(MAX_MACHO_SECTS) {
					if sect_cur + 68 > cursor + cmdsize {
						break;
					}
					let sectname = read_fixed_str(bytes, sect_cur, 16);
					let addr = u64::from(read_u32(bytes, sect_cur + 32, endian).unwrap_or(0));
					let size = u64::from(read_u32(bytes, sect_cur + 36, endian).unwrap_or(0));
					let offset = u64::from(read_u32(bytes, sect_cur + 40, endian).unwrap_or(0));
					let flags = read_u32(bytes, sect_cur + 56, endian).unwrap_or(0);
					if size > 0 {
						let is_bss = (flags & 0xff) == 1;
						let class = macho_section_class(initprot, flags, is_bss);
						segments.push(SegmentInfo {
							name: format!("{segname},{sectname}"),
							start_ea: addr,
							end_ea: addr.saturating_add(size),
							file_offset: (!is_bss && offset > 0)
								.then(|| slice_file_base.saturating_add(offset)),
							perm: perm.clone(),
							class: String::from(class),
							bitness,
						});
						added_sect = true;
					}
					sect_cur += 68;
				}
				if !added_sect && segname != "__PAGEZERO" && vmsize > 0 {
					segments.push(SegmentInfo {
						name: segname,
						start_ea: vmaddr,
						end_ea: vmaddr.saturating_add(vmsize),
						file_offset: (filesize > 0).then(|| slice_file_base.saturating_add(fileoff)),
						perm,
						class: String::from(macho_section_class(initprot, 0, filesize == 0)),
						bitness,
					});
				}
			},
			// LC_MAIN
			0x8000_0028 if cmdsize >= 24 => {
				entry_off = read_u64(bytes, cursor + 8, endian);
			},
			// LC_SYMTAB
			0x02 if cmdsize >= 24 => {
				symtab = Some((
					read_u32(bytes, cursor + 8, endian).unwrap_or(0),
					read_u32(bytes, cursor + 12, endian).unwrap_or(0),
					read_u32(bytes, cursor + 16, endian).unwrap_or(0),
					read_u32(bytes, cursor + 20, endian).unwrap_or(0),
				));
			},
			// LC_LOAD_DYLIB / LC_LOAD_WEAK_DYLIB / LC_REEXPORT_DYLIB /
			// LC_LAZY_LOAD_DYLIB
			0x0c | 0x8000_0018 | 0x8000_001f | 0x20 if cmdsize >= 24 => {
				let name_off = read_u32(bytes, cursor + 8, endian).unwrap_or(0) as usize;
				if name_off < cmdsize {
					let dylib = read_cstr(bytes, cursor + name_off);
					if !dylib.is_empty() {
						dylibs.push(dylib);
					}
				}
			},
			_ => {},
		}
		cursor = cursor.saturating_add(cmdsize);
	}

	segments.sort_by_key(|s| s.start_ea);

	if let Some((symoff, nsyms, stroff, strsize)) = symtab
		&& let Some(strtab) = slice_range(bytes, u64::from(stroff), u64::from(strsize))
	{
		let nlist_size = if is_64 { 16usize } else { 12usize };
		if let Some(sym_bytes) =
			slice_range(bytes, u64::from(symoff), (nsyms as u64).saturating_mul(nlist_size as u64))
		{
			let count = (sym_bytes.len() / nlist_size).min(MAX_SYMBOLS);
			for i in 0..count {
				let off = i * nlist_size;
				let n_strx = read_u32(sym_bytes, off, endian).unwrap_or(0) as usize;
				let n_type = sym_bytes[off + 4];
				let n_desc = read_u16(sym_bytes, off + 6, endian).unwrap_or(0);
				let n_value = if is_64 {
					read_u64(sym_bytes, off + 8, endian).unwrap_or(0)
				} else {
					u64::from(read_u32(sym_bytes, off + 8, endian).unwrap_or(0))
				};
				// Skip STAB debug symbols (N_STAB = 0xe0).
				if n_type & 0xe0 != 0 {
					continue;
				}
				let name = read_cstr(strtab, n_strx);
				if name.is_empty() {
					continue;
				}
				let kind = n_type & 0x0e;
				let is_ext = n_type & 0x01 != 0;
				if kind == 0x00 && is_ext {
					// N_UNDF + N_EXT -> import
					let ord = ((n_desc >> 8) & 0xff) as usize;
					let lib = if ord > 0 && ord <= dylibs.len() {
						dylibs[ord - 1]
							.rsplit('/')
							.next()
							.unwrap_or(&dylibs[ord - 1])
							.to_owned()
					} else {
						String::from("dyld")
					};
					imports.push(ImportInfo { ea: 0, module: lib, name, ordinal: None, xrefs: 0 });
				} else if kind == 0x0e && n_value != 0 {
					// N_SECT
					let seg = segment_name_for_ea(&segments, n_value);
					if is_code_ea(&segments, n_value) {
						functions.push(FunctionInfo {
							ea: n_value,
							end_ea: n_value,
							name: name.clone(),
							demangled: None,
							size: 0,
							seg,
							flags: Vec::new(),
							xrefs: 0,
							folder: None,
						});
					}
					if is_ext {
						exports.push(ExportInfo { ea: n_value, name, ordinal: None, forwarder: None });
					}
				}
			}
		}
	}

	if base_ea == u64::MAX {
		base_ea = text_base.unwrap_or_else(|| segments.first().map_or(0, |s| s.start_ea));
	}
	let entry_ea = entry_off.map_or(0, |off| text_base.unwrap_or(base_ea).saturating_add(off));

	let format = if fat.is_some() {
		String::from("Universal Mach-O")
	} else if is_64 {
		String::from("Mach-O 64")
	} else {
		String::from("Mach-O 32")
	};

	let meta = BinaryMeta {
		backend: None,
		backend_label: String::from("Static"),
		module: module.to_owned(),
		format,
		arch: macho_arch_name(cpu_type, cpu_subtype),
		bitness,
		endian: String::from(endian.label()),
		base_ea,
		entry_ea,
		fat,
		..BinaryMeta::default()
	};

	Ok(StaticSnapshot { meta, segments, functions, imports, exports, ..StaticSnapshot::default() })
}

fn macho_prot(prot: u32) -> String {
	format!(
		"{}{}{}",
		if prot & 1 != 0 { 'r' } else { '-' },
		if prot & 2 != 0 { 'w' } else { '-' },
		if prot & 4 != 0 { 'x' } else { '-' },
	)
}

const fn macho_section_class(prot: u32, flags: u32, is_bss: bool) -> &'static str {
	if prot & 4 != 0 || (flags & 0x8000_0000 != 0) {
		"CODE"
	} else if is_bss {
		"BSS"
	} else if prot & 2 != 0 {
		"DATA"
	} else {
		"CONST"
	}
}

// ---------------------------------------------------------------------------
// PE32 / PE32+ and COFF parser
// ---------------------------------------------------------------------------

const fn coff_arch_name(machine: u16) -> (&'static str, u32) {
	match machine {
		0x8664 => ("x86_64", 64),
		0x014c => ("x86", 32),
		0xaa64 => ("arm64", 64),
		0x01c0 | 0x01c4 => ("arm", 32),
		0x5064 => ("riscv64", 64),
		0x5032 => ("riscv32", 32),
		0x0200 => ("ia64", 64),
		_ => ("unknown", 32),
	}
}

struct PeSectionRaw {
	rva:      u64,
	vsize:    u64,
	raw_off:  u64,
	raw_size: u64,
}

fn rva_to_file_offset(sections: &[PeSectionRaw], rva: u64) -> Option<usize> {
	for s in sections {
		let span = s.vsize.max(s.raw_size);
		if rva >= s.rva && rva < s.rva.saturating_add(span) {
			let delta = rva - s.rva;
			if delta < s.raw_size {
				return usize::try_from(s.raw_off.checked_add(delta)?).ok();
			}
		}
	}
	None
}

fn parse_pe(module: &str, bytes: &[u8]) -> Result<StaticSnapshot> {
	let e_lfanew = read_u32(bytes, 0x3c, Endian::Little).unwrap_or(0) as usize;
	if bytes.get(e_lfanew..e_lfanew.saturating_add(4)) != Some(b"PE\0\0") {
		return Err(DisasmError::InvalidArgument(String::from("missing PE signature")));
	}
	let coff = e_lfanew + 4;
	if coff + 20 > bytes.len() {
		return Err(DisasmError::InvalidArgument(String::from("truncated COFF header")));
	}
	let machine = read_u16(bytes, coff, Endian::Little).unwrap_or(0);
	let num_sections = read_u16(bytes, coff + 2, Endian::Little).unwrap_or(0) as usize;
	let opt_size = read_u16(bytes, coff + 16, Endian::Little).unwrap_or(0) as usize;
	let opt_off = coff + 20;
	let sec_off = opt_off.saturating_add(opt_size);

	let (arch, mut bitness) = coff_arch_name(machine);
	let mut image_base = 0u64;
	let mut entry_rva = 0u64;
	let mut export_dir: Option<(u64, u64)> = None;
	let mut import_dir: Option<(u64, u64)> = None;
	let mut is_pe64 = bitness == 64;

	if opt_size >= 24 && opt_off + opt_size <= bytes.len() {
		let opt_magic = read_u16(bytes, opt_off, Endian::Little).unwrap_or(0);
		is_pe64 = opt_magic == 0x20b;
		bitness = if is_pe64 { 64 } else { 32 };
		entry_rva = u64::from(read_u32(bytes, opt_off + 16, Endian::Little).unwrap_or(0));
		image_base = if is_pe64 {
			read_u64(bytes, opt_off + 24, Endian::Little).unwrap_or(0)
		} else {
			u64::from(read_u32(bytes, opt_off + 28, Endian::Little).unwrap_or(0))
		};
		let dd_off = opt_off + if is_pe64 { 112 } else { 96 };
		let num_rva = read_u32(bytes, dd_off - 4, Endian::Little).unwrap_or(0);
		if num_rva >= 1 && dd_off + 8 <= opt_off + opt_size {
			let rva = u64::from(read_u32(bytes, dd_off, Endian::Little).unwrap_or(0));
			let sz = u64::from(read_u32(bytes, dd_off + 4, Endian::Little).unwrap_or(0));
			if rva > 0 && sz > 0 {
				export_dir = Some((rva, sz));
			}
		}
		if num_rva >= 2 && dd_off + 16 <= opt_off + opt_size {
			let rva = u64::from(read_u32(bytes, dd_off + 8, Endian::Little).unwrap_or(0));
			let sz = u64::from(read_u32(bytes, dd_off + 12, Endian::Little).unwrap_or(0));
			if rva > 0 && sz > 0 {
				import_dir = Some((rva, sz));
			}
		}
	}

	let mut segments = Vec::new();
	let mut raw_sections = Vec::new();
	for i in 0..num_sections.min(MAX_PE_SECTIONS) {
		let off = sec_off.saturating_add(i * 40);
		if off + 40 > bytes.len() {
			break;
		}
		let name = read_fixed_str(bytes, off, 8);
		let vsize = u64::from(read_u32(bytes, off + 8, Endian::Little).unwrap_or(0));
		let rva = u64::from(read_u32(bytes, off + 12, Endian::Little).unwrap_or(0));
		let raw_size = u64::from(read_u32(bytes, off + 16, Endian::Little).unwrap_or(0));
		let raw_off = u64::from(read_u32(bytes, off + 20, Endian::Little).unwrap_or(0));
		let chars = read_u32(bytes, off + 36, Endian::Little).unwrap_or(0);

		let span = vsize.max(raw_size);
		if span == 0 {
			continue;
		}
		let start_ea = image_base.saturating_add(rva);
		let is_r = chars & 0x4000_0000 != 0;
		let is_w = chars & 0x8000_0000 != 0;
		let is_x = chars & 0x2000_0000 != 0;
		let perm = format!(
			"{}{}{}",
			if is_r { 'r' } else { '-' },
			if is_w { 'w' } else { '-' },
			if is_x { 'x' } else { '-' },
		);
		let class = if is_x || (chars & 0x20 != 0) {
			"CODE"
		} else if raw_size == 0 || (chars & 0x80 != 0) {
			"BSS"
		} else if is_w {
			"DATA"
		} else {
			"CONST"
		};
		raw_sections.push(PeSectionRaw { rva, vsize, raw_off, raw_size });
		segments.push(SegmentInfo {
			name: if name.is_empty() {
				format!("sec_{i}")
			} else {
				name
			},
			start_ea,
			end_ea: start_ea.saturating_add(span),
			file_offset: (raw_size > 0).then_some(raw_off),
			perm,
			class: String::from(class),
			bitness,
		});
	}
	segments.sort_by_key(|s| s.start_ea);

	let mut exports = Vec::new();
	let mut functions = Vec::new();
	if let Some((exp_rva, _)) = export_dir
		&& let Some(exp_off) = rva_to_file_offset(&raw_sections, exp_rva)
		&& exp_off + 40 <= bytes.len()
	{
		let ord_base = u64::from(read_u32(bytes, exp_off + 16, Endian::Little).unwrap_or(1));
		let num_names = read_u32(bytes, exp_off + 24, Endian::Little).unwrap_or(0) as usize;
		let funcs_rva = u64::from(read_u32(bytes, exp_off + 28, Endian::Little).unwrap_or(0));
		let names_rva = u64::from(read_u32(bytes, exp_off + 32, Endian::Little).unwrap_or(0));
		let ords_rva = u64::from(read_u32(bytes, exp_off + 36, Endian::Little).unwrap_or(0));
		if let (Some(funcs_off), Some(names_off), Some(ords_off)) = (
			rva_to_file_offset(&raw_sections, funcs_rva),
			rva_to_file_offset(&raw_sections, names_rva),
			rva_to_file_offset(&raw_sections, ords_rva),
		) {
			for i in 0..num_names.min(MAX_PE_EXPORTS) {
				let Some(name_rva) = read_u32(bytes, names_off + i * 4, Endian::Little) else {
					break;
				};
				let Some(ord_idx) = read_u16(bytes, ords_off + i * 2, Endian::Little) else {
					break;
				};
				let Some(fn_rva) =
					read_u32(bytes, funcs_off + usize::from(ord_idx) * 4, Endian::Little)
				else {
					continue;
				};
				let name = rva_to_file_offset(&raw_sections, u64::from(name_rva))
					.map_or_else(String::new, |o| read_cstr(bytes, o));
				if name.is_empty() {
					continue;
				}
				let ea = image_base.saturating_add(u64::from(fn_rva));
				exports.push(ExportInfo {
					ea,
					name: name.clone(),
					ordinal: Some(ord_base + u64::from(ord_idx)),
					forwarder: None,
				});
				if is_code_ea(&segments, ea) {
					functions.push(FunctionInfo {
						ea,
						end_ea: ea,
						name,
						demangled: None,
						size: 0,
						seg: segment_name_for_ea(&segments, ea),
						flags: Vec::new(),
						xrefs: 0,
						folder: None,
					});
				}
			}
		}
	}

	let mut imports = Vec::new();
	if let Some((imp_rva, _)) = import_dir
		&& let Some(imp_off) = rva_to_file_offset(&raw_sections, imp_rva)
	{
		for i in 0..MAX_PE_IMPORT_DLLS {
			let desc = imp_off.saturating_add(i * 20);
			if desc + 20 > bytes.len() {
				break;
			}
			let orig_first_thunk = u64::from(read_u32(bytes, desc, Endian::Little).unwrap_or(0));
			let name_rva = u64::from(read_u32(bytes, desc + 12, Endian::Little).unwrap_or(0));
			let first_thunk = u64::from(read_u32(bytes, desc + 16, Endian::Little).unwrap_or(0));
			if orig_first_thunk == 0 && name_rva == 0 && first_thunk == 0 {
				break;
			}
			let dll = rva_to_file_offset(&raw_sections, name_rva)
				.map_or_else(|| String::from("unknown.dll"), |o| read_cstr(bytes, o));
			let ilt_rva = if orig_first_thunk != 0 {
				orig_first_thunk
			} else {
				first_thunk
			};
			let Some(thunk_off) = rva_to_file_offset(&raw_sections, ilt_rva) else {
				continue;
			};
			let stride = if is_pe64 { 8usize } else { 4usize };
			for t in 0..MAX_PE_THUNKS_PER_DLL {
				let off = thunk_off.saturating_add(t * stride);
				let val = if is_pe64 {
					read_u64(bytes, off, Endian::Little)
				} else {
					read_u32(bytes, off, Endian::Little).map(u64::from)
				};
				let Some(val) = val else {
					break;
				};
				if val == 0 {
					break;
				}
				let slot_ea = image_base
					.saturating_add(first_thunk)
					.saturating_add((t * stride) as u64);
				let is_ord = if is_pe64 {
					val & (1u64 << 63) != 0
				} else {
					val & (1u64 << 31) != 0
				};
				if is_ord {
					let ord = val & 0xffff;
					imports.push(ImportInfo {
						ea:      slot_ea,
						module:  dll.clone(),
						name:    format!("#{ord}"),
						ordinal: Some(ord),
						xrefs:   0,
					});
				} else if let Some(hint_off) = rva_to_file_offset(&raw_sections, val & 0x7fff_ffff) {
					let fn_name = read_cstr(bytes, hint_off + 2);
					if !fn_name.is_empty() {
						imports.push(ImportInfo {
							ea:      slot_ea,
							module:  dll.clone(),
							name:    fn_name,
							ordinal: None,
							xrefs:   0,
						});
					}
				}
			}
		}
	}

	let entry_ea = if entry_rva > 0 {
		image_base.saturating_add(entry_rva)
	} else {
		0
	};

	let meta = BinaryMeta {
		backend: None,
		backend_label: String::from("Static"),
		module: module.to_owned(),
		format: if is_pe64 {
			String::from("PE32+")
		} else {
			String::from("PE32")
		},
		arch: String::from(arch),
		bitness,
		endian: String::from("little"),
		base_ea: image_base,
		entry_ea,
		..BinaryMeta::default()
	};

	Ok(StaticSnapshot { meta, segments, functions, imports, exports, ..StaticSnapshot::default() })
}

fn parse_coff(module: &str, bytes: &[u8]) -> Result<StaticSnapshot> {
	if bytes.len() < 20 {
		return Err(DisasmError::InvalidArgument(String::from("truncated COFF object")));
	}
	let machine = read_u16(bytes, 0, Endian::Little).unwrap_or(0);
	let num_sections = read_u16(bytes, 2, Endian::Little).unwrap_or(0) as usize;
	let opt_size = read_u16(bytes, 16, Endian::Little).unwrap_or(0) as usize;
	let (arch, bitness) = coff_arch_name(machine);
	let sec_off = 20usize.saturating_add(opt_size);

	let mut segments = Vec::new();
	let mut cursor_va = 0u64;
	for i in 0..num_sections.min(MAX_PE_SECTIONS) {
		let off = sec_off.saturating_add(i * 40);
		if off + 40 > bytes.len() {
			break;
		}
		let name = read_fixed_str(bytes, off, 8);
		let raw_size = u64::from(read_u32(bytes, off + 16, Endian::Little).unwrap_or(0));
		let raw_off = u64::from(read_u32(bytes, off + 20, Endian::Little).unwrap_or(0));
		let chars = read_u32(bytes, off + 36, Endian::Little).unwrap_or(0);
		if raw_size == 0 {
			continue;
		}
		let start_ea = cursor_va;
		cursor_va = cursor_va.saturating_add(raw_size);
		let is_x = chars & 0x2000_0000 != 0 || chars & 0x20 != 0;
		let is_w = chars & 0x8000_0000 != 0;
		segments.push(SegmentInfo {
			name: if name.is_empty() {
				format!("sec_{i}")
			} else {
				name
			},
			start_ea,
			end_ea: cursor_va,
			file_offset: Some(raw_off),
			perm: format!("r{}{}", if is_w { 'w' } else { '-' }, if is_x { 'x' } else { '-' }),
			class: String::from(if is_x { "CODE" } else { "DATA" }),
			bitness,
		});
	}

	let meta = BinaryMeta {
		backend: None,
		backend_label: String::from("Static"),
		module: module.to_owned(),
		format: String::from("COFF"),
		arch: String::from(arch),
		bitness,
		endian: String::from("little"),
		..BinaryMeta::default()
	};
	Ok(StaticSnapshot { meta, segments, ..StaticSnapshot::default() })
}

// ---------------------------------------------------------------------------
// WebAssembly parser
// ---------------------------------------------------------------------------

fn read_leb_u32(buf: &[u8], pos: &mut usize) -> Option<u32> {
	let mut result = 0u32;
	let mut shift = 0u32;
	for _ in 0..5 {
		let byte = *buf.get(*pos)?;
		*pos += 1;
		result |= u32::from(byte & 0x7f) << shift;
		if byte & 0x80 == 0 {
			return Some(result);
		}
		shift += 7;
	}
	None
}

fn read_wasm_name(buf: &[u8], pos: &mut usize) -> Option<String> {
	let len = read_leb_u32(buf, pos)? as usize;
	let end = pos.checked_add(len)?;
	let slice = buf.get(*pos..end)?;
	*pos = end;
	Some(String::from_utf8_lossy(slice).into_owned())
}

const fn wasm_section_name(id: u8) -> &'static str {
	match id {
		0 => "custom",
		1 => "type",
		2 => "import",
		3 => "function",
		4 => "table",
		5 => "memory",
		6 => "global",
		7 => "export",
		8 => "start",
		9 => "element",
		10 => "code",
		11 => "data",
		12 => "data_count",
		_ => "section",
	}
}

fn parse_wasm(module: &str, bytes: &[u8]) -> StaticSnapshot {
	let mut segments = Vec::new();
	let mut imports = Vec::new();
	let mut exports = Vec::new();
	let mut functions = Vec::new();

	let mut pos = 8usize;
	for _ in 0..MAX_WASM_SECTIONS {
		let Some(&sec_id) = bytes.get(pos) else {
			break;
		};
		pos += 1;
		let Some(sec_len) = read_leb_u32(bytes, &mut pos).map(|v| v as usize) else {
			break;
		};
		let payload_start = pos;
		let Some(payload_end) = payload_start.checked_add(sec_len) else {
			break;
		};
		if payload_end > bytes.len() {
			break;
		}
		let payload = &bytes[payload_start..payload_end];
		let mut name = String::from(wasm_section_name(sec_id));
		if sec_id == 0 {
			let mut p = 0;
			if let Some(custom) = read_wasm_name(payload, &mut p)
				&& !custom.is_empty()
			{
				name = format!("custom:{custom}");
			}
		} else if sec_id == 2 {
			// Import section
			let mut p = 0;
			if let Some(count) = read_leb_u32(payload, &mut p) {
				for idx in 0..(count as usize).min(MAX_WASM_ENTRIES) {
					let Some(mod_name) = read_wasm_name(payload, &mut p) else {
						break;
					};
					let Some(field_name) = read_wasm_name(payload, &mut p) else {
						break;
					};
					let Some(&kind) = payload.get(p) else {
						break;
					};
					p += 1;
					// Skip import descriptor.
					let ok = match kind {
						0 => read_leb_u32(payload, &mut p).is_some(),
						1 => {
							p += 1;
							skip_wasm_limits(payload, &mut p)
						},
						2 => skip_wasm_limits(payload, &mut p),
						3 => {
							p = p.saturating_add(2);
							p <= payload.len()
						},
						_ => false,
					};
					imports.push(ImportInfo {
						ea:      (payload_start + idx) as u64,
						module:  mod_name,
						name:    field_name,
						ordinal: None,
						xrefs:   0,
					});
					if !ok {
						break;
					}
				}
			}
		} else if sec_id == 7 {
			// Export section
			let mut p = 0;
			if let Some(count) = read_leb_u32(payload, &mut p) {
				for _ in 0..(count as usize).min(MAX_WASM_ENTRIES) {
					let Some(exp_name) = read_wasm_name(payload, &mut p) else {
						break;
					};
					let Some(&kind) = payload.get(p) else {
						break;
					};
					p += 1;
					let Some(idx) = read_leb_u32(payload, &mut p) else {
						break;
					};
					let ea = u64::from(idx);
					exports.push(ExportInfo {
						ea,
						name: exp_name.clone(),
						ordinal: Some(ea),
						forwarder: None,
					});
					if kind == 0 {
						functions.push(FunctionInfo {
							ea,
							end_ea: ea,
							name: exp_name,
							demangled: None,
							size: 0,
							seg: String::from("code"),
							flags: Vec::new(),
							xrefs: 0,
							folder: None,
						});
					}
				}
			}
		}

		let class = if sec_id == 10 { "CODE" } else { "DATA" };
		let perm = if sec_id == 10 { "r-x" } else { "r--" };
		segments.push(SegmentInfo {
			name,
			start_ea: payload_start as u64,
			end_ea: payload_end as u64,
			file_offset: Some(payload_start as u64),
			perm: String::from(perm),
			class: String::from(class),
			bitness: 32,
		});
		pos = payload_end;
	}

	let meta = BinaryMeta {
		backend: None,
		backend_label: String::from("Static"),
		module: module.to_owned(),
		format: String::from("WebAssembly"),
		arch: String::from("wasm32"),
		bitness: 32,
		endian: String::from("little"),
		..BinaryMeta::default()
	};
	StaticSnapshot { meta, segments, functions, imports, exports, ..StaticSnapshot::default() }
}

fn skip_wasm_limits(buf: &[u8], pos: &mut usize) -> bool {
	let Some(&flags) = buf.get(*pos) else {
		return false;
	};
	*pos += 1;
	if read_leb_u32(buf, pos).is_none() {
		return false;
	}
	if flags & 1 != 0 && read_leb_u32(buf, pos).is_none() {
		return false;
	}
	true
}

// ---------------------------------------------------------------------------
// Finalization: strings, nav band, linear metrics, counts
// ---------------------------------------------------------------------------

fn slice_range(buf: &[u8], off: u64, len: u64) -> Option<&[u8]> {
	let start = usize::try_from(off).ok()?;
	let size = usize::try_from(len).ok()?;
	let end = start.checked_add(size)?;
	buf.get(start..end)
}

fn segment_name_for_ea(segments: &[SegmentInfo], ea: u64) -> String {
	segments
		.iter()
		.find(|s| ea >= s.start_ea && ea < s.end_ea)
		.map_or_else(String::new, |s| s.name.clone())
}

fn is_code_ea(segments: &[SegmentInfo], ea: u64) -> bool {
	segments
		.iter()
		.any(|s| ea >= s.start_ea && ea < s.end_ea && (s.class == "CODE" || s.perm.contains('x')))
}

fn finalize_snapshot(snap: &mut StaticSnapshot, bytes: &[u8]) {
	// If no segments were parsed (e.g. minimal binary), synthesize one flat file
	// segment.
	if snap.segments.is_empty() && !bytes.is_empty() {
		snap.segments.push(SegmentInfo {
			name:        String::from("RAW"),
			start_ea:    0,
			end_ea:      bytes.len() as u64,
			file_offset: Some(0),
			perm:        String::from("r--"),
			class:       String::from("DATA"),
			bitness:     snap.meta.bitness.max(32),
		});
	}

	// Deduplicate functions by EA and sort.
	snap.functions.sort_by_key(|f| f.ea);
	snap.functions.dedup_by_key(|f| f.ea);

	// Extract printable ASCII strings across file-backed segments.
	snap.strings = scan_strings(&snap.segments, bytes);

	// Compute VA bounds.
	let min_ea = snap.segments.iter().map(|s| s.start_ea).min().unwrap_or(0);
	let max_ea = snap
		.segments
		.iter()
		.map(|s| s.end_ea)
		.max()
		.unwrap_or(min_ea);
	snap.meta.min_ea = min_ea;
	snap.meta.max_ea = max_ea;
	let names_count = collect_static_names(snap).len() as u64;
	snap.meta.counts = BinaryCounts {
		functions: snap.functions.len() as u64,
		strings:   snap.strings.len() as u64,
		types:     0,
		imports:   snap.imports.len() as u64,
		exports:   snap.exports.len() as u64,
		segments:  snap.segments.len() as u64,
		names:     names_count,
		problems:  0,
	};

	// Build Navigation Band.
	snap.nav_band = build_nav_band(min_ea, max_ea, &snap.segments, &snap.functions, &snap.strings);

	// Build LinearMetrics (1 header row + ceil(seg_size / 16) data rows per
	// segment).
	let mut total_rows = 0u64;
	let mut spans = Vec::with_capacity(snap.segments.len());
	for seg in &snap.segments {
		let size = seg.end_ea.saturating_sub(seg.start_ea);
		let data_rows = size.div_ceil(BYTES_PER_ROW);
		let row_count = 1u64.saturating_add(data_rows);
		spans.push(LinearSegmentSpan {
			name: seg.name.clone(),
			start_ea: seg.start_ea,
			end_ea: seg.end_ea,
			start_row: total_rows,
			row_count,
		});
		total_rows = total_rows.saturating_add(row_count);
	}
	snap.linear_metrics = LinearMetrics { total_rows, segments: spans };
}

fn scan_strings(segments: &[SegmentInfo], bytes: &[u8]) -> Vec<StringInfo> {
	let mut out = Vec::new();
	// Scan non-code file-backed segments first (rodata/cstring/data), then code
	// segments if budget remains.
	let mut order: Vec<usize> = (0..segments.len()).collect();
	order.sort_by_key(|&i| i32::from(segments[i].class == "CODE"));

	for idx in order {
		if out.len() >= MAX_STRINGS {
			break;
		}
		let seg = &segments[idx];
		let Some(fo) = seg.file_offset else {
			continue;
		};
		let seg_len = seg.end_ea.saturating_sub(seg.start_ea);
		let Ok(start) = usize::try_from(fo) else {
			continue;
		};
		if start >= bytes.len() {
			continue;
		}
		let avail = (bytes.len() - start).min(usize::try_from(seg_len).unwrap_or(usize::MAX));
		let slice = &bytes[start..start + avail];

		let mut i = 0usize;
		while i < slice.len() && out.len() < MAX_STRINGS {
			if (0x20..=0x7e).contains(&slice[i]) {
				let run_start = i;
				while i < slice.len() && (0x20..=0x7e).contains(&slice[i]) {
					i += 1;
				}
				let run_len = i - run_start;
				if run_len >= MIN_STRING_LEN {
					let preview_len = run_len.min(MAX_STRING_PREVIEW);
					let text =
						String::from_utf8_lossy(&slice[run_start..run_start + preview_len]).into_owned();
					out.push(StringInfo {
						ea: seg.start_ea.saturating_add(run_start as u64),
						text,
						len: run_len as u32,
						encoding: String::from("ascii"),
						seg: seg.name.clone(),
						xrefs: 0,
					});
				}
			} else {
				i += 1;
			}
		}
	}
	out.sort_by_key(|s| s.ea);
	out
}

fn build_nav_band(
	min_ea: u64,
	max_ea: u64,
	segments: &[SegmentInfo],
	functions: &[FunctionInfo],
	strings: &[StringInfo],
) -> NavBand {
	if max_ea <= min_ea || segments.is_empty() {
		return NavBand { min_ea, max_ea, buckets: Vec::new(), segments: segments.to_vec() };
	}
	let span = max_ea - min_ea;
	let count = (span as usize).clamp(1, NAV_BAND_BUCKETS);
	let mut buckets = Vec::with_capacity(count);

	for i in 0..count {
		let b_start = min_ea + ((span as u128 * i as u128) / count as u128) as u64;
		let b_end = min_ea + ((span as u128 * (i + 1) as u128) / count as u128) as u64;
		let mid = b_start + (b_end.saturating_sub(b_start) / 2);

		let kind = if let Some(seg) = segments
			.iter()
			.find(|s| mid >= s.start_ea && mid < s.end_ea)
		{
			if seg.class == "CODE" {
				if functions.binary_search_by_key(&b_start, |f| f.ea).is_ok()
					|| functions
						.iter()
						.any(|f| f.ea < b_end && f.end_ea.max(f.ea + 1) > b_start)
				{
					NavBandKind::RegularFunc
				} else {
					NavBandKind::Instruction
				}
			} else if seg.class == "EXTERN" {
				NavBandKind::External
			} else if seg.class == "BSS" {
				NavBandKind::Unexplored
			} else if strings
				.binary_search_by(|s| {
					if s.ea >= b_end {
						std::cmp::Ordering::Greater
					} else if s.ea.saturating_add(u64::from(s.len)) <= b_start {
						std::cmp::Ordering::Less
					} else {
						std::cmp::Ordering::Equal
					}
				})
				.is_ok()
			{
				NavBandKind::String
			} else {
				NavBandKind::Data
			}
		} else {
			NavBandKind::Hole
		};
		buckets.push(NavBandBucket { kind, start_ea: b_start, end_ea: b_end });
	}

	NavBand { min_ea, max_ea, buckets, segments: segments.to_vec() }
}

#[cfg(test)]
mod tests {
	use super::*;

	fn minimal_elf64() -> Vec<u8> {
		let mut buf = vec![0u8; 512];
		buf[0..4].copy_from_slice(b"\x7fELF");
		buf[4] = 2; // ELF64
		buf[5] = 1; // LE
		buf[6] = 1; // version
		buf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
		buf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
		buf[24..32].copy_from_slice(&0x40_1000u64.to_le_bytes()); // e_entry
		buf[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
		buf[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
		buf[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum

		// Program header at offset 64: PT_LOAD covering offset 256..320 at VA
		// 0x401000
		let ph = 64;
		buf[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
		buf[ph + 4..ph + 8].copy_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
		buf[ph + 8..ph + 16].copy_from_slice(&256u64.to_le_bytes()); // p_offset
		buf[ph + 16..ph + 24].copy_from_slice(&0x40_1000u64.to_le_bytes()); // p_vaddr
		buf[ph + 32..ph + 40].copy_from_slice(&64u64.to_le_bytes()); // p_filesz
		buf[ph + 40..ph + 48].copy_from_slice(&64u64.to_le_bytes()); // p_memsz

		buf[256..270].copy_from_slice(b"Hello, Static!");
		buf
	}

	fn minimal_pe64() -> Vec<u8> {
		let mut buf = vec![0u8; 512];
		buf[0] = b'M';
		buf[1] = b'Z';
		buf[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
		buf[0x80..0x84].copy_from_slice(b"PE\0\0");
		let coff = 0x84;
		buf[coff..coff + 2].copy_from_slice(&0x8664u16.to_le_bytes()); // AMD64
		buf[coff + 2..coff + 4].copy_from_slice(&1u16.to_le_bytes()); // 1 section
		buf[coff + 16..coff + 18].copy_from_slice(&0x80u16.to_le_bytes()); // opt header size
		let opt = coff + 20;
		buf[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes()); // PE32+
		buf[opt + 16..opt + 20].copy_from_slice(&0x1000u32.to_le_bytes()); // Entry RVA
		buf[opt + 24..opt + 32].copy_from_slice(&0x1_4000_0000u64.to_le_bytes()); // ImageBase
		let sec = opt + 0x80;
		buf[sec..sec + 5].copy_from_slice(b".text");
		buf[sec + 8..sec + 12].copy_from_slice(&32u32.to_le_bytes()); // VirtualSize
		buf[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualAddress
		buf[sec + 16..sec + 20].copy_from_slice(&32u32.to_le_bytes()); // SizeOfRawData
		buf[sec + 20..sec + 24].copy_from_slice(&0x180u32.to_le_bytes()); // PointerToRawData
		buf[sec + 36..sec + 40].copy_from_slice(&0x6000_0020u32.to_le_bytes()); // RX CODE
		buf[0x180..0x18c].copy_from_slice(b"PE_CODE_TEXT");
		buf
	}

	fn minimal_macho64() -> Vec<u8> {
		let mut buf = vec![0u8; 256];
		buf[0..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]); // MH_MAGIC_64 LE
		buf[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes()); // ARM64
		buf[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds = 1
		buf[20..24].copy_from_slice(&72u32.to_le_bytes()); // sizeofcmds
		let lc = 32;
		buf[lc..lc + 4].copy_from_slice(&0x19u32.to_le_bytes()); // LC_SEGMENT_64
		buf[lc + 4..lc + 8].copy_from_slice(&72u32.to_le_bytes());
		buf[lc + 8..lc + 14].copy_from_slice(b"__TEXT");
		buf[lc + 24..lc + 32].copy_from_slice(&0x1_0000_0000u64.to_le_bytes()); // vmaddr
		buf[lc + 32..lc + 40].copy_from_slice(&64u64.to_le_bytes()); // vmsize
		buf[lc + 40..lc + 48].copy_from_slice(&128u64.to_le_bytes()); // fileoff
		buf[lc + 48..lc + 56].copy_from_slice(&64u64.to_le_bytes()); // filesize
		buf[lc + 60..lc + 64].copy_from_slice(&5u32.to_le_bytes()); // R-X
		buf[128..141].copy_from_slice(b"MachO_String!");
		buf
	}

	fn minimal_wasm() -> Vec<u8> {
		let mut buf = Vec::new();
		buf.extend_from_slice(b"\0asm\x01\0\0\0");
		// Export section (id 7): 1 export "run" func 0
		let mut exp = Vec::new();
		exp.push(1); // count
		exp.push(3); // name len
		exp.extend_from_slice(b"run");
		exp.push(0); // kind = func
		exp.push(0); // index = 0
		buf.push(7);
		buf.push(exp.len() as u8);
		buf.extend_from_slice(&exp);
		buf
	}

	#[test]
	fn sniffing_recognizes_elf_macho_pe_wasm_and_rejects_text() {
		assert!(is_executable_header(&minimal_elf64()));
		assert!(is_executable_header(&minimal_pe64()));
		assert!(is_executable_header(&minimal_macho64()));
		assert!(is_executable_header(&minimal_wasm()));
		assert!(!is_executable_header(b"MZshort"));
		assert!(!is_executable_header(b"#!/bin/sh\necho hi\n"));
		assert!(is_supported_binary(Path::new("foo.i64"), b"IDA1"));
		assert!(!is_supported_binary(Path::new("model.obj"), b"v 1.0 2.0 3.0\nf 1 2 3\n"));
	}

	#[test]
	fn analyze_static_parses_elf_pe_macho_wasm_and_slices_linear_rows() {
		let elf = minimal_elf64();
		let snap = analyze_static_bytes("app", Path::new("app"), &elf, None).unwrap();
		assert_eq!(snap.meta.format, "ELF64");
		assert_eq!(snap.meta.arch, "x86_64");
		assert_eq!(snap.meta.entry_ea, 0x40_1000);
		assert_eq!(snap.segments.len(), 1);
		assert!(snap.strings.iter().any(|s| s.text == "Hello, Static!"));
		assert!(!snap.nav_band.buckets.is_empty());

		// 1 header row + 64/16 = 4 data rows = 5 rows total
		assert_eq!(snap.linear_metrics.total_rows, 5);
		let slice = static_linear_slice(&snap, &elf, 0, 10);
		assert_eq!(slice.rows.len(), 5);
		assert_eq!(slice.rows[0].kind, LinearRowKind::SegmentHeader);
		assert_eq!(slice.rows[1].kind, LinearRowKind::Data);
		assert_eq!(slice.rows[1].ea, 0x40_1000);
		assert!(
			slice.rows[1]
				.comment
				.as_deref()
				.unwrap()
				.starts_with("Hello, Static!")
		);

		let pe = minimal_pe64();
		let pe_snap = analyze_static_bytes("app.exe", Path::new("app.exe"), &pe, None).unwrap();
		assert_eq!(pe_snap.meta.format, "PE32+");
		assert_eq!(pe_snap.meta.entry_ea, 0x1_4000_1000);
		assert!(pe_snap.strings.iter().any(|s| s.text == "PE_CODE_TEXT"));

		let macho = minimal_macho64();
		let m_snap = analyze_static_bytes("macho", Path::new("macho"), &macho, None).unwrap();
		assert_eq!(m_snap.meta.format, "Mach-O 64");
		assert_eq!(m_snap.meta.arch, "arm64");
		assert!(m_snap.strings.iter().any(|s| s.text == "MachO_String!"));

		let wasm = minimal_wasm();
		let w_snap = analyze_static_bytes("mod.wasm", Path::new("mod.wasm"), &wasm, None).unwrap();
		assert_eq!(w_snap.meta.format, "WebAssembly");
		assert_eq!(w_snap.exports.len(), 1);
		assert_eq!(w_snap.exports[0].name, "run");
	}

	#[test]
	fn elf_reads_one_symbol_table_of_each_kind() {
		const STRTAB: &[u8] = b"\0exported\0puts\0local\0";
		let symbol = |name: u32, info: u8, shndx: u16, value: u64| {
			let mut sym = [0u8; 24];
			sym[0..4].copy_from_slice(&name.to_le_bytes());
			sym[4] = info;
			sym[6..8].copy_from_slice(&shndx.to_le_bytes());
			sym[8..16].copy_from_slice(&value.to_le_bytes());
			sym
		};
		let section = |sh_type: u32, offset: usize, size: usize| {
			let mut sec = [0u8; 64];
			sec[4..8].copy_from_slice(&sh_type.to_le_bytes());
			sec[24..32].copy_from_slice(&(offset as u64).to_le_bytes());
			sec[32..40].copy_from_slice(&(size as u64).to_le_bytes());
			sec[40..44].copy_from_slice(&1u32.to_le_bytes()); // sh_link = string table
			sec[56..64].copy_from_slice(&24u64.to_le_bytes()); // sh_entsize
			sec
		};

		let mut elf = minimal_elf64();
		let strtab = elf.len();
		elf.extend_from_slice(STRTAB);
		let dynsym = elf.len();
		elf.extend_from_slice(&symbol(1, 0x12, 1, 0x40_1010)); // GLOBAL FUNC "exported"
		elf.extend_from_slice(&symbol(10, 0x12, 0, 0)); // undefined GLOBAL FUNC "puts"
		let symtab = elf.len();
		elf.extend_from_slice(&symbol(15, 0x02, 1, 0x40_1020)); // LOCAL FUNC "local"
		let shoff = elf.len();
		let sections = [
			section(0, 0, 0),
			section(3, strtab, STRTAB.len()),
			section(11, dynsym, 0), // empty: must not hide the real table
			section(11, dynsym, 48),
			section(11, dynsym, 48), // alias
			section(2, symtab, 24),
			section(11, dynsym, 48), // alias
		];
		elf.extend_from_slice(sections.as_flattened());
		elf[40..48].copy_from_slice(&(shoff as u64).to_le_bytes()); // e_shoff
		elf[58..60].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
		elf[60..62].copy_from_slice(&(sections.len() as u16).to_le_bytes()); // e_shnum

		let snap = analyze_static_bytes("app", Path::new("app"), &elf, None).unwrap();
		let exports: Vec<_> = snap.exports.iter().map(|e| e.name.as_str()).collect();
		let imports: Vec<_> = snap.imports.iter().map(|i| i.name.as_str()).collect();
		assert_eq!(exports, ["exported"]);
		assert_eq!(imports, ["puts"]);
		assert!(snap.functions.iter().any(|f| f.name == "local"));
	}

	fn sample_snapshot() -> StaticSnapshot {
		StaticSnapshot {
			meta: BinaryMeta {
				base_ea: 0x40_0000,
				min_ea: 0x40_1000,
				max_ea: 0x40_4000,
				entry_ea: 0x40_1000,
				..BinaryMeta::default()
			},
			segments: vec![
				SegmentInfo {
					name:        String::from(".text"),
					start_ea:    0x40_1000,
					end_ea:      0x40_2000,
					file_offset: Some(0x1000),
					perm:        String::from("r-x"),
					class:       String::from("CODE"),
					bitness:     64,
				},
				SegmentInfo {
					name:        String::from(".rodata"),
					start_ea:    0x40_2000,
					end_ea:      0x40_3000,
					file_offset: Some(0x2000),
					perm:        String::from("r--"),
					class:       String::from("CONST"),
					bitness:     64,
				},
				SegmentInfo {
					name:        String::from(".bss"),
					start_ea:    0x40_3000,
					end_ea:      0x40_4000,
					file_offset: None,
					perm:        String::from("rw-"),
					class:       String::from("BSS"),
					bitness:     64,
				},
			],
			functions: vec![
				FunctionInfo {
					ea:        0x40_1000,
					end_ea:    0x40_1040,
					name:      String::from("main"),
					demangled: None,
					size:      0x40,
					seg:       String::from(".text"),
					flags:     Vec::new(),
					xrefs:     0,
					folder:    None,
				},
				FunctionInfo {
					ea:        0x40_1100,
					end_ea:    0x40_1180,
					name:      String::from("helper"),
					demangled: None,
					size:      0x80,
					seg:       String::from(".text"),
					flags:     Vec::new(),
					xrefs:     0,
					folder:    None,
				},
			],
			strings: vec![StringInfo {
				ea:       0x40_2010,
				text:     String::from("hello"),
				len:      5,
				encoding: String::from("ascii"),
				seg:      String::from(".rodata"),
				xrefs:    0,
			}],
			imports: vec![ImportInfo {
				ea:      0x40_2f00,
				module:  String::from("libc.so.6"),
				name:    String::from("puts"),
				ordinal: None,
				xrefs:   0,
			}],
			exports: vec![
				ExportInfo {
					ea:        0x40_1000,
					name:      String::from("main"),
					ordinal:   None,
					forwarder: None,
				},
				ExportInfo {
					ea:        0x40_2080,
					name:      String::from("g_table"),
					ordinal:   None,
					forwarder: None,
				},
			],
			..StaticSnapshot::default()
		}
	}

	#[test]
	fn static_eval_expr_arithmetic_literals_and_symbols() {
		let snap = sample_snapshot();

		let r = static_eval_expr(&snap, "0x10 + 2 * (3 + 4)", None);
		assert!(r.ok);
		assert_eq!(r.value, Some(30));
		assert_eq!(r.hex, "0x1e");
		assert_eq!(r.dec, "30");
		assert_eq!(r.bin, "0b11110");
		assert_eq!(r.oct, "0o36");

		let r_hex_suffix = static_eval_expr(&snap, "100h - 0b1000 + 0o10", None);
		assert!(r_hex_suffix.ok);
		assert_eq!(r_hex_suffix.value, Some(0x100));

		let r_sym = static_eval_expr(&snap, "main + 0x10", None);
		assert!(r_sym.ok);
		assert_eq!(r_sym.value, Some(0x40_1010));
		assert_eq!(r_sym.symbol.as_deref(), Some("main+0x10"));

		let r_here = static_eval_expr(&snap, "$ + 4", Some(0x40_1100));
		assert!(r_here.ok);
		assert_eq!(r_here.value, Some(0x40_1104));
		assert_eq!(r_here.symbol.as_deref(), Some("helper+0x4"));

		let r_bit = static_eval_expr(&snap, "(1 << 8) | 0xff ^ 0x0f & 0xff", None);
		assert!(r_bit.ok);
		assert_eq!(r_bit.value, Some(0x1f0));

		let r_char = static_eval_expr(&snap, "'A'", None);
		assert!(r_char.ok);
		assert_eq!(r_char.value, Some(0x41));
		assert_eq!(r_char.ascii, "A");

		let r_neg = static_eval_expr(&snap, "-1", None);
		assert!(r_neg.ok);
		assert_eq!(r_neg.value, Some(u64::MAX));
		assert_eq!(r_neg.signed, Some(-1));

		for (expr, value) in [("-~5", 6), ("~-5", 4), ("! - 0", 1), ("-!0", u64::MAX), ("2 - -+3", 5)]
		{
			assert_eq!(static_eval_expr(&snap, expr, None).value, Some(value), "{expr}");
		}
		let long_run = format!("{}1", "- ".repeat(200_001));
		assert_eq!(static_eval_expr(&snap, &long_run, None).value, Some(u64::MAX));

		let r_div0 = static_eval_expr(&snap, "10 / 0", None);
		assert!(!r_div0.ok);
		assert!(
			r_div0
				.error
				.as_deref()
				.unwrap()
				.contains("division by zero")
		);

		let r_bad = static_eval_expr(&snap, "unknown_sym + 1", None);
		assert!(!r_bad.ok);
		assert!(r_bad.error.is_some());
	}

	#[test]
	fn static_list_names_merges_filters_sorts_and_paginates() {
		let snap = sample_snapshot();

		// main appears in functions + exports -> deduplicated with is_public =
		// true
		let all = static_list_names(&snap, 0, 50, None, ListSort::Address);
		assert_eq!(all.total, 4);
		assert_eq!(all.items[0].name, "main");
		assert_eq!(all.items[0].kind, "func");
		assert!(all.items[0].is_public);
		assert_eq!(all.items[1].name, "helper");
		assert_eq!(all.items[2].name, "g_table");
		assert_eq!(all.items[2].kind, "export");
		assert_eq!(all.items[3].name, "puts");
		assert_eq!(all.items[3].kind, "import");

		let by_name = static_list_names(&snap, 0, 2, None, ListSort::Name);
		assert_eq!(by_name.total, 4);
		assert_eq!(by_name.items.len(), 2);
		assert_eq!(by_name.items[0].name, "g_table");
		assert_eq!(by_name.items[1].name, "helper");

		let filtered = static_list_names(&snap, 0, 10, Some("PUT"), ListSort::Address);
		assert_eq!(filtered.total, 1);
		assert_eq!(filtered.items[0].name, "puts");
	}

	#[test]
	fn static_find_next_scans_forward_and_backward() {
		let snap = sample_snapshot();

		assert_eq!(static_find_next(&snap, 0x40_1000, FindNextKind::Code, false), Some(0x40_1100));
		assert_eq!(static_find_next(&snap, 0x40_1100, FindNextKind::Code, true), Some(0x40_1000));
		assert_eq!(static_find_next(&snap, 0x40_1000, FindNextKind::Data, false), Some(0x40_2000));
		assert_eq!(static_find_next(&snap, 0x40_2000, FindNextKind::Data, false), Some(0x40_2010));
		assert_eq!(
			static_find_next(&snap, 0x40_2000, FindNextKind::Unexplored, false),
			Some(0x40_3000)
		);
		assert_eq!(
			static_find_next(&snap, 0x40_1000, FindNextKind::Explored, false),
			Some(0x40_1100)
		);
		assert_eq!(static_find_next(&snap, 0x40_1000, FindNextKind::Error, false), None);
		assert_eq!(static_find_next(&snap, 0x40_1000, FindNextKind::Suspicious, false), None);
	}
}
