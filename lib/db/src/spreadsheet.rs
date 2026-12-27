//! Spreadsheet workbooks (`.xlsx`, `.xlsm`, `.ods`) as SQLite virtual tables
//! ([`crate::format::XLSX`], [`crate::format::ODS`], modules `xlsx` and `ods`).
//!
//! Opening a workbook through [`crate::sqlite::conn::Conn`] creates one
//! read-only virtual table per worksheet, named after the sheet (deduplicated
//! case-insensitively). Direct SQL can also attach a single sheet:
//!
//! ```sql
//! CREATE VIRTUAL TABLE sales USING xlsx('book.xlsx', sheet='Sales');
//! CREATE VIRTUAL TABLE budget USING ods('budget.ods', sheet='Q1', header=no);
//! ```
//!
//! Both readers enforce [`stencil_archive::Limits::DEFAULT`] on the ZIP
//! container and cap grid dimensions, XML nesting depth, and total
//! materialized cells so corrupt or adversarial inputs cannot panic or exhaust
//! memory.

use std::{
	fmt::{self, Write as _},
	ops::Range,
	path::{Path, PathBuf},
	sync::Arc,
};

use arrow_array::{
	Array as _, ArrayRef, BooleanArray, Float64Array, Int64Array, StringArray, UInt64Array,
};
use arrow_schema::{DataType, Field, Fields};
use quick_xml::{
	Reader, XmlVersion,
	events::{BytesStart, Event},
};
use stencil_archive::{Limits, normalize_path, zip::Archive};
use stencil_hash::{HashMap, HashSet};

use crate::table::{Batches, Error, Statistics, Table, text};

/// Rows per chunk for statistics and pruning.
const CHUNK_ROWS: usize = 4096;

/// Maximum columns materialized in a sheet (Excel's `XFD` limit).
pub const MAX_COLS: usize = 16_384;

/// Maximum rows materialized in a sheet (Excel's row limit).
pub const MAX_ROWS: usize = 1_048_576;

/// Maximum total cells materialized for one sheet (`rows × cols`), guarding
/// against sparse-coordinate and repeated-row OOM bombs.
pub const MAX_TOTAL_CELLS: usize = 4_000_000;

/// Maximum XML element nesting depth allowed while streaming a part.
const MAX_XML_DEPTH: usize = 256;

/// Maximum space count expanded from a single ODS `<text:s text:c="N"/>`.
const MAX_ODS_SPACES: usize = 65_536;

/// Relationship suffix for the OOXML workbook root part in `_rels/.rels`.
const OFFICE_DOCUMENT_REL: &str = "/officeDocument";

/// Relationship suffix for the OOXML shared strings table.
const SHARED_STRINGS_REL: &str = "/sharedStrings";

/// Relationship suffix for the OOXML styles part.
const STYLES_REL: &str = "/styles";

/// A single sheet opened from a workbook, paired with its SQL table name and
/// original worksheet name.
pub struct OpenedSheet {
	/// Deduplicated SQL table name in `main`.
	pub table_name: String,
	/// Original sheet name from the workbook.
	pub sheet_name: String,
	/// The decoded sheet as a [`Table`].
	pub table:      Arc<dyn Table>,
}

/// Which sheet a `CREATE VIRTUAL TABLE` call selects.
#[derive(Clone, Debug, Default)]
pub struct OpenArgs {
	pub(crate) sheet:  Option<String>,
	pub(crate) index:  Option<usize>,
	pub(crate) header: bool,
}

/// Format-specific error wrapped inside [`Error::Format`].
#[derive(Debug)]
enum SpreadsheetError {
	Archive(stencil_archive::Error),
	Xml(String),
	NotUtf8,
	MissingPart(&'static str),
	NoSheets,
	SheetNotFound(String),
	SheetIndexOutOfRange { index: usize, count: usize },
	TooLarge(&'static str),
}

impl fmt::Display for SpreadsheetError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Archive(err) => write!(f, "{err}"),
			Self::Xml(detail) => write!(f, "malformed XML: {detail}"),
			Self::NotUtf8 => f.write_str("XML part is not valid UTF-8"),
			Self::MissingPart(part) => write!(f, "missing required part '{part}'"),
			Self::NoSheets => f.write_str("workbook contains no worksheets"),
			Self::SheetNotFound(name) => write!(f, "worksheet '{name}' not found"),
			Self::SheetIndexOutOfRange { index, count } => {
				write!(f, "worksheet index {index} out of range (workbook has {count} sheets)")
			},
			Self::TooLarge(detail) => write!(f, "spreadsheet exceeds safety limits: {detail}"),
		}
	}
}

impl std::error::Error for SpreadsheetError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Archive(err) => Some(err),
			_ => None,
		}
	}
}

impl From<stencil_archive::Error> for SpreadsheetError {
	fn from(err: stencil_archive::Error) -> Self {
		Self::Archive(err)
	}
}

fn format_err(path: &Path, format: &'static str, err: SpreadsheetError) -> Error {
	Error::Format { path: path.to_owned(), format, source: Box::new(err) }
}

/// Opens a single worksheet of an `.xlsx` or `.xlsm` workbook as a [`Table`].
///
/// Options: `sheet='<name>'`, `index=<0-based>`, `header=yes|no`.
///
/// # Errors
///
/// Unknown or malformed option, unreadable file, corrupt ZIP/XML, or missing
/// worksheet.
pub fn open_xlsx(path: &Path, options: &[(String, String)]) -> Result<Arc<dyn Table>, Error> {
	let args = parse_options(options)?;
	let bytes = read_file_bounded(path, "XLSX")?;
	let sheet =
		parse_xlsx_selected(&bytes, path, &args).map_err(|err| format_err(path, "XLSX", err))?;
	Ok(Arc::new(sheet))
}

/// Opens a single worksheet of an `.ods` spreadsheet as a [`Table`].
///
/// Options: `sheet='<name>'`, `index=<0-based>`, `header=yes|no`.
///
/// # Errors
///
/// Unknown or malformed option, unreadable file, corrupt ZIP/XML, or missing
/// worksheet.
pub fn open_ods(path: &Path, options: &[(String, String)]) -> Result<Arc<dyn Table>, Error> {
	let args = parse_options(options)?;
	let bytes = read_file_bounded(path, "ODS")?;
	let sheet =
		parse_ods_selected(&bytes, path, &args).map_err(|err| format_err(path, "ODS", err))?;
	Ok(Arc::new(sheet))
}

/// Opens every worksheet of an `.xlsx` or `.xlsm` workbook in workbook order.
///
/// # Errors
///
/// Unreadable file, corrupt ZIP/XML, or a workbook with no worksheets.
pub fn open_xlsx_sheets(path: &Path) -> Result<Vec<OpenedSheet>, Error> {
	let _span = tracing::debug_span!("xlsx_open_sheets", path = %path.display()).entered();
	let bytes = read_file_bounded(path, "XLSX")?;
	let parsed = parse_xlsx_all(&bytes, path).map_err(|err| format_err(path, "XLSX", err))?;
	Ok(dedup_sheet_tables(parsed))
}

/// Opens every worksheet of an `.ods` spreadsheet in document order.
///
/// # Errors
///
/// Unreadable file, corrupt ZIP/XML, or a workbook with no worksheets.
pub fn open_ods_sheets(path: &Path) -> Result<Vec<OpenedSheet>, Error> {
	let _span = tracing::debug_span!("ods_open_sheets", path = %path.display()).entered();
	let bytes = read_file_bounded(path, "ODS")?;
	let parsed = parse_ods_all(&bytes, path).map_err(|err| format_err(path, "ODS", err))?;
	Ok(dedup_sheet_tables(parsed))
}

/// Reads a workbook file from disk while enforcing [`Limits::DEFAULT`]'s total
/// byte ceiling before allocating.
pub fn read_file_bounded(path: &Path, format: &'static str) -> Result<Vec<u8>, Error> {
	let meta =
		std::fs::metadata(path).map_err(|source| Error::Io { path: path.to_owned(), source })?;
	if meta.len() > Limits::DEFAULT.max_total_size {
		return Err(format_err(
			path,
			format,
			SpreadsheetError::TooLarge("file exceeds archive size limit"),
		));
	}
	std::fs::read(path).map_err(|source| Error::Io { path: path.to_owned(), source })
}

/// Parses `CREATE VIRTUAL TABLE … USING xlsx|ods|xls('file', …)` options.
pub fn parse_options(options: &[(String, String)]) -> Result<OpenArgs, Error> {
	let mut args = OpenArgs { sheet: None, index: None, header: true };
	for (name, value) in options {
		match name.as_str() {
			"sheet" => args.sheet = Some(value.clone()),
			"index" => {
				let idx = value
					.trim()
					.parse::<usize>()
					.map_err(|_| Error::Usage(format!("invalid sheet index '{value}'")))?;
				args.index = Some(idx);
			},
			"header" => {
				let yes = rusqlite::vtab::parse_boolean(value).ok_or_else(|| {
					Error::Usage(stencil_i18n::tr!("csv.invalid_header", value = value))
				})?;
				args.header = yes;
			},
			_ => return Err(Error::Usage(format!("unknown spreadsheet option '{name}'"))),
		}
	}
	Ok(args)
}

/// Deduplicates sheet names into SQLite-unique table names (case-insensitive).
pub fn dedup_sheet_tables(sheets: Vec<(String, SheetTable)>) -> Vec<OpenedSheet> {
	let mut seen = HashSet::default();
	sheets
		.into_iter()
		.enumerate()
		.map(|(i, (raw_name, table))| {
			let base = if raw_name.trim().is_empty() {
				format!("Sheet{}", i + 1)
			} else {
				raw_name.clone()
			};
			let mut candidate = base.clone();
			let mut n = 1_usize;
			while !seen.insert(candidate.to_lowercase()) {
				n += 1;
				candidate = format!("{base}_{n}");
			}
			OpenedSheet { table_name: candidate, sheet_name: raw_name, table: Arc::new(table) }
		})
		.collect()
}

// ------------------------------------------------------------------ Table impl

/// One decoded worksheet held as typed Arrow columns.
#[derive(Debug)]
pub struct SheetTable {
	path:    PathBuf,
	fields:  Fields,
	columns: Vec<ArrayRef>,
	chunks:  Vec<Range<u64>>,
	stats:   Vec<(ArrayRef, ArrayRef, UInt64Array)>,
	sizes:   Vec<u64>,
}

/// A single parsed cell value before column type inference.
#[derive(Clone, Debug, PartialEq)]
pub enum CellValue {
	Null,
	Bool(bool),
	Int(i64),
	Real(f64),
	Text(String),
}

impl CellValue {
	pub(crate) const fn is_null(&self) -> bool {
		matches!(self, Self::Null)
	}
}

/// Inferred Arrow column kind across a sheet's data rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColKind {
	Empty,
	Bool,
	Int,
	Real,
	Text,
}

impl ColKind {
	const fn merge(self, cell: &CellValue) -> Self {
		match cell {
			CellValue::Null => self,
			CellValue::Bool(_) => match self {
				Self::Empty | Self::Bool => Self::Bool,
				_ => Self::Text,
			},
			CellValue::Int(_) => match self {
				Self::Empty | Self::Int => Self::Int,
				Self::Real => Self::Real,
				_ => Self::Text,
			},
			CellValue::Real(_) => match self {
				Self::Empty | Self::Int | Self::Real => Self::Real,
				_ => Self::Text,
			},
			CellValue::Text(_) => Self::Text,
		}
	}
}

