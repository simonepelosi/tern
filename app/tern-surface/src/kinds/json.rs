//! `json` (`docs/src/elements/data.md`): `value` (any JSON) drawn as a
//! [`data`](super::data) `tree` whose items [`items`] builds from the value.
//!
//! - The value's top-level entries are the tree's roots (a scalar root is one
//!   row); a row reads `key: value`, array indices bare, dim and right-aligned
//!   like line numbers.
//! - A container whose one-line form fits [`INLINE`] characters is a leaf
//!   showing it whole (`0: [[3, "vt"], 98]`). A larger one is a folding row
//!   with a preview (`{name: "batch", ts: 62.5, args: {…}}`, `(30) [{…}, …]`),
//!   the first `open` levels of them expanded; a click anywhere on its row
//!   folds or unfolds it, locally, with no event to the program.
//! - A multi-line string is a folding row of its first line and line count, its
//!   lines as children.
//! - Long arrays take few rows. Past [`LIST`] items, scalars pack ten to a row
//!   (five when wider than [`NARROW`] characters), numbers right-aligned (`10
//!   70  77  84`), and booleans [`STRIP`] to a row as `■`/`□` in groups of
//!   [`GROUP`]; a folded boolean array previews its counts and the runs of its
//!   rarer value (`(69) 34 true, 35 false · true at 0‥12 14‥27`). A level of
//!   more than [`SPLIT`] rows shows at most [`FAN`] index ranges of a power of
//!   ten instead (`100‥199  [{…}, {…}, …]`), folded whatever `open` says, each
//!   splitting the same way when it opens. omp's terminal painter (`pi-tui`'s
//!   `term/painters/json.ts`) follows the same rules.
//!
//! Item ids are the entries' JSON pointers, so folds survive a changed value.
//! [`ITEMS`] items at most; the rest of a container shows as `… N more`.

use serde_json::{Value, json};
use stencil_i18n::tr;

/// Characters a container's one-line form may take to show whole on its row.
const INLINE: usize = 60;
/// Characters of a folded container's preview before `…` (the row clips the
/// rest).
const PREVIEW: usize = 100;
/// Characters a container nested in a preview may take before it reads `{…}`.
const NESTED: usize = 20;
/// Characters of a string kept in a preview.
const PREVIEW_STRING: usize = 40;
/// Characters of a string line kept on its row.
const LINE: usize = 2000;
/// Items built before the rest of a container folds into `… N more`.
const ITEMS: usize = 20_000;
/// Items an array lists one per row before its scalars pack or strip.
const LIST: usize = 10;
/// Rows a level lists before it groups them into index ranges.
const SPLIT: usize = 50;
/// Index ranges a level groups into, at most.
const FAN: usize = 10;
/// Booleans per strip row.
const STRIP: usize = 50;
/// Booleans per group of a strip row.
const GROUP: usize = 10;
/// Widest scalar, in characters, that packs ten to a row.
const NARROW: usize = 6;
/// Widest scalar that packs (five to a row); a wider one lists its array one
/// item per row.
const WIDE: usize = 14;

/// Span styles: omp's syntax tokens, as `code` blocks color them.
const PUNCT: &str = "muted";
const KEY: &str = "muted";
const INDEX: &str = "dim";
const STRING: &str = "syntaxString";
const NUMBER: &str = "syntaxNumber";
const KEYWORD: &str = "syntaxKeyword";
const NOTE: &str = "dim";

/// The `tree` items of `value` with containers `open` levels deep expanded.
pub fn items(value: &Value, open: usize) -> Vec<Value> {
	let mut b = Builder { open, budget: ITEMS };
	match value {
		Value::Array(a) if a.is_empty() => vec![leaf("", vec![("[]".into(), NOTE)])],
		Value::Object(o) if o.is_empty() => vec![leaf("", vec![("{}".into(), NOTE)])],
		Value::Array(_) | Value::Object(_) => b.entries(value, "", 0),
		scalar => vec![b.entry(Vec::new(), scalar, String::new(), 0)],
	}
}

