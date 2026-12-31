//! TSP wire nodes (`{"k", "p", "c"}`) as `serde_json::Value`s: the
//! vocabulary lenses build their native views from. Every builder returns a
//! [`Node`]; [`NodeExt`] adds props any node takes (`key`, `tone`, `role`).

use std::{
	fmt::Write as _,
	path::{Component, Path, PathBuf},
};

use serde_json::{Map, Value, json};
use stencil_os::path::PathStyle;

/// A TSP wire node.
pub type Node = Value;
/// A styled text span: `{"t", "s", "href"?}`.
pub type Span = Value;

/// Largest number of rows/items/lines a view shows; the rest is summarized
/// by [`overflow`].
pub const MAX_ROWS: usize = 5000;

/// A node of `kind` with `props` (dropped when empty) and `children`.
fn node(kind: &str, props: Map<String, Value>, children: Vec<Node>) -> Node {
	let mut out = Map::new();
	out.insert("k".into(), kind.into());
	if !props.is_empty() {
		out.insert("p".into(), Value::Object(props));
	}
	if !children.is_empty() {
		out.insert("c".into(), Value::Array(children));
	}
	Value::Object(out)
}

/// Props from `(name, value)` pairs, `null` values dropped.
fn props<const N: usize>(pairs: [(&str, Value); N]) -> Map<String, Value> {
	pairs
		.into_iter()
		.filter(|(_, v)| !v.is_null())
		.map(|(k, v)| (k.to_owned(), v))
		.collect()
}

/// A command's uppercase heading in sentence case, changing only ASCII.
pub(crate) fn sentence_case(heading: &str) -> String {
	let mut label = heading.to_ascii_lowercase();
	if let Some(first) = label.get_mut(..1) {
		first.make_ascii_uppercase();
	}
	label
}

/// A span of `t` styled with the tokens `s` (`""` for plain).
pub fn span(t: impl Into<String>, s: &str) -> Span {
	let mut out = Map::new();
	out.insert("t".into(), Value::String(t.into()));
	if !s.is_empty() {
		out.insert("s".into(), s.into());
	}
	Value::Object(out)
}

/// A span of `t` linking to `href`.
pub fn link(t: impl Into<String>, href: impl Into<String>, s: &str) -> Span {
	let mut out = span(t, s);
	out["href"] = Value::String(href.into());
	out
}

/// Path `p` as a `path` span linking to it ([`href`]; unlinked without one).
pub fn path(p: impl Into<String>, cwd: Option<&Path>) -> Span {
	let p = p.into();
	match href(&p, cwd, None, None) {
		Some(href) => link(p, href, "path"),
		None => span(p, "path"),
	}
}

/// The link of path `p`, with a `#L12C4` fragment when `line` is given: its
/// absolute `file://` URL (a relative path resolved against `cwd`), or for a
/// home path (`~`, `~/notes`) the path as written, percent-encoded, for the
/// pane's host to expand (a window runs the lenses of other machines' panes
/// too, whose home it doesn't know). `None` for `~user` paths and relative
/// paths without a `cwd`.
fn href(p: &str, cwd: Option<&Path>, line: Option<u32>, col: Option<u32>) -> Option<String> {
	let mut url = match p.strip_prefix('~') {
		Some("") => "~".to_owned(),
		Some(rest) if rest.starts_with('/') => {
			let mut url = stencil_os::path::file_url_of(rest.as_bytes(), PathStyle::Unix)?;
			url.replace_range(.."file://".len(), "~");
			url
		},
		Some(_) => return None,
		None => stencil_os::path::file_url(&absolute(p, cwd)?)?,
	};
	if let Some(line) = line {
		let _ = write!(url, "#L{line}");
		if let Some(col) = col {
			let _ = write!(url, "C{col}");
		}
	}
	Some(url)
}

/// `p` made absolute against `cwd`, `.` components dropped; `None` for an
/// empty path and relative paths without a `cwd`.
fn absolute(p: &str, cwd: Option<&Path>) -> Option<PathBuf> {
	if p.is_empty() {
		return None;
	}
	let path = Path::new(p);
	let joined = if path.is_absolute() {
		path.to_path_buf()
	} else {
		cwd?.join(path)
	};
	Some(
		joined
			.components()
			.filter(|c| *c != Component::CurDir)
			.collect(),
	)
}

/// A `text` node of `spans`.
pub fn text(spans: Vec<Span>) -> Node {
	node("text", props([("spans", Value::Array(spans))]), Vec::new())
}

/// Spacing between the children of [`col`] and [`row`] unless a `gap` prop
/// overrides it (`none|xs|sm|md|lg`; numbers aren't tokens and read as `none`).
const GAP: &str = "sm";

/// A vertical stack of parts [`GAP`] apart; lines of one text stream go in
/// [`lines`] instead.
pub fn col(c: Vec<Node>) -> Node {
	node("col", props([("gap", GAP.into())]), c)
}

/// Consecutive lines of one text stream (a log, stderr lines, notes) stacked
/// with no space between them, so they read as one passage inside a [`col`].
pub fn lines(c: Vec<Node>) -> Node {
	node("col", props([("gap", "none".into())]), c)
}

