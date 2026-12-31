//! JSON arrays of objects, JSONL/NDJSON, and HTTP Archive (HAR) files as
//! read-only SQLite virtual tables ([`crate::format::JSONL`],
//! [`crate::format::HAR`], [`crate::format::JSON_ARRAY`]).
//!
//! - **`jsonl`**: one JSON value per non-empty line; object keys across all
//!   rows are unioned in first-seen order and non-object lines go into a
//!   `value` column.
//! - **`json_table`**: a JSON array of objects (`[{...}, ...]`); keys across
//!   all elements are unioned in first-seen order. Plain JSON objects (such as
//!   `package.json`) and non-object arrays are rejected.
//! - **`har`**: an HTTP Archive 1.2 document (`log.entries`) flattened into
//!   queryable request/response/timing columns plus raw JSON columns.
//!
//! Rows are chunked into Arrow arrays with per-chunk min/max/null statistics
//! so [`crate::table`] prunes chunks on `WHERE`, serves `LIMIT … OFFSET`
//! directly, and serves `ORDER BY` without re-parsing the file.

use std::{
	fs::File,
	io::Read as _,
	ops::Range,
	path::{Path, PathBuf},
	sync::Arc,
};

use arrow_array::{
	Array as _, ArrayRef, BooleanArray, Float64Array, Int64Array, StringArray, UInt64Array,
	builder::{BooleanBuilder, Float64Builder, Int64Builder, StringViewBuilder},
};
use arrow_schema::{DataType, Field, Fields};
use serde_json::Value;
use stencil_hash::HashMap;

use crate::table::{Batches, Error, Statistics, Table};

/// Maximum file size read into memory for JSON, JSONL and HAR tables (256 MiB).
const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum upfront buffer capacity allocated from file metadata (64 MiB).
const MAX_PREALLOC_BYTES: usize = 64 * 1024 * 1024;

/// SQLite's default limit for a virtual table.
const MAX_COLUMNS: usize = 2000;

/// Maximum cells added for keys a row doesn't have (up to 16 bytes each, so
/// about 512 MiB).
const MAX_MISSING_CELLS: usize = 32_000_000;

/// Rows per decoded Arrow chunk (matches [`crate::table::scan`]'s batch size).
const CHUNK_ROWS: usize = 8192;

/// Opens a JSONL / NDJSON file at `path` as a [`Table`].
pub fn open_jsonl(path: &Path, options: &[(String, String)]) -> Result<Arc<dyn Table>, Error> {
	reject_options(options, "jsonl")?;
	let _span = tracing::debug_span!("jsonl_open", path = %path.display()).entered();
	let bytes = read_file_bytes(path, "JSONL")?;
	Ok(Arc::new(parse_jsonl(path, &bytes)?))
}

/// Opens a JSON array of objects file at `path` as a [`Table`].
pub fn open_json_array(path: &Path, options: &[(String, String)]) -> Result<Arc<dyn Table>, Error> {
	reject_options(options, "json_table")?;
	let _span = tracing::debug_span!("json_array_open", path = %path.display()).entered();
	let bytes = read_file_bytes(path, "JSON")?;
	Ok(Arc::new(parse_json_array(path, &bytes)?))
}

/// Opens an HTTP Archive (HAR 1.2) file at `path` as a [`Table`].
pub fn open_har(path: &Path, options: &[(String, String)]) -> Result<Arc<dyn Table>, Error> {
	reject_options(options, "har")?;
	let _span = tracing::debug_span!("har_open", path = %path.display()).entered();
	let bytes = read_file_bytes(path, "HAR")?;
	Ok(Arc::new(parse_har(path, &bytes)?))
}

fn reject_options(options: &[(String, String)], module: &str) -> Result<(), Error> {
	if let Some((name, _)) = options.first() {
		return Err(Error::Usage(format!("{module} takes no option '{name}'")));
	}
	Ok(())
}

fn format_err(path: &Path, format: &'static str, message: impl Into<String>) -> Error {
	let message = message.into();
	Error::Format { path: path.to_owned(), format, source: message.into() }
}

/// Reads `path` up to [`MAX_FILE_BYTES`] bytes and rejects UTF-16 BOMs.
fn read_file_bytes(path: &Path, format: &'static str) -> Result<Vec<u8>, Error> {
	let io = |source| Error::Io { path: path.to_owned(), source };
	let file = File::open(path).map_err(io)?;
	let meta_len = file.metadata().map_err(io)?.len();
	if meta_len > MAX_FILE_BYTES {
		return Err(format_err(
			path,
			format,
			format!("file exceeds maximum supported size ({MAX_FILE_BYTES} bytes)"),
		));
	}
	let cap = usize::try_from(meta_len)
		.unwrap_or(MAX_PREALLOC_BYTES)
		.min(MAX_PREALLOC_BYTES);
	let mut bytes = Vec::with_capacity(cap);
	file
		.take(MAX_FILE_BYTES + 1)
		.read_to_end(&mut bytes)
		.map_err(io)?;
	if bytes.len() as u64 > MAX_FILE_BYTES {
		return Err(format_err(
			path,
			format,
			format!("file exceeds maximum supported size ({MAX_FILE_BYTES} bytes)"),
		));
	}
	if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
		return Err(format_err(path, format, "UTF-16 encoded JSON is not supported"));
	}
	Ok(bytes)
}