/// Styled runs of one row's label.
type Runs = Vec<(String, &'static str)>;

/// A label item without children.
fn leaf(id: &str, runs: Runs) -> Value {
	json!({ "id": id, "label": spans(runs) })
}

/// Runs as wire spans.
fn spans(runs: Runs) -> Value {
	runs
		.into_iter()
		.map(|(t, s)| json!({ "t": t, "s": s }))
		.collect()
}

/// Builds items depth first within the [`ITEMS`] budget.
struct Builder {
	/// Levels of containers that start expanded.
	open:   usize,
	/// Items left to build.
	budget: usize,
}

impl Builder {
	/// The items of a container's entries (`path` its pointer, `depth` the
	/// entries' level).
	fn entries(&mut self, value: &Value, path: &str, depth: usize) -> Vec<Value> {
		match value {
			Value::Array(items) => {
				let array = Array {
					items,
					rows: Rows::of(items),
					path,
					depth,
					digits: items.len().saturating_sub(1).to_string().len(),
				};
				self.range(&array, 0, items.len())
			},
			Value::Object(map) => {
				let mut out = Vec::with_capacity(map.len().min(self.budget + 1));
				for (i, (key, item)) in map.iter().enumerate() {
					if self.budget == 0 {
						out.push(more(path, "", map.len() - i));
						break;
					}
					let id = format!("{path}/{}", pointer(key));
					out.push(self.entry(vec![(key.clone(), KEY)], item, id, depth));
				}
				out
			},
			_ => Vec::new(),
		}
	}

	/// The rows of `a`'s items `lo..hi`: as its [`Rows`] lays them out, or
	/// index ranges once there are more than [`SPLIT`].
	fn range(&mut self, a: &Array<'_>, lo: usize, hi: usize) -> Vec<Value> {
		let unit = a.rows.unit();
		let count = (hi - lo).div_ceil(unit);
		if count > SPLIT {
			return self.ranges(a, lo, hi);
		}
		let mut out = Vec::with_capacity(count.min(self.budget + 1));
		for start in (lo..hi).step_by(unit) {
			if self.budget == 0 {
				out.push(more(a.path, &start.to_string(), hi - start));
				break;
			}
			let end = hi.min(start + unit);
			let index = format!("{start:>width$}", width = a.digits);
			let runs = match &a.rows {
				Rows::Items => {
					let id = format!("{}/{start}", a.path);
					out.push(self.entry(vec![(index, INDEX)], &a.items[start], id, a.depth));
					continue;
				},
				Rows::Packed { cells, width, .. } => packed(&index, &cells[start..end], *width),
				Rows::Strip => strip(&index, &a.items[start..end]),
			};
			self.budget -= 1;
			out.push(leaf(&format!("{}~5{start}", a.path), runs));
		}
		out
	}

	/// At most [`FAN`] folded rows over `a`'s items `lo..hi`, a power of ten
	/// of them each, previewed and holding their own rows.
	fn ranges(&mut self, a: &Array<'_>, lo: usize, hi: usize) -> Vec<Value> {
		let size = bucket(hi - lo);
		let from = (lo + (hi - lo - 1) / size * size).to_string().len();
		let to = (hi - 1).to_string().len();
		let mut out = Vec::with_capacity(FAN);
		for start in (lo..hi).step_by(size) {
			if self.budget == 0 {
				out.push(more(a.path, &start.to_string(), hi - start));
				break;
			}
			self.budget -= 1;
			let end = hi.min(start + size);
			let mut preview = Line::default();
			match a.rows {
				Rows::Strip => preview.bools(&a.items[start..end], start),
				_ => preview.list(&a.items[start..end]),
			}
			let mut label = vec![(format!("{start:>from$}‥{:<to$}  ", end - 1), INDEX)];
			label.extend(preview.runs);
			let children = self.range(a, start, end);
			out.push(json!({
				"id": format!("{}~4{size}.{start}", a.path),
				"label": spans(label),
				"open": false,
				"children": children,
			}));
		}
		out
	}

	/// The item of one entry: `key` (empty for a scalar root) and its value.
	fn entry(&mut self, key: Runs, value: &Value, id: String, depth: usize) -> Value {
		self.budget = self.budget.saturating_sub(1);
		let mut label = key;
		if !label.is_empty() {
			label.push((": ".into(), PUNCT));
		}
		if let Some(whole) = inline(value, INLINE) {
			label.extend(whole);
			return leaf(&id, label);
		}
		match value {
			Value::Array(_) | Value::Object(_) => {
				label.extend(preview(value));
				let children = self.entries(value, &id, depth + 1);
				json!({ "id": id, "label": spans(label), "open": depth < self.open, "children": children })
			},
			Value::String(s) if s.contains('\n') => {
				let lines: Vec<&str> = s.split('\n').map(|l| l.trim_end_matches('\r')).collect();
				label.push((format!("\"{}…\"", clip(lines[0], LINE)), STRING));
				label.push((tr!("json.lines", count = lines.len()), NOTE));
				let mut children = Vec::with_capacity(lines.len());
				for (i, line) in lines.iter().enumerate() {
					if self.budget == 0 {
						children.push(leaf(&format!("{id}~3"), vec![(
							tr!("json.more_lines", count = lines.len() - i),
							NOTE,
						)]));
						break;
					}
					self.budget -= 1;
					children.push(leaf(&format!("{id}~2{i}"), vec![(clip(line, LINE), STRING)]));
				}
				json!({ "id": id, "label": spans(label), "open": false, "children": children })
			},
			Value::String(s) => {
				label.push((quoted(&clip(s, LINE)), STRING));
				leaf(&id, label)
			},
			scalar => {
				label.push(scalar_run(scalar));
				leaf(&id, label)
			},
		}
	}
}

/// An array being laid out.
struct Array<'a> {
	items:  &'a [Value],
	rows:   Rows,
	/// Its pointer.
	path:   &'a str,
	/// Its entries' level.
	depth:  usize,
	/// Digits of its last index: the width indices right-align to.
	digits: usize,
}