impl SheetTable {
	/// Builds a [`SheetTable`] from parsed non-empty rows, returning an error
	/// description if the materialized cell grid exceeds [`MAX_TOTAL_CELLS`].
	pub(crate) fn from_rows_checked(
		path: &Path,
		rows: Vec<Vec<CellValue>>,
		header: bool,
	) -> Result<Self, &'static str> {
		if rows.is_empty() {
			let field = Arc::new(Field::new("col_1", DataType::Utf8, true));
			let fields = Fields::from(vec![field]);
			let array: ArrayRef = Arc::new(StringArray::from(Vec::<Option<&str>>::new()));
			return Ok(Self {
				path: path.to_owned(),
				fields,
				columns: vec![array],
				chunks: Vec::new(),
				stats: Vec::new(),
				sizes: vec![0],
			});
		}

		let width = rows.iter().map(Vec::len).max().unwrap_or(0).max(1);
		let (col_names, data_rows): (Vec<String>, &[Vec<CellValue>]) = if header {
			let names = make_headers(&rows[0], width);
			(names, &rows[1..])
		} else {
			let names = (0..width).map(|i| format!("col_{}", i + 1)).collect();
			(names, &rows[..])
		};

		let num_rows = data_rows.len();
		if num_rows.saturating_mul(width) > MAX_TOTAL_CELLS {
			return Err("sheet exceeds cell count limit");
		}

		let mut chunks = Vec::new();
		let mut start = 0_usize;
		while start < num_rows {
			let end = (start + CHUNK_ROWS).min(num_rows);
			chunks.push(start as u64..end as u64);
			start = end;
		}

		let mut fields_vec = Vec::with_capacity(width);
		let mut columns = Vec::with_capacity(width);
		let mut stats = Vec::with_capacity(width);
		let mut sizes = Vec::with_capacity(width);

		for (col_idx, name) in col_names.into_iter().enumerate() {
			let mut kind = ColKind::Empty;
			for row in data_rows {
				if let Some(cell) = row.get(col_idx) {
					kind = kind.merge(cell);
				}
			}
			let (data_type, array, col_stats) = build_column(data_rows, col_idx, kind, &chunks);
			sizes.push(array.get_array_memory_size() as u64);
			fields_vec.push(Arc::new(Field::new(name, data_type, true)));
			columns.push(array);
			stats.push(col_stats);
		}

		Ok(Self {
			path: path.to_owned(),
			fields: Fields::from(fields_vec),
			columns,
			chunks,
			stats,
			sizes,
		})
	}

	/// Builds a [`SheetTable`] from parsed non-empty rows.
	fn from_rows(
		path: &Path,
		rows: Vec<Vec<CellValue>>,
		header: bool,
	) -> Result<Self, SpreadsheetError> {
		Self::from_rows_checked(path, rows, header).map_err(SpreadsheetError::TooLarge)
	}
}

/// Builds deduplicated column names from the first non-empty row.
fn make_headers(header_row: &[CellValue], width: usize) -> Vec<String> {
	let mut seen = HashSet::default();
	let mut names = Vec::with_capacity(width);
	for i in 0..width {
		let raw = match header_row.get(i) {
			Some(CellValue::Text(s)) => {
				let trimmed = s.trim();
				if trimmed.is_empty() {
					None
				} else {
					Some(trimmed.to_owned())
				}
			},
			Some(CellValue::Int(n)) => Some(n.to_string()),
			Some(CellValue::Real(r)) => Some(format_real(*r)),
			Some(CellValue::Bool(b)) => Some(String::from(if *b { "TRUE" } else { "FALSE" })),
			Some(CellValue::Null) | None => None,
		};
		let base = raw.unwrap_or_else(|| format!("col_{}", i + 1));
		let mut candidate = base.clone();
		let mut n = 1_usize;
		while !seen.insert(candidate.to_lowercase()) {
			n += 1;
			candidate = format!("{base}_{n}");
		}
		names.push(candidate);
	}
	names
}

/// Builds an Arrow array and per-chunk statistics for column `col_idx`.
fn build_column(
	rows: &[Vec<CellValue>],
	col_idx: usize,
	kind: ColKind,
	chunks: &[Range<u64>],
) -> (DataType, ArrayRef, (ArrayRef, ArrayRef, UInt64Array)) {
	match kind {
		ColKind::Bool => {
			let values: Vec<Option<bool>> = rows
				.iter()
				.map(|row| match row.get(col_idx) {
					Some(CellValue::Bool(b)) => Some(*b),
					_ => None,
				})
				.collect();
			let array = BooleanArray::from(values);
			let stats = bool_stats(&array, chunks);
			(DataType::Boolean, Arc::new(array), stats)
		},
		ColKind::Int => {
			let values: Vec<Option<i64>> = rows
				.iter()
				.map(|row| match row.get(col_idx) {
					Some(CellValue::Int(n)) => Some(*n),
					_ => None,
				})
				.collect();
			let array = Int64Array::from(values);
			let stats = int_stats(&array, chunks);
			(DataType::Int64, Arc::new(array), stats)
		},
		ColKind::Real => {
			let values: Vec<Option<f64>> = rows
				.iter()
				.map(|row| match row.get(col_idx) {
					Some(CellValue::Real(r)) => Some(*r),
					Some(CellValue::Int(n)) => Some(*n as f64),
					_ => None,
				})
				.collect();
			let array = Float64Array::from(values);
			let stats = float_stats(&array, chunks);
			(DataType::Float64, Arc::new(array), stats)
		},
		ColKind::Empty | ColKind::Text => {
			let values: Vec<Option<String>> = rows
				.iter()
				.map(|row| match row.get(col_idx) {
					Some(CellValue::Text(s)) => Some(s.clone()),
					Some(CellValue::Int(n)) => Some(n.to_string()),
					Some(CellValue::Real(r)) => Some(format_real(*r)),
					Some(CellValue::Bool(b)) => Some(String::from(if *b { "TRUE" } else { "FALSE" })),
					Some(CellValue::Null) | None => None,
				})
				.collect();
			let array = StringArray::from(values);
			let stats = string_stats(&array, chunks);
			(DataType::Utf8, Arc::new(array), stats)
		},
	}
}

fn bool_stats(array: &BooleanArray, chunks: &[Range<u64>]) -> (ArrayRef, ArrayRef, UInt64Array) {
	let mut mins = Vec::with_capacity(chunks.len());
	let mut maxes = Vec::with_capacity(chunks.len());
	let mut nulls = Vec::with_capacity(chunks.len());
	for chunk in chunks {
		let mut min: Option<bool> = None;
		let mut max: Option<bool> = None;
		let mut n = 0_u64;
		for row in chunk.start as usize..chunk.end as usize {
			if array.is_null(row) {
				n += 1;
			} else {
				let v = array.value(row);
				min = Some(min.map_or(v, |m| m.min(v)));
				max = Some(max.map_or(v, |m| m.max(v)));
			}
		}
		mins.push(min);
		maxes.push(max);
		nulls.push(n);
	}
	(
		Arc::new(BooleanArray::from(mins)),
		Arc::new(BooleanArray::from(maxes)),
		UInt64Array::from(nulls),
	)
}

fn int_stats(array: &Int64Array, chunks: &[Range<u64>]) -> (ArrayRef, ArrayRef, UInt64Array) {
	let mut mins = Vec::with_capacity(chunks.len());
	let mut maxes = Vec::with_capacity(chunks.len());
	let mut nulls = Vec::with_capacity(chunks.len());
	for chunk in chunks {
		let mut min: Option<i64> = None;
		let mut max: Option<i64> = None;
		let mut n = 0_u64;
		for row in chunk.start as usize..chunk.end as usize {
			if array.is_null(row) {
				n += 1;
			} else {
				let v = array.value(row);
				min = Some(min.map_or(v, |m| m.min(v)));
				max = Some(max.map_or(v, |m| m.max(v)));
			}
		}
		mins.push(min);
		maxes.push(max);
		nulls.push(n);
	}
	(Arc::new(Int64Array::from(mins)), Arc::new(Int64Array::from(maxes)), UInt64Array::from(nulls))
}

fn float_stats(array: &Float64Array, chunks: &[Range<u64>]) -> (ArrayRef, ArrayRef, UInt64Array) {
	let mut mins = Vec::with_capacity(chunks.len());
	let mut maxes = Vec::with_capacity(chunks.len());
	let mut nulls = Vec::with_capacity(chunks.len());
	for chunk in chunks {
		let mut min: Option<f64> = None;
		let mut max: Option<f64> = None;
		let mut n = 0_u64;
		for row in chunk.start as usize..chunk.end as usize {
			if array.is_null(row) {
				n += 1;
			} else {
				let v = array.value(row);
				if v.is_nan() {
					continue;
				}
				min = Some(min.map_or(v, |m| m.min(v)));
				max = Some(max.map_or(v, |m| m.max(v)));
			}
		}
		mins.push(min);
		maxes.push(max);
		nulls.push(n);
	}
	(
		Arc::new(Float64Array::from(mins)),
		Arc::new(Float64Array::from(maxes)),
		UInt64Array::from(nulls),
	)
}

fn string_stats(array: &StringArray, chunks: &[Range<u64>]) -> (ArrayRef, ArrayRef, UInt64Array) {
	let mut mins: Vec<Option<&str>> = Vec::with_capacity(chunks.len());
	let mut maxes: Vec<Option<&str>> = Vec::with_capacity(chunks.len());
	let mut nulls = Vec::with_capacity(chunks.len());
	for chunk in chunks {
		let mut min: Option<&str> = None;
		let mut max: Option<&str> = None;
		let mut n = 0_u64;
		for row in chunk.start as usize..chunk.end as usize {
			if array.is_null(row) {
				n += 1;
			} else {
				let v = array.value(row);
				min = Some(min.map_or(v, |m| m.min(v)));
				max = Some(max.map_or(v, |m| m.max(v)));
			}
		}
		mins.push(min);
		maxes.push(max);
		nulls.push(n);
	}
	(Arc::new(StringArray::from(mins)), Arc::new(StringArray::from(maxes)), UInt64Array::from(nulls))
}

impl Table for SheetTable {
	fn path(&self) -> &Path {
		&self.path
	}

	fn fields(&self) -> &Fields {
		&self.fields
	}

	fn chunks(&self) -> &[Range<u64>] {
		&self.chunks
	}

	fn statistics(&self, column: usize) -> Option<Statistics> {
		if self.chunks.is_empty() {
			return None;
		}
		let (mins, maxes, nulls) = self.stats.get(column)?;
		Some(Statistics {
			mins:  Arc::clone(mins),
			maxes: Arc::clone(maxes),
			nulls: Some(nulls.clone()),
		})
	}

	fn size(&self, column: usize) -> u64 {
		self.sizes.get(column).copied().unwrap_or(0)
	}

	fn read(&self, column: usize, rows: &[Range<u64>], batch: usize) -> Result<Batches, Error> {
		let Some(array) = self.columns.get(column).cloned() else {
			return Err(Error::Changed(self.path.clone()));
		};
		let batch = batch.max(1);
		let mut slices = Vec::new();
		for range in rows {
			let mut start = usize::try_from(range.start).unwrap_or_else(|_| array.len());
			let end = usize::try_from(range.end)
				.unwrap_or_else(|_| array.len())
				.min(array.len());
			while start < end {
				let len = (end - start).min(batch);
				slices.push(Ok(array.slice(start, len)));
				start += len;
			}
		}
		Ok(Box::new(slices.into_iter()))
	}
}

// ----------------------------------------------------------------- XML helpers

/// Validates `bytes` as UTF-8 (stripping an optional UTF-8 BOM).
fn xml_str(bytes: &[u8]) -> Result<&str, SpreadsheetError> {
	let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
	std::str::from_utf8(bytes).map_err(|_| SpreadsheetError::NotUtf8)
}

/// Reads an attribute by its local name, unescaping XML character references.
fn attr_local(start: &BytesStart<'_>, local: &str) -> Option<String> {
	for attr in start.attributes().flatten() {
		if attr.key.local_name().as_ref() == local {
			let value = attr
				.normalized_value(XmlVersion::Implicit1_0)
				.unwrap_or_else(|_| attr.value.clone());
			return Some(value.into_owned());
		}
	}
	None
}