/// Strips an optional UTF-8 BOM from `bytes`.
fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
	bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

/// An in-memory chunked Arrow table decoded from JSON, JSONL or HAR.
#[derive(Debug)]
struct JsonTable {
	path:    PathBuf,
	fields:  Fields,
	/// Adjacent row ranges from 0, one per chunk.
	chunks:  Vec<Range<u64>>,
	/// `columns[col][chunk]` holds chunk `chunk`'s values for column `col`.
	columns: Vec<Vec<ArrayRef>>,
	/// Per column: chunk statistics `(mins, maxes, nulls)`.
	stats:   Vec<(ArrayRef, ArrayRef, UInt64Array)>,
	/// Per column: total decoded Arrow memory size.
	sizes:   Vec<u64>,
}

impl Table for JsonTable {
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

	fn read(&self, column: usize, rows: &[Range<u64>], _batch: usize) -> Result<Batches, Error> {
		let col_chunks = self
			.columns
			.get(column)
			.ok_or_else(|| Error::Changed(self.path.clone()))?;
		let mut pieces = Vec::new();
		for range in rows {
			let mut start = range.start;
			while start < range.end {
				let chunk = self.chunks.partition_point(|r| r.end <= start);
				let span = self
					.chunks
					.get(chunk)
					.ok_or_else(|| Error::Changed(self.path.clone()))?;
				let end = range.end.min(span.end);
				let offset = (start - span.start) as usize;
				let len = (end - start) as usize;
				pieces.push(col_chunks[chunk].slice(offset, len));
				start = end;
			}
		}
		Ok(Box::new(pieces.into_iter().map(Ok)))
	}
}

/// Inferred Arrow column kind across JSON values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ColType {
	/// Only `null` (or absent) seen so far.
	#[default]
	Null,
	Bool,
	Int,
	Float,
	Text,
}

impl ColType {
	fn of(value: &Value) -> Self {
		match value {
			Value::Null => Self::Null,
			Value::Bool(_) => Self::Bool,
			Value::Number(n) => {
				if n.as_i64().is_some() {
					Self::Int
				} else {
					Self::Float
				}
			},
			Value::String(_) | Value::Array(_) | Value::Object(_) => Self::Text,
		}
	}

	const fn merge(self, other: Self) -> Self {
		match (self, other) {
			(Self::Null, x) | (x, Self::Null) => x,
			(Self::Bool, Self::Bool) => Self::Bool,
			(Self::Int, Self::Int) => Self::Int,
			(Self::Float | Self::Int, Self::Float) | (Self::Float, Self::Int) => Self::Float,
			_ => Self::Text,
		}
	}

	const fn data_type(self) -> DataType {
		match self {
			Self::Bool => DataType::Boolean,
			Self::Int => DataType::Int64,
			Self::Float => DataType::Float64,
			Self::Null | Self::Text => DataType::Utf8View,
		}
	}
}

/// Per-chunk min/max/null tracker for one column.
#[derive(Default)]
struct ChunkTally {
	nulls:  u64,
	bools:  Option<(bool, bool)>,
	ints:   Option<(i64, i64)>,
	floats: Option<(f64, f64)>,
	texts:  Option<(String, String)>,
}

impl ChunkTally {
	const fn add_null(&mut self) {
		self.nulls += 1;
	}

	fn add_bool(&mut self, v: bool) {
		self.bools = Some(self.bools.map_or((v, v), |(lo, hi)| (lo & v, hi | v)));
	}

	fn add_int(&mut self, v: i64) {
		self.ints = Some(self.ints.map_or((v, v), |(lo, hi)| (lo.min(v), hi.max(v))));
	}

	fn add_float(&mut self, v: f64) {
		if v.is_finite() {
			self.floats = Some(
				self
					.floats
					.map_or((v, v), |(lo, hi)| (lo.min(v), hi.max(v))),
			);
		}
	}

	fn add_text(&mut self, v: &str) {
		match &mut self.texts {
			None => self.texts = Some((v.to_owned(), v.to_owned())),
			Some((lo, hi)) => {
				if v < lo.as_str() {
					lo.clear();
					lo.push_str(v);
				} else if v > hi.as_str() {
					hi.clear();
					hi.push_str(v);
				}
			},
		}
	}
}

/// Typed Arrow array builder paired with its chunk tally.
struct ColBuilder {
	kind:  ColKind,
	tally: ChunkTally,
}

enum ColKind {
	Bool(BooleanBuilder),
	Int(Int64Builder),
	Float(Float64Builder),
	Text(StringViewBuilder),
}