/// How an array's items lay out in rows.
enum Rows {
	/// One entry per row.
	Items,
	/// Scalars `per` to a row, padded to the widest's `width`.
	Packed { cells: Vec<Cell>, width: usize, per: usize },
	/// Booleans as glyphs, [`STRIP`] to a row.
	Strip,
}

/// A packed scalar: its text, style and width in characters.
struct Cell {
	text:  String,
	style: &'static str,
	width: usize,
}

impl Rows {
	/// The layout of `items`: one per row up to [`LIST`] of them, a strip
	/// when all are booleans, packed when all are scalars up to [`WIDE`]
	/// characters.
	fn of(items: &[Value]) -> Self {
		if items.len() <= LIST {
			return Self::Items;
		}
		if strips(items) {
			return Self::Strip;
		}
		let mut cells = Vec::with_capacity(items.len());
		let mut widest = 0;
		for item in items {
			let (text, style) = match item {
				Value::Array(_) | Value::Object(_) => return Self::Items,
				Value::String(s) if s.contains('\n') || s.chars().nth(WIDE).is_some() => {
					return Self::Items;
				},
				Value::String(s) => (quoted(s), STRING),
				scalar => scalar_run(scalar),
			};
			let width = text.chars().count();
			if width > WIDE {
				return Self::Items;
			}
			widest = widest.max(width);
			cells.push(Cell { text, style, width });
		}
		let per = if widest <= NARROW { 10 } else { 5 };
		Self::Packed { cells, width: widest, per }
	}

	/// Items per row.
	const fn unit(&self) -> usize {
		match self {
			Self::Items => 1,
			Self::Packed { per, .. } => *per,
			Self::Strip => STRIP,
		}
	}
}

/// Whether `items` draw as a strip: more than [`LIST`], all booleans.
fn strips(items: &[Value]) -> bool {
	items.len() > LIST && items.iter().all(Value::is_boolean)
}

/// The smallest power of ten that splits `n` items into at most [`FAN`]
/// ranges.
const fn bucket(n: usize) -> usize {
	let mut size = 1;
	while n.div_ceil(size) > FAN {
		size *= 10;
	}
	size
}

/// A packed row: its first item's `index`, then `cells`, numbers
/// right-aligned and the rest left-aligned to `width`.
fn packed(index: &str, cells: &[Cell], width: usize) -> Runs {
	let mut line = Line::default();
	line.push(index, INDEX);
	line.push("  ", INDEX);
	for (i, cell) in cells.iter().enumerate() {
		let pad = " ".repeat(width - cell.width);
		if i > 0 {
			line.push(" ", PUNCT);
		}
		if cell.style == NUMBER {
			line.push(&pad, PUNCT);
			line.push(&cell.text, cell.style);
		} else {
			line.push(&cell.text, cell.style);
			if i + 1 < cells.len() {
				line.push(&pad, PUNCT);
			}
		}
	}
	line.runs
}

