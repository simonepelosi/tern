//! Document inspection for every driver.
//!
//! The layout dump written next to every shot (same shape as the reference
//! harness's `dom.json`, so `tools/compare` lines elements up by class path),
//! the visible element tree (`tree`), hit tests (`pick`) and selector queries
//! through the document's own CSS engine ([`Document::query_all`]), which also
//! aim the scenario's pointer and accessibility commands (and extensions'
//! own, `stencil-webview`'s `webview`).

use std::{borrow::Cow, fmt::Write as _};

use serde::Serialize;
use serde_json::{Value as Json, json};
use stencil_hash::HashMap;
use stencil_math::{DRect, Vec2};
#[cfg(native)]
use stencil_ui::a11y::{self, accesskit};
use stencil_ui::{
	ComputedStyle, Document, NodeId, NodeKind, ScrollBlock,
	color::{Rgba, Rgba8},
	css::{self, FontFamily, GenericFamily, Keyword, Property, Value},
};

/// Most elements inspected in a tree, or returned by a selector.
const TREE_LIMIT: usize = 4000;
/// Each visible level adds both an array and an object. Leave room for
/// the response envelope and fields under `serde_json`'s 128-level limit.
const TREE_DEPTH: usize = 60;
/// Full paths take quadratic space down a single branch.
const OUTLINE_DEPTH: usize = 1024;
/// Longest text a `tree` element carries (chars).
const TEXT_LIMIT: usize = 200;

/// One element with a class attribute (`dumpDom` in `tools/ref/capture.ts`),
/// or inside a Markdown view ([`elements`]).
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Element {
	/// Class path from `<body>`:
	/// `aside#sidebar>div.nav-group.g-runs>button.nav-row`.
	pub path:             String,
	/// `nth-of-type` path from `<body>`:
	/// `aside:nth-of-type(1)>div:nth-of-type(2)`.
	pub nth:              String,
	/// `getBoundingClientRect` `[x, y, width, height]` in CSS px (2 decimals).
	pub rect:             DRect,
	/// Rendered: not `display: none` / `visibility: hidden`, non-empty box.
	pub visible:          bool,
	/// Computed `font-family`.
	pub font_family:      String,
	/// Computed `font-size`.
	pub font_size:        String,
	/// Computed `font-weight`.
	pub font_weight:      String,
	/// Computed `color`.
	pub color:            String,
	/// Computed `background-color`.
	pub background_color: String,
	/// Computed `opacity`.
	pub opacity:          String,
	/// Computed `transform` (`none` or `matrix(…)` / `matrix3d(…)`).
	pub transform:        String,
}

/// The dump's viewport block.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewportInfo {
	/// Viewport width in CSS px.
	pub width:               f32,
	/// Viewport height in CSS px.
	pub height:              f32,
	/// Device px per CSS px.
	pub device_scale_factor: f32,
}

/// The dump header.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Header<'a> {
	/// Scenario name.
	pub scenario:   &'a str,
	/// Shot name.
	pub shot:       Cow<'a, str>,
	/// What rendered it (the app's binary name).
	pub page:       &'static str,
	/// Viewport.
	pub viewport:   ViewportInfo,
	/// `:root[data-theme]` (light when unset).
	pub theme:      String,
	/// Classes on `<html>`.
	pub html_class: String,
}

impl<'a> Header<'a> {
	/// The header for `doc` as `page` renders it now.
	pub fn new(
		doc: &Document,
		page: &'static str,
		scenario: &'a str,
		shot: impl Into<Cow<'a, str>>,
	) -> Self {
		let root = doc.root();
		let theme = doc
			.attr(root, "data-theme")
			.and_then(|v| v.text())
			.map_or_else(|| "light".to_owned(), |v| v.into_owned());
		let html_class = doc
			.node(root)
			.classes
			.iter()
			.map(|c| c.text().to_string())
			.collect::<Vec<_>>()
			.join(" ");
		Self {
			scenario,
			shot: shot.into(),
			page,
			viewport: ViewportInfo {
				width:               doc.viewport.w,
				height:              doc.viewport.h,
				device_scale_factor: doc.scale,
			},
			theme,
			html_class,
		}
	}
}

/// Whether `c` continues a CSS identifier.
const fn ident_char(c: char) -> bool {
	c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii()
}

/// Rounds to 2 decimals like the harness's `r2`.
fn r2(v: f32) -> f64 {
	(f64::from(v) * 100.0).round() / 100.0
}

/// A number the way Chrome serializes computed values: at most 6
/// significant digits, no trailing zeros.
fn num(v: f32) -> String {
	let v = f64::from(v);
	if v == 0.0 || !v.is_finite() {
		return "0".to_owned();
	}
	let decimals = (5 - v.abs().log10().floor() as i32).max(0) as usize;
	let mut s = format!("{v:.decimals$}");
	if s.contains('.') {
		let len = s.trim_end_matches('0').trim_end_matches('.').len();
		s.truncate(len);
	}
	if s == "-0" { "0".to_owned() } else { s }
}