/// A horizontal row, children [`GAP`] apart.
pub fn row(c: Vec<Node>) -> Node {
	node("row", props([("gap", GAP.into())]), c)
}

/// A card headed by `head` over `c`.
pub fn card(head: Vec<Span>, c: Vec<Node>) -> Node {
	node("card", props([("head", Value::Array(head))]), c)
}

/// A lighter disclosure group headed by `head`.
pub fn section(head: Vec<Span>, c: Vec<Node>) -> Node {
	node("section", props([("head", Value::Array(head))]), c)
}

/// A divider, labeled when `label` isn't empty.
pub fn rule(label: Vec<Span>) -> Node {
	let label = if label.is_empty() {
		Value::Null
	} else {
		Value::Array(label)
	};
	node("rule", props([("label", label)]), Vec::new())
}

/// A named-icon node.
pub fn icon(name: &str) -> Node {
	node("icon", props([("name", name.into())]), Vec::new())
}

/// A file's row as omp's tool output draws one (acpchat's `file_row`).
///
/// A `file` icon (the link's own file icon replaces it once the host finds
/// the file), [`path`] `p` on one line, cut in the middle when it runs long,
/// then `chip`.
pub fn file_row(p: &str, cwd: Option<&Path>, chip: Node) -> Node {
	let path = text(vec![path(p, cwd)])
		.prop("lines", 1)
		.prop("truncate", "middle")
		.prop("shrink", 1)
		.prop("title", p);
	row(vec![icon("file"), path, chip]).prop("align", "center")
}

/// A pill chip of `t` in `tone`.
pub fn badge(t: impl Into<String>, tone: &str) -> Node {
	node("badge", props([("text", Value::String(t.into())), ("tone", tone.into())]), Vec::new())
}

/// A push button labeled `text`.
///
/// It sends `{"ev":"action","act":"click"}` unless `actions.click` names
/// another act. Set `icon`, `keys`, `variant`
/// (`default`|`primary`|`quiet`|`danger`), `size` (`md`|`sm`), `on`,
/// `disabled` and `busy` with [`NodeExt::prop`].
pub fn button(text: impl Into<String>) -> Node {
	node("button", props([("text", Value::String(text.into()))]), Vec::new())
}

/// One tile of [`stats`].
#[derive(Clone, Debug, Default)]
pub struct Stat {
	/// What is counted.
	pub label: Vec<Span>,
	/// The figure, drawn large.
	pub value: Vec<Span>,
	/// A line under it (none when empty).
	pub sub:   Vec<Span>,
	/// The value's tone (none when empty).
	pub tone:  String,
	/// Tooltip (none when empty).
	pub title: String,
}

/// A well of stat tiles side by side.
pub fn stats(items: Vec<Stat>) -> Node {
	let items = items
		.into_iter()
		.map(|s| {
			let nonempty = |v: Value| {
				if v.as_str() == Some("") {
					Value::Null
				} else {
					v
				}
			};
			let sub = if s.sub.is_empty() {
				Value::Null
			} else {
				Value::Array(s.sub)
			};
			Value::Object(props([
				("label", Value::Array(s.label)),
				("value", Value::Array(s.value)),
				("sub", sub),
				("tone", nonempty(s.tone.into())),
				("title", nonempty(s.title.into())),
			]))
		})
		.collect();
	node("stats", props([("items", Value::Array(items))]), Vec::new())
}

/// An aligned key/value list.
pub fn kv(items: Vec<(Vec<Span>, Vec<Span>)>) -> Node {
	let items = items
		.into_iter()
		.map(|(k, v)| json!({ "k": k, "v": v }))
		.collect();
	node("kv", props([("items", Value::Array(items))]), Vec::new())
}

/// How a table column aligns its cells.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Align {
	/// Left (in left-to-right text).
	#[default]
	Start,
	/// Centered.
	Center,
	/// Right: numbers.
	End,
}

impl Align {
	/// The wire value.
	const fn as_str(self) -> &'static str {
		match self {
			Self::Start => "start",
			Self::Center => "center",
			Self::End => "end",
		}
	}
}

/// Where a cell that doesn't fit is cut.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Truncate {
	/// Keep the start: `abcd…`.
	#[default]
	End,
	/// Keep the end: `…wxyz`.
	Start,
	/// Keep both ends: `ab…yz` (paths drop directories first).
	Middle,
}

impl Truncate {
	/// The wire value.
	const fn as_str(self) -> &'static str {
		match self {
			Self::End => "end",
			Self::Start => "start",
			Self::Middle => "middle",
		}
	}
}

/// A table column.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Col {
	/// Id cells are keyed by.
	pub id:       &'static str,
	/// Header text.
	pub head:     String,
	/// Cell alignment.
	pub align:    Align,
	/// Columns with the lowest priority hide first when narrow.
	pub priority: i32,
	/// Share of spare width this column takes.
	pub grow:     f32,
	/// Where cells that don't fit are cut.
	pub truncate: Truncate,
	/// Cells in the mono face (code in a sans surface).
	pub mono:     bool,
}

