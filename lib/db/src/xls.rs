//! Legacy Excel workbooks (`.xls`, OLE2 Compound File Binary + BIFF5/BIFF8) as
//! SQLite virtual tables ([`crate::format::XLS`], module `xls`).
//!
//! Opening an `.xls` workbook through [`crate::sqlite::conn::Conn`] creates one
//! read-only virtual table per worksheet, named after the sheet (deduplicated
//! case-insensitively). Direct SQL can also attach a single sheet:
//!
//! ```sql
//! CREATE VIRTUAL TABLE sales USING xls('book.xls', sheet='Sales');
//! CREATE VIRTUAL TABLE raw USING xls('book.xls', index=1, header=no);
//! ```
//!
//! Both the OLE2 container reader and the BIFF5/BIFF8 record parser enforce
//! strict bounds checks, sector-chain cycle guards, and cell/row/byte ceilings
//! so truncated, cyclic, or adversarial inputs cannot panic or exhaust memory.

use std::{collections::BTreeMap, fmt, path::Path, sync::Arc};

use encoding_rs::Encoding;
use stencil_hash::{HashMap, HashSet};

use crate::{
	spreadsheet::{
		CellValue, DateKind, MAX_COLS, MAX_ROWS, MAX_TOTAL_CELLS, OpenArgs, OpenedSheet, SheetTable,
		builtin_date_kind, classify_custom_format, dedup_sheet_tables, excel_serial_to_iso,
		parse_options, read_file_bounded,
	},
	table::{Error, Table},
};

/// OLE2 Compound File Binary signature (`D0 CF 11 E0 A1 B1 1A E1`).
const OLE2_MAGIC: [u8; 8] = [0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1];

/// Highest valid regular sector ID in MS-CFB.
const MAXREGSECT: u32 = 0xffff_fffa;

/// MS-CFB end-of-chain marker.
const ENDOFCHAIN: u32 = 0xffff_fffe;

/// MS-CFB free/unallocated sector marker.
const FREESECT: u32 = 0xffff_ffff;

/// Maximum decompressed/extracted stream size read from an OLE2 container (128
/// MiB).
const MAX_STREAM_BYTES: usize = 128 << 20;

/// Decoded cell slots and owned text across all requested worksheets.
const MAX_WORKBOOK_BYTES: usize = 256 << 20;

/// Maximum FAT sectors accepted in one OLE2 container.
const MAX_FAT_SECTORS: usize = 65_536;

/// Maximum DIFAT sectors followed in one OLE2 container.
const MAX_DIFAT_SECTORS: usize = 4_096;

/// Maximum directory sectors followed in one OLE2 container.
const MAX_DIR_SECTORS: usize = 4_096;

/// Maximum unique strings accepted in a BIFF8 `SST` table.
const MAX_SST_ENTRIES: usize = 2_000_000;

/// Maximum BIFF records processed in a single substream.
const MAX_SUBSTREAM_RECORDS: usize = 8_000_000;

/// Maximum worksheet count accepted in one workbook.
const MAX_SHEETS: usize = 1_024;

// BIFF5 / BIFF8 record identifiers.
const REC_FORMULA: u16 = 0x0006;
const REC_EOF: u16 = 0x000a;
const REC_DATEMODE: u16 = 0x0022;
const REC_FILEPASS: u16 = 0x002f;
const REC_CONTINUE: u16 = 0x003c;
const REC_CODEPAGE: u16 = 0x0042;
const REC_BOUNDSHEET: u16 = 0x0085;
const REC_MULRK: u16 = 0x00bd;
const REC_MULBLANK: u16 = 0x00be;
const REC_RSTRING: u16 = 0x00d6;
const REC_XF: u16 = 0x00e0;
const REC_SST: u16 = 0x00fc;
const REC_LABELSST: u16 = 0x00fd;
const REC_BLANK: u16 = 0x0201;
const REC_NUMBER: u16 = 0x0203;
const REC_LABEL: u16 = 0x0204;
const REC_BOOLERR: u16 = 0x0205;
const REC_FORMULA_BIFF3: u16 = 0x0206;
const REC_STRING: u16 = 0x0207;
const REC_ARRAY: u16 = 0x0221;
const REC_TABLE: u16 = 0x0236;
const REC_RK: u16 = 0x027e;
const REC_FORMULA_BIFF4: u16 = 0x0406;
const REC_FORMAT: u16 = 0x041e;
const REC_SHRFMLA: u16 = 0x04bc;
const REC_BOF: u16 = 0x0809;

/// Format-specific error wrapped inside [`Error::Format`].
#[derive(Debug)]
enum XlsError {
	InvalidOle2(&'static str),
	MissingWorkbookStream,
	InvalidBiff(&'static str),
	Encrypted,
	NoSheets,
	SheetNotFound(String),
	SheetIndexOutOfRange { index: usize, count: usize },
	TooLarge(&'static str),
}

impl fmt::Display for XlsError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::InvalidOle2(detail) => write!(f, "invalid OLE2 container: {detail}"),
			Self::MissingWorkbookStream => {
				f.write_str("OLE2 container has no Workbook or Book stream")
			},
			Self::InvalidBiff(detail) => write!(f, "malformed BIFF workbook: {detail}"),
			Self::Encrypted => f.write_str("password-protected XLS workbooks are not supported"),
			Self::NoSheets => f.write_str("workbook contains no worksheets"),
			Self::SheetNotFound(name) => write!(f, "worksheet '{name}' not found"),
			Self::SheetIndexOutOfRange { index, count } => {
				write!(f, "worksheet index {index} out of range (workbook has {count} sheets)")
			},
			Self::TooLarge(detail) => write!(f, "workbook exceeds safety limits: {detail}"),
		}
	}
}

impl std::error::Error for XlsError {}

fn format_err(path: &Path, err: XlsError) -> Error {
	Error::Format { path: path.to_owned(), format: "XLS", source: Box::new(err) }
}

/// Opens a single worksheet of an `.xls` workbook as a [`Table`].
///
/// Options: `sheet='<name>'`, `index=<0-based>`, `header=yes|no`.
pub fn open(path: &Path, options: &[(String, String)]) -> Result<Arc<dyn Table>, Error> {
	let _span = tracing::debug_span!("xls_open", path = %path.display()).entered();
	let args = parse_options(options)?;
	let bytes = read_file_bounded(path, "XLS")?;
	let table = parse_xls_selected(&bytes, path, &args).map_err(|e| format_err(path, e))?;
	Ok(Arc::new(table))
}

/// Opens every worksheet of an `.xls` workbook in workbook order.
pub fn open_xls_sheets(path: &Path) -> Result<Vec<OpenedSheet>, Error> {
	let _span = tracing::debug_span!("xls_open_sheets", path = %path.display()).entered();
	let bytes = read_file_bounded(path, "XLS")?;
	let parsed = parse_xls_all(&bytes, path).map_err(|e| format_err(path, e))?;
	Ok(dedup_sheet_tables(parsed))
}

fn parse_xls_all(bytes: &[u8], path: &Path) -> Result<Vec<(String, SheetTable)>, XlsError> {
	let stream = extract_workbook_stream(bytes)?;
	let globals = parse_globals(&stream)?;
	if globals.sheets.is_empty() {
		return Err(XlsError::NoSheets);
	}
	let mut out = Vec::with_capacity(globals.sheets.len());
	let mut budget = SheetBudget::FULL;
	for sheet in &globals.sheets {
		let rows = parse_worksheet(&stream, sheet, &globals, &mut budget)?;
		let table = SheetTable::from_rows_checked(path, rows, true).map_err(XlsError::TooLarge)?;
		out.push((sheet.name.clone(), table));
	}
	Ok(out)
}

fn parse_xls_selected(bytes: &[u8], path: &Path, args: &OpenArgs) -> Result<SheetTable, XlsError> {
	let stream = extract_workbook_stream(bytes)?;
	let globals = parse_globals(&stream)?;
	let sheet = select_sheet(&globals.sheets, args)?;
	let mut budget = SheetBudget::FULL;
	let rows = parse_worksheet(&stream, sheet, &globals, &mut budget)?;
	SheetTable::from_rows_checked(path, rows, args.header).map_err(XlsError::TooLarge)
}

fn select_sheet<'a>(sheets: &'a [BoundSheet], args: &OpenArgs) -> Result<&'a BoundSheet, XlsError> {
	if sheets.is_empty() {
		return Err(XlsError::NoSheets);
	}
	if let Some(name) = &args.sheet {
		return sheets
			.iter()
			.find(|s| s.name == *name)
			.or_else(|| sheets.iter().find(|s| s.name.eq_ignore_ascii_case(name)))
			.ok_or_else(|| XlsError::SheetNotFound(name.clone()));
	}
	let index = args.index.unwrap_or(0);
	sheets
		.get(index)
		.ok_or(XlsError::SheetIndexOutOfRange { index, count: sheets.len() })
}

// ----------------------------------------------------------------- OLE2 / CFB

struct Ole2Container<'a> {
	data:                &'a [u8],
	major_version:       u16,
	sector_size:         usize,
	mini_sector_size:    usize,
	mini_stream_cutoff:  u64,
	first_dir_sector:    u32,
	first_minifat_sect:  u32,
	num_minifat_sectors: u32,
	fat:                 Vec<u32>,
}

struct DirEntry {
	name:         String,
	object_type:  u8,
	start_sector: u32,
	stream_size:  u64,
}

/// Extracts the `"Workbook"` (BIFF8) or `"Book"` (BIFF5) stream from an OLE2
/// Compound File Binary container.
fn extract_workbook_stream(data: &[u8]) -> Result<Vec<u8>, XlsError> {
	let cfb = Ole2Container::parse(data)?;
	let entries = cfb.read_directory()?;
	let root = entries.first().filter(|e| e.object_type == 5);

	// Prefer `Workbook` (BIFF8) over `Book` (BIFF5), matching
	// case-insensitively.
	let mut book_fallback: Option<&DirEntry> = None;
	let mut chosen: Option<&DirEntry> = None;
	for entry in entries.iter().skip(1) {
		if entry.object_type != 2 {
			continue;
		}
		if entry.name.eq_ignore_ascii_case("Workbook") {
			chosen = Some(entry);
			break;
		}
		if book_fallback.is_none() && entry.name.eq_ignore_ascii_case("Book") {
			book_fallback = Some(entry);
		}
	}
	let stream_entry = chosen
		.or(book_fallback)
		.ok_or(XlsError::MissingWorkbookStream)?;
	cfb.read_stream(stream_entry, root)
}