/// Reads an attribute matching `exact` qualified name first, else `local` name.
fn attr_exact_or_local(start: &BytesStart<'_>, exact: &str, local: &str) -> Option<String> {
	let mut fallback = None;
	for attr in start.attributes().flatten() {
		if attr.key.as_ref() == exact {
			let value = attr
				.normalized_value(XmlVersion::Implicit1_0)
				.unwrap_or_else(|_| attr.value.clone());
			return Some(value.into_owned());
		}
		if fallback.is_none() && attr.key.local_name().as_ref() == local {
			let value = attr
				.normalized_value(XmlVersion::Implicit1_0)
				.unwrap_or_else(|_| attr.value.clone());
			fallback = Some(value.into_owned());
		}
	}
	fallback
}

/// Appends a resolved XML character or predefined entity reference to `out`.
fn append_general_ref(out: &mut String, resolved: Option<char>, name: &str) {
	let ch = resolved.or(match name {
		"amp" => Some('&'),
		"lt" => Some('<'),
		"gt" => Some('>'),
		"apos" => Some('\''),
		"quot" => Some('"'),
		_ => None,
	});
	if let Some(ch) = ch {
		out.push(ch);
	}
}

/// Resolves an OOXML relationship `target` relative to `base_dir`.
fn resolve_rel_target(base_dir: &str, target: &str) -> String {
	let target = target.trim();
	if let Some(abs) = target.strip_prefix('/') {
		normalize_path(abs)
	} else if base_dir.is_empty() {
		normalize_path(target)
	} else {
		normalize_path(&format!("{base_dir}/{target}"))
	}
}

// --------------------------------------------------------- Number & date utils

/// Parses a spreadsheet numeric string as `Int` (when exact) or `Real`.
fn parse_number(raw: &str) -> CellValue {
	let trimmed = raw.trim();
	if trimmed.is_empty() {
		return CellValue::Null;
	}
	if let Ok(int) = trimmed.parse::<i64>() {
		return CellValue::Int(int);
	}
	if let Ok(real) = trimmed.parse::<f64>()
		&& real.is_finite()
	{
		if real == 0.0 {
			return CellValue::Int(0);
		}
		// Promote exact whole floats inside IEEE-754's exact integer range.
		const MAX_EXACT: f64 = 9_007_199_254_740_992.0; // 2^53
		if real.fract() == 0.0 && (-MAX_EXACT..=MAX_EXACT).contains(&real) {
			return CellValue::Int(real as i64);
		}
		return CellValue::Real(real);
	}
	CellValue::Text(trimmed.to_owned())
}

/// Formats a floating-point number cleanly for mixed-type text columns.
fn format_real(v: f64) -> String {
	if v == 0.0 {
		return String::from("0");
	}
	v.to_string()
}

/// Whether `text` is a spreadsheet formula error literal (`#DIV/0!`, `#REF!`,
/// `#N/A`, `#NAME?`, `#VALUE!`, `#NUM!`, `#NULL!`, or `LibreOffice` `Err:502`).
fn is_formula_error(text: &str) -> bool {
	let t = text.trim();
	if t.is_empty() {
		return false;
	}
	if t == "#N/A" {
		return true;
	}
	if t.starts_with('#') && (t.ends_with('!') || t.ends_with('?')) && t.len() <= 24 {
		return true;
	}
	if let Some(code) = t.strip_prefix("Err:") {
		return !code.is_empty() && code.bytes().all(|b| b.is_ascii_digit());
	}
	false
}

/// Normalizes an ISO-8601 date or timestamp (`YYYY-MM-DDTHH:MM:SS` ->
/// `YYYY-MM-DD HH:MM:SS`) so SQLite's date functions parse it uniformly.
fn normalize_iso_datetime(raw: &str) -> String {
	let trimmed = raw.trim();
	if trimmed.len() >= 11
		&& trimmed.as_bytes().get(4) == Some(&b'-')
		&& trimmed.as_bytes().get(7) == Some(&b'-')
		&& matches!(trimmed.as_bytes().get(10), Some(b'T' | b't'))
	{
		let mut out = trimmed.to_owned();
		// Replace only the date/time separator `T`.
		out.replace_range(10..11, " ");
		return out;
	}
	trimmed.to_owned()
}

/// Whether an Excel number format describes a date, a time, or both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateKind {
	None,
	Date,
	Time,
	DateTime,
}

/// Classifies an OOXML built-in number format ID (`ECMA-376` §18.8.30).
pub const fn builtin_date_kind(num_fmt_id: u32) -> DateKind {
	match num_fmt_id {
		14..=17 | 27..=36 | 50..=58 => DateKind::Date,
		18..=21 | 45..=47 => DateKind::Time,
		22 => DateKind::DateTime,
		_ => DateKind::None,
	}
}

/// Classifies a custom Excel number format string by inspecting its first
/// section outside quoted literals, backslash/padding escapes, and color or
/// locale brackets (`[Red]`, `[$-409]`, `[$USD]`).
pub fn classify_custom_format(code: &str) -> DateKind {
	let trimmed = code.trim();
	if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("general") {
		return DateKind::None;
	}
	let bytes = trimmed.as_bytes();
	let mut i = 0;
	let mut in_quotes = false;
	let mut has_date = false;
	let mut has_time = false;
	let mut has_m = false;

	while i < bytes.len() {
		let b = bytes[i];
		if in_quotes {
			if b == b'"' {
				in_quotes = false;
			}
			i += 1;
			continue;
		}
		match b {
			b';' => break, // Only inspect the positive/primary section.
			b'"' => {
				in_quotes = true;
				i += 1;
			},
			b'\\' | b'_' | b'*' => {
				// Skip the next UTF-8 character.
				i += 1;
				if i < bytes.len() {
					let ch_len = trimmed[i..].chars().next().map_or(1, char::len_utf8);
					i += ch_len;
				}
			},
			b'[' => {
				if let Some(rel_end) = bytes[i + 1..].iter().position(|&c| c == b']') {
					let inner = &trimmed[i + 1..i + 1 + rel_end];
					if is_elapsed_time_token(inner) {
						has_time = true;
					}
					i += rel_end + 2;
				} else {
					break;
				}
			},
			b'y' | b'Y' | b'd' | b'D' => {
				has_date = true;
				i += 1;
			},
			b'h' | b'H' | b's' | b'S' => {
				has_time = true;
				i += 1;
			},
			b'm' | b'M' => {
				has_m = true;
				i += 1;
			},
			b'a' | b'A' => {
				let rest = &bytes[i..];
				if rest.len() >= 5 && rest[..5].eq_ignore_ascii_case(b"am/pm") {
					has_time = true;
					i += 5;
				} else if rest.len() >= 3 && rest[..3].eq_ignore_ascii_case(b"a/p") {
					has_time = true;
					i += 3;
				} else {
					i += 1;
				}
			},
			_ => i += 1,
		}
	}

	match (has_date, has_time, has_m) {
		(true, true, _) => DateKind::DateTime,
		(true, false, _) => DateKind::Date,
		(false, true, _) => DateKind::Time,
		(false, false, true) => DateKind::Date,
		(false, false, false) => DateKind::None,
	}
}

/// Whether the text inside `[...]` is an elapsed time unit (`h`, `hh`, `m`,
/// `mm`, `s`, `ss`).
fn is_elapsed_time_token(inner: &str) -> bool {
	let lower = inner.to_ascii_lowercase();
	matches!(lower.as_str(), "h" | "hh" | "m" | "mm" | "s" | "ss")
}

/// Converts an Excel serial date/time to ISO-8601 text (`YYYY-MM-DD`,
/// `YYYY-MM-DD HH:MM:SS`, or `HH:MM:SS`).
///
/// Returns `None` if `serial` is non-finite or outside a sane calendar range.
pub fn excel_serial_to_iso(serial: f64, date1904: bool, kind: DateKind) -> Option<String> {
	if !serial.is_finite() || !(-693_594.0..=2_958_465.0).contains(&serial) {
		return None;
	}
	let whole = serial.floor();
	let frac = serial - whole;
	let mut secs = (frac * 86_400.0).round() as i64;
	let mut days = whole as i64;
	if secs >= 86_400 {
		secs -= 86_400;
		days += 1;
	}
	let hour = secs / 3600;
	let min = (secs % 3600) / 60;
	let sec = secs % 60;

	if kind == DateKind::Time && days == 0 {
		return Some(format!("{hour:02}:{min:02}:{sec:02}"));
	}

	let mut out = String::with_capacity(19);
	if !date1904 && days == 60 {
		// Excel's fictitious Lotus 1-2-3 leap day.
		out.push_str("1900-02-29");
	} else {
		let unix_days = if date1904 {
			days - 24_107
		} else if days < 60 {
			days - 25_568
		} else {
			days - 25_569
		};
		text::date(unix_days, &mut out);
	}

	let include_time = kind == DateKind::DateTime || secs != 0;
	if include_time {
		let _ = write!(out, " {hour:02}:{min:02}:{sec:02}");
	}
	Some(out)
}

/// Parses an ODF ISO-8601 duration (`PT14H30M05S`, `-PT01H02M03.5S`) into
/// `HH:MM:SS[.fff]`. Falls back to the trimmed raw string if unrecognized.
fn format_ods_time(raw: &str) -> String {
	let trimmed = raw.trim();
	let (neg, body) = match trimmed.strip_prefix('-') {
		Some(rest) => (true, rest),
		None => (false, trimmed),
	};
	let Some(mut rest) = body.strip_prefix("PT") else {
		return trimmed.to_owned();
	};
	let mut mins = 0_u64;
	let mut secs_whole = 0_u64;
	let mut secs_frac: Option<&str> = None;

	let (hours, mut matched_any) = if let Some(pos) = rest.find('H') {
		let Ok(h) = rest[..pos].parse::<u64>() else {
			return trimmed.to_owned();
		};
		rest = &rest[pos + 1..];
		(h, true)
	} else {
		(0_u64, false)
	};
	if let Some(pos) = rest.find('M') {
		let Ok(m) = rest[..pos].parse::<u64>() else {
			return trimmed.to_owned();
		};
		mins = m;
		rest = &rest[pos + 1..];
		matched_any = true;
	}
	if let Some(pos) = rest.find('S') {
		let sec_part = &rest[..pos];
		if let Some((whole, frac)) = sec_part.split_once('.') {
			let Ok(s) = whole.parse::<u64>() else {
				return trimmed.to_owned();
			};
			if !frac.bytes().all(|b| b.is_ascii_digit()) {
				return trimmed.to_owned();
			}
			secs_whole = s;
			let trimmed_frac = frac.trim_end_matches('0');
			if !trimmed_frac.is_empty() {
				secs_frac = Some(trimmed_frac);
			}
		} else {
			let Ok(s) = sec_part.parse::<u64>() else {
				return trimmed.to_owned();
			};
			secs_whole = s;
		}
		rest = &rest[pos + 1..];
		matched_any = true;
	}

	if !matched_any || !rest.is_empty() {
		return trimmed.to_owned();
	}

	let mut out = String::with_capacity(12);
	if neg {
		out.push('-');
	}
	let _ = write!(out, "{hours:02}:{mins:02}:{secs_whole:02}");
	if let Some(frac) = secs_frac {
		out.push('.');
		out.push_str(frac);
	}
	out
}

// ----------------------------------------------------------------- XLSX / XLSM

struct WorkbookMeta {
	date1904: bool,
	sheets:   Vec<WorkbookSheetRef>,
}

struct WorkbookSheetRef {
	name:   String,
	rel_id: String,
}

struct RelTarget {
	target:   String,
	rel_type: String,
}