impl Col {
	/// Column `id` headed `head`: start-aligned, priority 0, no grow, cut at
	/// the end.
	pub fn new(id: &'static str, head: impl Into<String>) -> Self {
		Self { id, head: head.into(), ..Self::default() }
	}
}

/// A table cell: spans (any `Vec<Span>` converts), a thin bar
/// ([`meter_cell`], [`meter_parts_cell`]), text after a mark
/// ([`text_cell`]), a pill ([`badge_cell`]), a small button
/// ([`button_cell`]) or a sparkline ([`spark_cell`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell(Value);

impl From<Vec<Span>> for Cell {
	fn from(spans: Vec<Span>) -> Self {
		Self(Value::Array(spans))
	}
}

/// The keys of the cell objects whose fields sit one level down.
const CELL_SHAPES: [&str; 4] = ["meter", "badge", "button", "spark"];

impl Cell {
	/// The object this cell's fields go in: a meter's, badge's, button's or
	/// spark's inner object, a text cell itself; `None` for span cells.
	fn fields(&mut self) -> Option<&mut Map<String, Value>> {
		let o = self.0.as_object_mut()?;
		match CELL_SHAPES.iter().find(|k| o.contains_key(**k)) {
			Some(k) => o.get_mut(*k)?.as_object_mut(),
			None => Some(o),
		}
	}

	/// Sets field `k` of a cell with fields ([`Cell::fields`]); span cells
	/// stay as they are.
	fn with(mut self, k: &str, v: impl Into<Value>) -> Self {
		if let Some(f) = self.fields() {
			f.insert(k.into(), v.into());
		}
		self
	}

	/// The tone of this cell's meter fill, badge, sparkline or text cell's
	/// icon (no effect on span cells).
	#[must_use]
	pub fn tone(self, t: &str) -> Self {
		self.with("tone", t)
	}

	/// This cell's tooltip (no effect on span cells).
	#[must_use]
	pub fn title(self, t: impl Into<String>) -> Self {
		self.with("title", t.into())
	}

	/// A named icon before a text cell's text, or a button cell's label.
	#[must_use]
	pub fn icon(self, name: &str) -> Self {
		self.with("icon", name)
	}

	/// A status dot in tone `t` before a text cell's text (wins over its
	/// icon).
	#[must_use]
	pub fn dot(self, t: &str) -> Self {
		self.with("dot", t)
	}

	/// A button cell's variant: `default`, `primary`, `quiet` or `danger`.
	#[must_use]
	pub fn variant(self, v: &str) -> Self {
		self.with("variant", v)
	}

	/// Keycaps drawn after a button cell's label.
	#[must_use]
	pub fn keys(self, keys: &[&str]) -> Self {
		self.with("keys", keys.to_vec())
	}

	/// The domain a spark cell's values are drawn over (default 0 to the
	/// largest value).
	#[must_use]
	pub fn range(mut self, min: Option<f64>, max: Option<f64>) -> Self {
		for (k, v) in [("min", min), ("max", max)] {
			if let Some(v) = v {
				self = self.with(k, v);
			}
		}
		self
	}

	/// A dimmed, inert button cell; a non-empty `reason` is its tooltip.
	#[must_use]
	pub fn disabled(self, reason: &str) -> Self {
		if reason.is_empty() {
			self.with("disabled", true)
		} else {
			self.with("disabled", reason)
		}
	}
}

/// A text cell: `text` after an optional status dot or icon ([`Cell::dot`],
/// [`Cell::icon`], [`Cell::tone`]).
pub fn text_cell(text: Vec<Span>) -> Cell {
	Cell(json!({ "text": text }))
}

/// A badge cell: the `badge` look, in tone `tone` (`""` for none).
pub fn badge_cell(text: impl Into<String>, tone: &str) -> Cell {
	let mut b = props([("text", Value::String(text.into()))]);
	if !tone.is_empty() {
		b.insert("tone".into(), tone.into());
	}
	Cell(json!({ "badge": b }))
}

/// A button cell labeled `text`: a click sends `act` for its row, without
/// selecting it ([`Cell::variant`], [`Cell::icon`], [`Cell::keys`],
/// [`Cell::disabled`]).
pub fn button_cell(text: impl Into<String>, act: &str) -> Cell {
	Cell(json!({ "button": { "text": text.into(), "act": act } }))
}

/// A sparkline cell of `values`, from 0 to the largest ([`Cell::tone`]).
pub fn spark_cell(values: &[f64]) -> Cell {
	Cell(json!({ "spark": { "values": values } }))
}

/// A table row with an id the program's events name ([`table_rows`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
	/// Row id (`item` of its `select`, `activate` and `action` events).
	pub id:       String,
	/// Its cells, one per column in order.
	pub cells:    Vec<Cell>,
	/// Dimmed and inert: `Some("")`, or `Some(reason)` shown as its tooltip.
	pub disabled: Option<String>,
	/// Right-click actions (each an `action` event naming the row).
	pub menu:     Vec<String>,
	/// Its tooltip.
	pub title:    Option<String>,
}