impl<'a> Ole2Container<'a> {
	fn parse(data: &'a [u8]) -> Result<Self, XlsError> {
		if data.len() < 512 {
			return Err(XlsError::InvalidOle2("file is shorter than 512-byte CFB header"));
		}
		if data[..8] != OLE2_MAGIC {
			return Err(XlsError::InvalidOle2("missing OLE2 signature"));
		}
		let major_version = read_u16(data, 26)?;
		let byte_order = read_u16(data, 28)?;
		if byte_order != 0xfffe {
			return Err(XlsError::InvalidOle2("invalid CFB byte-order mark"));
		}
		let sector_shift = read_u16(data, 30)?;
		let sector_size = match sector_shift {
			9 => 512_usize,
			12 => 4096_usize,
			_ => return Err(XlsError::InvalidOle2("unsupported CFB sector shift")),
		};
		if data.len() < sector_size {
			return Err(XlsError::InvalidOle2("truncated CFB header sector"));
		}
		let mini_sector_shift = read_u16(data, 32)?;
		if !(4..=sector_shift).contains(&mini_sector_shift) {
			return Err(XlsError::InvalidOle2("invalid CFB mini-sector shift"));
		}
		let mini_sector_size = 1_usize << usize::from(mini_sector_shift);

		let num_fat_sectors = read_u32(data, 44)? as usize;
		let first_dir_sector = read_u32(data, 48)?;
		let mini_stream_cutoff = u64::from(read_u32(data, 56)?);
		let first_minifat_sect = read_u32(data, 60)?;
		let num_minifat_sectors = read_u32(data, 64)?;
		let first_difat_sect = read_u32(data, 68)?;
		let num_difat_sectors = read_u32(data, 72)? as usize;

		if num_fat_sectors > MAX_FAT_SECTORS {
			return Err(XlsError::TooLarge("OLE2 FAT sector count exceeds limit"));
		}
		if num_difat_sectors > MAX_DIFAT_SECTORS {
			return Err(XlsError::TooLarge("OLE2 DIFAT sector count exceeds limit"));
		}

		let mut fat_sector_ids = Vec::with_capacity(num_fat_sectors.min(109));
		for i in 0..109_usize {
			let id = read_u32(data, 76 + i * 4)?;
			if id <= MAXREGSECT {
				fat_sector_ids.push(id);
			}
		}

		// Follow optional DIFAT chain for containers with more than 109 FAT
		// sectors.
		let mut difat_sector = first_difat_sect;
		let mut difat_seen = HashSet::default();
		let mut difat_steps = 0_usize;
		let entries_per_difat = (sector_size / 4).saturating_sub(1);
		while difat_sector <= MAXREGSECT && difat_steps < num_difat_sectors {
			if !difat_seen.insert(difat_sector) {
				return Err(XlsError::InvalidOle2("cycle detected in DIFAT chain"));
			}
			let slice = sector_slice(data, sector_size, difat_sector)?;
			for i in 0..entries_per_difat {
				let id = read_u32(slice, i * 4)?;
				if id <= MAXREGSECT {
					if fat_sector_ids.len() >= MAX_FAT_SECTORS {
						return Err(XlsError::TooLarge("OLE2 FAT sector count exceeds limit"));
					}
					fat_sector_ids.push(id);
				}
			}
			difat_sector = read_u32(slice, entries_per_difat * 4)?;
			difat_steps += 1;
		}

		let entries_per_sector = sector_size / 4;
		let fat_len = fat_sector_ids
			.len()
			.checked_mul(entries_per_sector)
			.ok_or(XlsError::TooLarge("FAT table size overflow"))?;
		let mut fat = Vec::with_capacity(fat_len.min(65_536));
		for fat_sect in fat_sector_ids {
			let slice = sector_slice(data, sector_size, fat_sect)?;
			for i in 0..entries_per_sector {
				fat.push(read_u32(slice, i * 4)?);
			}
		}

		Ok(Self {
			data,
			major_version,
			sector_size,
			mini_sector_size,
			mini_stream_cutoff,
			first_dir_sector,
			first_minifat_sect,
			num_minifat_sectors,
			fat,
		})
	}

	fn read_fat_chain(
		&self,
		start_sector: u32,
		expected_bytes: Option<usize>,
		max_sectors: usize,
	) -> Result<Vec<u8>, XlsError> {
		if start_sector == ENDOFCHAIN || start_sector == FREESECT {
			return Ok(Vec::new());
		}
		let cap = expected_bytes.unwrap_or(self.sector_size).min(1 << 20);
		let mut out = Vec::with_capacity(cap);
		let mut seen = HashSet::default();
		let mut current = start_sector;
		let mut steps = 0_usize;

		while current != ENDOFCHAIN && current != FREESECT {
			if current > MAXREGSECT {
				return Err(XlsError::InvalidOle2("invalid sector reference in FAT chain"));
			}
			if !seen.insert(current) {
				return Err(XlsError::InvalidOle2("cycle detected in FAT chain"));
			}
			steps += 1;
			if steps > max_sectors {
				return Err(XlsError::TooLarge("FAT sector chain exceeds limit"));
			}
			let remaining = expected_bytes.map(|n| n.saturating_sub(out.len()));
			let slice = sector_slice_partial(self.data, self.sector_size, current, remaining)?;
			let take = remaining.map_or(slice.len(), |rem| rem.min(slice.len()));
			if out.len().saturating_add(take) > MAX_STREAM_BYTES {
				return Err(XlsError::TooLarge("OLE2 stream exceeds size limit"));
			}
			out.extend_from_slice(&slice[..take]);
			if expected_bytes.is_some_and(|n| out.len() >= n) {
				break;
			}
			current = self
				.fat
				.get(current as usize)
				.copied()
				.ok_or(XlsError::InvalidOle2("FAT chain points past end of FAT"))?;
		}

		if let Some(expected) = expected_bytes
			&& out.len() < expected
		{
			return Err(XlsError::InvalidOle2("truncated OLE2 stream"));
		}
		Ok(out)
	}

	fn read_directory(&self) -> Result<Vec<DirEntry>, XlsError> {
		let dir_bytes = self.read_fat_chain(self.first_dir_sector, None, MAX_DIR_SECTORS)?;
		if dir_bytes.len() < 128 {
			return Err(XlsError::InvalidOle2("missing directory entries"));
		}
		let mut entries = Vec::with_capacity(dir_bytes.len() / 128);
		for chunk in dir_bytes.as_chunks::<128>().0 {
			let name_len = usize::from(read_u16(chunk, 64)?).min(64);
			let object_type = chunk[66];
			let start_sector = read_u32(chunk, 116)?;
			let stream_size = if self.major_version >= 4 {
				read_u64(chunk, 120)?
			} else {
				u64::from(read_u32(chunk, 120)?)
			};
			let name = if object_type == 0 || name_len < 2 {
				String::new()
			} else {
				decode_dir_name(&chunk[..name_len])
			};
			entries.push(DirEntry { name, object_type, start_sector, stream_size });
		}
		Ok(entries)
	}

	fn read_stream(&self, entry: &DirEntry, root: Option<&DirEntry>) -> Result<Vec<u8>, XlsError> {
		let size = usize::try_from(entry.stream_size)
			.map_err(|_| XlsError::TooLarge("OLE2 stream size overflows"))?;
		if size == 0 {
			return Ok(Vec::new());
		}
		if size > MAX_STREAM_BYTES {
			return Err(XlsError::TooLarge("OLE2 workbook stream exceeds size limit"));
		}
		if entry.stream_size < self.mini_stream_cutoff {
			self.read_mini_stream(entry, size, root)
		} else {
			let max_sectors = size.div_ceil(self.sector_size).saturating_add(16);
			self.read_fat_chain(entry.start_sector, Some(size), max_sectors)
		}
	}

	fn read_mini_stream(
		&self,
		entry: &DirEntry,
		size: usize,
		root: Option<&DirEntry>,
	) -> Result<Vec<u8>, XlsError> {
		let root = root.ok_or(XlsError::InvalidOle2("missing root entry for MiniStream"))?;
		let root_size = usize::try_from(root.stream_size)
			.map_err(|_| XlsError::TooLarge("root MiniStream size overflows"))?;
		if root_size > MAX_STREAM_BYTES {
			return Err(XlsError::TooLarge("OLE2 MiniStream exceeds size limit"));
		}
		let max_root_sectors = root_size.div_ceil(self.sector_size).saturating_add(16);
		let mini_container =
			self.read_fat_chain(root.start_sector, Some(root_size), max_root_sectors)?;

		let max_mfat_sectors = (self.num_minifat_sectors as usize).clamp(1, MAX_FAT_SECTORS);
		let mfat_bytes = self.read_fat_chain(self.first_minifat_sect, None, max_mfat_sectors)?;
		let mut minifat = Vec::with_capacity(mfat_bytes.len() / 4);
		for &chunk in mfat_bytes.as_chunks::<4>().0 {
			minifat.push(u32::from_le_bytes(chunk));
		}

		let mut out = Vec::with_capacity(size.min(1 << 20));
		let mut seen = HashSet::default();
		let mut current = entry.start_sector;
		let max_steps = size.div_ceil(self.mini_sector_size).saturating_add(16);
		let mut steps = 0_usize;

		while current != ENDOFCHAIN && current != FREESECT && out.len() < size {
			if current > MAXREGSECT {
				return Err(XlsError::InvalidOle2("invalid sector reference in MiniFAT chain"));
			}
			if !seen.insert(current) {
				return Err(XlsError::InvalidOle2("cycle detected in MiniFAT chain"));
			}
			steps += 1;
			if steps > max_steps {
				return Err(XlsError::TooLarge("MiniFAT chain exceeds limit"));
			}
			let start = (current as usize)
				.checked_mul(self.mini_sector_size)
				.ok_or(XlsError::InvalidOle2("MiniFAT offset overflow"))?;
			let remaining = size - out.len();
			let take = remaining.min(self.mini_sector_size);
			let end = start
				.checked_add(take)
				.ok_or(XlsError::InvalidOle2("MiniFAT slice overflow"))?;
			let slice = mini_container
				.get(start..end)
				.ok_or(XlsError::InvalidOle2("MiniFAT sector out of bounds"))?;
			out.extend_from_slice(slice);
			if out.len() >= size {
				break;
			}
			current = minifat
				.get(current as usize)
				.copied()
				.ok_or(XlsError::InvalidOle2("MiniFAT chain points past end of MiniFAT"))?;
		}

		if out.len() < size {
			return Err(XlsError::InvalidOle2("truncated MiniStream entry"));
		}
		Ok(out)
	}
}