/// `rgb(r, g, b)` / `rgba(r, g, b, a)`.
fn color(c: Rgba) -> String {
	let Rgba8([r, g, b, _]) = c.to_rgba8();
	if c.a() >= 1.0 {
		format!("rgb({r}, {g}, {b})")
	} else {
		format!("rgba({r}, {g}, {b}, {})", num(c.a()))
	}
}

/// The CSS spelling of a generic family.
const fn generic(g: GenericFamily) -> &'static str {
	match g {
		GenericFamily::Serif => "serif",
		GenericFamily::SansSerif => "sans-serif",
		GenericFamily::Monospace => "monospace",
		GenericFamily::Cursive => "cursive",
		GenericFamily::Fantasy => "fantasy",
		GenericFamily::SystemUi => "system-ui",
		GenericFamily::UiMonospace => "ui-monospace",
		GenericFamily::UiSansSerif => "ui-sans-serif",
		GenericFamily::UiSerif => "ui-serif",
		GenericFamily::UiRounded => "ui-rounded",
	}
}

/// Whether a family name serializes unquoted: Chrome quotes every name that
/// is not a single identifier (`"SF Pro Text"`).
fn is_ident(name: &str) -> bool {
	let mut chars = name.chars();
	let start = match chars.next() {
		Some('-') => chars
			.clone()
			.next()
			.is_some_and(|c| c.is_alphabetic() || c == '_' || c == '-'),
		Some(c) => c.is_alphabetic() || c == '_' || !c.is_ascii(),
		None => false,
	};
	start && chars.all(ident_char)
}

/// Computed `font-family`.
fn font_family(style: &ComputedStyle) -> String {
	let Value::FontFamilies(list) = style.get(Property::FontFamily) else {
		return String::new();
	};
	let names: Vec<String> = list
		.iter()
		.map(|family| match family {
			FontFamily::Named(name) if is_ident(name) => name.to_string(),
			FontFamily::Named(name) => {
				format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
			},
			FontFamily::Generic(g) => generic(*g).to_owned(),
		})
		.collect();
	names.join(", ")
}

/// Computed `font-weight` (the style stage always computes it to a number).
fn font_weight(style: &ComputedStyle) -> String {
	style
		.number(Property::FontWeight)
		.map_or_else(|| "400".to_owned(), num)
}

/// Computed `transform` (Chrome serializes the matrix, origin excluded).
fn transform(style: &ComputedStyle, width: f32, height: f32) -> String {
	let Value::Transforms(list) = style.get(Property::Transform) else {
		return "none".to_owned();
	};
	if list.is_empty() {
		return "none".to_owned();
	}
	let m = css::transform_matrix(list, &style.length_context(0.0), width, height).to_cols_array();
	let flat =
		[2, 3, 6, 7, 8, 9, 11, 14].iter().all(|&i| m[i] == 0.0) && m[10] == 1.0 && m[15] == 1.0;
	let parts: Vec<String> = if flat {
		[0, 1, 4, 5, 12, 13].iter().map(|&i| num(m[i])).collect()
	} else {
		m.iter().map(|&v| num(v)).collect()
	};
	format!("{}({})", if flat { "matrix" } else { "matrix3d" }, parts.join(", "))
}

/// Element children of `node` (no text or generated pseudo-element nodes).
fn element_children(doc: &Document, node: NodeId) -> impl Iterator<Item = NodeId> + '_ {
	doc.children(node).iter().copied().filter(|&c| {
		let n = doc.node(c);
		!n.is_text() && n.pseudo.is_none()
	})
}

/// The element's tag name.
fn tag_name(doc: &Document, node: NodeId) -> &'static str {
	doc.node(node).tag().map_or_default(|t| t.name())
}

/// `id` attribute text, if non-empty.
fn id_of(doc: &Document, node: NodeId) -> Option<String> {
	doc.attr(node, "id")
		.and_then(|v| v.text())
		.filter(|v| !v.is_empty())
		.map(|v| v.into_owned())
}

/// The class path segment: `tag#id.class.class`.
pub fn segment(doc: &Document, node: NodeId) -> String {
	let mut seg = tag_name(doc, node).to_owned();
	if let Some(id) = id_of(doc, node) {
		seg.push('#');
		seg.push_str(&id);
	}
	for class in &doc.node(node).classes {
		seg.push('.');
		seg.push_str(&class.text());
	}
	seg
}

/// The `nth-of-type` segment of `node` among its element siblings.
fn nth_segment(doc: &Document, node: NodeId) -> String {
	let tag = doc.node(node).tag();
	let n = doc.parent(node).map_or(1, |parent| {
		element_children(doc, parent)
			.take_while(|&c| c != node)
			.filter(|&c| doc.node(c).tag() == tag)
			.count()
			+ 1
	});
	format!("{}:nth-of-type({n})", tag_name(doc, node))
}