impl ColBuilder {
	fn new(col_type: ColType, capacity: usize) -> Self {
		let kind = match col_type {
			ColType::Bool => ColKind::Bool(BooleanBuilder::with_capacity(capacity)),
			ColType::Int => ColKind::Int(Int64Builder::with_capacity(capacity)),
			ColType::Float => ColKind::Float(Float64Builder::with_capacity(capacity)),
			ColType::Null | ColType::Text => ColKind::Text(StringViewBuilder::with_capacity(capacity)),
		};
		Self { kind, tally: ChunkTally::default() }
	}

	fn push_null(&mut self) {
		self.tally.add_null();
		match &mut self.kind {
			ColKind::Bool(b) => b.append_null(),
			ColKind::Int(b) => b.append_null(),
			ColKind::Float(b) => b.append_null(),
			ColKind::Text(b) => b.append_null(),
		}
	}

	fn push_bool(&mut self, v: Option<bool>) {
		match (&mut self.kind, v) {
			(ColKind::Bool(b), Some(v)) => {
				self.tally.add_bool(v);
				b.append_value(v);
			},
			_ => self.push_null(),
		}
	}

	fn push_int(&mut self, v: Option<i64>) {
		match (&mut self.kind, v) {
			(ColKind::Int(b), Some(v)) => {
				self.tally.add_int(v);
				b.append_value(v);
			},
			_ => self.push_null(),
		}
	}

	fn push_float(&mut self, v: Option<f64>) {
		match (&mut self.kind, v.filter(|f| f.is_finite())) {
			(ColKind::Float(b), Some(v)) => {
				self.tally.add_float(v);
				b.append_value(v);
			},
			_ => self.push_null(),
		}
	}

	fn push_str(&mut self, v: Option<&str>) {
		match (&mut self.kind, v) {
			(ColKind::Text(b), Some(v)) => {
				self.tally.add_text(v);
				b.append_value(v);
			},
			_ => self.push_null(),
		}
	}

	fn push_value(&mut self, value: Option<&Value>) {
		let Some(value) = value else {
			self.push_null();
			return;
		};
		if value.is_null() {
			self.push_null();
			return;
		}
		match &mut self.kind {
			ColKind::Bool(_) => self.push_bool(value.as_bool()),
			ColKind::Int(_) => self.push_int(value.as_i64()),
			ColKind::Float(_) => self.push_float(value.as_f64()),
			ColKind::Text(b) => match value {
				Value::String(s) => {
					self.tally.add_text(s);
					b.append_value(s);
				},
				Value::Bool(v) => {
					let text = if *v { "true" } else { "false" };
					self.tally.add_text(text);
					b.append_value(text);
				},
				Value::Number(n) => {
					let text = n.to_string();
					self.tally.add_text(&text);
					b.append_value(&text);
				},
				Value::Array(_) | Value::Object(_) => {
					let text = serde_json::to_string(value).unwrap_or_default();
					self.tally.add_text(&text);
					b.append_value(&text);
				},
				Value::Null => {
					self.tally.add_null();
					b.append_null();
				},
			},
		}
	}

	fn finish(self) -> (ArrayRef, ChunkTally) {
		let array: ArrayRef = match self.kind {
			ColKind::Bool(mut b) => Arc::new(b.finish()),
			ColKind::Int(mut b) => Arc::new(b.finish()),
			ColKind::Float(mut b) => Arc::new(b.finish()),
			ColKind::Text(mut b) => Arc::new(b.finish()),
		};
		(array, self.tally)
	}
}

/// Builds per-column `(mins, maxes, nulls)` statistics across all chunks.
fn build_statistics(
	tallies: &[ChunkTally],
	col_type: ColType,
) -> (ArrayRef, ArrayRef, UInt64Array) {
	let nulls = tallies
		.iter()
		.map(|t| Some(t.nulls))
		.collect::<UInt64Array>();
	let (mins, maxes): (ArrayRef, ArrayRef) = match col_type {
		ColType::Bool => (
			Arc::new(
				tallies
					.iter()
					.map(|t| t.bools.map(|b| b.0))
					.collect::<BooleanArray>(),
			),
			Arc::new(
				tallies
					.iter()
					.map(|t| t.bools.map(|b| b.1))
					.collect::<BooleanArray>(),
			),
		),
		ColType::Int => (
			Arc::new(
				tallies
					.iter()
					.map(|t| t.ints.map(|b| b.0))
					.collect::<Int64Array>(),
			),
			Arc::new(
				tallies
					.iter()
					.map(|t| t.ints.map(|b| b.1))
					.collect::<Int64Array>(),
			),
		),
		ColType::Float => (
			Arc::new(
				tallies
					.iter()
					.map(|t| t.floats.map(|b| b.0))
					.collect::<Float64Array>(),
			),
			Arc::new(
				tallies
					.iter()
					.map(|t| t.floats.map(|b| b.1))
					.collect::<Float64Array>(),
			),
		),
		ColType::Null | ColType::Text => (
			Arc::new(
				tallies
					.iter()
					.map(|t| t.texts.as_ref().map(|b| b.0.as_str()))
					.collect::<StringArray>(),
			),
			Arc::new(
				tallies
					.iter()
					.map(|t| t.texts.as_ref().map(|b| b.1.as_str()))
					.collect::<StringArray>(),
			),
		),
	};
	(mins, maxes, nulls)
}