fn sector_slice(data: &[u8], sector_size: usize, sector_id: u32) -> Result<&[u8], XlsError> {
	let start = (sector_id as usize)
		.checked_add(1)
		.and_then(|n| n.checked_mul(sector_size))
		.ok_or(XlsError::InvalidOle2("sector offset overflow"))?;
	let end = start
		.checked_add(sector_size)
		.ok_or(XlsError::InvalidOle2("sector end overflow"))?;
	data
		.get(start..end)
		.ok_or(XlsError::InvalidOle2("sector out of file bounds"))
}

/// Like [`sector_slice`], but allows a short final sector when `remaining`
/// bytes still fit inside the file.
fn sector_slice_partial(
	data: &[u8],
	sector_size: usize,
	sector_id: u32,
	remaining: Option<usize>,
) -> Result<&[u8], XlsError> {
	let start = (sector_id as usize)
		.checked_add(1)
		.and_then(|n| n.checked_mul(sector_size))
		.ok_or(XlsError::InvalidOle2("sector offset overflow"))?;
	if start >= data.len() {
		return Err(XlsError::InvalidOle2("sector out of file bounds"));
	}
	let want = remaining.map_or(sector_size, |rem| rem.min(sector_size));
	let end = start
		.checked_add(want)
		.ok_or(XlsError::InvalidOle2("sector end overflow"))?;
	if end > data.len() {
		return Err(XlsError::InvalidOle2("truncated sector data"));
	}
	Ok(&data[start..end])
}

fn decode_dir_name(raw: &[u8]) -> String {
	let units: Vec<u16> = raw
		.as_chunks::<2>()
		.0
		.iter()
		.copied()
		.map(u16::from_le_bytes)
		.take_while(|&u| u != 0)
		.collect();
	String::from_utf16_lossy(&units)
}

// --------------------------------------------------------------- BIFF5 / BIFF8

struct BoundSheet {
	name:       String,
	bof_offset: usize,
	end:        usize,
}

struct SheetBudget {
	bytes: usize,
}

impl SheetBudget {
	const FULL: Self = Self { bytes: MAX_WORKBOOK_BYTES };

	fn charge(&mut self, bytes: usize) -> Result<(), XlsError> {
		self.bytes = self
			.bytes
			.checked_sub(bytes)
			.ok_or(XlsError::TooLarge("decoded workbook exceeds size limit"))?;
		Ok(())
	}
}

struct WorkbookGlobals {
	is_biff8: bool,
	date1904: bool,
	codepage: u16,
	xf_dates: Vec<DateKind>,
	sst:      Vec<String>,
	sheets:   Vec<BoundSheet>,
}

impl WorkbookGlobals {
	fn xf_date_kind(&self, xf_idx: u16) -> DateKind {
		self
			.xf_dates
			.get(usize::from(xf_idx))
			.copied()
			.unwrap_or(DateKind::None)
	}

	fn encoding(&self) -> &'static Encoding {
		codepage_encoding(self.codepage)
	}
}

type BiffRecord<'a> = (u16, &'a [u8], usize);

/// Reads the next BIFF record `(record_id, payload, next_pos)` at `pos`.
fn next_record(stream: &[u8], pos: usize) -> Result<Option<BiffRecord<'_>>, XlsError> {
	if pos >= stream.len() {
		return Ok(None);
	}
	let header = stream
		.get(pos..pos + 4)
		.ok_or(XlsError::InvalidBiff("truncated BIFF record header"))?;
	let id = u16::from_le_bytes([header[0], header[1]]);
	let len = usize::from(u16::from_le_bytes([header[2], header[3]]));
	let body_start = pos + 4;
	let body_end = body_start
		.checked_add(len)
		.ok_or(XlsError::InvalidBiff("BIFF record length overflow"))?;
	let payload = stream
		.get(body_start..body_end)
		.ok_or(XlsError::InvalidBiff("truncated BIFF record payload"))?;
	Ok(Some((id, payload, body_end)))
}

/// Collects a record payload plus any immediately following `CONTINUE` records.
fn collect_continues<'a>(
	stream: &'a [u8],
	first_payload: &'a [u8],
	mut pos: usize,
) -> Result<(Vec<&'a [u8]>, usize), XlsError> {
	let mut fragments = vec![first_payload];
	while let Some((next_id, next_payload, next_pos)) = next_record(stream, pos)? {
		if next_id != REC_CONTINUE {
			break;
		}
		fragments.push(next_payload);
		pos = next_pos;
	}
	Ok((fragments, pos))
}

fn parse_globals(stream: &[u8]) -> Result<WorkbookGlobals, XlsError> {
	let Some((first_id, first_payload, mut pos)) = next_record(stream, 0)? else {
		return Err(XlsError::InvalidBiff("empty workbook stream"));
	};
	if first_id != REC_BOF || first_payload.len() < 4 {
		return Err(XlsError::InvalidBiff("workbook stream does not start with BOF"));
	}
	let version = u16::from_le_bytes([first_payload[0], first_payload[1]]);
	let is_biff8 = version >= 0x0600;

	let mut date1904 = false;
	let mut codepage = 1252_u16;
	let mut custom_formats: HashMap<u16, DateKind> = HashMap::default();
	let mut xf_num_fmts: Vec<u16> = Vec::new();
	let mut sst: Vec<String> = Vec::new();
	let mut sheets: Vec<BoundSheet> = Vec::new();
	let mut depth = 1_usize;
	let mut count = 0_usize;

	while let Some((id, payload, next_pos)) = next_record(stream, pos)? {
		pos = next_pos;
		count += 1;
		if count > MAX_SUBSTREAM_RECORDS {
			return Err(XlsError::TooLarge("workbook global substream exceeds record limit"));
		}

		if id == REC_BOF {
			depth += 1;
			continue;
		}
		if id == REC_EOF {
			depth = depth.saturating_sub(1);
			if depth == 0 {
				break;
			}
			continue;
		}
		if depth != 1 {
			continue;
		}

		match id {
			REC_FILEPASS => return Err(XlsError::Encrypted),
			REC_DATEMODE if payload.len() >= 2 => {
				date1904 = u16::from_le_bytes([payload[0], payload[1]]) == 1;
			},
			REC_CODEPAGE if payload.len() >= 2 => {
				codepage = u16::from_le_bytes([payload[0], payload[1]]);
			},
			REC_FORMAT if payload.len() >= 3 => {
				let fmt_id = u16::from_le_bytes([payload[0], payload[1]]);
				let fmt_str = if is_biff8 {
					parse_biff8_unicode_string(&payload[2..])
				} else {
					parse_biff5_short_string(&payload[2..], codepage_encoding(codepage))
				};
				if let Some(code) = fmt_str {
					custom_formats.insert(fmt_id, classify_custom_format(&code));
				}
			},
			REC_XF if payload.len() >= 4 => {
				let num_fmt_id = u16::from_le_bytes([payload[2], payload[3]]);
				xf_num_fmts.push(num_fmt_id);
			},
			REC_BOUNDSHEET if payload.len() >= 7 => {
				let bof_offset =
					u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
				let sheet_type = payload[5];
				// 0x00 = worksheet or dialog sheet; skip macro sheets, charts, VB
				// modules.
				if sheet_type == 0x00 {
					let name = if is_biff8 {
						parse_biff8_short_unicode_string(&payload[6..])
					} else {
						parse_biff5_short_string(&payload[6..], codepage_encoding(codepage))
					}
					.unwrap_or_default();
					if sheets.len() >= MAX_SHEETS {
						return Err(XlsError::TooLarge("workbook exceeds sheet count limit"));
					}
					sheets.push(BoundSheet { name, bof_offset, end: stream.len() });
				}
			},
			REC_SST => {
				let (fragments, after_cont) = collect_continues(stream, payload, pos)?;
				pos = after_cont;
				sst = parse_sst(&fragments)?;
			},
			_ => {},
		}
	}

	// Directory order is the tab order, not necessarily the order on disk.
	let mut physical: Vec<_> = sheets.iter_mut().collect();
	physical.sort_unstable_by_key(|s| s.bof_offset);
	let mut end = stream.len();
	for sheet in physical.into_iter().rev() {
		if sheet.bof_offset < pos || sheet.bof_offset >= end {
			return Err(XlsError::InvalidBiff("invalid or duplicate worksheet offset"));
		}
		sheet.end = end;
		end = sheet.bof_offset;
	}

	let xf_dates = xf_num_fmts
		.into_iter()
		.map(|num_fmt_id| {
			custom_formats
				.get(&num_fmt_id)
				.copied()
				.unwrap_or_else(|| builtin_date_kind(u32::from(num_fmt_id)))
		})
		.collect();

	Ok(WorkbookGlobals { is_biff8, date1904, codepage, xf_dates, sst, sheets })
}