/// The class path and nth path of `node` from `<body>` (as the harness
/// builds them while walking).
pub fn paths(doc: &Document, node: NodeId) -> (String, String) {
	let body = doc.body();
	let mut chain = vec![node];
	chain.extend(
		doc.ancestors(node)
			.take_while(|&a| a != body && a != doc.root()),
	);
	chain.reverse();
	let class_path = chain
		.iter()
		.map(|&n| segment(doc, n))
		.collect::<Vec<_>>()
		.join(">");
	let nth_path = chain
		.iter()
		.map(|&n| nth_segment(doc, n))
		.collect::<Vec<_>>()
		.join(">");
	(class_path, nth_path)
}

/// Dumps one element. `doc` must be flushed.
fn element(doc: &Document, node: NodeId, path: String, nth: String) -> Element {
	let r = doc.rect_now(node).raw();
	let n = doc.node(node);
	let style = &n.style().computed;
	let shown = !style.is(Property::Display, Keyword::None)
		&& !style.is(Property::Visibility, Keyword::Hidden)
		&& !style.is(Property::Visibility, Keyword::Collapse);
	Element {
		path,
		nth,
		rect: DRect::new(r2(r.x), r2(r.y), r2(r.w), r2(r.h)),
		visible: shown && r.w > 0.0 && r.h > 0.0,
		font_family: font_family(style),
		font_size: format!("{}px", num(style.font_size())),
		font_weight: font_weight(style),
		color: color(style.color(Property::Color)),
		background_color: color(style.color(Property::BackgroundColor)),
		opacity: style
			.number(Property::Opacity)
			.map_or_else(|| "1".to_owned(), num),
		transform: transform(style, n.layout().width, n.layout().height),
	}
}

/// The class of a Markdown view's root (`stencil_markdown_view`'s
/// `<div class="md">`): the prose inside it (headings, paragraphs, list
/// items, code, links, emphasis) is classless markup the dump lists too.
const MARKDOWN_ROOT: &str = "md";

/// Every element with a class under `<body>`, and every element inside a
/// Markdown view ([`MARKDOWN_ROOT`]), in document order.
///
/// The Markdown elements let prose metrics (heading sizes, code chips, link
/// colors, measure) be asserted. Resolve deferred styles in one batch.
pub fn elements(doc: &mut Document) -> Vec<Element> {
	doc.begin_layout_batch();
	doc.render_components();
	doc.resolve_styles(doc.body());
	doc.end_layout_batch();
	let doc = &*doc;
	let mut out = Vec::new();
	// Each element with its class path, nth path and whether it sits in a
	// Markdown view.
	let mut stack: Vec<(NodeId, String, String, bool)> = Vec::new();
	// Not interned: no Markdown view in this document.
	let markdown_root = stencil_ui::Atom::lookup(MARKDOWN_ROOT);
	let push_children = |stack: &mut Vec<(NodeId, String, String, bool)>,
	                     parent: NodeId,
	                     cp: &str,
	                     np: &str,
	                     prose: bool| {
		let children: Vec<NodeId> = element_children(doc, parent).collect();
		for &child in children.iter().rev() {
			let seg = segment(doc, child);
			let nth = nth_segment(doc, child);
			let cp = if cp.is_empty() {
				seg
			} else {
				format!("{cp}>{seg}")
			};
			let np = if np.is_empty() {
				nth
			} else {
				format!("{np}>{nth}")
			};
			stack.push((child, cp, np, prose));
		}
	};
	push_children(&mut stack, doc.body(), "", "", false);
	while let Some((node, cp, np, prose)) = stack.pop() {
		let classes = &doc.node(node).classes;
		let markdown = prose || markdown_root.is_some_and(|root| classes.contains(&root));
		push_children(&mut stack, node, &cp, &np, markdown);
		if prose || !classes.is_empty() {
			out.push(element(doc, node, cp, np));
		}
	}
	out
}

/// Dumps `nodes` (e.g. selector matches), classless ones included.
pub fn elements_of(doc: &mut Document, nodes: &[NodeId]) -> Vec<Element> {
	doc.begin_layout_batch();
	for &node in nodes {
		doc.resolve_styles(node);
	}
	doc.end_layout_batch();
	nodes
		.iter()
		.map(|&node| {
			let (cp, np) = paths(doc, node);
			element(doc, node, cp, np)
		})
		.collect()
}

/// What a shot's `layout.json` holds: the document as the shot renders it.
#[derive(Clone, Debug)]
pub struct Layout<'a> {
	/// Which shot it is, and the document's viewport and theme.
	pub header:   Header<'a>,
	/// The document's elements ([`elements`]).
	pub elements: Vec<Element>,
}

impl<'a> Layout<'a> {
	/// The layout of `doc` now, for `shot` of `scenario` as `page` renders it.
	pub fn new(
		doc: &mut Document,
		page: &'static str,
		scenario: &'a str,
		shot: impl Into<Cow<'a, str>>,
	) -> Self {
		let elements = elements(doc);
		Self { header: Header::new(doc, page, scenario, shot), elements }
	}