impl Row {
	/// Row `id` of `cells`.
	pub fn new<C: Into<Cell>>(id: impl Into<String>, cells: Vec<C>) -> Self {
		Self { id: id.into(), cells: cells.into_iter().map(Into::into).collect(), ..Self::default() }
	}
}

/// A meter cell at `value` (0–1, clamped), tinted `warn`/`bad` at or above
/// `thresholds` `(warn, bad)`.
pub fn meter_cell(value: f64, thresholds: Option<(f64, f64)>) -> Cell {
	let mut m = props([("value", json!(value.clamp(0.0, 1.0)))]);
	if let Some((warn, bad)) = thresholds {
		m.insert("thresholds".into(), json!({ "warn": warn, "bad": bad }));
	}
	Cell(json!({ "meter": m }))
}

/// A meter cell stacking `parts` `(value 0–1, omp theme token)` from the
/// left (they are clamped to sum to at most 1).
pub fn meter_parts_cell(parts: &[(f64, &str)]) -> Cell {
	let parts: Vec<Value> = parts
		.iter()
		.map(|&(value, token)| json!({ "value": value.clamp(0.0, 1.0), "token": token }))
		.collect();
	Cell(json!({ "meter": { "parts": parts } }))
}

/// A table; `rows[i][j]` is the cell of `cols[j]` in row `i` (rows get ids
/// `r<i>`).
pub fn table<C: Into<Cell>>(cols: Vec<Col>, rows: Vec<Vec<C>>) -> Node {
	let rows = rows
		.into_iter()
		.enumerate()
		.map(|(i, cells)| Row::new(format!("r{i}"), cells))
		.collect();
	table_rows(cols, rows)
}

/// A table of `rows` with their own ids and row fields; `rows[i].cells[j]`
/// is the cell of `cols[j]`. Set `selectable`, `selected` and `empty` with
/// [`NodeExt::prop`].
pub fn table_rows(cols: Vec<Col>, rows: Vec<Row>) -> Node {
	let rows = rows
		.into_iter()
		.map(|row| {
			let cells: Map<String, Value> = cols
				.iter()
				.zip(row.cells)
				.map(|(c, cell)| (c.id.to_owned(), cell.0))
				.collect();
			let mut out = props([("id", Value::String(row.id)), ("cells", Value::Object(cells))]);
			match row.disabled {
				Some(reason) if reason.is_empty() => {
					out.insert("disabled".into(), true.into());
				},
				Some(reason) => {
					out.insert("disabled".into(), reason.into());
				},
				None => {},
			}
			if !row.menu.is_empty() {
				out.insert("menu".into(), row.menu.into());
			}
			if let Some(title) = row.title {
				out.insert("title".into(), title.into());
			}
			Value::Object(out)
		})
		.collect();
	let cols = cols
		.iter()
		.map(|c| {
			let mut col = json!({
				"id": c.id,
				"head": c.head,
				"align": c.align.as_str(),
				"truncate": c.truncate.as_str(),
				"priority": c.priority,
				"grow": c.grow,
			});
			if c.mono {
				col["mono"] = true.into();
			}
			col
		})
		.collect();
	node("table", props([("cols", Value::Array(cols)), ("rows", Value::Array(rows))]), Vec::new())
}

/// A node of a disclosure tree.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TreeNode {
	/// Its label.
	pub label:    Vec<Span>,
	/// Named icon.
	pub icon:     Option<String>,
	/// Whether its children show.
	pub open:     bool,
	/// Its children.
	pub children: Vec<Self>,
}

/// A disclosure tree (node ids `t<i>`, unique within the tree).
pub fn tree(nodes: Vec<TreeNode>) -> Node {
	/// `n` as a wire tree node, numbering ids from `next`.
	fn wire(n: TreeNode, next: &mut usize) -> Value {
		let mut out = Map::new();
		out.insert("id".into(), Value::String(format!("t{next}")));
		*next += 1;
		out.insert("label".into(), Value::Array(n.label));
		if let Some(icon) = n.icon {
			out.insert("icon".into(), Value::String(icon));
		}
		if !n.children.is_empty() {
			out.insert("open".into(), Value::Bool(n.open));
			let children = n.children.into_iter().map(|c| wire(c, next)).collect();
			out.insert("children".into(), Value::Array(children));
		}
		Value::Object(out)
	}
	let mut next = 0;
	let nodes = nodes.into_iter().map(|n| wire(n, &mut next)).collect();
	node("tree", props([("nodes", Value::Array(nodes))]), Vec::new())
}

/// A row of a list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Item {
	/// Main text.
	pub label:  Vec<Span>,
	/// Secondary text after the label.
	pub detail: Vec<Span>,
	/// Right-aligned value.
	pub value:  Vec<Span>,
	/// Named icon.
	pub icon:   Option<String>,
	/// Tone of the row.
	pub tone:   Option<&'static str>,
}