fn parse_worksheet(
	stream: &[u8],
	sheet: &BoundSheet,
	globals: &WorkbookGlobals,
	budget: &mut SheetBudget,
) -> Result<Vec<Vec<CellValue>>, XlsError> {
	let last = sheet.end == stream.len();
	let stream = &stream[..sheet.end];
	let Some((first_id, first_payload, mut pos)) = next_record(stream, sheet.bof_offset)? else {
		return Err(XlsError::InvalidBiff("worksheet BOF offset out of bounds"));
	};
	if first_id != REC_BOF || first_payload.len() < 4 {
		return Err(XlsError::InvalidBiff("worksheet does not start with BOF"));
	}

	let mut rows_map: BTreeMap<usize, Vec<CellValue>> = BTreeMap::new();
	let mut max_width = 0_usize;
	let mut depth = 1_usize;
	let mut count = 0_usize;
	let mut pending_formula_string: Option<(usize, usize)> = None;

	while let Some((id, payload, next_pos)) = next_record(stream, pos)? {
		pos = next_pos;
		count += 1;
		if count > MAX_SUBSTREAM_RECORDS {
			return Err(XlsError::TooLarge("worksheet exceeds record count limit"));
		}

		if id == REC_BOF {
			depth += 1;
			pending_formula_string = None;
			continue;
		}
		if id == REC_EOF {
			depth = depth.saturating_sub(1);
			pending_formula_string = None;
			if depth == 0 {
				break;
			}
			continue;
		}
		if depth != 1 {
			continue;
		}

		// Clear pending formula string if an unrelated record arrives.
		if !matches!(id, REC_STRING | REC_SHRFMLA | REC_ARRAY | REC_TABLE) {
			pending_formula_string = None;
		}

		match id {
			REC_LABELSST if payload.len() >= 10 => {
				let row = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
				let col = usize::from(u16::from_le_bytes([payload[2], payload[3]]));
				let sst_idx =
					u32::from_le_bytes([payload[6], payload[7], payload[8], payload[9]]) as usize;
				if let Some(text) = globals.sst.get(sst_idx) {
					budget.charge(text.len())?;
					set_cell(&mut rows_map, &mut max_width, row, col, CellValue::Text(text.clone()))?;
				}
			},
			REC_LABEL | REC_RSTRING if payload.len() >= 8 => {
				let row = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
				let col = usize::from(u16::from_le_bytes([payload[2], payload[3]]));
				let text = if globals.is_biff8 {
					let (fragments, after_cont) = collect_continues(stream, &payload[6..], pos)?;
					pos = after_cont;
					parse_biff8_rich_string_fragments(&fragments)
				} else {
					parse_biff5_long_string(&payload[6..], globals.encoding())
				};
				if let Some(s) = text {
					budget.charge(s.len())?;
					set_cell(&mut rows_map, &mut max_width, row, col, CellValue::Text(s))?;
				}
			},
			REC_RK if payload.len() >= 10 => {
				let row = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
				let col = usize::from(u16::from_le_bytes([payload[2], payload[3]]));
				let xf = u16::from_le_bytes([payload[4], payload[5]]);
				let rk = u32::from_le_bytes([payload[6], payload[7], payload[8], payload[9]]);
				let cell = number_cell(decode_rk(rk), xf, globals);
				set_cell(&mut rows_map, &mut max_width, row, col, cell)?;
			},
			REC_MULRK if payload.len() >= 12 => {
				let row = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
				let col_first = usize::from(u16::from_le_bytes([payload[2], payload[3]]));
				let col_last = usize::from(u16::from_le_bytes([
					payload[payload.len() - 2],
					payload[payload.len() - 1],
				]));
				if col_last >= col_first {
					let entries = &payload[4..payload.len() - 2];
					for (offset, chunk) in entries.as_chunks::<6>().0.iter().enumerate() {
						let col = col_first + offset;
						if col > col_last {
							break;
						}
						let xf = u16::from_le_bytes([chunk[0], chunk[1]]);
						let rk = u32::from_le_bytes([chunk[2], chunk[3], chunk[4], chunk[5]]);
						let cell = number_cell(decode_rk(rk), xf, globals);
						set_cell(&mut rows_map, &mut max_width, row, col, cell)?;
					}
				}
			},
			REC_NUMBER if payload.len() >= 14 => {
				let row = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
				let col = usize::from(u16::from_le_bytes([payload[2], payload[3]]));
				let xf = u16::from_le_bytes([payload[4], payload[5]]);
				let raw = f64::from_le_bytes([
					payload[6],
					payload[7],
					payload[8],
					payload[9],
					payload[10],
					payload[11],
					payload[12],
					payload[13],
				]);
				let cell = number_cell(raw, xf, globals);
				set_cell(&mut rows_map, &mut max_width, row, col, cell)?;
			},
			REC_BOOLERR if payload.len() >= 8 => {
				let row = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
				let col = usize::from(u16::from_le_bytes([payload[2], payload[3]]));
				let value = payload[6];
				let is_err = payload[7] != 0;
				let cell = if is_err {
					excel_error_cell(value)
				} else {
					CellValue::Bool(value != 0)
				};
				set_cell(&mut rows_map, &mut max_width, row, col, cell)?;
			},
			REC_BLANK | REC_MULBLANK => {
				// Empty cells stay `Null`.
			},
			REC_FORMULA | REC_FORMULA_BIFF3 | REC_FORMULA_BIFF4 if payload.len() >= 14 => {
				let row = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
				let col = usize::from(u16::from_le_bytes([payload[2], payload[3]]));
				let xf = u16::from_le_bytes([payload[4], payload[5]]);
				let res = [
					payload[6],
					payload[7],
					payload[8],
					payload[9],
					payload[10],
					payload[11],
					payload[12],
					payload[13],
				];
				if res[6] == 0xff && res[7] == 0xff {
					match res[0] {
						0x00 => {
							// Cached string result follows in a `STRING` (0x0207)
							// record.
							pending_formula_string = Some((row, col));
						},
						0x01 => {
							set_cell(
								&mut rows_map,
								&mut max_width,
								row,
								col,
								CellValue::Bool(res[2] != 0),
							)?;
						},
						0x02 => {
							let cell = excel_error_cell(res[2]);
							set_cell(&mut rows_map, &mut max_width, row, col, cell)?;
						},
						0x03 => {
							set_cell(
								&mut rows_map,
								&mut max_width,
								row,
								col,
								CellValue::Text(String::new()),
							)?;
						},
						_ => {},
					}
				} else {
					let num = f64::from_le_bytes(res);
					let cell = number_cell(num, xf, globals);
					set_cell(&mut rows_map, &mut max_width, row, col, cell)?;
				}
			},
			REC_STRING => {
				if let Some((row, col)) = pending_formula_string.take() {
					let text = if globals.is_biff8 {
						let (fragments, after_cont) = collect_continues(stream, payload, pos)?;
						pos = after_cont;
						parse_biff8_rich_string_fragments(&fragments)
					} else {
						parse_biff5_long_string(payload, globals.encoding())
					};
					if let Some(s) = text {
						budget.charge(s.len())?;
						set_cell(&mut rows_map, &mut max_width, row, col, CellValue::Text(s))?;
					}
				}
			},
			_ => {},
		}
	}

	if depth != 0 && !last {
		return Err(XlsError::InvalidBiff("worksheet ends before EOF"));
	}
	budget.charge(
		rows_map
			.len()
			.saturating_mul(max_width)
			.saturating_mul(size_of::<CellValue>()),
	)?;
	let mut rows = Vec::with_capacity(rows_map.len());
	for mut row in rows_map.into_values() {
		while row.last().is_some_and(CellValue::is_null) {
			row.pop();
		}
		if !row.is_empty() {
			rows.push(row);
		}
	}
	Ok(rows)
}

fn set_cell(
	rows_map: &mut BTreeMap<usize, Vec<CellValue>>,
	max_width: &mut usize,
	row: usize,
	col: usize,
	value: CellValue,
) -> Result<(), XlsError> {
	if value.is_null() {
		return Ok(());
	}
	if col >= MAX_COLS {
		return Err(XlsError::TooLarge("column index exceeds limit"));
	}
	let new_width = (*max_width).max(col + 1);
	let new_rows = if rows_map.contains_key(&row) {
		rows_map.len()
	} else {
		rows_map.len() + 1
	};
	if new_rows > MAX_ROWS {
		return Err(XlsError::TooLarge("row count exceeds limit"));
	}
	if new_rows.saturating_mul(new_width) > MAX_TOTAL_CELLS {
		return Err(XlsError::TooLarge("sheet exceeds cell count limit"));
	}
	*max_width = new_width;
	let entry = rows_map.entry(row).or_default();
	if col >= entry.len() {
		entry.resize(col + 1, CellValue::Null);
	}
	entry[col] = value;
	Ok(())
}

// ------------------------------------------------------------ BIFF value utils

fn decode_rk(rk: u32) -> f64 {
	let is_div100 = (rk & 0x01) != 0;
	let is_int = (rk & 0x02) != 0;
	let value = if is_int {
		f64::from((rk as i32) >> 2)
	} else {
		f64::from_bits(u64::from(rk & 0xffff_fffc) << 32)
	};
	if is_div100 { value / 100.0 } else { value }
}

fn number_cell(value: f64, xf: u16, globals: &WorkbookGlobals) -> CellValue {
	if !value.is_finite() {
		return CellValue::Null;
	}
	let date_kind = globals.xf_date_kind(xf);
	if date_kind != DateKind::None
		&& let Some(iso) = excel_serial_to_iso(value, globals.date1904, date_kind)
	{
		return CellValue::Text(iso);
	}
	if value == 0.0 {
		return CellValue::Int(0);
	}
	const MAX_EXACT: f64 = 9_007_199_254_740_992.0; // 2^53
	if value.fract() == 0.0 && (-MAX_EXACT..=MAX_EXACT).contains(&value) {
		return CellValue::Int(value as i64);
	}
	CellValue::Real(value)
}

fn excel_error_cell(code: u8) -> CellValue {
	let literal = match code {
		0x00 => "#NULL!",
		0x07 => "#DIV/0!",
		0x0f => "#VALUE!",
		0x17 => "#REF!",
		0x1d => "#NAME?",
		0x24 => "#NUM!",
		0x2a => "#N/A",
		_ => return CellValue::Null,
	};
	CellValue::Text(String::from(literal))
}