	/// The `layout.json` text: the header object with the elements appended,
	/// one per line (the harness's `dom.json` layout).
	pub fn json(&self) -> String {
		let head = serde_json::to_string(&self.header).unwrap_or_else(|_| "{}".to_owned());
		let head = head.strip_suffix('}').unwrap_or(&head);
		let sep = if head.len() > 1 { "," } else { "" };
		let lines: Vec<String> = self
			.elements
			.iter()
			.filter_map(|e| serde_json::to_string(e).ok())
			.collect();
		format!("{head}{sep}\"elements\":[\n{}\n]}}\n", lines.join(",\n"))
	}
}

// ---------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------

/// Every element matching `selector`, in document order.
///
/// # Errors
/// The selector does not parse (the message quotes it).
pub fn query(doc: &mut Document, selector: &str) -> Result<Vec<NodeId>, String> {
	doc.render_components();
	doc.query_all(selector).map_err(|e| {
		stencil_i18n::tr!("control.bad_selector", selector = selector, error = e.message,)
	})
}

/// Whether `node`'s border box has area.
fn visible(doc: &mut Document, node: NodeId) -> bool {
	let r = doc.rect(node).raw();
	r.w > 0.0 && r.h > 0.0
}

/// The center of the first visible element matching `selector` (else the
/// first match).
///
/// When the center does not hit the element, it is first centered in its
/// scroll containers, as Playwright scrolls a click or hover target into view.
///
/// # Errors
/// The selector does not parse or matches nothing.
pub fn center_of(doc: &mut Document, selector: &str) -> Result<Vec2, String> {
	let nodes = query(doc, selector)?;
	let node = nodes
		.iter()
		.copied()
		.find(|&n| visible(doc, n))
		.or_else(|| nodes.first().copied())
		.ok_or_else(|| stencil_i18n::tr!("control.element_missing", selector = selector))?;
	let r = doc.rect(node).raw();
	let c = r.center();
	let hit = doc.hit_test(c.x, c.y);
	if hit.is_some_and(|h| h == node || doc.ancestors(h).any(|a| a == node)) {
		return Ok(c);
	}
	doc.scroll_into_view(node, ScrollBlock::Center);
	let r = doc.rect(node).raw();
	Ok(r.center())
}

/// The AccessKit request for the scenario's `a11y` `action` with `data` on
/// the first element matching `selector`.
///
/// # Errors
/// The selector does not parse or matches nothing, or a text selection's
/// target is not a text field.
#[cfg(native)]
pub fn a11y_request(
	doc: &mut Document,
	selector: &str,
	action: accesskit::Action,
	data: &crate::scenario::A11yData,
) -> Result<accesskit::ActionRequest, String> {
	use crate::scenario::A11yData;
	let node = query(doc, selector)?
		.first()
		.copied()
		.ok_or_else(|| stencil_i18n::tr!("control.element_missing", selector = selector))?;
	let data = match data {
		A11yData::None => None,
		A11yData::Offset(at) => {
			Some(accesskit::ActionData::SetScrollOffset(accesskit::Point::new(at.x, at.y)))
		},
		A11yData::Text(text) => Some(accesskit::ActionData::Value(text.as_str().into())),
		A11yData::Selection(anchor, focus) => {
			let selection = a11y::field_selection(doc, node, *anchor, *focus)
				.ok_or_else(|| stencil_i18n::tr!("control.not_text_field", selector = selector))?;
			Some(accesskit::ActionData::SetTextSelection(selection))
		},
	};
	Ok(accesskit::ActionRequest {
		action,
		target_tree: accesskit::TreeId::ROOT,
		target_node: a11y::node_id(node),
		data,
	})
}

/// `dump [selector]`: the layout dump of every classed element, or of the
/// selector's matches.
///
/// # Errors
/// The selector does not parse.
pub fn dump_json(
	doc: &mut Document,
	page: &'static str,
	scenario: &str,
	selector: Option<&str>,
) -> Result<Json, String> {
	let elements = match selector {
		None => elements(doc),
		Some(selector) => {
			let nodes = query(doc, selector)?;
			elements_of(doc, &nodes)
		},
	};
	let header = Header::new(doc, page, scenario, "dump");
	Ok(json!({ "header": header, "elements": elements }))
}

/// `pick x y`: the element hit at a viewport point, with its paths and rect.
pub fn pick_json(doc: &Document, x: f32, y: f32) -> Json {
	let Some(node) = doc.hit_test(x, y) else {
		return Json::Null;
	};
	let (path, nth) = paths(doc, node);
	let r = doc.rect_now(node).raw();
	json!({ "path": path, "nth": nth, "rect": [r.x, r.y, r.w, r.h] })
}