/// A list of `item` nodes.
pub fn list(items: Vec<Item>) -> Node {
	let spans = |s: Vec<Span>| {
		if s.is_empty() {
			Value::Null
		} else {
			Value::Array(s)
		}
	};
	let items = items
		.into_iter()
		.map(|i| {
			let p = props([
				("label", Value::Array(i.label)),
				("detail", spans(i.detail)),
				("value", spans(i.value)),
				("icon", i.icon.map_or(Value::Null, Value::String)),
				("tone", i.tone.map_or(Value::Null, Value::from)),
			]);
			node("item", p, Vec::new())
		})
		.collect();
	node("list", Map::new(), items)
}

/// Highlighted code; line numbers show from `start` when given.
pub fn code(text: impl Into<String>, lang: Option<&str>, start: Option<u32>) -> Node {
	let p = props([
		("text", Value::String(text.into())),
		("lang", lang.map_or(Value::Null, Value::from)),
		("start", start.map_or(Value::Null, Value::from)),
		(
			"numbers",
			if start.is_some() {
				Value::Bool(true)
			} else {
				Value::Null
			},
		),
	]);
	node("code", p, Vec::new())
}

/// A native diff of unified diff `text`; `path` picks the grammar.
pub fn diff(text: impl Into<String>, path: Option<&str>) -> Node {
	let p = props([
		("text", Value::String(text.into())),
		("path", path.map_or(Value::Null, Value::from)),
	]);
	node("diff", p, Vec::new())
}

/// Markdown.
pub fn md(text: impl Into<String>) -> Node {
	node("md", props([("text", Value::String(text.into()))]), Vec::new())
}

/// A meter at `value` (0–1, clamped) labeled `label`.
pub fn meter(value: f64, label: Vec<Span>) -> Node {
	node(
		"meter",
		props([("value", json!(value.clamp(0.0, 1.0))), ("label", Value::Array(label))]),
		Vec::new(),
	)
}

/// A progress bar at `value` (0–1), indeterminate when `None`.
pub fn progress(value: Option<f64>, label: Vec<Span>) -> Node {
	let value = value.map_or(Value::Null, |v| json!(v.clamp(0.0, 1.0)));
	let mut p = props([("label", Value::Array(label))]);
	p.insert("value".into(), value);
	node("progress", p, Vec::new())
}

/// A chart of `kind` over labeled values.
fn chart(kind: &str, series: Vec<(String, f64)>) -> Node {
	let series = series
		.into_iter()
		.map(|(label, value)| json!({ "value": value, "label": label }))
		.collect();
	node("chart", props([("kind", kind.into()), ("series", Value::Array(series))]), Vec::new())
}

/// A bar chart.
pub fn bars(series: Vec<(String, f64)>) -> Node {
	chart("bars", series)
}

/// A sparkline.
pub fn spark(series: Vec<(String, f64)>) -> Node {
	chart("spark", series)
}

/// A mini terminal showing ANSI `text`.
pub fn ansi(text: impl Into<String>) -> Node {
	node("ansi", props([("text", Value::String(text.into()))]), Vec::new())
}

/// How severe a diagnostic is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Severity {
	/// Fails the build.
	#[default]
	Error,
	/// Worth a look.
	Warning,
	/// Extra information.
	Note,
	/// A suggested fix.
	Help,
}

impl Severity {
	/// The tone it shows in.
	#[must_use]
	pub const fn tone(self) -> &'static str {
		match self {
			Self::Error => "error",
			Self::Warning => "warning",
			Self::Note => "info",
			Self::Help => "muted",
		}
	}

	/// The word compilers print for it.
	#[must_use]
	pub const fn label(self) -> &'static str {
		match self {
			Self::Error => "error",
			Self::Warning => "warning",
			Self::Note => "note",
			Self::Help => "help",
		}
	}
}

/// A compiler/linter diagnostic card: severity tone, code badge, message,
/// location link, snippet with marked lines, notes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Diag {
	/// How severe it is.
	pub severity:    Severity,
	/// Lint or error code (`E0308`, `no-unused-vars`).
	pub code:        Option<String>,
	/// The message.
	pub message:     String,
	/// File it points at, as printed.
	pub path:        Option<String>,
	/// 1-based line.
	pub line:        Option<u32>,
	/// 1-based column.
	pub col:         Option<u32>,
	/// Source excerpt and the line number of its first line.
	pub snippet:     Option<(u32, String)>,
	/// Notes and help lines under it.
	pub notes:       Vec<String>,
	/// Suggested edits (`help:` blocks with replacement source): message, first
	/// line, code.
	pub suggestions: Vec<(String, u32, String)>,
}

/// The highlighter token of a file name: its extension, else the whole
/// name (`Makefile`), lowercased.
#[must_use]
pub fn lang_of(name: &str) -> String {
	let base = name.rsplit('/').next().unwrap_or(name);
	base
		.rsplit_once('.')
		.map_or(base, |(_, ext)| ext)
		.to_ascii_lowercase()
}