/// A strip row: its first item's `index`, then `■` per `true` and `□` per
/// `false` in groups of [`GROUP`].
fn strip(index: &str, items: &[Value]) -> Runs {
	let mut line = Line::default();
	line.push(index, INDEX);
	line.push("  ", INDEX);
	for (i, item) in items.iter().enumerate() {
		if i > 0 && i.is_multiple_of(GROUP) {
			line.push(" ", NOTE);
		}
		if item.as_bool() == Some(true) {
			line.push("■", KEYWORD);
		} else {
			line.push("□", NOTE);
		}
	}
	line.runs
}

/// The `… N more` row ending entries the [`ITEMS`] budget cut; `at` tells
/// apart the cuts of one array's ranges.
fn more(path: &str, at: &str, left: usize) -> Value {
	leaf(&format!("{path}~3{at}"), vec![(format!("… {left} more"), NOTE)])
}

/// `key` escaped as a JSON pointer token. Item ids add `~2` (a string's
/// line), `~3` (a `… more` row), `~4` (an index range) and `~5` (a packed
/// or strip row), which no escaped token contains.
fn pointer(key: &str) -> String {
	key.replace('~', "~0").replace('/', "~1")
}

/// `s` cut to `max` characters, `…` marking the cut.
fn clip(s: &str, max: usize) -> String {
	match s.char_indices().nth(max) {
		Some((at, _)) => format!("{}…", &s[..at]),
		None => s.to_owned(),
	}
}

/// `s` as a JSON string literal.
fn quoted(s: &str) -> String {
	Value::from(s).to_string()
}

/// A number, boolean or null as its JSON text.
fn scalar_run(value: &Value) -> (String, &'static str) {
	let style = if value.is_number() { NUMBER } else { KEYWORD };
	(value.to_string(), style)
}

/// An object key in a one-line form: bare when ASCII word characters, `$`
/// or `-`, else quoted.
fn inline_key(key: &str) -> String {
	let bare = !key.is_empty()
		&& key
			.chars()
			.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '-'));
	if bare { key.to_owned() } else { quoted(key) }
}

/// A one-line form being built, as styled runs.
#[derive(Default)]
struct Line {
	runs: Runs,
	len:  usize,
}

impl Line {
	/// Appends `text`, merged into the last run when `style` matches.
	fn push(&mut self, text: &str, style: &'static str) {
		if text.is_empty() {
			return;
		}
		self.len += text.chars().count();
		match self.runs.last_mut() {
			Some((run, last)) if *last == style => run.push_str(text),
			_ => self.runs.push((text.to_owned(), style)),
		}
	}

	/// Appends `value` whole; `None` once the line passes `max` characters.
	/// Every container pushes a bracket before descending, so the cap also
	/// bounds the depth.
	fn whole(&mut self, value: &Value, max: usize) -> Option<()> {
		if self.len > max {
			return None;
		}
		match value {
			Value::Array(items) => {
				self.push("[", PUNCT);
				for (i, item) in items.iter().enumerate() {
					if i > 0 {
						self.push(", ", PUNCT);
					}
					self.whole(item, max)?;
				}
				self.push("]", PUNCT);
			},
			Value::Object(map) => {
				self.push("{", PUNCT);
				for (i, (key, item)) in map.iter().enumerate() {
					if i > 0 {
						self.push(", ", PUNCT);
					}
					self.push(&inline_key(key), KEY);
					self.push(": ", PUNCT);
					self.whole(item, max)?;
				}
				self.push("}", PUNCT);
			},
			Value::String(s) => self.push(&quoted(s), STRING),
			scalar => {
				let (text, style) = scalar_run(scalar);
				self.push(&text, style);
			},
		}
		(self.len <= max).then_some(())
	}

	/// Before a preview's entry `i`: its separator, or `…` and `false` once
	/// the line passes [`PREVIEW`].
	fn more(&mut self, i: usize) -> bool {
		if i > 0 {
			self.push(", ", PUNCT);
		}
		if self.len > PREVIEW {
			self.push("…", PUNCT);
			return false;
		}
		true
	}