/// One element of [`outline`].
#[derive(Clone, Debug)]
pub struct Outlined {
	/// The element.
	pub node:    NodeId,
	/// Its path from `<body>`: `div.card>div.row:nth-of-type(2)>span.dot`,
	/// a segment carrying `:nth-of-type(N)` when a sibling has the same tag,
	/// id and classes.
	pub path:    String,
	/// Where its own segment starts in `path`.
	pub name_at: usize,
	/// Ancestors between it and `<body>`.
	pub depth:   usize,
	/// Border box `[x, y, width, height]` in CSS px.
	pub rect:    [f32; 4],
	/// `display: none` (its subtree is left out).
	pub none:    bool,
}

/// Elements under `<body>` in document order, classless ones included,
/// with a path that tells siblings apart. A `display: none` element or one
/// at the 1024th level stands for its subtree. `doc` must be flushed.
pub fn outline(doc: &Document) -> Vec<Outlined> {
	let mut out = Vec::new();
	let mut stack = Vec::new();
	outline_children(doc, doc.body(), "", 0, &mut stack);
	while let Some(item) = stack.pop() {
		if !item.none && item.depth + 1 < OUTLINE_DEPTH {
			outline_children(doc, item.node, &item.path, item.depth + 1, &mut stack);
		}
		out.push(item);
	}
	out
}

/// Push one sibling group in reverse, numbering like tags in document order.
fn outline_children(
	doc: &Document,
	parent: NodeId,
	prefix: &str,
	depth: usize,
	stack: &mut Vec<Outlined>,
) {
	let children: Vec<_> = element_children(doc, parent)
		.map(|c| (c, segment(doc, c)))
		.collect();
	let mut counts = HashMap::<_, usize>::default();
	if children.len() > 1 {
		for (_, name) in &children {
			*counts.entry(name.as_str()).or_default() += 1;
		}
	}
	let duplicates = children.len() > 1 && counts.len() < children.len();
	let start = stack.len();
	let mut ordinals = HashMap::<_, usize>::default();
	for (child, name) in &children {
		let n = doc.node(*child);
		let mut path = String::with_capacity(prefix.len() + 1 + name.len());
		if !prefix.is_empty() {
			path.push_str(prefix);
			path.push('>');
		}
		let name_at = path.len();
		path.push_str(name);
		if duplicates {
			let ordinal = ordinals.entry(n.tag()).or_default();
			*ordinal += 1;
			if counts[name.as_str()] > 1 {
				let _ = write!(path, ":nth-of-type({ordinal})");
			}
		}
		let none = !n.layout().has_box && n.style().computed.is(Property::Display, Keyword::None);
		let r = doc.rect_now(*child).raw();
		stack.push(Outlined { node: *child, path, name_at, depth, rect: [r.x, r.y, r.w, r.h], none });
	}
	stack[start..].reverse();
}

/// Longest own text a [`layout_text`] line quotes (chars).
const LAYOUT_TEXT: usize = 60;

/// `boxes [selector]`: one line per element, for reading positions at a
/// glance.
///
/// Without a selector, every element under `<body>` (indented by depth,
/// its own path segment); with one, its matches by full path, each
/// followed by the author rules it matches (`selector  sheet:line`) and its
/// inline style's properties. A line is `segment  x,y w×h` (CSS px), then
/// what is not the default: `display:`, `position:`, `visibility:`,
/// `opacity:`, `transform:`, then the element's own text, quoted.
///
/// # Errors
/// The selector does not parse or matches nothing.
pub fn layout_text(doc: &mut Document, selector: Option<&str>) -> Result<String, String> {
	doc.begin_layout_batch();
	doc.render_components();
	doc.resolve_styles(doc.body());
	doc.end_layout_batch();
	let matches = selector.map(|selector| query(doc, selector)).transpose()?;
	let doc = &*doc;
	let outline = outline(doc);
	let mut out = String::new();
	let Some(matches) = matches else {
		for e in &outline {
			if !out.is_empty() {
				out.push('\n');
			}
			out.push_str(&"  ".repeat(e.depth));
			layout_line(doc, e.node, &e.path[e.name_at..], &mut out);
		}
		return Ok(out);
	};
	if matches.is_empty() {
		return Err(stencil_i18n::tr!(
			"control.element_missing",
			selector = selector.unwrap_or_default()
		));
	}
	let labels: std::collections::HashMap<NodeId, &str> =
		outline.iter().map(|e| (e.node, e.path.as_str())).collect();
	for node in matches {
		if !out.is_empty() {
			out.push('\n');
		}
		match labels.get(&node) {
			Some(path) => layout_line(doc, node, path, &mut out),
			None => layout_line(doc, node, &paths(doc, node).0, &mut out),
		}
		let cascade = doc.cascade(node);
		for rule in cascade
			.rules
			.iter()
			.filter(|r| !r.user_agent && r.pseudo.is_none())
		{
			let selectors: Vec<String> = rule
				.selectors
				.iter()
				.zip(&rule.matched)
				.filter(|(_, matched)| **matched)
				.map(|(s, _)| s.to_string())
				.collect();
			let _ = write!(out, "\n    {}  {}:{}", selectors.join(", "), rule.sheet, rule.line);
		}
		if !cascade.inline.is_empty() {
			let names: Vec<&str> = cascade.inline.iter().map(|d| d.name()).collect();
			let _ = write!(out, "\n    style  {}", names.join(" "));
		}
	}
	Ok(out)
}