#[derive(Default)]
struct XlsxStyles {
	/// `cellXfs` index -> `DateKind`.
	xf_dates: Vec<DateKind>,
}

impl XlsxStyles {
	fn date_kind(&self, style_index: Option<usize>) -> DateKind {
		style_index
			.and_then(|idx| self.xf_dates.get(idx).copied())
			.unwrap_or(DateKind::None)
	}
}

struct XlsxContext {
	date1904:       bool,
	sheets:         Vec<(String, String)>,
	shared_strings: Vec<String>,
	styles:         XlsxStyles,
}

/// Opens the ZIP package and parses workbook metadata, relationships, shared
/// strings, and styles once.
fn load_xlsx_context(archive: &Archive<'_>) -> Result<XlsxContext, SpreadsheetError> {
	let workbook_path = find_xlsx_workbook_path(archive);
	let workbook_dir = workbook_path
		.rsplit_once('/')
		.map_or("", |(dir, _)| dir)
		.to_owned();
	let workbook_file = workbook_path
		.rsplit_once('/')
		.map_or(workbook_path.as_str(), |(_, file)| file);

	let wb_entry = archive
		.find(&workbook_path)
		.ok_or(SpreadsheetError::MissingPart("xl/workbook.xml"))?;
	let wb_bytes = archive.read_with_limits(wb_entry, Limits::DEFAULT)?;
	let meta = parse_xlsx_workbook(xml_str(&wb_bytes)?)?;

	let rels_path = if workbook_dir.is_empty() {
		format!("_rels/{workbook_file}.rels")
	} else {
		format!("{workbook_dir}/_rels/{workbook_file}.rels")
	};
	let rels = match archive.find(&rels_path) {
		Some(entry) => {
			let bytes = archive.read_with_limits(entry, Limits::DEFAULT)?;
			parse_xlsx_rels(xml_str(&bytes)?)?
		},
		None => HashMap::default(),
	};

	let mut sheets = Vec::with_capacity(meta.sheets.len());
	for (i, sheet) in meta.sheets.into_iter().enumerate() {
		let resolved = if let Some(rel) = rels.get(&sheet.rel_id) {
			if rel.rel_type.ends_with("/chartsheet") || rel.rel_type.ends_with("/dialogsheet") {
				continue;
			}
			resolve_rel_target(&workbook_dir, &rel.target)
		} else {
			// Fallback when workbook.xml.rels is absent in a minimal package.
			let fallback =
				resolve_rel_target(&workbook_dir, &format!("worksheets/sheet{}.xml", i + 1));
			if archive.find(&fallback).is_some() {
				fallback
			} else {
				continue;
			}
		};
		sheets.push((sheet.name, resolved));
	}
	if sheets.is_empty() {
		return Err(SpreadsheetError::NoSheets);
	}

	let sst_path = rels
		.values()
		.find(|r| r.rel_type.ends_with(SHARED_STRINGS_REL))
		.map_or_else(
			|| resolve_rel_target(&workbook_dir, "sharedStrings.xml"),
			|r| resolve_rel_target(&workbook_dir, &r.target),
		);
	let shared_strings = match archive.find(&sst_path) {
		Some(entry) => {
			let bytes = archive.read_with_limits(entry, Limits::DEFAULT)?;
			parse_xlsx_shared_strings(xml_str(&bytes)?)?
		},
		None => Vec::new(),
	};

	let styles_path = rels
		.values()
		.find(|r| r.rel_type.ends_with(STYLES_REL))
		.map_or_else(
			|| resolve_rel_target(&workbook_dir, "styles.xml"),
			|r| resolve_rel_target(&workbook_dir, &r.target),
		);
	let styles = match archive.find(&styles_path) {
		Some(entry) => {
			let bytes = archive.read_with_limits(entry, Limits::DEFAULT)?;
			parse_xlsx_styles(xml_str(&bytes)?)?
		},
		None => XlsxStyles::default(),
	};

	Ok(XlsxContext { date1904: meta.date1904, sheets, shared_strings, styles })
}

fn find_xlsx_workbook_path(archive: &Archive<'_>) -> String {
	if let Some(entry) = archive.find("_rels/.rels")
		&& let Ok(bytes) = archive.read_with_limits(entry, Limits::DEFAULT)
		&& let Ok(text) = xml_str(&bytes)
		&& let Ok(rels) = parse_xlsx_rels(text)
		&& let Some(rel) = rels
			.values()
			.find(|r| r.rel_type.ends_with(OFFICE_DOCUMENT_REL))
	{
		let resolved = resolve_rel_target("", &rel.target);
		if !resolved.is_empty() {
			return resolved;
		}
	}
	String::from("xl/workbook.xml")
}

fn parse_xlsx_all(
	bytes: &[u8],
	path: &Path,
) -> Result<Vec<(String, SheetTable)>, SpreadsheetError> {
	let archive = Archive::open_with_limits(bytes, Limits::DEFAULT)?;
	let cx = load_xlsx_context(&archive)?;
	let mut out = Vec::with_capacity(cx.sheets.len());
	for (name, target) in &cx.sheets {
		let entry = archive
			.find(target)
			.ok_or(SpreadsheetError::MissingPart("worksheet XML"))?;
		let ws_bytes = archive.read_with_limits(entry, Limits::DEFAULT)?;
		let rows = parse_xlsx_worksheet(xml_str(&ws_bytes)?, &cx)?;
		let table = SheetTable::from_rows(path, rows, true)?;
		out.push((name.clone(), table));
	}
	Ok(out)
}

fn parse_xlsx_selected(
	bytes: &[u8],
	path: &Path,
	args: &OpenArgs,
) -> Result<SheetTable, SpreadsheetError> {
	let archive = Archive::open_with_limits(bytes, Limits::DEFAULT)?;
	let cx = load_xlsx_context(&archive)?;
	let (_, target) = select_sheet(&cx.sheets, args)?;
	let entry = archive
		.find(target)
		.ok_or(SpreadsheetError::MissingPart("worksheet XML"))?;
	let ws_bytes = archive.read_with_limits(entry, Limits::DEFAULT)?;
	let rows = parse_xlsx_worksheet(xml_str(&ws_bytes)?, &cx)?;
	SheetTable::from_rows(path, rows, args.header)
}

fn select_sheet<'a, T>(
	sheets: &'a [(String, T)],
	args: &OpenArgs,
) -> Result<&'a (String, T), SpreadsheetError> {
	if sheets.is_empty() {
		return Err(SpreadsheetError::NoSheets);
	}
	if let Some(name) = &args.sheet {
		return sheets
			.iter()
			.find(|(n, _)| n == name)
			.or_else(|| sheets.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)))
			.ok_or_else(|| SpreadsheetError::SheetNotFound(name.clone()));
	}
	let index = args.index.unwrap_or(0);
	sheets
		.get(index)
		.ok_or(SpreadsheetError::SheetIndexOutOfRange { index, count: sheets.len() })
}

fn parse_xlsx_workbook(xml: &str) -> Result<WorkbookMeta, SpreadsheetError> {
	let mut reader = Reader::from_str(xml);
	let mut depth = 0_usize;
	let mut date1904 = false;
	let mut sheets = Vec::new();
	loop {
		let event = reader
			.read_event()
			.map_err(|err| SpreadsheetError::Xml(err.to_string()))?;
		match event {
			Event::Start(start) => {
				depth += 1;
				if depth > MAX_XML_DEPTH {
					return Err(SpreadsheetError::TooLarge("XML nesting too deep"));
				}
				handle_workbook_tag(&start, &mut date1904, &mut sheets);
			},
			Event::Empty(start) => {
				handle_workbook_tag(&start, &mut date1904, &mut sheets);
			},
			Event::End(_) => depth = depth.saturating_sub(1),
			Event::Eof => break,
			_ => {},
		}
	}
	Ok(WorkbookMeta { date1904, sheets })
}

fn handle_workbook_tag(
	start: &BytesStart<'_>,
	date1904: &mut bool,
	sheets: &mut Vec<WorkbookSheetRef>,
) {
	match start.local_name().as_ref() {
		"workbookPr" => {
			if let Some(val) = attr_local(start, "date1904") {
				*date1904 = matches!(val.trim(), "1" | "true" | "TRUE" | "True");
			}
		},
		"sheet" => {
			let name = attr_local(start, "name").unwrap_or_default();
			let rel_id = attr_exact_or_local(start, "r:id", "id").unwrap_or_default();
			sheets.push(WorkbookSheetRef { name, rel_id });
		},
		_ => {},
	}
}

fn parse_xlsx_rels(xml: &str) -> Result<HashMap<String, RelTarget>, SpreadsheetError> {
	let mut reader = Reader::from_str(xml);
	let mut depth = 0_usize;
	let mut rels = HashMap::default();
	loop {
		let event = reader
			.read_event()
			.map_err(|err| SpreadsheetError::Xml(err.to_string()))?;
		match event {
			Event::Start(start) => {
				depth += 1;
				if depth > MAX_XML_DEPTH {
					return Err(SpreadsheetError::TooLarge("XML nesting too deep"));
				}
				handle_rel_tag(&start, &mut rels);
			},
			Event::Empty(start) => handle_rel_tag(&start, &mut rels),
			Event::End(_) => depth = depth.saturating_sub(1),
			Event::Eof => break,
			_ => {},
		}
	}
	Ok(rels)
}

fn handle_rel_tag(start: &BytesStart<'_>, rels: &mut HashMap<String, RelTarget>) {
	if start.local_name().as_ref() != "Relationship" {
		return;
	}
	if attr_local(start, "TargetMode").is_some_and(|mode| mode.eq_ignore_ascii_case("external")) {
		return;
	}
	let Some(id) = attr_local(start, "Id") else {
		return;
	};
	let Some(target) = attr_local(start, "Target") else {
		return;
	};
	let rel_type = attr_local(start, "Type").unwrap_or_default();
	rels.insert(id, RelTarget { target, rel_type });
}

fn parse_xlsx_shared_strings(xml: &str) -> Result<Vec<String>, SpreadsheetError> {
	let mut reader = Reader::from_str(xml);
	let mut depth = 0_usize;
	let mut strings = Vec::new();
	let mut in_si = false;
	let mut in_t = false;
	let mut rph_depth = 0_usize;
	let mut current = String::new();

	loop {
		let event = reader
			.read_event()
			.map_err(|err| SpreadsheetError::Xml(err.to_string()))?;
		match event {
			Event::Start(start) => {
				depth += 1;
				if depth > MAX_XML_DEPTH {
					return Err(SpreadsheetError::TooLarge("XML nesting too deep"));
				}
				match start.local_name().as_ref() {
					"si" => {
						in_si = true;
						current.clear();
					},
					"rPh" if in_si => rph_depth += 1,
					"t" if in_si && rph_depth == 0 => in_t = true,
					_ => {},
				}
			},
			Event::Empty(start) => {
				if start.local_name().as_ref() == "si" {
					strings.push(String::new());
				}
			},
			Event::End(end) => {
				depth = depth.saturating_sub(1);
				match end.local_name().as_ref() {
					"si" if in_si => {
						in_si = false;
						in_t = false;
						rph_depth = 0;
						strings.push(std::mem::take(&mut current));
					},
					"rPh" if rph_depth > 0 => rph_depth -= 1,
					"t" => in_t = false,
					_ => {},
				}
			},
			Event::Text(text) if in_t => current.push_str(&text.xml10_content()),
			Event::CData(text) if in_t => current.push_str(&text.xml10_content()),
			Event::GeneralRef(reference) if in_t => {
				append_general_ref(
					&mut current,
					reference.resolve_char_ref().ok().flatten(),
					reference.xml10_content().as_ref(),
				);
			},
			Event::Eof => break,
			_ => {},
		}
	}
	Ok(strings)
}