/// Diagnostic `d` as a card toned by severity, keyed
/// `path:line:col:code`; its location links to the file (relative paths
/// resolved against `cwd`).
pub fn diagnostic(d: &Diag, cwd: Option<&Path>) -> Node {
	diagnostic_card(d, cwd, false)
}

/// [`diagnostic`] for a card under a section headed by its file: the
/// location shows only `:line:col` (still linking to the file).
pub fn file_diagnostic(d: &Diag, cwd: Option<&Path>) -> Node {
	diagnostic_card(d, cwd, true)
}

fn diagnostic_card(d: &Diag, cwd: Option<&Path>, grouped: bool) -> Node {
	let tone = d.severity.tone();
	let label = match d.severity {
		Severity::Error => stencil_i18n::tr!("build.error"),
		Severity::Warning => stencil_i18n::tr!("build.warning"),
		Severity::Note => stencil_i18n::tr!("build.note"),
		Severity::Help => stencil_i18n::tr!("build.help"),
	};
	let mut head = vec![span(label, &format!("strong {tone}"))];
	if let Some(code) = &d.code {
		head.push(span(" ", ""));
		head.push(span(code.clone(), "code"));
	}
	head.push(span(" ", ""));
	head.push(span(d.message.clone(), "strong"));
	let mut body = Vec::new();
	if let Some(p) = &d.path {
		let place = diagnostic_position(d);
		let url = href(p, cwd, d.line, d.col);
		// Under its file's section the location joins the head, its own
		// quiet span after the message (`--t3`), never a line of its own.
		let spans = match (grouped, url) {
			(true, _) if place.is_empty() => Vec::new(),
			(true, Some(url)) => {
				head.push(span("  ", ""));
				head.push(link(place, url, "muted loc"));
				Vec::new()
			},
			(true, None) => {
				head.push(span("  ", ""));
				head.push(span(place, "muted loc"));
				Vec::new()
			},
			(false, Some(url)) => vec![link(p.clone(), url, "path"), span(place, "muted")],
			(false, None) => vec![span(p.clone(), "path"), span(place, "muted")],
		};
		if !spans.is_empty() {
			body.push(text(spans));
		}
	}
	body.extend(diagnostic_details(d));
	card(head, body).tone(tone).key(diagnostic_key(d))
}

/// An issue row with a separate source link and locally collapsible compiler
/// detail.
pub fn inline_diagnostic(d: &Diag, cwd: Option<&Path>, open: bool) -> Node {
	let mut head = vec![span(d.message.clone(), "strong")];
	if let Some(code) = &d.code {
		head.push(span(format!("  {code}"), "muted"));
	}
	let body = diagnostic_details(d);
	let collapsible = !body.is_empty();
	let icon = match d.severity {
		Severity::Error => "error",
		Severity::Warning => "warning",
		Severity::Note | Severity::Help => "info",
	};
	let mut issue = card(head, body)
		.role("lens.build.issue")
		.tone(d.severity.tone())
		.prop("icon", icon)
		.key(format!("{}:{}", diagnostic_key(d), d.message));
	if let Some(path) = &d.path {
		let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
		let label = format!("{name}{}", diagnostic_position(d));
		let location = match href(path, cwd, d.line, d.col) {
			Some(url) => link(label, url, "loc"),
			None => span(label, "loc"),
		};
		issue = issue.prop("meta", json!([location]));
	}
	if collapsible {
		issue = issue.collapsed(!open);
	}
	issue
}

fn diagnostic_position(d: &Diag) -> String {
	match (d.line, d.col) {
		(Some(l), Some(c)) => format!(":{l}:{c}"),
		(Some(l), None) => format!(":{l}"),
		_ => String::new(),
	}
}

fn diagnostic_details(d: &Diag) -> Vec<Node> {
	let mut body = Vec::new();
	let lang = d.path.as_deref().map(lang_of);
	let lang = lang.as_deref();
	let tone = d.severity.tone();
	if let Some((start, snippet)) = &d.snippet {
		let mark = d.line.unwrap_or(*start);
		body.push(
			code(snippet.clone(), lang, Some(*start))
				.prop("marks", json!([{ "line": mark, "tone": tone }])),
		);
	}
	body.extend(d.notes.iter().map(|n| text(vec![span(n.clone(), "muted")])));
	for (message, start, suggestion) in &d.suggestions {
		body.push(text(vec![span(message.clone(), "muted")]));
		body.push(code(suggestion.clone(), lang, Some(*start)));
	}
	body
}

fn diagnostic_key(d: &Diag) -> String {
	format!(
		"{}:{}:{}:{}",
		d.path.as_deref().unwrap_or_default(),
		d.line.map_or_default(|l| l.to_string()),
		d.col.map_or_default(|c| c.to_string()),
		d.code.as_deref().unwrap_or_default(),
	)
}