	/// Items as a preview's list: `[a, b, …]`.
	fn list(&mut self, items: &[Value]) {
		self.push("[", PUNCT);
		for (i, item) in items.iter().enumerate() {
			if !self.more(i) {
				break;
			}
			self.nested(item);
		}
		self.push("]", PUNCT);
	}

	/// All-boolean `items`' counts, then the runs of their rarer value by
	/// index from `base` (`34 true, 35 false · true at 0‥12 14‥27 29`), `…`
	/// once the summary passes [`PREVIEW`] characters.
	fn bools(&mut self, items: &[Value], base: usize) {
		let start = self.len;
		let trues = items.iter().filter(|v| v.as_bool() == Some(true)).count();
		let falses = items.len() - trues;
		let counts = [(trues, "true"), (falses, "false")];
		for (i, (n, name)) in counts.into_iter().filter(|&(n, _)| n > 0).enumerate() {
			if i > 0 {
				self.push(", ", PUNCT);
			}
			self.push(&format!("{n} "), NOTE);
			self.push(name, KEYWORD);
		}
		if trues == 0 || falses == 0 {
			return;
		}
		let rare = trues <= falses;
		self.push(" · ", PUNCT);
		self.push(if rare { "true" } else { "false" }, KEYWORD);
		self.push(" at", NOTE);
		let mut at = base;
		for run in items.chunk_by(|a, b| a == b) {
			let first = at;
			at += run.len();
			if run[0].as_bool() != Some(rare) {
				continue;
			}
			if self.len - start > PREVIEW {
				self.push(" …", PUNCT);
				return;
			}
			let text = if run.len() > 1 {
				format!(" {first}‥{}", at - 1)
			} else {
				format!(" {first}")
			};
			self.push(&text, INDEX);
		}
	}

	/// Appends a value nested in a preview: whole when short, `{…}`/`[…]`
	/// for a longer container, a long string cut.
	fn nested(&mut self, value: &Value) {
		match value {
			Value::Array(_) | Value::Object(_) => match inline(value, NESTED) {
				Some(runs) => runs.iter().for_each(|(t, s)| self.push(t, s)),
				None => self.push(if value.is_array() { "[…]" } else { "{…}" }, PUNCT),
			},
			Value::String(s) => self.push(&quoted(&clip(s, PREVIEW_STRING)), STRING),
			scalar => {
				let (text, style) = scalar_run(scalar);
				self.push(&text, style);
			},
		}
	}
}

/// A container's one-line form when it fits `max` characters.
fn inline(value: &Value, max: usize) -> Option<Runs> {
	if !value.is_array() && !value.is_object() {
		return None;
	}
	let mut line = Line::default();
	line.whole(value, max)?;
	Some(line.runs)
}

/// A folded container's preview: its entries with nested containers and
/// strings shortened, `…` after [`PREVIEW`] characters; arrays lead with
/// their length, a strip's continuing with its counts ([`Line::bools`]).
fn preview(value: &Value) -> Runs {
	let mut line = Line::default();
	match value {
		Value::Array(items) => {
			line.push(&format!("({}) ", items.len()), NOTE);
			if strips(items) {
				line.bools(items, 0);
			} else {
				line.list(items);
			}
		},
		Value::Object(map) => {
			line.push("{", PUNCT);
			for (i, (key, item)) in map.iter().enumerate() {
				if !line.more(i) {
					break;
				}
				line.push(&inline_key(key), KEY);
				line.push(": ", PUNCT);
				line.nested(item);
			}
			line.push("}", PUNCT);
		},
		_ => {},
	}
	line.runs
}

#[cfg(test)]
mod tests {
	use super::*;

	/// An item's label text.
	fn label(item: &Value) -> String {
		item["label"]
			.as_array()
			.expect("spans")
			.iter()
			.filter_map(|s| s["t"].as_str())
			.collect()
	}

	/// The top-level rows: label text, whether they fold, and whether open.
	fn rows(value: &Value, open: usize) -> Vec<(String, bool, bool)> {
		items(value, open)
			.iter()
			.map(|item| {
				let folds = item.get("children").is_some();
				(label(item), folds, item["open"].as_bool() == Some(true))
			})
			.collect()
	}