/// Appends `label  x,y w×h`, the non-default `display`, `position`,
/// `visibility`, `opacity` and `transform`, and the own text of `node`.
fn layout_line(doc: &Document, node: NodeId, label: &str, out: &mut String) {
	let r = doc.rect_now(node).raw();
	let _ = write!(out, "{label}  {},{} {}×{}", r2(r.x), r2(r.y), r2(r.w), r2(r.h));
	let n = doc.node(node);
	let style = &n.style().computed;
	for (property, default) in [
		(Property::Display, &["block", "inline"][..]),
		(Property::Position, &["static"][..]),
		(Property::Visibility, &["visible"][..]),
	] {
		let value = style.get(property).to_string();
		if !default.contains(&value.as_str()) {
			let _ = write!(out, "  {}:{value}", property.name());
		}
	}
	if let Some(opacity) = style.number(Property::Opacity).filter(|&o| o < 1.0) {
		let _ = write!(out, "  opacity:{}", num(opacity));
	}
	let transform = style.get(Property::Transform).to_string();
	if !transform.is_empty() && transform != "none" {
		let _ = write!(out, "  transform:{transform}");
	}
	let text: Vec<&str> = n
		.children
		.iter()
		.filter_map(|&c| match &doc.node(c).kind {
			NodeKind::Text(t) => Some(t.as_str()),
			NodeKind::Element(_) => None,
		})
		.flat_map(str::split_whitespace)
		.collect();
	if !text.is_empty() {
		let text = text.join(" ");
		let mut quoted: String = text.chars().take(LAYOUT_TEXT).collect();
		if quoted.len() < text.len() {
			quoted.push('…');
		}
		let _ = write!(out, "  {quoted:?}");
	}
}

/// `tree [selector]`: the visible element tree under `<body>` (boxless
/// wrappers skipped, their visible descendants lifted), or the visible
/// elements matching `selector` with their full text.
/// The tree reports `truncated` when it skips elements beyond the first
/// 4000 inspected or descendants beyond 60 visible levels.
///
/// # Errors
/// The selector does not parse.
pub fn tree_json(doc: &mut Document, selector: Option<&str>) -> Result<Json, String> {
	// Both forms read one committed layout from the driver.
	if let Some(selector) = selector {
		let nodes = query(doc, selector)?;
		let mut total = 0;
		let mut list = Vec::new();
		for n in nodes {
			let r = doc.rect_now(n).raw();
			if has_area(r) {
				total += 1;
				if list.len() < TREE_LIMIT {
					list.push(tree_element(doc, n, true, r));
				}
			}
		}
		return Ok(json!({ "count": total, "nodes": list }));
	}
	Ok(visible_tree(doc))
}

/// Whether a border box has area.
const fn has_area(r: stencil_ui::gfx::Rect) -> bool {
	r.w > 0.0 && r.h > 0.0
}

/// Each frame resumes one DOM sibling list. Only visible elements start a
/// new JSON list; a boxless wrapper shares the current one.
fn visible_tree(doc: &Document) -> Json {
	let mut stack = vec![(element_children(doc, doc.body()), None)];
	let mut tree = Vec::new();
	let mut visited = 0;
	let mut depth = 0;
	let mut truncated = false;
	while let Some((children, _)) = stack.last_mut() {
		let next = children.next();
		if let Some(child) = next
			&& visited < TREE_LIMIT
		{
			visited += 1;
			let n = doc.node(child);
			if !n.layout().has_box && n.style().computed.is(Property::Display, Keyword::None) {
				continue;
			}
			let r = doc.rect_now(child).raw();
			let parent = if has_area(r) {
				if depth == TREE_DEPTH {
					truncated = true;
					continue;
				}
				depth += 1;
				Some((tree_element(doc, child, false, r), std::mem::take(&mut tree)))
			} else {
				None
			};
			stack.push((element_children(doc, child), parent));
		} else {
			// Finish open parents even when the visit limit cut the walk short.
			truncated |= next.is_some();
			if let Some((mut parent, mut siblings)) = stack.pop().unwrap().1 {
				depth -= 1;
				if !tree.is_empty() {
					parent["children"] = Json::Array(tree);
				}
				siblings.push(parent);
				tree = siblings;
			}
		}
	}
	// Move the tree into the response without serializing it again.
	let mut result = serde_json::Map::new();
	result.insert("tree".into(), Json::Array(tree));
	result.insert("truncated".into(), Json::Bool(truncated));
	Json::Object(result)
}

/// Whether `node` is a text field.
fn is_field(doc: &Document, node: NodeId) -> bool {
	doc.node(node)
		.tag()
		.is_some_and(stencil_ui::Tag::is_text_field)
}