/// Pass/fail/skip meter with counts and duration.
pub fn test_summary(passed: u32, failed: u32, skipped: u32, took: Option<&str>) -> Node {
	let total = f64::from(passed) + f64::from(failed) + f64::from(skipped);
	let parts: Vec<Value> = [
		(passed, "toolDiffAdded", stencil_i18n::tr!("build.passed_label")),
		(failed, "toolDiffRemoved", stencil_i18n::tr!("build.failed_label")),
		(skipped, "toolDiffContext", stencil_i18n::tr!("build.skipped_label")),
	]
	.into_iter()
	.filter(|(n, ..)| *n > 0)
	.map(
		|(n, token, label)| json!({ "value": f64::from(n) / total, "token": token, "label": label }),
	)
	.collect();
	let bar = if parts.is_empty() {
		meter(0.0, Vec::new())
	} else {
		node("meter", props([("parts", Value::Array(parts))]), Vec::new())
	};
	let mut counts = vec![span(stencil_i18n::tr!("build.passed", passed = passed), "success")];
	if failed > 0 {
		counts.push(span(" · ", "muted"));
		counts.push(span(stencil_i18n::tr!("build.failed", failed = failed), "error strong"));
	}
	if skipped > 0 {
		counts.push(span(" · ", "muted"));
		counts.push(span(stencil_i18n::tr!("build.skipped", skipped = skipped), "muted"));
	}
	if let Some(took) = took {
		counts.push(span(" · ", "muted"));
		counts.push(span(took, "muted"));
	}
	let tone = if failed > 0 { "error" } else { "success" };
	row(vec![bar, text(counts)]).tone(tone)
}

/// A generic HTML-subset element `tag` (`div`, `form`, `label`, `button`, …)
/// over `c`; set `class`, `text` and `attrs` with [`NodeExt::prop`].
pub fn el(tag: &str, c: Vec<Node>) -> Node {
	node("el", props([("tag", tag.into())]), c)
}

/// A pointer-only checkbox control named `name` (its value reads as a bool,
/// or `"on"` among same-named boxes in a form's `values`).
pub fn checkbox(name: &str, checked: bool) -> Node {
	node(
		"el",
		props([
			("tag", "input".into()),
			("type", "checkbox".into()),
			("name", name.into()),
			("checked", checked.into()),
		]),
		Vec::new(),
	)
}

/// A pointer-only radio control of group `name` carrying `value`.
pub fn radio(name: &str, value: &str, checked: bool) -> Node {
	node(
		"el",
		props([
			("tag", "input".into()),
			("type", "radio".into()),
			("name", name.into()),
			("value", value.into()),
			("checked", checked.into()),
		]),
		Vec::new(),
	)
}

/// Muted "… N more (Raw shows everything)" line.
pub fn overflow(hidden: usize) -> Node {
	text(vec![span(stencil_i18n::tr!("build.more_raw_shows_everything", hidden = hidden), "muted")])
}

/// Extension trait for extra props on any node.
pub trait NodeExt {
	/// Sets prop `k` to `v`.
	fn prop(self, k: &str, v: impl Into<Value>) -> Node;
	/// Sets the identity key that keeps local state (collapse) across
	/// updates.
	fn key(self, k: impl Into<String>) -> Node;
	/// Sets the tone.
	fn tone(self, t: &str) -> Node;
	/// Sets the role (`lens.git.log`).
	fn role(self, r: &str) -> Node;
	/// Makes the node collapsible, collapsed or open.
	fn collapsed(self, c: bool) -> Node;
}

impl NodeExt for Node {
	fn prop(mut self, k: &str, v: impl Into<Self>) -> Node {
		if let Self::Object(o) = &mut self
			&& let Self::Object(p) = o.entry("p").or_insert_with(|| Self::Object(Map::new()))
		{
			p.insert(k.to_owned(), v.into());
		}
		self
	}

	fn key(self, k: impl Into<String>) -> Node {
		self.prop("key", k.into())
	}

	fn tone(self, t: &str) -> Node {
		self.prop("tone", t)
	}

	fn role(self, r: &str) -> Node {
		self.prop("role", r)
	}