/// Parses JSONL / NDJSON (one JSON value per non-empty line).
fn parse_jsonl(path: &Path, bytes: &[u8]) -> Result<JsonTable, Error> {
	let text = std::str::from_utf8(strip_utf8_bom(bytes))
		.map_err(|e| format_err(path, "JSONL", e.to_string()))?;
	let mut rows = Vec::new();
	for (idx, line) in text.lines().enumerate() {
		let trimmed = line.trim();
		if trimmed.is_empty() {
			continue;
		}
		let value: Value = serde_json::from_str(trimmed)
			.map_err(|e| format_err(path, "JSONL", format!("line {}: {e}", idx + 1)))?;
		rows.push(value);
	}
	if rows.is_empty() {
		return Err(format_err(path, "JSONL", "JSONL file has no rows"));
	}
	build_from_values(path, "JSONL", &rows)
}

/// Parses a JSON array of objects (`[{...}, ...]`).
fn parse_json_array(path: &Path, bytes: &[u8]) -> Result<JsonTable, Error> {
	let body = strip_utf8_bom(bytes);
	let root: Value =
		serde_json::from_slice(body).map_err(|e| format_err(path, "JSON", e.to_string()))?;
	let Value::Array(rows) = root else {
		return Err(format_err(path, "JSON", "JSON root value must be an array of objects"));
	};
	if rows.is_empty() {
		return Err(format_err(path, "JSON", "JSON array is empty"));
	}
	if !rows.first().is_some_and(Value::is_object) {
		return Err(format_err(path, "JSON", "JSON array does not contain objects"));
	}
	build_from_values(path, "JSON", &rows)
}

/// Infers union schema in first-seen key order and builds a chunked
/// [`JsonTable`].
fn build_from_values(
	path: &Path,
	format: &'static str,
	rows: &[Value],
) -> Result<JsonTable, Error> {
	// The input cap already bounds explicit values. Only missing keys
	// cost extra cells when the table becomes dense.
	let mut present = 0usize;
	let mut col_names: Vec<String> = Vec::new();
	let mut col_index: HashMap<String, usize> = HashMap::default();
	let mut col_types: Vec<ColType> = Vec::new();

	let register = |key: &str,
	                val: &Value,
	                col_names: &mut Vec<String>,
	                col_index: &mut HashMap<String, usize>,
	                col_types: &mut Vec<ColType>| {
		let kind = ColType::of(val);
		if let Some(&idx) = col_index.get(key) {
			col_types[idx] = col_types[idx].merge(kind);
		} else {
			let idx = col_names.len();
			if idx >= MAX_COLUMNS {
				return Err(format_err(path, format, format!("table exceeds {MAX_COLUMNS} columns")));
			}
			col_names.push(key.to_owned());
			col_index.insert(key.to_owned(), idx);
			col_types.push(kind);
		}
		Ok(())
	};

	for row in rows {
		match row {
			Value::Object(map) => {
				present += map.len();
				for (key, val) in map {
					register(key, val, &mut col_names, &mut col_index, &mut col_types)?;
				}
			},
			other => {
				present += 1;
				register("value", other, &mut col_names, &mut col_index, &mut col_types)?;
			},
		}
	}

	// SQLite virtual tables require at least one column (e.g. `[{}]` or `{}\n`).
	if col_names.is_empty() {
		col_names.push(String::from("value"));
		col_index.insert(String::from("value"), 0);
		col_types.push(ColType::Text);
	}

	let value_col = col_index.get("value").copied();
	let width = col_names.len();
	if rows.len().saturating_mul(width) - present > MAX_MISSING_CELLS {
		return Err(format_err(path, format, "too many missing cells in sparse table"));
	}
	let fields: Fields = col_names
		.iter()
		.zip(&col_types)
		.map(|(name, col_type)| Field::new(name, col_type.data_type(), true))
		.collect();

	let num_chunks = rows.len().div_ceil(CHUNK_ROWS);
	let mut chunks = Vec::with_capacity(num_chunks);
	let mut columns: Vec<Vec<ArrayRef>> =
		(0..width).map(|_| Vec::with_capacity(num_chunks)).collect();
	let mut tallies: Vec<Vec<ChunkTally>> =
		(0..width).map(|_| Vec::with_capacity(num_chunks)).collect();

	let mut row_start = 0_u64;
	for slice in rows.chunks(CHUNK_ROWS) {
		let mut builders: Vec<ColBuilder> = col_types
			.iter()
			.map(|&ct| ColBuilder::new(ct, slice.len()))
			.collect();
		for row in slice {
			match row {
				Value::Object(map) => {
					for (c, name) in col_names.iter().enumerate() {
						builders[c].push_value(map.get(name));
					}
				},
				other => {
					for (c, builder) in builders.iter_mut().enumerate() {
						if Some(c) == value_col {
							builder.push_value(Some(other));
						} else {
							builder.push_null();
						}
					}
				},
			}
		}
		for (c, builder) in builders.into_iter().enumerate() {
			let (array, tally) = builder.finish();
			columns[c].push(array);
			tallies[c].push(tally);
		}
		let row_end = row_start + slice.len() as u64;
		chunks.push(row_start..row_end);
		row_start = row_end;
	}

	let stats = tallies
		.iter()
		.zip(&col_types)
		.map(|(col_tallies, &ct)| build_statistics(col_tallies, ct))
		.collect();
	let sizes = columns
		.iter()
		.map(|col_chunks| {
			col_chunks
				.iter()
				.map(|a| a.get_array_memory_size() as u64)
				.sum()
		})
		.collect();

	tracing::debug!(rows = row_start, columns = width, chunks = chunks.len(), "json table opened");
	Ok(JsonTable { path: path.to_owned(), fields, chunks, columns, stats, sizes })
}