/// One tree element: tag, id, classes, text (its own text nodes, or all
/// text when `deep`), a few attributes, the value of fields and the
/// misspelled words they mark (`misspelled`), focus, its web view's address
/// and title (`web`), rect.
/// `r` is its rect; `doc` must be flushed.
fn tree_element(doc: &Document, node: NodeId, deep: bool, r: stencil_ui::gfx::Rect) -> Json {
	let n = doc.node(node);
	let mut map = serde_json::Map::new();
	map.insert(String::from("tag"), json!(tag_name(doc, node)));
	if let Some(id) = id_of(doc, node) {
		map.insert(String::from("id"), json!(id));
	}
	let classes: Vec<String> = n.classes.iter().map(|c| c.text().to_string()).collect();
	if !classes.is_empty() {
		map.insert(String::from("class"), json!(classes.join(" ")));
	}
	let text = if deep {
		doc.text_content(node)
	} else {
		n.children
			.iter()
			.filter_map(|&c| match &doc.node(c).kind {
				NodeKind::Text(t) => Some(t.as_str()),
				NodeKind::Element(_) => None,
			})
			.collect::<Vec<_>>()
			.join(" ")
	};
	let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
	if !text.is_empty() {
		map.insert(String::from("text"), json!(text.chars().take(TEXT_LIMIT).collect::<String>()));
	}
	for attr in ["title", "placeholder", "aria-selected", "role", "disabled"] {
		if let Some(v) = doc.attr(node, attr).and_then(|v| v.text()) {
			map.insert(attr.to_owned(), json!(v));
		}
	}
	if is_field(doc, node) {
		map.insert(String::from("value"), json!(doc.input_value(node)));
		let misspelled: Vec<String> = doc.misspellings(node).into_iter().map(|m| m.word).collect();
		if !misspelled.is_empty() {
			map.insert(String::from("misspelled"), json!(misspelled));
		}
	}
	if doc.focused() == Some(node) {
		map.insert(String::from("focused"), json!(true));
	}
	if let Some(slot) = doc.native_slot(node) {
		let fields: serde_json::Map<String, Json> = slot
			.view
			.fields()
			.into_iter()
			.map(|(name, value)| (name.to_owned(), Json::String(value)))
			.collect();
		map.insert(slot.view.kind().to_owned(), Json::Object(fields));
	}
	map.insert(String::from("rect"), json!([r.x, r.y, r.w, r.h]));
	Json::Object(map)
}

/// The focused element as `tag#id.class…` (`null` when none).
pub fn focused_json(doc: &Document) -> Json {
	doc.focused()
		.map_or(Json::Null, |node| json!(segment(doc, node)))
}

#[cfg(test)]
mod tests {
	use stencil_ui::{Document, Tag};

	use super::*;

	#[test]
	fn a_markdown_views_classless_prose_is_dumped() {
		let mut ui = Document::new();
		ui.set_viewport(400.0, 300.0, 1.0);
		let body = ui.body();
		let md = ui.create(Tag::Div);
		ui.add_class(md, "md");
		ui.append(body, md);
		let heading = ui.create(Tag::H2);
		ui.append(md, heading);
		let link = ui.create(Tag::A);
		ui.append_text(link, "Docs");
		ui.append(heading, link);
		let plain = ui.create(Tag::Div);
		ui.append(body, plain);
		let span = ui.create(Tag::Span);
		ui.append_text(span, "chrome");
		ui.append(plain, span);
		let paths: Vec<String> = elements(&mut ui).into_iter().map(|e| e.path).collect();
		assert_eq!(paths, ["div.md", "div.md>h2", "div.md>h2>a"]);
	}

	/// The tags along `tree_json`'s tree, depth first, `>` for nesting.
	fn tags(nodes: &[Json], out: &mut Vec<String>, prefix: &str) {
		for n in nodes {
			let name = n["id"]
				.as_str()
				.map_or_else(|| n["tag"].as_str().unwrap().to_owned(), str::to_owned);
			let path = if prefix.is_empty() {
				name
			} else {
				format!("{prefix}>{name}")
			};
			out.push(path.clone());
			if let Some(kids) = n["children"].as_array() {
				tags(kids, out, &path);
			}
		}
	}

	fn boxed(ui: &mut Document, parent: NodeId, id: &'static str, style: &'static str) -> NodeId {
		let n = ui.create(Tag::Div);
		ui.set_attr(n, "id", id);
		ui.set_style(n, style);
		ui.append(parent, n);
		n
	}