	/// Visits `items` and their children, depth first.
	fn walk(items: &[Value], f: &mut impl FnMut(&Value)) {
		for item in items {
			f(item);
			if let Some(children) = item["children"].as_array() {
				walk(children, f);
			}
		}
	}

	/// Sixty-nine flags, `true` at 0‥12 14‥27 29 36 49‥50 56‥58.
	fn flags() -> Value {
		let runs = [0..13, 14..28, 29..30, 36..37, 49..51, 56..59];
		(0..69)
			.map(|i| runs.iter().any(|r| r.contains(&i)))
			.collect()
	}

	#[test]
	fn booleans_draw_as_strips_and_fold_to_counts_and_runs() {
		assert_eq!(rows(&flags(), 0), [
			(" 0  ■■■■■■■■■■ ■■■□■■■■■■ ■■■■■■■■□■ □□□□□□■□□□ □□□□□□□□□■".to_owned(), false, false),
			("50  ■□□□□□■■■□ □□□□□□□□□".to_owned(), false, false),
		]);
		assert_eq!(rows(&json!({"used": flags()}), 0), [(
			"used: (69) 34 true, 35 false · true at 0‥12 14‥27 29 36 49‥50 56‥58".to_owned(),
			true,
			false
		)]);
	}

	#[test]
	fn scalars_pack_ten_or_five_to_a_row() {
		let numbers: Value = (0..23).map(|i| i * 7).collect();
		let texts: Vec<String> = rows(&numbers, 0).into_iter().map(|r| r.0).collect();
		assert_eq!(texts, [
			" 0    0   7  14  21  28  35  42  49  56  63",
			"10   70  77  84  91  98 105 112 119 126 133",
			"20  140 147 154",
		]);
		let mixed: Value = (0..12)
			.map(|i| {
				if i % 3 == 0 {
					Value::Null
				} else {
					json!("x".repeat(i % 3))
				}
			})
			.collect();
		assert_eq!(rows(&mixed, 0)[1].0, r#"10  "x"  "xx""#);
		let wide: Value = (0..12).map(|i| 100_000.25 + f64::from(i)).collect();
		let wide = rows(&wide, 0);
		assert_eq!(
			(wide.len(), wide[1].0.as_str()),
			(3, " 5  100005.25 100006.25 100007.25 100008.25 100009.25")
		);
	}

	#[test]
	fn long_arrays_fold_into_decimal_ranges_that_split_again() {
		let tag = "x".repeat(INLINE);
		let objects: Value = (0..345).map(|i| json!({"id": i, "tag": tag})).collect();
		let top = items(&objects, 2);
		assert_eq!(top.len(), 4);
		assert!(label(&top[0]).starts_with("  0‥99   [{…}, {…}, "), "{}", label(&top[0]));
		assert!(label(&top[3]).starts_with("300‥344  [{…}, "), "{}", label(&top[3]));
		assert_eq!((top[0]["id"].as_str(), top[0]["open"].as_bool()), (Some("~4100.0"), Some(false)));
		let tens = top[0]["children"].as_array().expect("ranges of ten");
		assert_eq!((tens.len(), tens[9]["id"].as_str()), (10, Some("~410.90")));
		assert!(label(&tens[9]).starts_with("90‥99  [{…}, "), "{}", label(&tens[9]));
		let item = &tens[9]["children"][3];
		assert_eq!((item["id"].as_str(), item["open"].as_bool()), (Some("/93"), Some(true)));
		assert!(label(item).starts_with(" 93: {id: 93, "), "{}", label(item));

		let thirds: Value = (0..3000).map(|i| i % 3 == 0).collect();
		let top = items(&thirds, 0);
		let first = label(&top[0]);
		assert_eq!(top.len(), 3);
		assert!(first.starts_with("   0‥999   334 true, 666 false · true at 0 3 6 "), "{first}");
		assert!(first.ends_with(" …"), "{first}");
		let strips = top[0]["children"].as_array().expect("strip rows");
		assert_eq!(
			(strips.len(), label(&strips[1]).as_str()),
			(20, "  50  □■□□■□□■□□ ■□□■□□■□□■ □□■□□■□□■□ □■□□■□□■□□ ■□□■□□■□□■")
		);
	}

	#[test]
	fn small_containers_show_whole_with_bare_aligned_indices() {
		let counts: Vec<Value> = (0..11).map(|i| json!([[i, "vt"], 98])).collect();
		let rows = rows(&Value::Array(counts), 0);
		assert_eq!(rows[0], (r#" 0: [[0, "vt"], 98]"#.to_owned(), false, false));
		assert_eq!(rows[10].0, r#"10: [[10, "vt"], 98]"#);
		assert_eq!(
			self::rows(&json!({"args": {"stream": 0, "line count": 70, "empty": []}}), 0)[0].0,
			r#"args: {stream: 0, "line count": 70, empty: []}"#
		);
	}

	#[test]
	fn a_one_line_form_stops_descending_once_it_is_too_long() {
		let deep = (0..100).fold(Value::Null, |v, _| json!([v]));
		let mut line = Line::default();
		assert_eq!(line.whole(&deep, INLINE), None);
		assert_eq!(line.len, INLINE + 1);
	}

	#[test]
	fn a_container_past_the_inline_budget_folds_to_a_preview() {
		let fits = "x".repeat(INLINE - 4);
		let rows = rows(&json!([[fits], [format!("{fits}x")]]), 0);
		assert_eq!(rows[0], (format!(r#"0: ["{fits}"]"#), false, false));
		assert_eq!(rows[1], (format!(r#"1: (1) ["{}…"]"#, &fits[..PREVIEW_STRING]), true, false));
		let span = json!({"name": "highlight_batch", "args": {"stream": 0, "start": 0, "lines": 70}, "ts": 62.5});
		assert_eq!(
			self::rows(&json!({"span": span}), 0)[0].0,
			r#"span: {name: "highlight_batch", args: {…}, ts: 62.5}"#
		);
	}

	#[test]
	fn open_levels_expand_containers_and_ids_are_pointers() {
		let wide = "y".repeat(INLINE);
		let value = json!({"a/b": {"c": {"d": wide, "e": wide}, "f": wide}});
		assert!(!rows(&value, 0)[0].2);
		let items = items(&value, 1);
		assert_eq!(items[0]["id"], "/a~1b");
		assert_eq!(items[0]["open"], true);
		let c = &items[0]["children"][0];
		assert_eq!((c["id"].as_str(), c["open"].as_bool()), (Some("/a~1b/c"), Some(false)));
	}

	#[test]
	fn multi_line_strings_fold_into_their_lines() {
		let rows = rows(&json!({"log": "one\ntwo\nthree"}), 0);
		assert_eq!(rows[0], (r#"log: "one…" 3 lines"#.to_owned(), true, false));
		let items = items(&json!("a\nb"), 0);
		let lines: Vec<_> = items[0]["children"]
			.as_array()
			.expect("lines")
			.iter()
			.map(|l| l["label"][0]["t"].as_str().unwrap_or(""))
			.collect();
		assert_eq!(lines, ["a", "b"]);
	}

	#[test]
	fn scalars_and_empty_roots_are_one_row() {
		assert_eq!(rows(&json!(3), 0), [("3".to_owned(), false, false)]);
		assert_eq!(rows(&json!([]), 0), [("[]".to_owned(), false, false)]);
		assert_eq!(rows(&json!({}), 0), [("{}".to_owned(), false, false)]);
	}

	#[test]
	fn the_item_budget_folds_the_rest_into_more() {
		let big: serde_json::Map<String, Value> = (0..ITEMS + 5)
			.map(|i| (format!("k{i}"), json!(i)))
			.collect();
		let rows = rows(&Value::Object(big), 0);
		assert_eq!(rows.len(), ITEMS + 1);
		assert_eq!(rows[ITEMS].0, "… 5 more");
	}

	#[test]
	fn the_item_budget_cuts_ranges_with_unique_ids() {
		let big: Value = (0..ITEMS * 2)
			.map(|i| json!([i, "x".repeat(INLINE)]))
			.collect();
		let (mut ids, mut built, mut cuts) = (std::collections::BTreeSet::new(), 0, 0);
		walk(&items(&big, 0), &mut |item| {
			let id = item["id"].as_str().expect("id").to_owned();
			assert!(ids.insert(id.clone()), "duplicate id {id}");
			if label(item).starts_with("… ") {
				cuts += 1;
			} else {
				built += 1;
			}
		});
		assert_eq!(built, ITEMS);
		assert!(cuts > 0);
	}
}