/// Fixed HAR 1.2 flattened schema.
const HAR_COLUMNS: [(&str, ColType); 14] = [
	("started", ColType::Text),
	("method", ColType::Text),
	("url", ColType::Text),
	("status", ColType::Int),
	("status_text", ColType::Text),
	("mime_type", ColType::Text),
	("time_ms", ColType::Float),
	("body_size", ColType::Int),
	("transfer_size", ColType::Int),
	("http_version", ColType::Text),
	("server_ip", ColType::Text),
	("timings", ColType::Text),
	("request", ColType::Text),
	("response", ColType::Text),
];

/// Extracts an `i64` from a JSON number (including whole-valued floats).
fn value_as_i64(value: Option<&Value>) -> Option<i64> {
	let value = value?;
	if let Some(i) = value.as_i64() {
		return Some(i);
	}
	if let Some(u) = value.as_u64() {
		return i64::try_from(u).ok();
	}
	value
		.as_f64()
		.filter(|&f| {
			f.is_finite()
				&& f.fract() == 0.0
				&& f >= i64::MIN as f64
				&& f < 9_223_372_036_854_775_808.0
		})
		.map(|f| f as i64)
}

/// Serializes a non-null JSON value as compact JSON text.
fn value_as_json(value: Option<&Value>) -> Option<String> {
	value
		.filter(|v| !v.is_null())
		.and_then(|v| serde_json::to_string(v).ok())
}

/// Parses an HTTP Archive (HAR 1.2) file into a flattened 14-column table.
fn parse_har(path: &Path, bytes: &[u8]) -> Result<JsonTable, Error> {
	let body = strip_utf8_bom(bytes);
	let root: Value =
		serde_json::from_slice(body).map_err(|e| format_err(path, "HAR", e.to_string()))?;
	let log = root
		.get("log")
		.and_then(Value::as_object)
		.ok_or_else(|| format_err(path, "HAR", "HAR file is missing a \"log\" object"))?;
	let entries = log
		.get("entries")
		.and_then(Value::as_array)
		.ok_or_else(|| format_err(path, "HAR", "HAR log is missing an \"entries\" array"))?;

	let width = HAR_COLUMNS.len();
	let fields: Fields = HAR_COLUMNS
		.iter()
		.map(|&(name, col_type)| Field::new(name, col_type.data_type(), true))
		.collect();

	let num_chunks = entries.len().div_ceil(CHUNK_ROWS);
	let mut chunks = Vec::with_capacity(num_chunks);
	let mut columns: Vec<Vec<ArrayRef>> =
		(0..width).map(|_| Vec::with_capacity(num_chunks)).collect();
	let mut tallies: Vec<Vec<ChunkTally>> =
		(0..width).map(|_| Vec::with_capacity(num_chunks)).collect();

	let mut row_start = 0_u64;
	for slice in entries.chunks(CHUNK_ROWS) {
		let mut builders: Vec<ColBuilder> = HAR_COLUMNS
			.iter()
			.map(|&(_, ct)| ColBuilder::new(ct, slice.len()))
			.collect();
		for entry in slice {
			let request = entry.get("request");
			let response = entry.get("response");
			let content = response.and_then(|r| r.get("content"));

			builders[0].push_str(entry.get("startedDateTime").and_then(Value::as_str));
			builders[1].push_str(
				request
					.and_then(|r| r.get("method"))
					.and_then(Value::as_str),
			);
			builders[2].push_str(request.and_then(|r| r.get("url")).and_then(Value::as_str));
			builders[3].push_int(value_as_i64(response.and_then(|r| r.get("status"))));
			builders[4].push_str(
				response
					.and_then(|r| r.get("statusText"))
					.and_then(Value::as_str),
			);
			builders[5].push_str(
				content
					.and_then(|c| c.get("mimeType"))
					.and_then(Value::as_str),
			);
			builders[6].push_float(entry.get("time").and_then(Value::as_f64));
			builders[7].push_int(
				value_as_i64(content.and_then(|c| c.get("size")))
					.or_else(|| value_as_i64(response.and_then(|r| r.get("bodySize")))),
			);
			builders[8].push_int(
				value_as_i64(response.and_then(|r| r.get("_transferSize")))
					.or_else(|| value_as_i64(response.and_then(|r| r.get("bodySize")))),
			);
			builders[9].push_str(
				request
					.and_then(|r| r.get("httpVersion"))
					.and_then(Value::as_str)
					.or_else(|| {
						response
							.and_then(|r| r.get("httpVersion"))
							.and_then(Value::as_str)
					}),
			);
			builders[10].push_str(entry.get("serverIPAddress").and_then(Value::as_str));
			builders[11].push_str(value_as_json(entry.get("timings")).as_deref());
			builders[12].push_str(value_as_json(request).as_deref());
			builders[13].push_str(value_as_json(response).as_deref());
		}
		for (c, builder) in builders.into_iter().enumerate() {
			let (array, tally) = builder.finish();
			columns[c].push(array);
			tallies[c].push(tally);
		}
		let row_end = row_start + slice.len() as u64;
		chunks.push(row_start..row_end);
		row_start = row_end;
	}

	let stats = if chunks.is_empty() {
		Vec::new()
	} else {
		tallies
			.iter()
			.zip(&HAR_COLUMNS)
			.map(|(col_tallies, &(_, ct))| build_statistics(col_tallies, ct))
			.collect()
	};
	let sizes = columns
		.iter()
		.map(|col_chunks| {
			col_chunks
				.iter()
				.map(|a| a.get_array_memory_size() as u64)
				.sum()
		})
		.collect();

	tracing::debug!(rows = row_start, chunks = chunks.len(), "har table opened");
	Ok(JsonTable { path: path.to_owned(), fields, chunks, columns, stats, sizes })
}