	#[test]
	fn outline_numbers_like_tags_and_prunes_hidden_descendants() {
		let mut ui = Document::new();
		ui.set_viewport(400.0, 300.0, 1.0);
		let body = ui.body();
		let first = ui.create(Tag::Div);
		ui.append(body, first);
		let span = ui.create(Tag::Span);
		ui.append(first, span);
		let hidden = boxed(&mut ui, body, "hidden", "display:none");
		boxed(&mut ui, hidden, "absent", "width:10px");
		let last = ui.create(Tag::Div);
		ui.append(body, last);
		ui.update(ui.now);

		let rows = outline(&ui);
		assert_eq!(
			rows
				.iter()
				.map(|e| (e.path.as_str(), e.depth, e.none))
				.collect::<Vec<_>>(),
			[
				("div:nth-of-type(1)", 0, false),
				("div:nth-of-type(1)>span", 1, false),
				("div#hidden", 0, true),
				("div:nth-of-type(3)", 0, false),
			]
		);
		assert_eq!(&rows[1].path[rows[1].name_at..], "span");
	}

	#[test]
	fn outline_bounds_deep_paths_and_resumes_at_siblings() {
		let mut ui = Document::new();
		let body = ui.body();
		let mut parent = body;
		for _ in 0..=OUTLINE_DEPTH {
			let next = ui.create(Tag::Div);
			ui.append(parent, next);
			parent = next;
		}
		let tail = ui.create(Tag::Span);
		ui.append(body, tail);
		let rows = outline(&ui);
		assert_eq!(rows.len(), OUTLINE_DEPTH + 1);
		assert_eq!(rows[OUTLINE_DEPTH - 1].depth, OUTLINE_DEPTH - 1);
		assert_eq!(rows[OUTLINE_DEPTH].path, "span");
	}

	#[test]
	fn tree_counts_boxless_elements_and_finishes_open_parents_at_the_limit() {
		let mut ui = Document::new();
		ui.set_viewport(400.0, 300.0, 1.0);
		let body = ui.body();
		let parent = boxed(&mut ui, body, "parent", "width:20px;height:20px");
		boxed(&mut ui, parent, "child", "width:10px;height:10px");
		ui.update(ui.now);
		// The dump reads committed boxes. New wrappers have no layout yet.
		let mut deepest = parent;
		for _ in 2..TREE_LIMIT {
			let wrapper = ui.create(Tag::Div);
			ui.append(deepest, wrapper);
			deepest = wrapper;
		}
		let full = tree_json(&mut ui, None).unwrap();
		assert_eq!(full["truncated"], json!(false));
		assert_eq!(full["tree"][0]["children"][0]["id"], "child");
		let extra = ui.create(Tag::Div);
		ui.append(deepest, extra);
		let cut = tree_json(&mut ui, None).unwrap();
		assert_eq!(cut["truncated"], json!(true));
		assert_eq!(cut["tree"], full["tree"]);
	}

	#[test]
	fn tree_depth_limit_keeps_the_response_readable_and_preserves_siblings() {
		let mut ui = Document::new();
		ui.set_viewport(400.0, 300.0, 1.0);
		let body = ui.body();
		let mut parent = body;
		for _ in 0..=TREE_DEPTH {
			let next = ui.create(Tag::Div);
			ui.set_style(next, "width:10px;height:10px");
			ui.append(parent, next);
			parent = next;
		}
		boxed(&mut ui, body, "tail", "width:10px;height:10px");
		ui.update(ui.now);
		let tree = tree_json(&mut ui, None).unwrap();
		let response: Json = serde_json::from_str(&tree.to_string()).unwrap();
		assert_eq!(response["truncated"], json!(true));
		assert_eq!(response["tree"][1]["id"], "tail");
		let mut node = &response["tree"][0];
		for _ in 1..TREE_DEPTH {
			node = &node["children"][0];
		}
		assert_eq!(node["tag"], "div");
		assert!(node.get("children").is_none());
	}

	#[test]
	fn tree_dump_prunes_display_none_and_lifts_through_hidden_wrappers() {
		let mut ui = Document::new();
		ui.set_viewport(400.0, 300.0, 1.0);
		let body = ui.body();
		let gone = boxed(&mut ui, body, "gone", "display:none");
		boxed(&mut ui, gone, "under-gone", "width:10px;height:10px");
		let contents = boxed(&mut ui, body, "contents", "display:contents");
		boxed(&mut ui, contents, "in-contents", "width:10px;height:10px");
		let hidden = boxed(&mut ui, body, "hidden", "visibility:hidden;width:20px;height:20px");
		boxed(&mut ui, hidden, "shown", "visibility:visible;width:10px;height:10px");
		ui.update(ui.now);
		let tree = tree_json(&mut ui, None).unwrap();
		let mut out = Vec::new();
		tags(tree["tree"].as_array().unwrap(), &mut out, "");
		assert_eq!(out, ["in-contents", "hidden", "hidden>shown"]);
		assert_eq!(tree["truncated"], json!(false));

		let found = tree_json(&mut ui, Some("div")).unwrap();
		let ids: Vec<&str> = found["nodes"]
			.as_array()
			.unwrap()
			.iter()
			.map(|n| n["id"].as_str().unwrap())
			.collect();
		assert_eq!(ids, ["in-contents", "hidden", "shown"]);
		assert_eq!(found["count"], json!(3));
		assert_eq!(found["nodes"][2]["rect"], json!([8.0, 18.0, 10.0, 10.0]));
	}
}