fn parse_xlsx_styles(xml: &str) -> Result<XlsxStyles, SpreadsheetError> {
	let mut reader = Reader::from_str(xml);
	let mut depth = 0_usize;
	let mut custom_fmts: HashMap<u32, String> = HashMap::default();
	let mut xf_num_fmts: Vec<u32> = Vec::new();
	let mut in_cell_xfs = false;

	loop {
		let event = reader
			.read_event()
			.map_err(|err| SpreadsheetError::Xml(err.to_string()))?;
		match event {
			Event::Start(start) => {
				depth += 1;
				if depth > MAX_XML_DEPTH {
					return Err(SpreadsheetError::TooLarge("XML nesting too deep"));
				}
				match start.local_name().as_ref() {
					"cellXfs" => in_cell_xfs = true,
					"numFmt" => record_num_fmt(&start, &mut custom_fmts),
					"xf" if in_cell_xfs => record_cell_xf(&start, &mut xf_num_fmts),
					_ => {},
				}
			},
			Event::Empty(start) => match start.local_name().as_ref() {
				"numFmt" => record_num_fmt(&start, &mut custom_fmts),
				"xf" if in_cell_xfs => record_cell_xf(&start, &mut xf_num_fmts),
				_ => {},
			},
			Event::End(end) => {
				depth = depth.saturating_sub(1);
				if end.local_name().as_ref() == "cellXfs" {
					in_cell_xfs = false;
				}
			},
			Event::Eof => break,
			_ => {},
		}
	}

	let xf_dates = xf_num_fmts
		.into_iter()
		.map(|id| match custom_fmts.get(&id) {
			Some(code) => classify_custom_format(code),
			None => builtin_date_kind(id),
		})
		.collect();

	Ok(XlsxStyles { xf_dates })
}

fn record_num_fmt(start: &BytesStart<'_>, custom_fmts: &mut HashMap<u32, String>) {
	if let (Some(id), Some(code)) = (attr_local(start, "numFmtId"), attr_local(start, "formatCode"))
		&& let Ok(id) = id.trim().parse::<u32>()
	{
		custom_fmts.insert(id, code);
	}
}

fn record_cell_xf(start: &BytesStart<'_>, xf_num_fmts: &mut Vec<u32>) {
	let id = attr_local(start, "numFmtId")
		.and_then(|v| v.trim().parse::<u32>().ok())
		.unwrap_or(0);
	xf_num_fmts.push(id);
}