#[cfg(test)]
mod tests {
	use std::fmt::Write as _;

	use rusqlite::{Connection, types::Value as SqlValue};

	use super::*;
	use crate::table::{
		create_sql, register,
		testing::{column, open as oracle_open, rows, same_filters, same_pages, same_sorts},
	};

	fn mount(module: &str, name: &str, content: &[u8]) -> (tempfile::TempDir, Connection) {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join(name);
		std::fs::write(&path, content).unwrap();
		let db = Connection::open_in_memory().unwrap();
		register(&db).unwrap();
		db.execute_batch(&create_sql(module, "t", &path)).unwrap();
		(dir, db)
	}

	fn schema(db: &Connection) -> Vec<(String, String)> {
		let mut stmt = db
			.prepare("SELECT name, type FROM pragma_table_info('t')")
			.unwrap();
		stmt
			.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
			.unwrap()
			.collect::<Result<_, _>>()
			.unwrap()
	}

	fn text(s: &str) -> SqlValue {
		SqlValue::Text(s.to_owned())
	}

	fn named(cols: &[(&str, &str)]) -> Vec<(String, String)> {
		cols
			.iter()
			.map(|(n, t)| ((*n).to_owned(), (*t).to_owned()))
			.collect()
	}

	#[test]
	fn sparse_rows_count_toward_the_dense_table_limits() {
		let path = Path::new("rows");
		let mut lines = String::new();
		for i in 0..MAX_COLUMNS {
			writeln!(lines, r#"{{"k{i}":1}}"#).unwrap();
		}
		// Each empty row adds 2000 missing cells, not just one.
		lines.push_str(&"{}\n".repeat(MAX_MISSING_CELLS / MAX_COLUMNS));
		assert!(matches!(
			parse_jsonl(path, lines.as_bytes()),
			Err(Error::Format { format: "JSONL", .. })
		));
		let mut object = serde_json::Map::new();
		for i in 0..MAX_COLUMNS {
			object.insert(i.to_string(), Value::Null);
		}
		let json = serde_json::to_vec(&[&object]).unwrap();
		assert_eq!(parse_json_array(path, &json).unwrap().fields.len(), MAX_COLUMNS);
		object.insert("extra".into(), Value::Null);
		let json = serde_json::to_vec(&[object]).unwrap();
		assert!(matches!(parse_json_array(path, &json), Err(Error::Format { format: "JSON", .. })));
	}

	#[test]
	fn json_array_heterogeneous_keys_and_types() {
		let json = concat!(
			"\u{feff}[\n",
			"  {\"id\": 1, \"name\": \"Ada\", \"active\": true, \"score\": 10, \"meta\": {\"role\": \
			 \"admin\"}, \"tags\": [\"a\", \"b\"]},\n",
			"  {\"id\": 2, \"name\": \"Grace\", \"active\": false, \"score\": 9.5, \"extra\": \
			 null},\n",
			"  {\"id\": 3, \"active\": null, \"score\": 8, \"mixed\": 42, \"extra\": \"note\"},\n",
			"  {\"id\": 4, \"mixed\": \"forty-two\"}\n",
			"]\n",
		);
		let (_dir, db) = mount("json_table", "users.json", json.as_bytes());
		assert_eq!(
			schema(&db),
			named(&[
				("id", "BIGINT"),
				("name", "TEXT"),
				("active", "BOOLEAN"),
				("score", "DOUBLE"),
				("meta", "TEXT"),
				("tags", "TEXT"),
				("extra", "TEXT"),
				("mixed", "TEXT"),
			])
		);
		assert_eq!(rows(&db, "SELECT id, name, active, score, extra, mixed FROM t"), [
			vec![
				SqlValue::Integer(1),
				text("Ada"),
				SqlValue::Integer(1),
				SqlValue::Real(10.0),
				SqlValue::Null,
				SqlValue::Null,
			],
			vec![
				SqlValue::Integer(2),
				text("Grace"),
				SqlValue::Integer(0),
				SqlValue::Real(9.5),
				SqlValue::Null,
				SqlValue::Null,
			],
			vec![
				SqlValue::Integer(3),
				SqlValue::Null,
				SqlValue::Null,
				SqlValue::Real(8.0),
				text("note"),
				text("42"),
			],
			vec![
				SqlValue::Integer(4),
				SqlValue::Null,
				SqlValue::Null,
				SqlValue::Null,
				SqlValue::Null,
				text("forty-two"),
			],
		]);
		assert_eq!(column::<Option<String>>(&db, "SELECT meta FROM t WHERE id = 1"), [Some(
			String::from("{\"role\":\"admin\"}")
		)]);
		assert_eq!(column::<Option<String>>(&db, "SELECT tags FROM t WHERE id = 1"), [Some(
			String::from("[\"a\",\"b\"]")
		)]);
		assert_eq!(column::<i64>(&db, "SELECT id FROM t WHERE score >= 9.0 ORDER BY score DESC"), [
			1, 2
		]);
	}

	#[test]
	fn jsonl_skips_blank_lines_and_handles_non_objects() {
		let jsonl = "\n  \r\n{\"b\": 2, \"a\": \"first\"}\r\n\n{\"a\": \"second\", \"c\": \
		             true}\n42\n[\"x\", 1]\n";
		let (_dir, db) = mount("jsonl", "events.ndjson", jsonl.as_bytes());
		assert_eq!(
			schema(&db),
			named(&[("b", "BIGINT"), ("a", "TEXT"), ("c", "BOOLEAN"), ("value", "TEXT"),])
		);
		assert_eq!(rows(&db, "SELECT b, a, c, value FROM t"), [
			vec![SqlValue::Integer(2), text("first"), SqlValue::Null, SqlValue::Null],
			vec![SqlValue::Null, text("second"), SqlValue::Integer(1), SqlValue::Null],
			vec![SqlValue::Null, SqlValue::Null, SqlValue::Null, text("42")],
			vec![SqlValue::Null, SqlValue::Null, SqlValue::Null, text("[\"x\",1]")],
		]);
		// Pure primitive JSONL stays typed in the `value` column.
		let (_dir2, db2) = mount("jsonl", "nums.jsonl", b"10\n\n20\n30\n");
		assert_eq!(schema(&db2), named(&[("value", "BIGINT")]));
		assert_eq!(column::<i64>(&db2, "SELECT value FROM t ORDER BY value DESC"), [30, 20, 10]);
	}

	#[test]
	fn har_flattens_log_entries_and_supports_sql() {
		let har = r#"{
			"log": {
				"version": "1.2",
				"creator": { "name": "DevTools", "version": "1.0" },
				"entries": [
					{
						"startedDateTime": "2026-01-15T10:00:00.000Z",
						"time": 42.5,
						"serverIPAddress": "93.184.216.34",
						"request": {
							"method": "GET",
							"url": "https://example.com/api/items",
							"httpVersion": "HTTP/2"
						},
						"response": {
							"status": 200,
							"statusText": "OK",
							"bodySize": 512,
							"_transferSize": 640,
							"content": { "size": 1024, "mimeType": "application/json" }
						},
						"timings": { "wait": 30.0, "receive": 12.5 }
					},
					{
						"startedDateTime": "2026-01-15T10:00:01.000Z",
						"time": 120,
						"request": {
							"method": "POST",
							"url": "https://example.com/api/login",
							"httpVersion": "HTTP/1.1"
						},
						"response": {
							"status": 404,
							"statusText": "Not Found",
							"bodySize": 99,
							"content": { "mimeType": "text/plain" }
						}
					}
				]
			}
		}"#;
		let (_dir, db) = mount("har", "session.har", har.as_bytes());
		assert_eq!(
			schema(&db),
			named(&[
				("started", "TEXT"),
				("method", "TEXT"),
				("url", "TEXT"),
				("status", "BIGINT"),
				("status_text", "TEXT"),
				("mime_type", "TEXT"),
				("time_ms", "DOUBLE"),
				("body_size", "BIGINT"),
				("transfer_size", "BIGINT"),
				("http_version", "TEXT"),
				("server_ip", "TEXT"),
				("timings", "TEXT"),
				("request", "TEXT"),
				("response", "TEXT"),
			])
		);
		assert_eq!(
			rows(
				&db,
				"SELECT started, method, url, status, status_text, mime_type, time_ms, body_size, \
				 transfer_size, http_version, server_ip FROM t ORDER BY status ASC"
			),
			[
				vec![
					text("2026-01-15T10:00:00.000Z"),
					text("GET"),
					text("https://example.com/api/items"),
					SqlValue::Integer(200),
					text("OK"),
					text("application/json"),
					SqlValue::Real(42.5),
					SqlValue::Integer(1024),
					SqlValue::Integer(640),
					text("HTTP/2"),
					text("93.184.216.34"),
				],
				vec![
					text("2026-01-15T10:00:01.000Z"),
					text("POST"),
					text("https://example.com/api/login"),
					SqlValue::Integer(404),
					text("Not Found"),
					text("text/plain"),
					SqlValue::Real(120.0),
					SqlValue::Integer(99),
					SqlValue::Integer(99),
					text("HTTP/1.1"),
					SqlValue::Null,
				],
			]
		);
		assert_eq!(column::<String>(&db, "SELECT url FROM t WHERE status = 404"), [
			"https://example.com/api/login"
		]);
		assert_eq!(column::<Option<String>>(&db, "SELECT timings FROM t ORDER BY status"), [
			Some(String::from("{\"wait\":30.0,\"receive\":12.5}")),
			None
		]);
		// Empty HAR entries still declare all 14 columns and return 0 rows.
		let (_dir_empty, db_empty) =
			mount("har", "empty.har", br#"{"log":{"version":"1.2","entries":[]}}"#);
		assert_eq!(schema(&db_empty).len(), 14);
		assert_eq!(column::<i64>(&db_empty, "SELECT count(*) FROM t"), [0]);
	}

	#[test]
	fn oracle_filters_pages_and_sorts_across_multiple_chunks() {
		// > CHUNK_ROWS so pruning, paging, and served sorts exercise multiple
		// > chunks.
		let mut content = String::new();
		let total = CHUNK_ROWS + 500;
		for i in 0..total {
			let flag = if i % 2 == 0 { "true" } else { "false" };
			let score = (i % 100) as f64 + 0.25;
			let _ = writeln!(
				content,
				"{{\"id\": {i}, \"bucket\": {}, \"flag\": {flag}, \"score\": {score}, \"label\": \
				 \"row-{i:05}\"}}",
				i / 1000
			);
		}
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("many.jsonl");
		std::fs::write(&path, content.as_bytes()).unwrap();
		let db = oracle_open("jsonl", &path);
		same_filters(&db, &[
			"id = 0",
			"id = 8500",
			"id > 8190 AND id < 8200",
			"bucket = 8",
			"flag = 1 AND score >= 90.0",
			"label >= 'row-08190' AND label <= 'row-08195'",
		]);
		same_pages(&db, &[(0, 5), (8190, 10), (total as u64 - 3, 10)]);
		same_sorts(&db, &["id DESC", "score ASC, id DESC", "label DESC"], &[(0, 5), (50, 10)]);
	}

	#[test]
	fn rejects_non_array_json_and_malformed_inputs() {
		let dir = tempfile::tempdir().unwrap();
		let write = |name: &str, bytes: &[u8]| {
			let p = dir.path().join(name);
			std::fs::write(&p, bytes).unwrap();
			p
		};

		// Plain config objects, empty arrays, and scalar arrays are not JSON
		// tables.
		assert!(open_json_array(&write("package.json", br#"{"name":"tern"}"#), &[]).is_err());
		assert!(open_json_array(&write("empty.json", b"[]"), &[]).is_err());
		assert!(open_json_array(&write("scalars.json", b"[1, 2, 3]"), &[]).is_err());
		assert!(open_json_array(&write("string.json", b"\"hello\""), &[]).is_err());

		// Malformed and truncated inputs return Err without panicking.
		assert!(open_json_array(&write("trunc.json", b"[{\"a\": 1"), &[]).is_err());
		assert!(open_json_array(&write("utf16.json", b"\xff\xfe[\x00{\x00"), &[]).is_err());
		assert!(open_jsonl(&write("bad.jsonl", b"{\"a\":1}\n{not json}\n"), &[]).is_err());
		assert!(open_jsonl(&write("blank.jsonl", b"  \n\t\r\n"), &[]).is_err());
		assert!(open_har(&write("no_log.har", br#"{"foo": 1}"#), &[]).is_err());
		assert!(open_har(&write("no_entries.har", br#"{"log": {}}"#), &[]).is_err());
		assert!(open_har(&write("trunc.har", br#"{"log": {"entries": [{"#), &[]).is_err());

		// Unknown virtual table options fail cleanly.
		let valid = write("ok.jsonl", b"{\"a\":1}\n");
		assert!(open_jsonl(&valid, &[(String::from("foo"), String::from("bar"))]).is_err());
	}

	#[test]
	fn empty_objects_still_produce_valid_sqlite_table() {
		let (_dir, db) = mount("json_table", "empty_objs.json", b"[{}, {}]");
		assert_eq!(schema(&db), named(&[("value", "TEXT")]));
		assert_eq!(column::<i64>(&db, "SELECT count(*) FROM t"), [2]);
	}
}