fn codepage_encoding(codepage: u16) -> &'static Encoding {
	match codepage {
		874 => encoding_rs::WINDOWS_874,
		932 => encoding_rs::SHIFT_JIS,
		936 => encoding_rs::GBK,
		949 => encoding_rs::EUC_KR,
		950 => encoding_rs::BIG5,
		1250 => encoding_rs::WINDOWS_1250,
		1251 => encoding_rs::WINDOWS_1251,
		1253 => encoding_rs::WINDOWS_1253,
		1254 | 28599 => encoding_rs::WINDOWS_1254,
		1255 => encoding_rs::WINDOWS_1255,
		1256 => encoding_rs::WINDOWS_1256,
		1257 => encoding_rs::WINDOWS_1257,
		1258 => encoding_rs::WINDOWS_1258,
		10000 => encoding_rs::MACINTOSH,
		28592 => encoding_rs::ISO_8859_2,
		28595 => encoding_rs::ISO_8859_5,
		28597 => encoding_rs::ISO_8859_7,
		28605 => encoding_rs::ISO_8859_15,
		65001 => encoding_rs::UTF_8,
		_ => encoding_rs::WINDOWS_1252,
	}
}

// ----------------------------------------------------- BIFF strings & SST

/// Cursor over a BIFF8 record payload plus its `CONTINUE` fragments.
struct BiffCursor<'a> {
	fragments: Vec<&'a [u8]>,
	frag_idx:  usize,
	pos:       usize,
}

impl<'a> BiffCursor<'a> {
	const fn new(fragments: Vec<&'a [u8]>) -> Self {
		Self { fragments, frag_idx: 0, pos: 0 }
	}

	fn advance_if_empty(&mut self) {
		while self.frag_idx < self.fragments.len() && self.pos >= self.fragments[self.frag_idx].len()
		{
			self.frag_idx += 1;
			self.pos = 0;
		}
	}

	fn read_u8(&mut self) -> Option<u8> {
		self.advance_if_empty();
		let frag = self.fragments.get(self.frag_idx)?;
		let byte = *frag.get(self.pos)?;
		self.pos += 1;
		Some(byte)
	}

	fn read_u16_le(&mut self) -> Option<u16> {
		let b0 = self.read_u8()?;
		let b1 = self.read_u8()?;
		Some(u16::from_le_bytes([b0, b1]))
	}

	fn read_u32_le(&mut self) -> Option<u32> {
		let b0 = self.read_u8()?;
		let b1 = self.read_u8()?;
		let b2 = self.read_u8()?;
		let b3 = self.read_u8()?;
		Some(u32::from_le_bytes([b0, b1, b2, b3]))
	}

	fn skip_raw_bytes(&mut self, mut count: usize) -> bool {
		while count > 0 {
			self.advance_if_empty();
			let Some(frag) = self.fragments.get(self.frag_idx) else {
				return false;
			};
			let avail = frag.len() - self.pos;
			let step = count.min(avail);
			self.pos += step;
			count -= step;
		}
		true
	}

	/// Reads a BIFF8 `XLUnicodeRichExtendedString` across `CONTINUE` boundaries.
	///
	/// Per MS-XLS §2.4.265, when character data crosses into a `CONTINUE`
	/// record, the first byte of that `CONTINUE` record is a new `fHighByte`
	/// compression flag; rich-text runs and phonetic bytes carry no flag byte.
	fn read_biff8_rich_string(&mut self) -> Option<String> {
		let cch = usize::from(self.read_u16_le()?);
		let flags = self.read_u8()?;
		let mut is_utf16 = (flags & 0x01) != 0;
		let has_ext = (flags & 0x04) != 0;
		let has_rich = (flags & 0x08) != 0;

		let c_run = if has_rich {
			usize::from(self.read_u16_le()?)
		} else {
			0
		};
		let cb_ext = if has_ext {
			self.read_u32_le()? as usize
		} else {
			0
		};

		let mut out = String::with_capacity(cch.min(4096));
		let mut pending_surrogate: Option<u16> = None;
		let mut remaining = cch;

		while remaining > 0 {
			let frag = self.fragments.get(self.frag_idx)?;
			if self.pos >= frag.len() {
				// Crossing into a `CONTINUE` record mid-string: consume new
				// `grbit`.
				loop {
					self.frag_idx += 1;
					self.pos = 0;
					let next = self.fragments.get(self.frag_idx)?;
					if !next.is_empty() {
						is_utf16 = (next[0] & 0x01) != 0;
						self.pos = 1;
						break;
					}
				}
				continue;
			}
			let avail = &frag[self.pos..];
			if is_utf16 {
				let avail_units = avail.len() / 2;
				if avail_units == 0 {
					return None;
				}
				let take = remaining.min(avail_units);
				decode_utf16le_chunk(&avail[..take * 2], &mut pending_surrogate, &mut out);
				self.pos += take * 2;
				remaining -= take;
			} else {
				flush_pending_surrogate(&mut pending_surrogate, &mut out);
				let take = remaining.min(avail.len());
				for &b in &avail[..take] {
					out.push(char::from(b));
				}
				self.pos += take;
				remaining -= take;
			}
		}
		flush_pending_surrogate(&mut pending_surrogate, &mut out);

		// Skip formatting runs (`4 * c_run` bytes) and phonetic data (`cb_ext`
		// bytes).
		let skip_total = c_run.checked_mul(4)?.checked_add(cb_ext)?;
		if !self.skip_raw_bytes(skip_total) {
			return None;
		}
		Some(out)
	}
}

fn decode_utf16le_chunk(bytes: &[u8], pending: &mut Option<u16>, out: &mut String) {
	for &pair in bytes.as_chunks::<2>().0 {
		let unit = u16::from_le_bytes(pair);
		if let Some(high) = pending.take() {
			if (0xdc00..=0xdfff).contains(&unit) {
				let code = 0x10000 + ((u32::from(high) - 0xd800) << 10) + (u32::from(unit) - 0xdc00);
				out.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
				continue;
			}
			out.push(char::REPLACEMENT_CHARACTER);
		}
		if (0xd800..=0xdbff).contains(&unit) {
			*pending = Some(unit);
		} else if (0xdc00..=0xdfff).contains(&unit) {
			out.push(char::REPLACEMENT_CHARACTER);
		} else {
			out.push(char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER));
		}
	}
}

fn flush_pending_surrogate(pending: &mut Option<u16>, out: &mut String) {
	if pending.take().is_some() {
		out.push(char::REPLACEMENT_CHARACTER);
	}
}

fn parse_sst(fragments: &[&[u8]]) -> Result<Vec<String>, XlsError> {
	let Some(first) = fragments.first() else {
		return Ok(Vec::new());
	};
	if first.len() < 8 {
		return Err(XlsError::InvalidBiff("truncated SST header"));
	}
	let unique_count = u32::from_le_bytes([first[4], first[5], first[6], first[7]]) as usize;
	if unique_count > MAX_SST_ENTRIES {
		return Err(XlsError::TooLarge("SST unique string count exceeds limit"));
	}

	let mut tail = Vec::with_capacity(fragments.len());
	tail.push(&first[8..]);
	tail.extend_from_slice(&fragments[1..]);
	let mut cursor = BiffCursor::new(tail);

	let mut strings = Vec::with_capacity(unique_count.min(4096));
	for _ in 0..unique_count {
		let s = cursor
			.read_biff8_rich_string()
			.ok_or(XlsError::InvalidBiff("truncated SST string entry"))?;
		strings.push(s);
	}
	Ok(strings)
}

fn parse_biff8_rich_string_fragments(fragments: &[&[u8]]) -> Option<String> {
	let mut cursor = BiffCursor::new(fragments.to_vec());
	cursor.read_biff8_rich_string()
}

fn parse_biff8_unicode_string(bytes: &[u8]) -> Option<String> {
	let mut cursor = BiffCursor::new(vec![bytes]);
	cursor.read_biff8_rich_string()
}

fn parse_biff8_short_unicode_string(bytes: &[u8]) -> Option<String> {
	if bytes.len() < 2 {
		return None;
	}
	let cch = usize::from(bytes[0]);
	let flags = bytes[1];
	let is_utf16 = (flags & 0x01) != 0;
	let data = &bytes[2..];
	if is_utf16 {
		let slice = data.get(..cch.checked_mul(2)?)?;
		let mut out = String::with_capacity(cch);
		let mut pending = None;
		decode_utf16le_chunk(slice, &mut pending, &mut out);
		flush_pending_surrogate(&mut pending, &mut out);
		Some(out)
	} else {
		let slice = data.get(..cch)?;
		Some(slice.iter().map(|&b| char::from(b)).collect())
	}
}

fn parse_biff5_short_string(bytes: &[u8], encoding: &'static Encoding) -> Option<String> {
	let cch = usize::from(*bytes.first()?);
	let raw = bytes.get(1..1 + cch)?;
	let (decoded, ..) = encoding.decode(raw);
	Some(decoded.into_owned())
}

fn parse_biff5_long_string(bytes: &[u8], encoding: &'static Encoding) -> Option<String> {
	if bytes.len() < 2 {
		return None;
	}
	let cch = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
	let raw = bytes.get(2..2 + cch)?;
	let (decoded, ..) = encoding.decode(raw);
	Some(decoded.into_owned())
}