/// Parses an Excel column reference prefix from a cell address like `"AB12"`
/// into a 0-based column index.
fn parse_cell_col(reference: &str) -> Option<usize> {
	let mut col = 0_usize;
	let mut saw_letter = false;
	for byte in reference.bytes() {
		let digit = match byte {
			b'A'..=b'Z' => usize::from(byte - b'A' + 1),
			b'a'..=b'z' => usize::from(byte - b'a' + 1),
			_ => break,
		};
		saw_letter = true;
		col = col.checked_mul(26)?.checked_add(digit)?;
		if col > MAX_COLS {
			return None;
		}
	}
	saw_letter.then(|| col - 1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum XlsxCellType {
	Number,
	SharedString,
	InlineString,
	FormulaString,
	Boolean,
	Error,
	IsoDate,
}

impl XlsxCellType {
	fn parse(raw: Option<&str>) -> Self {
		match raw {
			Some("s") => Self::SharedString,
			Some("inlineStr") => Self::InlineString,
			Some("str") => Self::FormulaString,
			Some("b") => Self::Boolean,
			Some("e") => Self::Error,
			Some("d") => Self::IsoDate,
			_ => Self::Number,
		}
	}
}

fn parse_xlsx_worksheet(
	xml: &str,
	cx: &XlsxContext,
) -> Result<Vec<Vec<CellValue>>, SpreadsheetError> {
	let mut reader = Reader::from_str(xml);
	let mut depth = 0_usize;
	let mut in_sheet_data = false;
	let mut in_row = false;
	let mut in_cell = false;
	let mut in_v = false;
	let mut in_is = false;
	let mut in_t = false;
	let mut rph_depth = 0_usize;

	let mut cell_type = XlsxCellType::Number;
	let mut cell_style: Option<usize> = None;
	let mut cell_col = 0_usize;
	let mut next_col = 0_usize;
	let mut has_value = false;
	let mut text_buf = String::new();

	let mut rows: Vec<Vec<CellValue>> = Vec::new();
	let mut current_row: Vec<CellValue> = Vec::new();
	let mut max_width = 0_usize;

	loop {
		let event = reader
			.read_event()
			.map_err(|err| SpreadsheetError::Xml(err.to_string()))?;
		match event {
			Event::Start(start) => {
				depth += 1;
				if depth > MAX_XML_DEPTH {
					return Err(SpreadsheetError::TooLarge("XML nesting too deep"));
				}
				match start.local_name().as_ref() {
					"sheetData" => in_sheet_data = true,
					"row" if in_sheet_data => {
						in_row = true;
						current_row.clear();
						next_col = 0;
					},
					"c" if in_row => {
						in_cell = true;
						in_v = false;
						in_is = false;
						in_t = false;
						rph_depth = 0;
						has_value = false;
						text_buf.clear();
						cell_type = XlsxCellType::parse(attr_local(&start, "t").as_deref());
						cell_style = attr_local(&start, "s").and_then(|s| s.trim().parse().ok());
						cell_col = match attr_local(&start, "r") {
							Some(r) => parse_cell_col(&r)
								.ok_or(SpreadsheetError::TooLarge("column reference out of bounds"))?,
							None => next_col,
						};
						if cell_col >= MAX_COLS {
							return Err(SpreadsheetError::TooLarge("column index exceeds limit"));
						}
						next_col = cell_col + 1;
					},
					"v" if in_cell && !in_is => {
						in_v = true;
						has_value = true;
						text_buf.clear();
					},
					"is" if in_cell => {
						in_is = true;
						has_value = true;
						text_buf.clear();
					},
					"rPh" if in_is => rph_depth += 1,
					"t" if in_is && rph_depth == 0 => in_t = true,
					_ => {},
				}
			},
			Event::Empty(start) => match start.local_name().as_ref() {
				"c" if in_row => {
					let col = match attr_local(&start, "r") {
						Some(r) => parse_cell_col(&r)
							.ok_or(SpreadsheetError::TooLarge("column reference out of bounds"))?,
						None => next_col,
					};
					if col >= MAX_COLS {
						return Err(SpreadsheetError::TooLarge("column index exceeds limit"));
					}
					next_col = col + 1;
				},
				"v" if in_cell && !in_is => {
					has_value = true;
					text_buf.clear();
				},
				"is" if in_cell => {
					has_value = true;
					text_buf.clear();
				},
				_ => {},
			},
			Event::End(end) => {
				depth = depth.saturating_sub(1);
				match end.local_name().as_ref() {
					"sheetData" => in_sheet_data = false,
					"row" if in_row => {
						in_row = false;
						while current_row.last().is_some_and(CellValue::is_null) {
							current_row.pop();
						}
						if !current_row.is_empty() {
							if rows.len() >= MAX_ROWS {
								return Err(SpreadsheetError::TooLarge("row count exceeds limit"));
							}
							max_width = max_width.max(current_row.len());
							if (rows.len() + 1).saturating_mul(max_width) > MAX_TOTAL_CELLS {
								return Err(SpreadsheetError::TooLarge("sheet exceeds cell count limit"));
							}
							rows.push(std::mem::take(&mut current_row));
						}
					},
					"c" if in_cell => {
						in_cell = false;
						in_v = false;
						in_is = false;
						in_t = false;
						rph_depth = 0;
						let value = if has_value {
							decode_xlsx_cell(cell_type, cell_style, &text_buf, cx)
						} else {
							CellValue::Null
						};
						if !value.is_null() {
							if cell_col >= current_row.len() {
								current_row.resize(cell_col + 1, CellValue::Null);
							}
							current_row[cell_col] = value;
						}
					},
					"v" => in_v = false,
					"is" => {
						in_is = false;
						in_t = false;
						rph_depth = 0;
					},
					"rPh" if rph_depth > 0 => rph_depth -= 1,
					"t" => in_t = false,
					_ => {},
				}
			},
			Event::Text(text) if in_v || in_t => text_buf.push_str(&text.xml10_content()),
			Event::CData(text) if in_v || in_t => text_buf.push_str(&text.xml10_content()),
			Event::GeneralRef(reference) if in_v || in_t => {
				append_general_ref(
					&mut text_buf,
					reference.resolve_char_ref().ok().flatten(),
					reference.xml10_content().as_ref(),
				);
			},
			Event::Eof => break,
			_ => {},
		}
	}

	Ok(rows)
}

fn decode_xlsx_cell(
	cell_type: XlsxCellType,
	style: Option<usize>,
	raw: &str,
	cx: &XlsxContext,
) -> CellValue {
	match cell_type {
		XlsxCellType::SharedString => raw
			.trim()
			.parse::<usize>()
			.ok()
			.and_then(|idx| cx.shared_strings.get(idx))
			.map_or(CellValue::Null, |s| CellValue::Text(s.clone())),
		XlsxCellType::InlineString | XlsxCellType::FormulaString => CellValue::Text(raw.to_owned()),
		XlsxCellType::Error => {
			let t = raw.trim();
			if t.is_empty() {
				CellValue::Null
			} else {
				CellValue::Text(t.to_owned())
			}
		},
		XlsxCellType::IsoDate => {
			let t = raw.trim();
			if t.is_empty() {
				CellValue::Null
			} else {
				CellValue::Text(normalize_iso_datetime(t))
			}
		},
		XlsxCellType::Boolean => match raw.trim() {
			"1" | "true" | "TRUE" | "True" => CellValue::Bool(true),
			"0" | "false" | "FALSE" | "False" => CellValue::Bool(false),
			"" => CellValue::Null,
			other => CellValue::Text(other.to_owned()),
		},
		XlsxCellType::Number => {
			let trimmed = raw.trim();
			if trimmed.is_empty() {
				return CellValue::Null;
			}
			let date_kind = cx.styles.date_kind(style);
			if date_kind != DateKind::None
				&& let Ok(serial) = trimmed.parse::<f64>()
				&& let Some(iso) = excel_serial_to_iso(serial, cx.date1904, date_kind)
			{
				return CellValue::Text(iso);
			}
			parse_number(trimmed)
		},
	}
}

// ------------------------------------------------------------------------- ODS

#[derive(Default)]
struct OdsCellState {
	repeat:        usize,
	value_type:    Option<String>,
	value:         Option<String>,
	date_value:    Option<String>,
	time_value:    Option<String>,
	boolean_value: Option<String>,
	string_value:  Option<String>,
	text:          String,
	saw_paragraph: bool,
}

impl OdsCellState {
	fn from_start(start: &BytesStart<'_>) -> Self {
		let repeat =
			attr_exact_or_local(start, "table:number-columns-repeated", "number-columns-repeated")
				.and_then(|v| v.trim().parse::<usize>().ok())
				.unwrap_or(1);
		Self {
			repeat,
			value_type: attr_exact_or_local(start, "office:value-type", "value-type"),
			value: attr_exact_or_local(start, "office:value", "value"),
			date_value: attr_exact_or_local(start, "office:date-value", "date-value"),
			time_value: attr_exact_or_local(start, "office:time-value", "time-value"),
			boolean_value: attr_exact_or_local(start, "office:boolean-value", "boolean-value"),
			string_value: attr_exact_or_local(start, "office:string-value", "string-value"),
			text: String::new(),
			saw_paragraph: false,
		}
	}

	fn into_value(self) -> CellValue {
		let display = self.saw_paragraph.then_some(self.text);
		if let Some(ref text) = display
			&& is_formula_error(text)
		{
			return CellValue::Text(text.trim().to_owned());
		}
		match self.value_type.as_deref() {
			Some("float" | "currency" | "percentage") => {
				if let Some(raw) = self.value.as_deref().or(display.as_deref()) {
					parse_number(raw)
				} else {
					CellValue::Null
				}
			},
			Some("boolean") => {
				let raw = self
					.boolean_value
					.as_deref()
					.or(display.as_deref())
					.unwrap_or("")
					.trim();
				match raw {
					"true" | "TRUE" | "True" | "1" => CellValue::Bool(true),
					"false" | "FALSE" | "False" | "0" => CellValue::Bool(false),
					"" => CellValue::Null,
					other => CellValue::Text(other.to_owned()),
				}
			},
			Some("date") => {
				let raw = self
					.date_value
					.as_deref()
					.or(display.as_deref())
					.unwrap_or("");
				let trimmed = raw.trim();
				if trimmed.is_empty() {
					CellValue::Null
				} else {
					CellValue::Text(normalize_iso_datetime(trimmed))
				}
			},
			Some("time") => {
				let raw = self
					.time_value
					.as_deref()
					.or(display.as_deref())
					.unwrap_or("");
				let trimmed = raw.trim();
				if trimmed.is_empty() {
					CellValue::Null
				} else {
					CellValue::Text(format_ods_time(trimmed))
				}
			},
			Some("string") => match (display, self.string_value) {
				(Some(text), _) => CellValue::Text(text),
				(None, Some(s)) => CellValue::Text(s),
				(None, None) => CellValue::Null,
			},
			_ => match display {
				Some(text) if !text.is_empty() => CellValue::Text(text),
				_ => CellValue::Null,
			},
		}
	}
}

fn parse_ods_all(bytes: &[u8], path: &Path) -> Result<Vec<(String, SheetTable)>, SpreadsheetError> {
	let archive = Archive::open_with_limits(bytes, Limits::DEFAULT)?;
	let entry = archive
		.find("content.xml")
		.ok_or(SpreadsheetError::MissingPart("content.xml"))?;
	let content = archive.read_with_limits(entry, Limits::DEFAULT)?;
	let raw_sheets = parse_ods_content(xml_str(&content)?)?;
	if raw_sheets.is_empty() {
		return Err(SpreadsheetError::NoSheets);
	}
	raw_sheets
		.into_iter()
		.map(|(name, rows)| Ok((name, SheetTable::from_rows(path, rows, true)?)))
		.collect()
}

fn parse_ods_selected(
	bytes: &[u8],
	path: &Path,
	args: &OpenArgs,
) -> Result<SheetTable, SpreadsheetError> {
	let archive = Archive::open_with_limits(bytes, Limits::DEFAULT)?;
	let entry = archive
		.find("content.xml")
		.ok_or(SpreadsheetError::MissingPart("content.xml"))?;
	let content = archive.read_with_limits(entry, Limits::DEFAULT)?;
	let mut raw_sheets = parse_ods_content(xml_str(&content)?)?;
	let selected_idx = {
		let names: Vec<(String, usize)> = raw_sheets
			.iter()
			.enumerate()
			.map(|(i, (name, _))| (name.clone(), i))
			.collect();
		select_sheet(&names, args)?.1
	};
	let (_, rows) = raw_sheets.swap_remove(selected_idx);
	SheetTable::from_rows(path, rows, args.header)
}

type OdsSheet = (String, Vec<Vec<CellValue>>);

fn parse_ods_content(xml: &str) -> Result<Vec<OdsSheet>, SpreadsheetError> {
	let mut reader = Reader::from_str(xml);
	let mut depth = 0_usize;
	let mut sheets: Vec<OdsSheet> = Vec::new();

	// Track top-level `<table:table>` nesting so nested tables inside
	// annotations/cells never corrupt the active sheet.
	let mut table_depth = 0_usize;
	let mut sheet_name = String::new();
	let mut sheet_rows: Vec<Vec<CellValue>> = Vec::new();
	let mut sheet_max_width = 0_usize;

	let mut in_row = false;
	let mut row_repeat = 1_usize;
	let mut current_row: Vec<CellValue> = Vec::new();
	let mut pending_empty_cols = 0_usize;

	let mut active_cell: Option<OdsCellState> = None;
	let mut annotation_depth = 0_usize;
	let mut in_p = false;

	loop {
		let event = reader
			.read_event()
			.map_err(|err| SpreadsheetError::Xml(err.to_string()))?;
		match event {
			Event::Start(start) => {
				depth += 1;
				if depth > MAX_XML_DEPTH {
					return Err(SpreadsheetError::TooLarge("XML nesting too deep"));
				}
				match start.local_name().as_ref() {
					"table" => {
						table_depth += 1;
						if table_depth == 1 {
							sheet_name =
								attr_exact_or_local(&start, "table:name", "name").unwrap_or_default();
							sheet_rows.clear();
							sheet_max_width = 0;
						}
					},
					"table-row" if table_depth == 1 => {
						in_row = true;
						row_repeat = attr_exact_or_local(
							&start,
							"table:number-rows-repeated",
							"number-rows-repeated",
						)
						.and_then(|v| v.trim().parse::<usize>().ok())
						.unwrap_or(1);
						current_row.clear();
						pending_empty_cols = 0;
					},
					"table-cell" if table_depth == 1 && in_row => {
						active_cell = Some(OdsCellState::from_start(&start));
						annotation_depth = 0;
						in_p = false;
					},
					"covered-table-cell" if table_depth == 1 && in_row => {
						let rep = attr_exact_or_local(
							&start,
							"table:number-columns-repeated",
							"number-columns-repeated",
						)
						.and_then(|v| v.trim().parse::<usize>().ok())
						.unwrap_or(1);
						pending_empty_cols = pending_empty_cols.saturating_add(rep);
					},
					"annotation" if active_cell.is_some() => annotation_depth += 1,
					"p" if active_cell.is_some() && annotation_depth == 0 => {
						if let Some(cell) = active_cell.as_mut() {
							if cell.saw_paragraph {
								cell.text.push('\n');
							}
							cell.saw_paragraph = true;
						}
						in_p = true;
					},
					"s" if in_p && annotation_depth == 0 => {
						if let Some(cell) = active_cell.as_mut() {
							push_ods_spaces(&start, &mut cell.text);
						}
					},
					"tab" if in_p && annotation_depth == 0 => {
						if let Some(cell) = active_cell.as_mut() {
							cell.text.push('\t');
						}
					},
					"line-break" if in_p && annotation_depth == 0 => {
						if let Some(cell) = active_cell.as_mut() {
							cell.text.push('\n');
						}
					},
					_ => {},
				}
			},
			Event::Empty(start) => match start.local_name().as_ref() {
				"table" if table_depth == 0 => {
					let name = attr_exact_or_local(&start, "table:name", "name").unwrap_or_default();
					sheets.push((name, Vec::new()));
				},
				"table-cell" if table_depth == 1 && in_row => {
					let cell = OdsCellState::from_start(&start);
					let repeat = cell.repeat;
					let value = cell.into_value();
					push_ods_cell(&mut current_row, &mut pending_empty_cols, value, repeat)?;
				},
				"covered-table-cell" if table_depth == 1 && in_row => {
					let rep = attr_exact_or_local(
						&start,
						"table:number-columns-repeated",
						"number-columns-repeated",
					)
					.and_then(|v| v.trim().parse::<usize>().ok())
					.unwrap_or(1);
					pending_empty_cols = pending_empty_cols.saturating_add(rep);
				},
				"p" if active_cell.is_some() && annotation_depth == 0 => {
					if let Some(cell) = active_cell.as_mut() {
						if cell.saw_paragraph {
							cell.text.push('\n');
						}
						cell.saw_paragraph = true;
					}
				},
				"s" if in_p && annotation_depth == 0 => {
					if let Some(cell) = active_cell.as_mut() {
						push_ods_spaces(&start, &mut cell.text);
					}
				},
				"tab" if in_p && annotation_depth == 0 => {
					if let Some(cell) = active_cell.as_mut() {
						cell.text.push('\t');
					}
				},
				"line-break" if in_p && annotation_depth == 0 => {
					if let Some(cell) = active_cell.as_mut() {
						cell.text.push('\n');
					}
				},
				_ => {},
			},
			Event::End(end) => {
				depth = depth.saturating_sub(1);
				match end.local_name().as_ref() {
					"table" if table_depth > 0 => {
						if table_depth == 1 {
							sheets
								.push((std::mem::take(&mut sheet_name), std::mem::take(&mut sheet_rows)));
							in_row = false;
							active_cell = None;
						}
						table_depth -= 1;
					},
					"table-row" if table_depth == 1 && in_row => {
						in_row = false;
						// Trailing `pending_empty_cols` are intentionally discarded!
						while current_row.last().is_some_and(CellValue::is_null) {
							current_row.pop();
						}
						if !current_row.is_empty() && row_repeat > 0 {
							let new_rows = sheet_rows.len().saturating_add(row_repeat);
							if new_rows > MAX_ROWS {
								return Err(SpreadsheetError::TooLarge("row repetition exceeds limit"));
							}
							sheet_max_width = sheet_max_width.max(current_row.len());
							if new_rows.saturating_mul(sheet_max_width) > MAX_TOTAL_CELLS {
								return Err(SpreadsheetError::TooLarge(
									"repeated rows exceed cell count limit",
								));
							}
							for _ in 1..row_repeat {
								sheet_rows.push(current_row.clone());
							}
							sheet_rows.push(std::mem::take(&mut current_row));
						}
					},
					"table-cell" if table_depth == 1 && active_cell.is_some() => {
						let cell = active_cell.take().unwrap_or_default();
						in_p = false;
						annotation_depth = 0;
						let repeat = cell.repeat;
						let value = cell.into_value();
						push_ods_cell(&mut current_row, &mut pending_empty_cols, value, repeat)?;
					},
					"annotation" if annotation_depth > 0 => annotation_depth -= 1,
					"p" if annotation_depth == 0 => in_p = false,
					_ => {},
				}
			},
			Event::Text(text) if in_p && annotation_depth == 0 => {
				if let Some(cell) = active_cell.as_mut() {
					cell.text.push_str(&text.xml10_content());
				}
			},
			Event::CData(text) if in_p && annotation_depth == 0 => {
				if let Some(cell) = active_cell.as_mut() {
					cell.text.push_str(&text.xml10_content());
				}
			},
			Event::GeneralRef(reference) if in_p && annotation_depth == 0 => {
				if let Some(cell) = active_cell.as_mut() {
					append_general_ref(
						&mut cell.text,
						reference.resolve_char_ref().ok().flatten(),
						reference.xml10_content().as_ref(),
					);
				}
			},
			Event::Eof => break,
			_ => {},
		}
	}

	Ok(sheets)
}

fn push_ods_spaces(start: &BytesStart<'_>, out: &mut String) {
	let count = attr_exact_or_local(start, "text:c", "c")
		.and_then(|v| v.trim().parse::<usize>().ok())
		.unwrap_or(1)
		.min(MAX_ODS_SPACES);
	out.extend(std::iter::repeat_n(' ', count));
}

/// Appends `value` repeated `repeat` times to `row`, deferring empty cells so
/// trailing `table:number-columns-repeated="16384"` never allocates.
fn push_ods_cell(
	row: &mut Vec<CellValue>,
	pending_empty_cols: &mut usize,
	value: CellValue,
	repeat: usize,
) -> Result<(), SpreadsheetError> {
	if repeat == 0 {
		return Ok(());
	}
	if value.is_null() {
		*pending_empty_cols = pending_empty_cols.saturating_add(repeat);
		return Ok(());
	}
	let new_len = row
		.len()
		.saturating_add(*pending_empty_cols)
		.saturating_add(repeat);
	if new_len > MAX_COLS {
		return Err(SpreadsheetError::TooLarge("column repetition exceeds limit"));
	}
	row.resize(row.len() + *pending_empty_cols, CellValue::Null);
	*pending_empty_cols = 0;
	for _ in 1..repeat {
		row.push(value.clone());
	}
	row.push(value);
	Ok(())
}

// ----------------------------------------------------------------------- Tests

#[cfg(test)]
mod tests {
	use rusqlite::{Connection, types::Value};
	use stencil_archive::zip::Builder;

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

	fn text(s: &str) -> Value {
		Value::Text(s.to_owned())
	}

	fn build_xlsx(entries: &[(&str, &str)]) -> Vec<u8> {
		let mut b = Builder::new();
		for &(name, body) in entries {
			b = b.deflated(name, body.as_bytes());
		}
		b.finish(b"")
	}

	fn sample_multi_sheet_xlsx() -> Vec<u8> {
		let workbook = r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <workbookPr/>
  <sheets>
    <sheet name="People" sheetId="1" r:id="rId1"/>
    <sheet name="Metrics" sheetId="2" r:id="rId2"/>
  </sheets>
</workbook>"#;

		let rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>
  <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#;

		let sst = r#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="6" uniqueCount="6">
  <si><t>id</t></si>
  <si><t>name</t></si>
  <si><r><t>Ada </t></r><r><t>Lovelace &amp; Co</t></r><rPh sb="0" eb="3"><t>IGNORE</t></rPh></si>
  <si><t>joined</t></si>
  <si><t>active</t></si>
  <si><t>score</t></si>
</sst>"#;

		let styles = r#"<?xml version="1.0" encoding="UTF-8"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <numFmts count="3">
    <numFmt numFmtId="164" formatCode="yyyy-mm-dd hh:mm:ss"/>
    <numFmt numFmtId="165" formatCode="[Red]#,##0.00"/>
    <numFmt numFmtId="166" formatCode="&quot;Date:&quot; yyyy/mm/dd"/>
  </numFmts>
  <cellXfs count="5">
    <xf numFmtId="0"/>
    <xf numFmtId="14"/>
    <xf numFmtId="164"/>
    <xf numFmtId="165"/>
    <xf numFmtId="166"/>
  </cellXfs>
</styleSheet>"#;

		let sheet1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="s"><v>0</v></c>
      <c r="B1" t="s"><v>1</v></c>
      <c r="C1" t="s"><v>3</v></c>
      <c r="D1" t="s"><v>4</v></c>
      <c r="E1" t="s"><v>5</v></c>
    </row>
    <row r="2">
      <c r="A2"><v>1</v></c>
      <c r="B2" t="s"><v>2</v></c>
      <c r="C2" s="1"><v>44927</v></c>
      <c r="D2" t="b"><v>1</v></c>
      <c r="E2" s="3"><v>98.5</v></c>
    </row>
    <row r="3">
      <c r="A3"><v>2</v></c>
      <c r="B3" t="inlineStr"><is><t>Grace Hopper</t></is></c>
      <c r="C3" s="2"><v>45292.5</v></c>
      <c r="D3" t="b"><v>0</v></c>
      <c r="E3" s="3"><v>100</v></c>
    </row>
    <row r="4">
      <c r="A4"><v>3</v></c>
      <c r="B4" t="str"><f>"Alan"</f><v>Alan Turing</v></c>
      <c r="C4" s="4"><v>45351</v></c>
      <c r="D4" t="b"><v>TRUE</v></c>
    </row>
  </sheetData>
</worksheet>"#;

		let sheet2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="inlineStr"><is><t>metric</t></is></c>
      <c r="B1" t="inlineStr"><is><t>result</t></is></c>
      <c r="C1" t="inlineStr"><is><t></t></is></c>
    </row>
    <row r="2">
      <c r="A2" t="inlineStr"><is><t>ratio</t></is></c>
      <c r="B2" t="e"><v>#DIV/0!</v></c>
      <c r="C2" t="e"><v>#REF!</v></c>
    </row>
    <row r="3">
      <c r="A3" t="inlineStr"><is><t>total</t></is></c>
      <c r="B3"><v>42</v></c>
      <c r="C3" t="e"><v>#N/A</v></c>
    </row>
  </sheetData>
</worksheet>"#;

		build_xlsx(&[
			("xl/workbook.xml", workbook),
			("xl/_rels/workbook.xml.rels", rels),
			("xl/sharedStrings.xml", sst),
			("xl/styles.xml", styles),
			("xl/worksheets/sheet1.xml", sheet1),
			("xl/worksheets/sheet2.xml", sheet2),
		])
	}

	#[test]
	fn workbook_signature_overrides_a_csv_filename_when_opening_tables() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("export.csv");
		std::fs::write(&path, sample_multi_sheet_xlsx()).unwrap();

		let mut conn = Conn::new();
		conn
			.open(Target::File { path, read_only: true }, &OpenOptions::default())
			.unwrap();
		assert_eq!(conn.query_value("SELECT COUNT(*) FROM People").unwrap(), DbValue::Integer(3));
	}

	#[test]
	fn xlsx_opens_multi_sheet_workbook_into_one_table_per_sheet() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("company.xlsx");
		std::fs::write(&path, sample_multi_sheet_xlsx()).unwrap();

		let mut conn = Conn::new();
		conn
			.open(Target::File { path, read_only: true }, &OpenOptions::default())
			.unwrap();
		assert!(conn.data_file());
		assert!(conn.read_only());

		let people_id = ObjectId::new("main", "People");
		let metrics_id = ObjectId::new("main", "Metrics");
		assert!(conn.schema().table(&people_id).is_some());
		assert!(conn.schema().table(&metrics_id).is_some());
		assert_eq!(conn.known_rows(&people_id), Some(3));
		assert_eq!(conn.known_rows(&metrics_id), Some(2));

		assert_eq!(conn.query_value("SELECT COUNT(*) FROM \"People\"").unwrap(), DbValue::Integer(3));
		assert_eq!(
			conn
				.query_value("SELECT COUNT(*) FROM \"Metrics\"")
				.unwrap(),
			DbValue::Integer(2)
		);

		let res = conn
			.query_readonly("SELECT id, name, joined, active, score FROM \"People\" ORDER BY id", 10)
			.unwrap();
		assert_eq!(res.rows, vec![
			vec![
				DbValue::Integer(1),
				DbValue::Text(String::from("Ada Lovelace & Co")),
				DbValue::Text(String::from("2023-01-01")),
				DbValue::Integer(1),
				DbValue::Real(98.5),
			],
			vec![
				DbValue::Integer(2),
				DbValue::Text(String::from("Grace Hopper")),
				DbValue::Text(String::from("2024-01-01 12:00:00")),
				DbValue::Integer(0),
				DbValue::Real(100.0),
			],
			vec![
				DbValue::Integer(3),
				DbValue::Text(String::from("Alan Turing")),
				DbValue::Text(String::from("2024-02-29")),
				DbValue::Integer(1),
				DbValue::Null,
			],
		]);

		let filtered = conn
			.query_readonly("SELECT name FROM \"People\" WHERE active = 1 AND id > 1", 10)
			.unwrap();
		assert_eq!(filtered.rows, vec![vec![DbValue::Text(String::from("Alan Turing"))]]);

		// Metrics sheet: blank 3rd header became `col_3`, formula errors
		// preserved.
		let metrics = conn
			.query_readonly(
				"SELECT metric, result, col_3 FROM \"Metrics\" WHERE result = '#DIV/0!'",
				10,
			)
			.unwrap();
		assert_eq!(metrics.rows, vec![vec![
			DbValue::Text(String::from("ratio")),
			DbValue::Text(String::from("#DIV/0!")),
			DbValue::Text(String::from("#REF!")),
		]]);
	}

	#[test]
	fn xlsm_opens_macro_enabled_workbook() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("macros.xlsm");
		let workbook = r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Data" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
		let rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
		let sheet = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>k</t></is></c><c r="B1" t="inlineStr"><is><t>v</t></is></c></row>
    <row r="2"><c r="A2" t="inlineStr"><is><t>alpha</t></is></c><c r="B2"><v>7</v></c></row>
  </sheetData>
</worksheet>"#;
		let bytes = Builder::new()
			.deflated("xl/workbook.xml", workbook.as_bytes())
			.deflated("xl/_rels/workbook.xml.rels", rels.as_bytes())
			.deflated("xl/worksheets/sheet1.xml", sheet.as_bytes())
			.stored("xl/vbaProject.bin", b"\x00\x01\x02VBA_BINARY_STUB")
			.finish(b"");
		std::fs::write(&path, bytes).unwrap();

		let mut conn = Conn::new();
		conn
			.open(Target::File { path, read_only: true }, &OpenOptions::default())
			.unwrap();
		assert_eq!(
			conn
				.query_value("SELECT v FROM \"Data\" WHERE k = 'alpha'")
				.unwrap(),
			DbValue::Integer(7)
		);
	}

	#[test]
	fn xlsx_date_systems_1900_and_1904_and_time_formats() {
		// Verify 1900 edge cases directly.
		assert_eq!(excel_serial_to_iso(1.0, false, DateKind::Date).as_deref(), Some("1900-01-01"));
		assert_eq!(excel_serial_to_iso(59.0, false, DateKind::Date).as_deref(), Some("1900-02-28"));
		assert_eq!(excel_serial_to_iso(60.0, false, DateKind::Date).as_deref(), Some("1900-02-29"));
		assert_eq!(excel_serial_to_iso(61.0, false, DateKind::Date).as_deref(), Some("1900-03-01"));
		assert_eq!(
			excel_serial_to_iso(25569.0, false, DateKind::Date).as_deref(),
			Some("1970-01-01")
		);
		assert_eq!(excel_serial_to_iso(0.25, false, DateKind::Time).as_deref(), Some("06:00:00"));
		assert_eq!(excel_serial_to_iso(0.0, true, DateKind::Date).as_deref(), Some("1904-01-01"));
		assert_eq!(excel_serial_to_iso(43465.0, true, DateKind::Date).as_deref(), Some("2023-01-01"));

		// Verify custom format classifier ignores quoted literals & color
		// brackets.
		assert_eq!(classify_custom_format("yyyy-mm-dd"), DateKind::Date);
		assert_eq!(classify_custom_format("yyyy-mm-dd hh:mm:ss"), DateKind::DateTime);
		assert_eq!(classify_custom_format("[h]:mm:ss"), DateKind::Time);
		assert_eq!(classify_custom_format("[Red]#,##0.00"), DateKind::None);
		assert_eq!(classify_custom_format("[$USD] #,##0.00"), DateKind::None);
		assert_eq!(classify_custom_format("0.00\" days\""), DateKind::None);
		assert_eq!(classify_custom_format("General"), DateKind::None);
		// An 'a'/'A' before a multi-byte character must not slice inside it.
		assert_eq!(classify_custom_format("a一"), DateKind::None);
		assert_eq!(classify_custom_format("a一二"), DateKind::None);
		assert_eq!(classify_custom_format("yyyy\"年\"m\"月\"d\"日\" a一"), DateKind::Date);
		assert_eq!(classify_custom_format("h:mm AM/PM"), DateKind::Time);
		assert_eq!(classify_custom_format("h:mm a/p"), DateKind::Time);

		// End-to-end 1904 workbook test via virtual table.
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("mac1904.xlsx");
		let bytes = build_xlsx(&[
			(
				"xl/workbook.xml",
				r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
					<workbookPr date1904="1"/>
					<sheets><sheet name="Dates" sheetId="1" r:id="rId1"/></sheets>
				</workbook>"#,
			),
			(
				"xl/_rels/workbook.xml.rels",
				r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
					<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
					<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
				</Relationships>"#,
			),
			(
				"xl/styles.xml",
				r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
					<cellXfs count="3">
						<xf numFmtId="14"/>
						<xf numFmtId="20"/>
						<xf numFmtId="22"/>
					</cellXfs>
				</styleSheet>"#,
			),
			(
				"xl/worksheets/sheet1.xml",
				r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
					<sheetData>
						<row r="1">
							<c r="A1" t="inlineStr"><is><t>d</t></is></c>
							<c r="B1" t="inlineStr"><is><t>t</t></is></c>
							<c r="C1" t="inlineStr"><is><t>dt</t></is></c>
						</row>
						<row r="2">
							<c r="A2" s="0"><v>0</v></c>
							<c r="B2" s="1"><v>0.5</v></c>
							<c r="C2" s="2"><v>43465.75</v></c>
						</row>
					</sheetData>
				</worksheet>"#,
			),
		]);
		std::fs::write(&path, bytes).unwrap();

		let db = Connection::open_in_memory().unwrap();
		register(&db).unwrap();
		db.execute_batch(&create_sql_with("xlsx", "dates", &path, &[("sheet", "Dates")]))
			.unwrap();
		assert_eq!(rows(&db, "SELECT d, t, dt FROM dates"), vec![vec![
			text("1904-01-01"),
			text("12:00:00"),
			text("2023-01-01 18:00:00"),
		]]);
	}

	#[test]
	fn ods_opens_multi_sheet_with_all_value_types_and_repeats() {
		let content = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content
    xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
    xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
    xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body>
    <office:spreadsheet>
      <table:table table:name="Orders">
        <table:table-row>
          <table:table-cell office:value-type="string"><text:p>item</text:p></table:table-cell>
          <table:table-cell office:value-type="string"><text:p>qty</text:p></table:table-cell>
          <table:table-cell office:value-type="string"><text:p>price</text:p></table:table-cell>
          <table:table-cell office:value-type="string"><text:p>discount</text:p></table:table-cell>
          <table:table-cell office:value-type="string"><text:p>day</text:p></table:table-cell>
          <table:table-cell office:value-type="string"><text:p>at</text:p></table:table-cell>
          <table:table-cell office:value-type="string"><text:p>paid</text:p></table:table-cell>
          <table:table-cell table:number-columns-repeated="16377"/>
        </table:table-row>
        <table:table-row>
          <table:table-cell office:value-type="string">
            <office:annotation><text:p>secret note</text:p></office:annotation>
            <text:p>Widget<text:s text:c="2"/>A</text:p>
          </table:table-cell>
          <table:table-cell office:value-type="float" office:value="5"><text:p>5</text:p></table:table-cell>
          <table:table-cell office:value-type="currency" office:value="19.99"><text:p>$19.99</text:p></table:table-cell>
          <table:table-cell office:value-type="percentage" office:value="0.15"><text:p>15%</text:p></table:table-cell>
          <table:table-cell office:value-type="date" office:date-value="2025-05-01"><text:p>2025-05-01</text:p></table:table-cell>
          <table:table-cell office:value-type="time" office:time-value="PT09H15M30S"><text:p>09:15:30</text:p></table:table-cell>
          <table:table-cell office:value-type="boolean" office:boolean-value="true"><text:p>TRUE</text:p></table:table-cell>
          <table:table-cell table:number-columns-repeated="16377"/>
        </table:table-row>
        <table:table-row table:number-rows-repeated="2">
          <table:table-cell office:value-type="string"><text:p>Bolt</text:p></table:table-cell>
          <table:table-cell office:value-type="float" office:value="10"><text:p>10</text:p></table:table-cell>
          <table:table-cell office:value-type="currency" office:value="2.5"><text:p>$2.50</text:p></table:table-cell>
          <table:table-cell table:number-columns-repeated="2"/>
          <table:table-cell office:value-type="time" office:time-value="PT14H05M00S"><text:p>14:05:00</text:p></table:table-cell>
          <table:table-cell office:value-type="boolean" office:boolean-value="false"><text:p>FALSE</text:p></table:table-cell>
        </table:table-row>
        <table:table-row table:number-rows-repeated="1048570">
          <table:table-cell table:number-columns-repeated="16384"/>
        </table:table-row>
      </table:table>
      <table:table table:name="Errors">
        <table:table-row>
          <table:table-cell office:value-type="string"><text:p>label</text:p></table:table-cell>
          <table:table-cell office:value-type="string" table:number-columns-repeated="2"><text:p>val</text:p></table:table-cell>
        </table:table-row>
        <table:table-row>
          <table:table-cell office:value-type="string"><text:p>bad</text:p></table:table-cell>
          <table:table-cell office:value-type="float" office:value="0"><text:p>#DIV/0!</text:p></table:table-cell>
          <table:table-cell office:value-type="string"><text:p>#REF!</text:p></table:table-cell>
        </table:table-row>
      </table:table>
    </office:spreadsheet>
  </office:body>
</office:document-content>"#;

		let bytes = Builder::new()
			.stored("mimetype", b"application/vnd.oasis.opendocument.spreadsheet")
			.deflated("content.xml", content.as_bytes())
			.finish(b"");

		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("ledger.ods");
		std::fs::write(&path, bytes).unwrap();

		let mut conn = Conn::new();
		conn
			.open(Target::File { path: path.clone(), read_only: true }, &OpenOptions::default())
			.unwrap();
		assert!(conn.data_file());
		assert_eq!(conn.known_rows(&ObjectId::new("main", "Orders")), Some(3));
		assert_eq!(conn.known_rows(&ObjectId::new("main", "Errors")), Some(1));

		let orders = conn
			.query_readonly("SELECT item, qty, price, discount, day, at, paid FROM \"Orders\"", 10)
			.unwrap();
		assert_eq!(orders.rows, vec![
			vec![
				DbValue::Text(String::from("Widget  A")),
				DbValue::Integer(5),
				DbValue::Real(19.99),
				DbValue::Real(0.15),
				DbValue::Text(String::from("2025-05-01")),
				DbValue::Text(String::from("09:15:30")),
				DbValue::Integer(1),
			],
			vec![
				DbValue::Text(String::from("Bolt")),
				DbValue::Integer(10),
				DbValue::Real(2.5),
				DbValue::Null,
				DbValue::Null,
				DbValue::Text(String::from("14:05:00")),
				DbValue::Integer(0),
			],
			vec![
				DbValue::Text(String::from("Bolt")),
				DbValue::Integer(10),
				DbValue::Real(2.5),
				DbValue::Null,
				DbValue::Null,
				DbValue::Text(String::from("14:05:00")),
				DbValue::Integer(0),
			],
		]);

		// Duplicate header `val` repeated twice -> `val`, `val_2`.
		let errs = conn
			.query_readonly("SELECT label, val, val_2 FROM \"Errors\"", 10)
			.unwrap();
		assert_eq!(errs.rows, vec![vec![
			DbValue::Text(String::from("bad")),
			DbValue::Text(String::from("#DIV/0!")),
			DbValue::Text(String::from("#REF!")),
		]]);

		// Direct SQL with `header=no`.
		let db = Connection::open_in_memory().unwrap();
		register(&db).unwrap();
		db.execute_batch(&create_sql_with("ods", "raw_errors", &path, &[
			("sheet", "Errors"),
			("header", "no"),
		]))
		.unwrap();
		assert_eq!(column::<String>(&db, "SELECT col_1 FROM raw_errors"), vec!["label", "bad"]);
	}

	#[test]
	fn ods_rejects_zip_bomb_row_and_column_repetition() {
		let row_bomb = r#"<office:document-content
    xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
    xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
    xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet><table:table table:name="Bomb">
    <table:table-row table:number-rows-repeated="5000000">
      <table:table-cell office:value-type="string"><text:p>x</text:p></table:table-cell>
    </table:table-row>
  </table:table></office:spreadsheet></office:body>
</office:document-content>"#;
		let bytes = Builder::new()
			.deflated("content.xml", row_bomb.as_bytes())
			.finish(b"");
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("bomb.ods");
		std::fs::write(&path, bytes).unwrap();
		assert!(open_ods_sheets(&path).is_err());

		let col_bomb = r#"<office:document-content
    xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
    xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
    xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:spreadsheet><table:table table:name="Bomb">
    <table:table-row>
      <table:table-cell office:value-type="string" table:number-columns-repeated="50000"><text:p>x</text:p></table:table-cell>
    </table:table-row>
  </table:table></office:spreadsheet></office:body>
</office:document-content>"#;
		let bytes = Builder::new()
			.deflated("content.xml", col_bomb.as_bytes())
			.finish(b"");
		let path2 = dir.path().join("col_bomb.ods");
		std::fs::write(&path2, bytes).unwrap();
		assert!(open_ods_sheets(&path2).is_err());
	}

	#[test]
	fn corrupt_and_truncated_archives_return_errors_without_panicking() {
		let dir = tempfile::tempdir().unwrap();
		let valid = sample_multi_sheet_xlsx();

		// Truncated ZIP archive.
		let trunc = dir.path().join("trunc.xlsx");
		std::fs::write(&trunc, &valid[..valid.len() / 2]).unwrap();
		assert!(open_xlsx_sheets(&trunc).is_err());

		// Random non-ZIP garbage.
		let garbage = dir.path().join("garbage.ods");
		std::fs::write(&garbage, b"not a zip file at all").unwrap();
		assert!(open_ods_sheets(&garbage).is_err());

		// Valid ZIP missing workbook.xml / content.xml.
		let empty_zip = Builder::new().stored("readme.txt", b"hi").finish(b"");
		let missing_xlsx = dir.path().join("missing.xlsx");
		std::fs::write(&missing_xlsx, &empty_zip).unwrap();
		assert!(open_xlsx_sheets(&missing_xlsx).is_err());

		let missing_ods = dir.path().join("missing.ods");
		std::fs::write(&missing_ods, &empty_zip).unwrap();
		assert!(open_ods_sheets(&missing_ods).is_err());

		// Malformed XML inside valid ZIP.
		let bad_xml = Builder::new()
			.deflated("content.xml", b"<office:document-content><unclosed>")
			.finish(b"");
		let bad_ods = dir.path().join("bad.ods");
		std::fs::write(&bad_ods, bad_xml).unwrap();
		assert!(open_ods_sheets(&bad_ods).is_err());
	}

	#[test]
	fn empty_sheets_and_duplicate_sheet_names_open_cleanly() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("dups.xlsx");
		let bytes = build_xlsx(&[
			(
				"xl/workbook.xml",
				r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
					<sheets>
						<sheet name="Sheet" sheetId="1" r:id="rId1"/>
						<sheet name="sheet" sheetId="2" r:id="rId2"/>
					</sheets>
				</workbook>"#,
			),
			(
				"xl/_rels/workbook.xml.rels",
				r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
					<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
					<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
				</Relationships>"#,
			),
			(
				"xl/worksheets/sheet1.xml",
				r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#,
			),
			(
				"xl/worksheets/sheet2.xml",
				r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
					<sheetData>
						<row r="1"><c r="A1" t="inlineStr"><is><t>x</t></is></c></row>
						<row r="2"><c r="A2"><v>9</v></c></row>
					</sheetData>
				</worksheet>"#,
			),
		]);
		std::fs::write(&path, bytes).unwrap();

		let mut conn = Conn::new();
		conn
			.open(Target::File { path, read_only: true }, &OpenOptions::default())
			.unwrap();
		assert_eq!(conn.known_rows(&ObjectId::new("main", "Sheet")), Some(0));
		assert_eq!(conn.known_rows(&ObjectId::new("main", "sheet_2")), Some(1));
		assert_eq!(conn.query_value("SELECT COUNT(*) FROM \"Sheet\"").unwrap(), DbValue::Integer(0));
		assert_eq!(conn.query_value("SELECT x FROM \"sheet_2\"").unwrap(), DbValue::Integer(9));
	}
}