	fn collapsed(self, c: bool) -> Node {
		self.prop("collapsible", true).prop("collapsed", c)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn el_controls_are_input_elements() {
		let r = radio("size", "lg", true);
		assert_eq!(
			r,
			json!({"k": "el", "p": {"tag": "input", "type": "radio", "name": "size",
			"value": "lg", "checked": true}})
		);
		let f = el("form", vec![checkbox("tos", false)]).prop("class", "f");
		assert_eq!(f["p"], json!({"tag": "form", "class": "f"}));
		assert_eq!(f["c"][0]["p"]["type"], "checkbox");
	}

	#[test]
	fn paths_link_to_absolute_file_urls() {
		let cwd = Path::new("/work/my repo");
		assert_eq!(path("./src/a.rs", Some(cwd))["href"], "file:///work/my%20repo/src/a.rs");
		assert_eq!(path("/etc/hosts", None)["href"], "file:///etc/hosts");
		assert!(path("src/a.rs", None).get("href").is_none());
		// Home paths stay as written for the pane's host to expand.
		assert_eq!(path("~/my notes", Some(cwd))["href"], "~/my%20notes");
		assert_eq!(path("~", None)["href"], "~");
		assert!(path("~bob/notes", Some(cwd)).get("href").is_none());
		assert_eq!(path("x", None)["s"], "path");
	}

	#[test]
	fn table_rows_key_cells_by_column_and_number_rows() {
		let t = table(
			vec![Col::new("name", "Name"), Col { align: Align::End, ..Col::new("size", "Size") }],
			vec![vec![vec![span("a", "")], vec![span("1", "num")]], vec![vec![span("b", "")]]],
		);
		let rows = t["p"]["rows"].as_array().unwrap();
		assert_eq!(rows[1]["id"], "r1");
		assert_eq!(rows[0]["cells"]["size"][0]["t"], "1");
		assert!(rows[1]["cells"].get("size").is_none(), "a short row leaves cells out");
		assert_eq!(t["p"]["cols"][1]["align"], "end");
		assert_eq!(t["p"]["cols"][0]["truncate"], "end");
	}

	#[test]
	fn meter_cells_sit_beside_span_cells() {
		let t = table(
			vec![Col::new("name", "Name"), Col::new("use", "Use"), Col::new("mix", "Mix")],
			vec![vec![
				vec![span("a", "")].into(),
				meter_cell(1.4, Some((0.8, 0.9))).tone("info"),
				meter_parts_cell(&[(0.25, "toolDiffAdded"), (0.5, "toolDiffRemoved")]),
			]],
		);
		let cells = &t["p"]["rows"][0]["cells"];
		assert_eq!(cells["name"][0]["t"], "a");
		assert_eq!(
			cells["use"],
			json!({ "meter": { "value": 1.0, "thresholds": { "warn": 0.8, "bad": 0.9 }, "tone": "info" } })
		);
		assert_eq!(
			cells["mix"]["meter"]["parts"][1],
			json!({ "value": 0.5, "token": "toolDiffRemoved" })
		);
		assert!(cells["mix"]["meter"].get("value").is_none(), "parts carry the value");
	}

	#[test]
	fn tree_ids_are_unique_across_depths() {
		let leaf = |t: &str| TreeNode { label: vec![span(t, "")], ..TreeNode::default() };
		let t = tree(vec![
			TreeNode { children: vec![leaf("a"), leaf("b")], open: true, ..leaf("dir") },
			leaf("c"),
		]);
		let nodes = t["p"]["nodes"].as_array().unwrap();
		let ids = [
			&nodes[0]["id"],
			&nodes[0]["children"][0]["id"],
			&nodes[0]["children"][1]["id"],
			&nodes[1]["id"],
		];
		assert_eq!(ids, ["t0", "t1", "t2", "t3"]);
		assert!(nodes[1].get("open").is_none(), "leaves carry no open state");
	}

	#[test]
	fn diagnostics_mark_their_line_and_link_their_location() {
		let d = Diag {
			severity:    Severity::Warning,
			code:        Some("unused_variables".into()),
			message:     "unused variable: `x`".into(),
			path:        Some("src/main.rs".into()),
			line:        Some(3),
			col:         Some(9),
			snippet:     Some((2, "fn main() {\n    let x = 1;\n}".into())),
			notes:       vec!["help: prefix it with an underscore".into()],
			suggestions: Vec::new(),
		};
		let card = diagnostic(&d, Some(Path::new("/p")));
		assert_eq!(card["p"]["tone"], "warning");
		assert_eq!(card["p"]["key"], "src/main.rs:3:9:unused_variables");
		let body = card["c"].as_array().unwrap();
		assert_eq!(body[0]["p"]["spans"][0]["href"], "file:///p/src/main.rs#L3C9");
		assert_eq!(body[0]["p"]["spans"][1]["t"], ":3:9");
		assert_eq!(body[1]["p"]["marks"][0], json!({ "line": 3, "tone": "warning" }));
		assert_eq!(body[1]["p"]["start"], 2);
		assert_eq!(body[2]["p"]["spans"][0]["s"], "muted");

		let bare = diagnostic(&Diag { message: "linker failed".into(), ..Diag::default() }, None);
		assert_eq!(bare["p"]["key"], ":::");
		assert!(bare.get("c").is_none());
	}

	#[test]
	fn test_summary_splits_the_meter_by_outcome() {
		let s = test_summary(6, 2, 0, Some("1.2s"));
		assert_eq!(s["p"]["tone"], "error");
		let parts = s["c"][0]["p"]["parts"].as_array().unwrap();
		assert_eq!(parts.len(), 2, "empty outcomes get no part");
		assert!((parts[0]["value"].as_f64().unwrap() - 0.75).abs() < 1e-9);
		let empty = test_summary(0, 0, 0, None);
		assert_eq!(empty["c"][0]["p"]["value"], 0.0);
		assert_eq!(empty["p"]["tone"], "success");
	}

	#[test]
	fn node_ext_adds_props_to_nodes_without_any() {
		let n = list(Vec::new()).key("k").collapsed(true).role("lens.x");
		assert_eq!(
			n["p"],
			json!({ "key": "k", "collapsible": true, "collapsed": true, "role": "lens.x" })
		);
	}
}