// ------------------------------------------------------------ Byte helpers

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, XlsError> {
	let slice = bytes
		.get(offset..offset + 2)
		.ok_or(XlsError::InvalidOle2("unexpected EOF reading u16"))?;
	Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, XlsError> {
	let slice = bytes
		.get(offset..offset + 4)
		.ok_or(XlsError::InvalidOle2("unexpected EOF reading u32"))?;
	Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, XlsError> {
	let slice = bytes
		.get(offset..offset + 8)
		.ok_or(XlsError::InvalidOle2("unexpected EOF reading u64"))?;
	Ok(u64::from_le_bytes([
		slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
	]))
}

// ---------------------------------------------------------------------- Tests

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		sqlite::{
			ObjectId, Value as DbValue,
			conn::{Conn, OpenOptions, Target},
		},
		table::{
			create_sql_with, register,
			testing::{column, rows},
		},
	};

	/// Builds a minimal valid OLE2 CFB v3 (512-byte sector) file containing a
	/// single stream with the given `stream_name` and `payload`.
	///
	/// Streams shorter than 4096 bytes are stored in the `MiniStream`/`MiniFAT`
	/// to exercise the mini-stream path; streams `>= 4096` bytes use the regular
	/// FAT chain.
	fn build_ole2_single_stream(stream_name: &str, payload: &[u8]) -> Vec<u8> {
		const SECT: usize = 512;
		let use_mini = !payload.is_empty() && payload.len() < 4096;

		// Layout:
		// Sector 0: FAT
		// Sector 1: Directory
		// If regular stream:
		//   Sectors 2..(2 + n): stream data
		// If mini stream:
		//   Sector 2: MiniFAT
		//   Sectors 3..(3 + m): Root MiniStream container
		let mut sectors: Vec<[u8; SECT]> = Vec::new();
		sectors.push([0_u8; SECT]); // 0 = FAT
		sectors.push([0_u8; SECT]); // 1 = Directory

		let mut fat: Vec<u32> = Vec::new();
		fat.push(0xffff_fffd); // sector 0 = FATSECT
		fat.push(ENDOFCHAIN); // sector 1 = Directory

		let (root_start, root_size, stream_start, minifat_start, minifat_count) = if use_mini {
			let mini_sectors = payload.len().div_ceil(64);
			let mini_bytes_len = mini_sectors * 64;
			let mut mini_buf = vec![0_u8; mini_bytes_len];
			mini_buf[..payload.len()].copy_from_slice(payload);

			// Sector 2: MiniFAT
			let mut mfat_sect = [0xff_u8; SECT];
			for i in 0..mini_sectors {
				let next = if i + 1 < mini_sectors {
					(i + 1) as u32
				} else {
					ENDOFCHAIN
				};
				mfat_sect[i * 4..i * 4 + 4].copy_from_slice(&next.to_le_bytes());
			}
			sectors.push(mfat_sect);
			fat.push(ENDOFCHAIN); // sector 2 = MiniFAT

			// Sectors 3..: Root MiniStream container
			let container_sectors = mini_buf.len().div_ceil(SECT);
			let container_start = 3_u32;
			for i in 0..container_sectors {
				let mut s = [0_u8; SECT];
				let start = i * SECT;
				let end = (start + SECT).min(mini_buf.len());
				s[..end - start].copy_from_slice(&mini_buf[start..end]);
				sectors.push(s);
				let next = if i + 1 < container_sectors {
					container_start + (i + 1) as u32
				} else {
					ENDOFCHAIN
				};
				fat.push(next);
			}
			(container_start, mini_buf.len() as u32, 0_u32, 2_u32, 1_u32)
		} else {
			let data_sectors = payload.len().div_ceil(SECT);
			let data_start = if data_sectors == 0 { ENDOFCHAIN } else { 2_u32 };
			for i in 0..data_sectors {
				let mut s = [0_u8; SECT];
				let start = i * SECT;
				let end = (start + SECT).min(payload.len());
				s[..end - start].copy_from_slice(&payload[start..end]);
				sectors.push(s);
				let next = if i + 1 < data_sectors {
					2 + (i + 1) as u32
				} else {
					ENDOFCHAIN
				};
				fat.push(next);
			}
			(ENDOFCHAIN, 0_u32, data_start, ENDOFCHAIN, 0_u32)
		};

		// Write FAT into sector 0 (up to 128 entries).
		let mut fat_sect = [0xff_u8; SECT];
		for (i, &val) in fat.iter().enumerate() {
			fat_sect[i * 4..i * 4 + 4].copy_from_slice(&val.to_le_bytes());
		}
		sectors[0] = fat_sect;

		// Write Directory into sector 1: entry 0 = Root Entry, entry 1 = stream.
		let mut dir = [0_u8; SECT];
		write_dir_entry(&mut dir[0..128], "Root Entry", 5, root_start, root_size);
		write_dir_entry(&mut dir[128..256], stream_name, 2, stream_start, payload.len() as u32);
		sectors[1] = dir;

		// Build 512-byte CFB header.
		let mut header = [0_u8; SECT];
		header[0..8].copy_from_slice(&OLE2_MAGIC);
		header[24..26].copy_from_slice(&0x003e_u16.to_le_bytes());
		header[26..28].copy_from_slice(&3_u16.to_le_bytes());
		header[28..30].copy_from_slice(&0xfffe_u16.to_le_bytes());
		header[30..32].copy_from_slice(&9_u16.to_le_bytes());
		header[32..34].copy_from_slice(&6_u16.to_le_bytes());
		header[44..48].copy_from_slice(&1_u32.to_le_bytes()); // 1 FAT sector
		header[48..52].copy_from_slice(&1_u32.to_le_bytes()); // first dir sector = 1
		header[56..60].copy_from_slice(&4096_u32.to_le_bytes()); // mini stream cutoff
		header[60..64].copy_from_slice(&minifat_start.to_le_bytes());
		header[64..68].copy_from_slice(&minifat_count.to_le_bytes());
		header[68..72].copy_from_slice(&ENDOFCHAIN.to_le_bytes()); // no DIFAT
		header[72..76].copy_from_slice(&0_u32.to_le_bytes());
		// DIFAT[0] = sector 0 (FAT), rest = FREESECT.
		header[76..80].copy_from_slice(&0_u32.to_le_bytes());
		for i in 1..109_usize {
			header[76 + i * 4..80 + i * 4].copy_from_slice(&FREESECT.to_le_bytes());
		}

		let mut out = Vec::with_capacity(SECT * (1 + sectors.len()));
		out.extend_from_slice(&header);
		for s in sectors {
			out.extend_from_slice(&s);
		}
		out
	}

	fn write_dir_entry(slot: &mut [u8], name: &str, obj_type: u8, start: u32, size: u32) {
		let mut units: Vec<u16> = name.encode_utf16().collect();
		units.push(0);
		for (i, u) in units.iter().enumerate() {
			slot[i * 2..i * 2 + 2].copy_from_slice(&u.to_le_bytes());
		}
		let byte_len = (units.len() * 2) as u16;
		slot[64..66].copy_from_slice(&byte_len.to_le_bytes());
		slot[66] = obj_type;
		slot[116..120].copy_from_slice(&start.to_le_bytes());
		slot[120..124].copy_from_slice(&size.to_le_bytes());
	}

	fn push_rec(buf: &mut Vec<u8>, id: u16, payload: &[u8]) {
		buf.extend_from_slice(&id.to_le_bytes());
		buf.extend_from_slice(&(payload.len() as u16).to_le_bytes());
		buf.extend_from_slice(payload);
	}

	fn biff8_unicode_str(s: &str, utf16: bool) -> Vec<u8> {
		let mut out = Vec::new();
		if utf16 {
			let units: Vec<u16> = s.encode_utf16().collect();
			out.extend_from_slice(&(units.len() as u16).to_le_bytes());
			out.push(0x01);
			for u in units {
				out.extend_from_slice(&u.to_le_bytes());
			}
		} else {
			out.extend_from_slice(&(s.len() as u16).to_le_bytes());
			out.push(0x00);
			out.extend_from_slice(s.as_bytes());
		}
		out
	}

	fn biff8_short_str(s: &str) -> Vec<u8> {
		let mut out = Vec::new();
		out.push(s.len() as u8);
		out.push(0x00);
		out.extend_from_slice(s.as_bytes());
		out
	}

	/// Builds a synthetic multi-sheet BIFF8 workbook (>= 4096 bytes so it
	/// exercises regular FAT chains, SST + CONTINUE splitting,
	/// rich-text/phonetic skip, RK/MULRK, NUMBER, BOOLERR, built-in and custom
	/// date XF, and FORMULA).
	fn sample_biff8_workbook() -> Vec<u8> {
		// Build worksheet 1 ("Sales") and worksheet 2 ("Summary") first so we
		// can patch exact BOF offsets in BOUNDSHEET.
		let mut ws1 = Vec::new();
		push_rec(&mut ws1, REC_BOF, &[0x00, 0x06, 0x10, 0x00, 0, 0, 0, 0]);
		// Header row (row 0): item, qty, price, active, date, note
		for (col, sst_idx) in (0_u16..6).enumerate() {
			let mut p = Vec::new();
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&(col as u16).to_le_bytes());
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&u32::from(sst_idx).to_le_bytes());
			push_rec(&mut ws1, REC_LABELSST, &p);
		}
		// Row 1:
		// col 0: LABELSST 6 ("Widget €" — split across CONTINUE!)
		{
			let mut p = Vec::new();
			p.extend_from_slice(&1_u16.to_le_bytes());
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&6_u32.to_le_bytes());
			push_rec(&mut ws1, REC_LABELSST, &p);
		}
		// col 1..=2 via MULRK: qty=12 (int RK), price=19.95 (int 1995 / 100 RK)
		{
			let mut p = Vec::new();
			p.extend_from_slice(&1_u16.to_le_bytes()); // row
			p.extend_from_slice(&1_u16.to_le_bytes()); // col_first
			let rk_qty = ((12_i32 << 2) as u32) | 0x02;
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&rk_qty.to_le_bytes());
			let rk_price = ((1995_i32 << 2) as u32) | 0x03;
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&rk_price.to_le_bytes());
			p.extend_from_slice(&2_u16.to_le_bytes()); // col_last
			push_rec(&mut ws1, REC_MULRK, &p);
		}
		// col 3: BOOLERR true
		push_rec(&mut ws1, REC_BOOLERR, &[1, 0, 3, 0, 0, 0, 1, 0]);
		// col 4: NUMBER 45658.0 with XF 1 (built-in date format 14 -> 2025-01-01)
		{
			let mut p = Vec::new();
			p.extend_from_slice(&1_u16.to_le_bytes());
			p.extend_from_slice(&4_u16.to_le_bytes());
			p.extend_from_slice(&1_u16.to_le_bytes());
			p.extend_from_slice(&45_658.0_f64.to_le_bytes());
			push_rec(&mut ws1, REC_NUMBER, &p);
		}
		// col 5: FORMULA with cached string -> followed by STRING ("ok-formula")
		{
			let mut p = Vec::new();
			p.extend_from_slice(&1_u16.to_le_bytes());
			p.extend_from_slice(&5_u16.to_le_bytes());
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&[0x00, 0, 0, 0, 0, 0, 0xff, 0xff]); // string marker
			push_rec(&mut ws1, REC_FORMULA, &p);
			push_rec(&mut ws1, REC_STRING, &biff8_unicode_str("ok-formula", false));
		}

		// Row 2:
		// col 0: LABELSST 7 ("Gadget", rich-text + phonetic skipped)
		{
			let mut p = Vec::new();
			p.extend_from_slice(&2_u16.to_le_bytes());
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&7_u32.to_le_bytes());
			push_rec(&mut ws1, REC_LABELSST, &p);
		}
		// col 1: RK negative int (-4)
		{
			let mut p = Vec::new();
			p.extend_from_slice(&2_u16.to_le_bytes());
			p.extend_from_slice(&1_u16.to_le_bytes());
			p.extend_from_slice(&0_u16.to_le_bytes());
			let rk_neg = ((-4_i32 << 2) as u32) | 0x02;
			p.extend_from_slice(&rk_neg.to_le_bytes());
			push_rec(&mut ws1, REC_RK, &p);
		}
		// col 2: FORMULA cached float (3.5)
		{
			let mut p = Vec::new();
			p.extend_from_slice(&2_u16.to_le_bytes());
			p.extend_from_slice(&2_u16.to_le_bytes());
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&3.5_f64.to_le_bytes());
			push_rec(&mut ws1, REC_FORMULA, &p);
		}
		// col 3: BOOLERR false
		push_rec(&mut ws1, REC_BOOLERR, &[2, 0, 3, 0, 0, 0, 0, 0]);
		// col 4: NUMBER 45659.5 with XF 2 (custom date-time format 164 ->
		// 2025-01-02 12:00:00)
		{
			let mut p = Vec::new();
			p.extend_from_slice(&2_u16.to_le_bytes());
			p.extend_from_slice(&4_u16.to_le_bytes());
			p.extend_from_slice(&2_u16.to_le_bytes());
			p.extend_from_slice(&45_659.5_f64.to_le_bytes());
			push_rec(&mut ws1, REC_NUMBER, &p);
		}
		// col 5: BOOLERR error #DIV/0! (0x07)
		push_rec(&mut ws1, REC_BOOLERR, &[2, 0, 5, 0, 0, 0, 0x07, 1]);
		// BLANK record (ignored)
		push_rec(&mut ws1, REC_BLANK, &[3, 0, 0, 0, 0, 0]);
		push_rec(&mut ws1, REC_EOF, &[]);

		// Worksheet 2 ("Summary")
		let mut ws2 = Vec::new();
		push_rec(&mut ws2, REC_BOF, &[0x00, 0x06, 0x10, 0x00, 0, 0, 0, 0]);
		{
			let mut p = Vec::new();
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&biff8_unicode_str("metric", true));
			push_rec(&mut ws2, REC_LABEL, &p);
		}
		{
			let mut p = Vec::new();
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&1_u16.to_le_bytes());
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&biff8_unicode_str("val", false));
			push_rec(&mut ws2, REC_LABEL, &p);
		}
		{
			let mut p = Vec::new();
			p.extend_from_slice(&1_u16.to_le_bytes());
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&biff8_unicode_str("total", false));
			push_rec(&mut ws2, REC_LABEL, &p);
		}
		{
			let mut p = Vec::new();
			p.extend_from_slice(&1_u16.to_le_bytes());
			p.extend_from_slice(&1_u16.to_le_bytes());
			p.extend_from_slice(&0_u16.to_le_bytes());
			p.extend_from_slice(&99.0_f64.to_le_bytes());
			push_rec(&mut ws2, REC_NUMBER, &p);
		}
		push_rec(&mut ws2, REC_EOF, &[]);

		// Globals substream
		let mut globals = Vec::new();
		push_rec(&mut globals, REC_BOF, &[0x00, 0x06, 0x05, 0x00, 0, 0, 0, 0]);
		push_rec(&mut globals, REC_CODEPAGE, &1200_u16.to_le_bytes());
		push_rec(&mut globals, REC_DATEMODE, &0_u16.to_le_bytes());
		// Custom FORMAT 164: "yyyy-mm-dd hh:mm:ss"
		{
			let mut p = Vec::new();
			p.extend_from_slice(&164_u16.to_le_bytes());
			p.extend_from_slice(&biff8_unicode_str("yyyy-mm-dd hh:mm:ss", false));
			push_rec(&mut globals, REC_FORMAT, &p);
		}
		// XF 0: General (fmt 0)
		push_rec(&mut globals, REC_XF, &[0, 0, 0, 0, 0, 0, 0, 0]);
		// XF 1: Built-in date (fmt 14)
		push_rec(&mut globals, REC_XF, &[0, 0, 14, 0, 0, 0, 0, 0]);
		// XF 2: Custom date-time (fmt 164)
		push_rec(&mut globals, REC_XF, &[0, 0, 164, 0, 0, 0, 0, 0]);

		// BOUNDSHEET placeholders (patch offsets after globals end).
		let bs1_offset_pos = globals.len() + 4;
		{
			let mut p = vec![0, 0, 0, 0, 0, 0x00];
			p.extend_from_slice(&biff8_short_str("Sales"));
			push_rec(&mut globals, REC_BOUNDSHEET, &p);
		}
		// Chart sheet (type 0x02) — must be skipped.
		{
			let mut p = vec![0, 0, 0, 0, 0, 0x02];
			p.extend_from_slice(&biff8_short_str("Chart1"));
			push_rec(&mut globals, REC_BOUNDSHEET, &p);
		}
		let bs2_offset_pos = globals.len() + 4;
		{
			let mut p = vec![0, 0, 0, 0, 0, 0x00];
			p.extend_from_slice(&biff8_short_str("Summary"));
			push_rec(&mut globals, REC_BOUNDSHEET, &p);
		}

		// SST (8 strings): 0..6 headers, 6 = "Widget €" split across CONTINUE
		// switching Latin-1 -> UTF-16LE, 7 = "Gadget" with rich-text + phonetic
		// data.
		let mut sst_part1 = Vec::new();
		sst_part1.extend_from_slice(&8_u32.to_le_bytes()); // total
		sst_part1.extend_from_slice(&8_u32.to_le_bytes()); // unique
		for h in ["item", "qty", "price", "active", "date", "note"] {
			sst_part1.extend_from_slice(&biff8_unicode_str(h, false));
		}
		// String 6 ("Widget €", 8 chars): first 7 chars in compressed Latin-1
		// ("Widget ")
		sst_part1.extend_from_slice(&8_u16.to_le_bytes());
		sst_part1.push(0x00); // Latin-1
		sst_part1.extend_from_slice(b"Widget ");
		push_rec(&mut globals, REC_SST, &sst_part1);

		// CONTINUE: grbit=0x01 (UTF-16LE) + '€' (0x20AC), then string 7
		// ("Gadget") with rich-text (1 run = 4 bytes) and phonetic (3 bytes).
		let mut cont = Vec::new();
		cont.push(0x01); // switch to UTF-16LE mid-string
		cont.extend_from_slice(&0x20ac_u16.to_le_bytes()); // '€'
		cont.extend_from_slice(&6_u16.to_le_bytes()); // cch = 6
		cont.push(0x08 | 0x04); // Latin-1 + rich-text + phonetic
		cont.extend_from_slice(&1_u16.to_le_bytes()); // cRun = 1 (4 bytes)
		cont.extend_from_slice(&3_u32.to_le_bytes()); // cbExtRst = 3
		cont.extend_from_slice(b"Gadget");
		cont.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]); // 4-byte rich run
		cont.extend_from_slice(&[0x01, 0x02, 0x03]); // 3-byte phonetic
		push_rec(&mut globals, REC_CONTINUE, &cont);

		// Pad with a harmless dummy record so the workbook stream >= 4096 bytes
		// (exercises the regular FAT chain path).
		push_rec(&mut globals, 0x00ff, &[0_u8; 4096]);
		push_rec(&mut globals, REC_EOF, &[]);

		let ws1_offset = globals.len() as u32;
		let ws2_offset = (globals.len() + ws1.len()) as u32;
		globals[bs1_offset_pos..bs1_offset_pos + 4].copy_from_slice(&ws1_offset.to_le_bytes());
		globals[bs2_offset_pos..bs2_offset_pos + 4].copy_from_slice(&ws2_offset.to_le_bytes());

		let mut stream = globals;
		stream.extend_from_slice(&ws1);
		stream.extend_from_slice(&ws2);
		build_ole2_single_stream("Workbook", &stream)
	}

	#[test]
	fn worksheets_cannot_share_or_overlap_a_substream() {
		let mut stream = extract_workbook_stream(&sample_biff8_workbook())
			.unwrap()
			.to_vec();
		let mut offsets = Vec::new();
		let mut pos = 0;
		while let Some((id, payload, next)) = next_record(&stream, pos).unwrap() {
			if id == REC_BOUNDSHEET && payload[5] == 0 {
				offsets.push(pos + 4);
			}
			if id == REC_EOF {
				break;
			}
			pos = next;
		}
		let first = read_u32(&stream, offsets[0]).unwrap();
		let second = read_u32(&stream, offsets[1]).unwrap();
		stream[offsets[0]..offsets[0] + 4].copy_from_slice(&second.to_le_bytes());
		stream[offsets[1]..offsets[1] + 4].copy_from_slice(&first.to_le_bytes());
		let reordered = parse_globals(&stream).unwrap();
		let mut budget = SheetBudget::FULL;
		for (sheet, name, heading) in
			[(&reordered.sheets[0], "Sales", "metric"), (&reordered.sheets[1], "Summary", "item")]
		{
			assert_eq!(sheet.name, name);
			let rows = parse_worksheet(&stream, sheet, &reordered, &mut budget).unwrap();
			assert!(matches!(&rows[0][0],CellValue::Text(s) if s==heading));
		}
		stream[offsets[0]..offsets[0] + 4].copy_from_slice(&first.to_le_bytes());
		// A nested chart is a real BOF, but the first sheet hasn't ended yet.
		let mut chart = Vec::new();
		push_rec(&mut chart, REC_BOF, &[0, 6, 0x20, 0, 0, 0, 0, 0]);
		push_rec(&mut chart, REC_EOF, &[]);
		let nested = first + 12;
		let index = nested as usize;
		stream.splice(index..index, chart);
		for start in [first, nested] {
			stream[offsets[1]..offsets[1] + 4].copy_from_slice(&start.to_le_bytes());
			let file = build_ole2_single_stream("Workbook", &stream);
			assert!(matches!(
				parse_xls_all(&file, Path::new("data.xls")),
				Err(XlsError::InvalidBiff(_))
			));
		}
	}

	#[test]
	fn final_worksheet_can_end_at_the_stream_boundary() {
		let file = sample_biff8_workbook();
		let stream = extract_workbook_stream(&file).unwrap();
		let file = build_ole2_single_stream("Workbook", &stream[..stream.len() - 4]);
		let sheets = parse_xls_all(&file, Path::new("data.xls")).unwrap();
		assert_eq!(sheets[1].0, "Summary");
	}

	#[test]
	fn shared_strings_consume_the_workbook_budget_before_copying() {
		let file = sample_biff8_workbook();
		let stream = extract_workbook_stream(&file).unwrap();
		let globals = parse_globals(&stream).unwrap();
		let first = &globals.sheets[0];
		let mut budget = SheetBudget::FULL;
		parse_worksheet(&stream, first, &globals, &mut budget).unwrap();
		let size = MAX_WORKBOOK_BYTES - budget.bytes;
		let mut second_only = SheetBudget::FULL;
		parse_worksheet(&stream, &globals.sheets[1], &globals, &mut second_only).unwrap();
		let mut combined = SheetBudget { bytes: size + (MAX_WORKBOOK_BYTES - second_only.bytes) - 1 };
		parse_worksheet(&stream, first, &globals, &mut combined).unwrap();
		assert!(matches!(
			parse_worksheet(&stream, &globals.sheets[1], &globals, &mut combined),
			Err(XlsError::TooLarge(_))
		));
		budget.bytes = "item".len() - 1;
		assert!(matches!(
			parse_worksheet(&stream, first, &globals, &mut budget),
			Err(XlsError::TooLarge(_))
		));
	}

	#[test]
	fn biff8_multi_sheet_workbook_opens_and_queries_all_cell_types() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("report.xls");
		std::fs::write(&path, sample_biff8_workbook()).unwrap();

		// Opening through Conn mounts one table per worksheet (skipping Chart1).
		let mut conn = Conn::new();
		conn
			.open(Target::File { path: path.clone(), read_only: true }, &OpenOptions::default())
			.unwrap();
		assert_eq!(conn.known_rows(&ObjectId::new("main", "Sales")), Some(2));
		assert_eq!(conn.known_rows(&ObjectId::new("main", "Summary")), Some(1));

		assert_eq!(
			conn
				.query_value("SELECT item FROM \"Sales\" WHERE qty = 12")
				.unwrap(),
			DbValue::Text(String::from("Widget €"))
		);
		assert_eq!(
			conn
				.query_value("SELECT price FROM \"Sales\" WHERE item = 'Widget €'")
				.unwrap(),
			DbValue::Real(19.95)
		);
		assert_eq!(
			conn
				.query_value("SELECT active FROM \"Sales\" WHERE item = 'Widget €'")
				.unwrap(),
			DbValue::Integer(1)
		);
		assert_eq!(
			conn
				.query_value("SELECT date FROM \"Sales\" WHERE item = 'Widget €'")
				.unwrap(),
			DbValue::Text(String::from("2025-01-01"))
		);
		assert_eq!(
			conn
				.query_value("SELECT note FROM \"Sales\" WHERE item = 'Widget €'")
				.unwrap(),
			DbValue::Text(String::from("ok-formula"))
		);
		assert_eq!(
			conn
				.query_value("SELECT qty FROM \"Sales\" WHERE item = 'Gadget'")
				.unwrap(),
			DbValue::Integer(-4)
		);
		assert_eq!(
			conn
				.query_value("SELECT price FROM \"Sales\" WHERE item = 'Gadget'")
				.unwrap(),
			DbValue::Real(3.5)
		);
		assert_eq!(
			conn
				.query_value("SELECT date FROM \"Sales\" WHERE item = 'Gadget'")
				.unwrap(),
			DbValue::Text(String::from("2025-01-02 12:00:00"))
		);
		assert_eq!(
			conn
				.query_value("SELECT note FROM \"Sales\" WHERE item = 'Gadget'")
				.unwrap(),
			DbValue::Text(String::from("#DIV/0!"))
		);
		assert_eq!(
			conn
				.query_value("SELECT val FROM \"Summary\" WHERE metric = 'total'")
				.unwrap(),
			DbValue::Integer(99)
		);

		// Direct SQL virtual table options (`sheet`, `index`, `header=no`).
		let db = rusqlite::Connection::open_in_memory().unwrap();
		register(&db).unwrap();
		db.execute_batch(&create_sql_with("xls", "sum_raw", &path, &[
			("index", "1"),
			("header", "no"),
		]))
		.unwrap();
		assert_eq!(column::<String>(&db, "SELECT col_1 FROM sum_raw"), vec!["metric", "total"]);
		assert_eq!(rows(&db, "SELECT col_1, col_2 FROM sum_raw").len(), 2);
	}

	#[test]
	fn biff5_ministream_and_1904_date_mode_decode_cleanly() {
		let mut ws = Vec::new();
		push_rec(&mut ws, REC_BOF, &[0x00, 0x05, 0x10, 0x00, 0, 0, 0, 0]);
		// Row 0: "city", "when"
		push_rec(&mut ws, REC_LABEL, &[0, 0, 0, 0, 0, 0, 4, 0, b'c', b'i', b't', b'y']);
		push_rec(&mut ws, REC_LABEL, &[0, 0, 1, 0, 0, 0, 4, 0, b'w', b'h', b'e', b'n']);
		// Row 1: Windows-1252 "Caf\xe9" + 1904 serial date 1.0 (1904-01-02) with
		// XF 1
		push_rec(&mut ws, REC_LABEL, &[1, 0, 0, 0, 0, 0, 4, 0, b'C', b'a', b'f', 0xe9]);
		{
			let mut p = vec![1, 0, 1, 0, 1, 0];
			p.extend_from_slice(&1.0_f64.to_le_bytes());
			push_rec(&mut ws, REC_NUMBER, &p);
		}
		push_rec(&mut ws, REC_EOF, &[]);

		let mut globals = Vec::new();
		push_rec(&mut globals, REC_BOF, &[0x00, 0x05, 0x05, 0x00, 0, 0, 0, 0]);
		push_rec(&mut globals, REC_CODEPAGE, &1252_u16.to_le_bytes());
		push_rec(&mut globals, REC_DATEMODE, &1_u16.to_le_bytes()); // 1904 system
		push_rec(&mut globals, REC_XF, &[0, 0, 0, 0, 0, 0, 0, 0]);
		push_rec(&mut globals, REC_XF, &[0, 0, 14, 0, 0, 0, 0, 0]); // built-in date
		let bs_pos = globals.len() + 4;
		push_rec(&mut globals, REC_BOUNDSHEET, &[0, 0, 0, 0, 0, 0x00, 4, b'D', b'a', b't', b'a']);
		push_rec(&mut globals, REC_EOF, &[]);

		let ws_off = globals.len() as u32;
		globals[bs_pos..bs_pos + 4].copy_from_slice(&ws_off.to_le_bytes());
		globals.extend_from_slice(&ws);

		// Stream is < 4096 bytes -> stored in MiniStream/MiniFAT under "Book".
		let xls_bytes = build_ole2_single_stream("Book", &globals);
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("legacy.xls");
		std::fs::write(&path, xls_bytes).unwrap();

		let mut conn = Conn::new();
		conn
			.open(Target::File { path, read_only: true }, &OpenOptions::default())
			.unwrap();
		assert_eq!(
			conn.query_value("SELECT city FROM \"Data\"").unwrap(),
			DbValue::Text(String::from("Café"))
		);
		assert_eq!(
			conn.query_value("SELECT \"when\" FROM \"Data\"").unwrap(),
			DbValue::Text(String::from("1904-01-02"))
		);
	}

	#[test]
	fn corrupt_truncated_cyclic_and_encrypted_xls_fail_without_panicking() {
		let dir = tempfile::tempdir().unwrap();
		let write = |name: &str, bytes: &[u8]| {
			let p = dir.path().join(name);
			std::fs::write(&p, bytes).unwrap();
			p
		};

		// Empty / non-OLE2 / truncated header.
		assert!(open_xls_sheets(&write("empty.xls", b"")).is_err());
		assert!(open_xls_sheets(&write("garbage.xls", b"not ole2")).is_err());
		assert!(open_xls_sheets(&write("short.xls", &OLE2_MAGIC)).is_err());

		// Valid OLE2 container without Workbook/Book (like a Word .doc).
		let word_like = build_ole2_single_stream("WordDocument", &[0_u8; 128]);
		assert!(open_xls_sheets(&write("fake.xls", &word_like)).is_err());

		// Truncated valid XLS at several cut points (cutting into the stream
		// itself).
		let valid = sample_biff8_workbook();
		for cut in [512, 768, 1024, valid.len() / 2, valid.len() - 600] {
			assert!(open_xls_sheets(&write("trunc.xls", &valid[..cut])).is_err());
		}

		// Cyclic FAT chain on directory sector (sector 1 points back to sector
		// 1).
		let mut cyclic = valid;
		cyclic[512 + 4..512 + 8].copy_from_slice(&1_u32.to_le_bytes());
		assert!(open_xls_sheets(&write("cyclic.xls", &cyclic)).is_err());

		// Encrypted workbook (FILEPASS record).
		let mut enc_stream = Vec::new();
		push_rec(&mut enc_stream, REC_BOF, &[0x00, 0x06, 0x05, 0x00, 0, 0, 0, 0]);
		push_rec(&mut enc_stream, REC_FILEPASS, &[0x01, 0x00, 0x00, 0x00]);
		push_rec(&mut enc_stream, REC_EOF, &[]);
		let enc_xls = build_ole2_single_stream("Workbook", &enc_stream);
		assert!(open_xls_sheets(&write("encrypted.xls", &enc_xls)).is_err());
	}
}
