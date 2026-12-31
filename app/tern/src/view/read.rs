//! Capped, window-side block reads shared by plugins and Carly.

use std::fmt::Write;

use serde_json::{Value, json};
use stencil_term::{
	Capture, CaptureFormat,
	surface::{Document, Node, SurfaceMode},
};

use super::Tern;
use crate::session::{Body, Pane};

/// Limits and text range for a block or tree read.
#[derive(Clone, Debug)]
pub struct Caps {
	/// Most terminal or file lines.
	pub lines:      usize,
	/// Most row-shaped records.
	pub rows:       usize,
	/// Most tree nodes.
	pub nodes:      usize,
	/// Levels below a tree root.
	pub depth:      usize,
	/// Most rendered characters.
	pub chars:      usize,
	/// Include terminal history.
	pub scrollback: bool,
	/// First file line, one-based.
	pub from:       Option<usize>,
}

impl Default for Caps {
	fn default() -> Self {
		Self {
			lines:      60,
			rows:       25,
			nodes:      500,
			depth:      usize::MAX,
			chars:      8000,
			scrollback: true,
			from:       None,
		}
	}
}

impl Caps {
	/// Reads bounded options, retaining defaults for absent or invalid values.
	pub fn clamp(opts: &Value) -> Self {
		let size = |key: &str, default: usize, max: usize| {
			opts
				.get(key)
				.and_then(Value::as_u64)
				.map_or(default, |n| usize::try_from(n).unwrap_or(max).clamp(1, max))
		};
		Self {
			lines:      size("lines", 60, 2000),
			rows:       size("rows", 25, 500),
			nodes:      size("nodes", 500, 5000),
			chars:      size("max_chars", 8000, 64000),
			depth:      opts
				.get("depth")
				.and_then(Value::as_u64)
				.map_or(usize::MAX, |n| usize::try_from(n).unwrap_or(64).min(64)),
			scrollback: opts
				.get("scrollback")
				.and_then(Value::as_bool)
				.unwrap_or(true),
			from:       opts
				.get("from")
				.and_then(Value::as_u64)
				.map(|n| usize::try_from(n).unwrap_or(usize::MAX).max(1)),
		}
	}
}

/// The block's window-aware pane information.
pub fn info(app: &Tern, pane: &Pane) -> Value {
	crate::plugins::PaneInput::of(&app.session, pane).info()
}

/// A block's stable read kind: `plugin` for a plugin block (a chat one
/// included), `agent` for every other [`Pane::is_agent`], an agent block or a
/// shell running omp.
pub fn kind(pane: &Pane) -> &'static str {
	match &pane.body {
		Body::Program if pane.plugin.is_some() => "plugin",
		Body::Program if pane.is_agent() => "agent",
		Body::Program => "terminal",
		Body::Browser(_) => "browser",
		Body::File(_) => "file",
		Body::Git(_) => "git",
		Body::Sqlite(_) => "database",
		Body::Notebook(_) => "notebook",
		Body::Board(_) => "board",
		Body::Canvas(_) => "canvas",
		Body::Procs(_) => "procs",
		Body::Screen(_) => "screen",
		Body::Profile(_) => "profile",
		Body::Disasm(_) => "disasm",
		Body::Carly => "carly",
		Body::Workplane(_) => "workplane",
		Body::Chooser => "chooser",
		Body::Explorer(_) => "files",
		Body::GitHub(_) => "github",
	}
}

/// What one pane shows, without focusing it or evaluating a browser page.
pub fn read(app: &Tern, id: u64, caps: &Caps) -> Option<Value> {
	let pane = app.session.pane(id)?;
	let mut value = match &pane.body {
		Body::Program => {
			let terminal = pane.term.as_ref().or(pane.ended.as_ref());
			let capture = terminal.map_or_default(|term| {
				term.screen().capture(CaptureFormat::Text, Capture {
					scrollback: caps.scrollback,
					surfaces:   true,
				})
			});
			let captured = capture.trim_end();
			let more = xutf::lines_str(captured, xutf::LineEnds::Lf)
				.count()
				.saturating_sub(caps.lines);
			let lines: Vec<&str> = captured.lines().skip(more).collect();
			let live = terminal.and_then(|term| term.screen().surfaces().live());
			if pane.plugin.is_some() {
				let text = live
					.map_or_else(|| lines.join("\n"), |surface| surface_text(surface.doc(), caps.chars));
				json!({ "title": pane.label(), "text": text })
			} else {
				json!({ "lines": lines, "more": more, "surface": live.is_some() })
			}
		},
		Body::Browser(tabs) => {
			let page = tabs.shown();
			let all: Vec<_> = tabs
				.iter()
				.map(|(_, page)| json!({ "url": page.url, "title": page.title }))
				.collect();
			json!({ "url": page.url, "title": page.title,
				"loading": page.loading.is_some(), "progress": page.loading, "error": page.error,
				"back": page.back, "forward": page.forward, "driven": app.automation.drives(id),
				"tabs": all, "tab": tabs.shown_index() })
		},
		#[cfg(native)]
		Body::File(_) => super::fileworld::read(app, id, caps),
		#[cfg(native)]
		Body::Git(_) => super::gitworld::read(app, id, caps),
		Body::Sqlite(_) => super::sqlite::read(app, id, caps),
		Body::Notebook(_) => super::notebook::read(app, id, caps),
		Body::Board(_) => super::board::read(app, id, caps),
		Body::Canvas(_) => super::canvas::read(app, id),
		Body::Procs(_) => super::procs::read(app, id, caps),
		Body::Screen(_) => super::screen::read(app, id, caps),
		Body::Profile(_) => super::profiler::read(app, id, caps),
		Body::Disasm(_) => super::disasm::read(app, id),
		Body::Carly => super::carly::block::read(app, caps),
		Body::Workplane(_) => super::workplane::read(app, id),
		Body::Chooser => super::chooser::read(app, id),
		Body::Explorer(_) => super::explorer::read(app, id),
		Body::GitHub(_) => super::github::read(app, id),
		#[cfg(wasm)]
		_ => json!({}),
	};
	let fields = value.as_object_mut()?;
	if matches!(&pane.body, Body::File(_))
		&& let Some(file_kind) = fields.remove("kind")
	{
		fields.insert(String::from("file_kind"), file_kind);
	}
	fields.insert(String::from("kind"), kind(pane).into());
	fields.insert(String::from("info"), info(app, pane));
	Some(value)
}

/// The text selected in pane `id`, as copying takes it.
///
/// Its terminal's cell selection, else the window's document selection when
/// it starts inside the pane (a surface's transcript, a chat, block UI) or,
/// for a tmux pane mirror `id`, inside its overlay. `None` when nothing there
/// is selected; a file block's selections are in its [`read`].
pub fn selection(app: &Tern, id: u64) -> Option<String> {
	let term = match app.session.pane(id) {
		Some(pane) => pane.term.as_ref().or(pane.ended.as_ref()),
		None => app.session.mirror_term(id),
	};
	let cells = term
		.and_then(|term| term.screen().selection_text())
		.filter(|text| !text.is_empty());
	if cells.is_some() {
		return cells;
	}
	document_selection(app, id)?;
	let text = stencil_ui::input::selection_text(&app.ui);
	(!text.is_empty()).then_some(text)
}

/// A live, non-collapsed document selection starting in this pane (or tmux
/// pane mirror), without copying the selected text.
pub(super) fn document_selection(app: &Tern, id: u64) -> Option<stencil_ui::input::Selection> {
	let s = app.ui.input().selection()?;
	let root = if app.session.pane(id).is_some() {
		app.stage.pane_root(id)?
	} else {
		app.stage.grid(&app.ui, id)?.root()
	};
	(s.anchor != s.focus
		&& s.anchor.is_current(&app.ui)
		&& s.focus.is_current(&app.ui)
		&& app.ui.inclusive_ancestors(s.anchor.node).any(|a| a == root))
	.then_some(s)
}

/// The pane holding the user's selection ([`selection`]) and its text: the
/// focused pane's first, then the first other pane's with one.
pub fn selected(app: &Tern) -> Option<(u64, String)> {
	let focused = app.session.focus_id();
	focused
		.into_iter()
		.chain(
			app.session
				.panes
				.iter()
				.map(|p| p.id)
				.filter(|&id| Some(id) != focused),
		)
		.find_map(|id| selection(app, id).map(|text| (id, text)))
}

/// The selection read plugins and Carly get (`cx.session:selection`): the
/// pane, its [`kind`] and the text, clipped to `chars` characters.
pub fn selection_value(app: &Tern, id: u64, text: &str, chars: usize) -> Option<Value> {
	let pane = app.session.pane(id)?;
	let shown = prefix(text, chars);
	let mut value = json!({ "pane": id, "kind": kind(pane), "text": shown });
	if shown.len() < text.len() {
		value["chars_clipped"] = true.into();
	}
	if let Some(source) = selection_source(app, pane, chars) {
		value["source"] = source;
	}
	Some(value)
}

/// Most ranges a selection's `source` lists.
pub const SOURCE_RANGES_MAX: usize = 256;

/// Where the window's text selection lies in `pane`'s surfaces
/// ([`tern_surface::View::selection`]): the surface, whether it is a chat,
/// and a range per node whose own text it covers, each range's `text`
/// clipped to `chars` characters. `None` when the selection is the
/// terminal's cells or lies in none of its surfaces.
fn selection_source(app: &Tern, pane: &Pane, chars: usize) -> Option<Value> {
	let term = pane.term.as_ref().or(pane.ended.as_ref())?;
	if term
		.screen()
		.selection_text()
		.is_some_and(|cells| !cells.is_empty())
	{
		return None;
	}
	let (surface, parts) = app.stage.surfaces(pane.id)?.selection(&app.ui, term)?;
	let more = parts.len().saturating_sub(SOURCE_RANGES_MAX);
	let ranges: Vec<Value> = parts
		.into_iter()
		.take(SOURCE_RANGES_MAX)
		.map(|part| source_range(part, chars))
		.collect();
	let mut source = json!({ "surface": surface.id(), "chat": surface.chat(), "ranges": ranges });
	if more > 0 {
		source["more"] = more.into();
	}
	Some(source)
}

/// A selection source's range ([`selection_source`]): `part`, its `text`
/// clipped to `chars` characters.
fn source_range(part: tern_surface::notes::Selected, chars: usize) -> Value {
	let text = prefix(&part.text, chars);
	let mut range = json!({
		"node": part.range.node,
		"kind": part.kind,
		"from": part.range.from,
		"to": part.range.to,
		"of": part.range.of.name(),
		"text": text,
	});
	if text.len() < part.text.len() {
		range["chars_clipped"] = true.into();
	}
	if let Some(message) = part.message {
		range["message"] = message.into();
	}
	let role = part.part.and_then(|p| match p {
		stencil_term::surface::part::Chat::Prompt => Some("user"),
		stencil_term::surface::part::Chat::Reply => Some("assistant"),
		_ => None,
	});
	if let Some(role) = role {
		range["role"] = role.into();
	}
	if part.thought {
		range["thought"] = true.into();
	}
	range
}

fn surface_text(doc: &Document, chars: usize) -> String {
	fn append(out: &mut String, text: &str, left: &mut usize) {
		for c in text.chars().take(*left) {
			out.push(c);
			*left -= 1;
		}
	}
	fn collect(doc: &Document, node: &Node, out: &mut String, left: &mut usize) {
		if *left == 0 {
			return;
		}
		let before = out.len();
		if let Some(text) = node.props().get("text").and_then(Value::as_str) {
			append(out, text, left);
		} else if let Some(spans) = node.props().get("spans").and_then(Value::as_array) {
			for span in spans {
				if let Some(text) = span.get("t").and_then(Value::as_str) {
					append(out, text, left);
				}
			}
		}
		if out.len() > before {
			append(out, "\n", left);
		}
		for child in doc.children(node) {
			collect(doc, child, out, left);
		}
	}
	let mut out = String::new();
	let mut left = chars.saturating_add(1);
	for region in ["main", "dock", "layer"] {
		if let Some(node) = doc.get(region) {
			collect(doc, node, &mut out, &mut left);
		}
	}
	clip(out.trim_end(), chars)
}

fn tsp(doc: &Document, node: &Node, left: &mut usize, depth: usize) -> Value {
	*left -= 1;
	let mut value = json!({ "id": node.id(), "k": node.kind().as_str() });
	if !node.props().is_empty() {
		value["p"] = Value::Object(node.props().clone());
	}
	let mut children = Vec::new();
	let mut more = 0;
	for child in doc.children(node) {
		if *left == 0 || depth == 0 {
			more += count(doc, child);
		} else {
			children.push(tsp(doc, child, left, depth.saturating_sub(1)));
		}
	}
	if !children.is_empty() {
		value["c"] = children.into();
	}
	if more > 0 {
		value["more"] = more.into();
	}
	value
}

fn count(doc: &Document, node: &Node) -> usize {
	1 + doc
		.children(node)
		.map(|child| count(doc, child))
		.sum::<usize>()
}

/// The top live surface, or newest retained one, in capped TSP wire form.
pub fn surface(app: &Tern, id: u64, root: Option<&str>, caps: &Caps) -> Option<Value> {
	let pane = app.session.pane(id)?;
	let screen = pane.term.as_ref().or(pane.ended.as_ref())?.screen();
	let surfaces = screen.surfaces();
	let surface = surfaces.live().or_else(|| {
		surfaces
			.iter()
			.rev()
			.find(|surface| surface.mode() == SurfaceMode::Inline)
	})?;
	let doc = surface.doc();
	let mode = match surface.mode() {
		SurfaceMode::Inline => "inline",
		SurfaceMode::Screen => "screen",
		SurfaceMode::Flow => "flow",
		SurfaceMode::Block => "block",
	};
	let mut value = json!({ "surface": { "id": surface.id(), "title": surface.title(),
		"role": surface.role(), "mode": mode } });
	let mut left = caps.nodes.max(1);
	if let Some(root) = root {
		value["main"] = tsp(doc, doc.get(root)?, &mut left, caps.depth);
	} else {
		for region in ["main", "dock", "layer"] {
			if let Some(node) = doc.get(region) {
				if left > 0 {
					value[region] = tsp(doc, node, &mut left, caps.depth);
				} else {
					let more = value["more"].as_u64().unwrap_or(0) as usize + count(doc, node);
					value["more"] = more.into();
				}
			}
		}
	}
	Some(value)
}

/// The visible block's accessibility subtree, without ids or bounds.
#[cfg(native)]
pub fn view(app: &mut Tern, id: u64, caps: &Caps) -> Option<Value> {
	let root = stencil_ui::a11y::node_id(app.stage.pane_root(id)?);
	let mut value = stencil_harness::control::a11y_subtree_json(&mut app.ui, root)?;
	fn trim(value: &mut Value, left: &mut usize, depth: usize) {
		*left -= 1;
		let Some(fields) = value.as_object_mut() else {
			return;
		};
		for key in
			["id", "bounds", "actions", "description", "placeholder", "level", "posinset", "setsize"]
		{
			fields.remove(key);
		}
		if let Some(Value::Array(children)) = fields.get_mut("children") {
			let mut keep = 0;
			for child in children.iter_mut() {
				if *left == 0 || depth == 0 {
					break;
				}
				trim(child, left, depth.saturating_sub(1));
				keep += 1;
			}
			fn count(node: &Value) -> usize {
				1 + node["children"]
					.as_array()
					.map_or_default(|children| children.iter().map(count).sum::<usize>())
			}
			let more = children[keep..].iter().map(count).sum::<usize>();
			children.truncate(keep);
			if more > 0 {
				fields.insert(String::from("more"), more.into());
			}
		}
	}
	let mut left = caps.nodes.max(1);
	trim(&mut value, &mut left, caps.depth);
	Some(value)
}

/// Compact block text with an explicit option marker when clipped.
pub fn text(kind: &str, value: &Value, chars: usize) -> String {
	let mut out = String::new();
	match kind {
		"terminal" | "agent" => {
			if let Some(lines) = value["lines"].as_array() {
				for line in lines {
					let _ = writeln!(out, "{}", line.as_str().unwrap_or_default());
				}
			}
			if let Some(more) = value["more"].as_u64().filter(|n| *n > 0) {
				out.insert_str(0, &format!("[… {more} earlier lines; increase lines]\n"));
			}
		},
		"plugin" => {
			out.push_str(string(value, "text"));
			out.push_str("\n[Structure: cx.session:surface(pane)]");
		},
		"browser" => {
			let _ = write!(out, "Page: {} {:?}", string(value, "url"), string(value, "title"));
			if let Some(error) = value["error"].as_str() {
				let _ = write!(out, "\nError: {error}");
			}
		},
		"file" => {
			let _ = writeln!(out, "File: {} ({})", path(value), string(value, "mode"));
			let first = value["first"].as_u64().unwrap_or(1);
			if let Some(lines) = value["lines"].as_array() {
				for (i, line) in lines.iter().enumerate() {
					let _ = writeln!(out, "{}│{}", first + i as u64, line.as_str().unwrap_or_default());
				}
			} else {
				facts(&mut out, value, 0);
			}
			omitted(&mut out, value, "more", "lines/from");
			clipped(&mut out, value, "chars_clipped");
		},
		"board" if let Some(lanes) = value["lanes"].as_array() => {
			for lane in lanes {
				let _ = writeln!(out, "## {}", string(lane, "title"));
				if let Some(cards) = lane["cards"].as_array() {
					for card in cards {
						let _ = write!(
							out,
							"- [{}] {}",
							if card["done"].as_bool() == Some(true) {
								"x"
							} else {
								" "
							},
							string(card, "text")
						);
						if !card["subtasks"].is_null() {
							let _ = write!(
								out,
								" ({}/{})",
								card["subtasks"]["done"], card["subtasks"]["total"]
							);
						}
						if card["cursor"] == true {
							out.push_str(" ◀");
						}
						out.push('\n');
						clipped(&mut out, card, "text_clipped");
					}
				}
				omitted(&mut out, lane, "more", "rows");
			}
		},
		"notebook" => {
			let _ = writeln!(out, "Notebook: {} ({})", path(value), string(value, "phase"));
			if let Some(cells) = value["cells"].as_array() {
				for cell in cells {
					let _ = writeln!(
						out,
						"[{}] {} ▸ {}",
						cell["index"],
						string(cell, "kind"),
						string(cell, "state")
					);
					limited_lines(&mut out, string(cell, "source"), 20);
					omitted(&mut out, cell, "source_more", "lines");
					clipped(&mut out, cell, "source_chars_clipped");
					omitted(&mut out, cell, "outputs_more", "rows");
					if let Some(outputs) = cell["outputs"].as_array() {
						for output in outputs {
							limited_lines(&mut out, string(output, "text"), 10);
							omitted(&mut out, output, "more", "lines");
							clipped(&mut out, output, "chars_clipped");
							if !output["ename"].is_null() {
								let _ = writeln!(out, "{}: {}", output["ename"], output["evalue"]);
							}
						}
					}
				}
			}
		},
		"git" => {
			let head = &value["head"];
			let _ = writeln!(out, "## {} {}", string(head, "branch"), string(head, "oid"));
			if !value["upstream"].is_null() {
				let upstream = &value["upstream"];
				let _ = writeln!(
					out,
					"Upstream: {} [ahead {}; behind {}]",
					string(upstream, "name"),
					upstream["ahead"],
					upstream["behind"]
				);
			}
			for (key, mark) in [("staged", "S"), ("unstaged", "U")] {
				if let Some(files) = value[key].as_array() {
					for file in files {
						let _ =
							writeln!(out, "{mark}{} {}", string(file, "change"), string(file, "path"));
					}
				}
				omitted(&mut out, value, &format!("{key}_more"), "rows");
			}
			if let Some(conflicts) = value["conflicts"].as_array() {
				for path in conflicts {
					let _ = writeln!(out, "!! {}", path.as_str().unwrap_or_default());
				}
			}
			if let Some(path) = value["resolving"]["path"].as_str() {
				let _ = match value["resolving"]["unresolved"].as_u64() {
					Some(left) => writeln!(out, "Resolving {path} ({left} conflicts left)"),
					None => writeln!(out, "Resolving {path}"),
				};
			}
			omitted(&mut out, value, "conflicts_more", "rows");
			if let Some(commits) = value["commits"].as_array() {
				for commit in commits {
					let _ = writeln!(
						out,
						"{} {} — {}",
						string(commit, "id"),
						string(commit, "subject"),
						string(commit, "author")
					);
					clipped(&mut out, commit, "subject_clipped");
				}
			}
			if value["ready"] == false {
				out.push_str("(repository not loaded)\n");
			}
			if !value["operation"].is_null() {
				let _ = writeln!(out, "Operation: {}", value["operation"]);
			}
		},
		"database" => {
			let _ = writeln!(out, "Database: {} ({})", path(value), value["phase"]);
			if let Some(schema) = value["schema"].as_array() {
				for object in schema {
					let _ = write!(out, "{}(", string(object, "name"));
					if let Some(columns) = object["columns"].as_array() {
						for (i, column) in columns.iter().enumerate() {
							if i > 0 {
								out.push_str(", ");
							}
							let _ = write!(out, "{} {}", string(column, "name"), string(column, "type"));
						}
					}
					out.push_str(")\n");
				}
			}
			omitted(&mut out, value, "schema_more", "rows");
			for key in ["browse", "execute"] {
				let query = &value[key];
				if query.is_null() {
					continue;
				}
				let _ = writeln!(out, "{key}: {}", string(query, "sql"));
				table(&mut out, query, &["columns"]);
				omitted(&mut out, query, "more", "rows");
				omitted(&mut out, query, "sql_more", "lines");
				clipped(&mut out, query, "sql_chars_clipped");
				clipped(&mut out, query, "chars_clipped");
				if !query["error"].is_null() {
					let _ = writeln!(out, "Error: {}", query["error"]);
				}
			}
		},
		"procs" => {
			let _ = writeln!(
				out,
				"Sampled: {}; CPU {}%; memory {}/{}; load {}",
				value["sampled"],
				value["totals"]["cpu"],
				value["totals"]["memory_used"],
				value["totals"]["memory_total"],
				value["totals"]["load"]
			);
			table(&mut out, value, &["pid", "name", "cpu", "memory", "user", "state"]);
		},
		"profile" => {
			let _ = writeln!(
				out,
				"Profile: {} pid {} ({}); {} samples",
				string(value, "process"),
				value["pid"],
				string(value, "show"),
				value["samples"]
			);
			if let Some(functions) = value["functions"].as_array() {
				for function in functions {
					let _ = writeln!(
						out,
						"{} | self {} | total {}",
						string(function, "name"),
						function["self"],
						function["total"]
					);
					clipped(&mut out, function, "name_clipped");
				}
			}
		},
		"surface" => {
			fn outline(out: &mut String, node: &Value, depth: usize) {
				let _ = writeln!(
					out,
					"{}{} {} {}",
					"  ".repeat(depth),
					node["id"].as_str().unwrap_or_default(),
					node["k"]
						.as_str()
						.or_else(|| node["role"].as_str())
						.unwrap_or_default(),
					node["p"]["text"]
						.as_str()
						.or_else(|| node["name"].as_str())
						.unwrap_or_default()
				);
				if let Some(children) = node["c"].as_array().or_else(|| node["children"].as_array()) {
					for child in children {
						outline(out, child, depth + 1);
					}
				}
				omitted(out, node, "more", "nodes/depth");
			}
			if value["role"].is_string() {
				outline(&mut out, value, 0);
			} else {
				for region in ["main", "dock", "layer"] {
					if !value[region].is_null() {
						outline(&mut out, &value[region], 0);
					}
				}
			}
			omitted(&mut out, value, "more", "nodes/depth");
		},
		"screen" => {
			facts(&mut out, value, 0);
			out.push_str("\n(the picture is not text)");
		},
		_ => facts(&mut out, value, 0),
	}
	if let Some(more) = value["more"].as_u64().filter(|n| *n > 0)
		&& !matches!(kind, "terminal" | "agent" | "file" | "surface")
	{
		let _ = write!(out, "\n[… {more} more records; increase rows]");
	}
	clip(out.trim_end(), chars)
}

fn string<'a>(value: &'a Value, key: &str) -> &'a str {
	value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A block's file (`path`), the home directory written `~`
/// ([`crate::session::display_path`]), as its header shows it.
fn path(value: &Value) -> String {
	crate::session::display_path(std::path::Path::new(string(value, "path")))
}

fn clipped(out: &mut String, value: &Value, key: &str) {
	if value[key] == true || value[key].as_u64().is_some_and(|n| n > 0) {
		out.push_str("[… more text; increase max_chars]\n");
	}
}

fn omitted(out: &mut String, value: &Value, key: &str, option: &str) {
	if let Some(more) = value[key].as_u64().filter(|n| *n > 0) {
		let _ = writeln!(out, "[… {more} more; increase {option}]");
	}
}

fn table(out: &mut String, value: &Value, columns: &[&str]) {
	if columns == ["columns"] {
		if let Some(names) = value["columns"].as_array() {
			for name in names {
				let _ = write!(out, "{} | ", name.as_str().unwrap_or_default());
			}
			out.push('\n');
		}
	} else {
		let _ = writeln!(out, "{}", columns.join(" | "));
	}
	if let Some(rows) = value["rows"].as_array() {
		for row in rows {
			if row.is_null() {
				out.push_str("(row not loaded)\n");
				continue;
			}
			if let Some(cells) = row.as_array() {
				for cell in cells {
					let text = cell
						.as_str()
						.map_or_else(|| cell.to_string(), str::to_owned);
					let cell = prefix(&text, 60).replace('\n', " ");
					let _ = write!(out, "{cell}{} | ", if cell.len() < text.len() { "…" } else { "" });
				}
			} else {
				for key in columns {
					let cell = &row[*key];
					let text = cell
						.as_str()
						.map_or_else(|| cell.to_string(), str::to_owned);
					let cell = prefix(&text, 60).replace('\n', " ");
					let _ = write!(out, "{cell}{} | ", if cell.len() < text.len() { "…" } else { "" });
				}
			}
			out.push('\n');
		}
	}
}

fn limited_lines(out: &mut String, text: &str, lines: usize) {
	for line in text.lines().take(lines) {
		let _ = writeln!(out, "{line}");
	}
	if text.lines().nth(lines).is_some() {
		out.push_str("[… more lines; read table form]\n");
	}
}

fn facts(out: &mut String, value: &Value, depth: usize) {
	match value {
		Value::Object(fields) => {
			for (key, value) in fields {
				if matches!(key.as_str(), "info" | "kind") || value.is_null() {
					continue;
				}
				let _ = write!(out, "{}{key}: ", "  ".repeat(depth));
				facts(out, value, depth + 1);
				if !out.ends_with('\n') {
					out.push('\n');
				}
			}
		},
		Value::Array(rows) => {
			for row in rows {
				if row.is_object() || row.is_array() {
					out.push('\n');
					facts(out, row, depth);
				} else {
					let _ = write!(out, "{} | ", clip(&row.to_string(), 60));
				}
			}
		},
		Value::String(text) => out.push_str(text),
		_ => {
			let _ = write!(out, "{value}");
		},
	}
}

/// Borrows at most `chars` Unicode scalar values without copying the source.
pub(crate) fn prefix(text: &str, chars: usize) -> &str {
	let end = text
		.char_indices()
		.nth(chars)
		.map_or(text.len(), |(byte, _)| byte);
	&text[..end]
}

fn clip(text: &str, chars: usize) -> String {
	if text.chars().count() <= chars {
		return text.to_owned();
	}
	let marker = "\n[… more text; increase max_chars]";
	let keep = chars.saturating_sub(marker.chars().count());
	text
		.chars()
		.take(keep)
		.chain(marker.chars().take(chars - keep))
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn caps_clamp_options_and_keep_zero_depth() {
		let caps = Caps::clamp(&json!({"lines": 0, "rows": 99999, "nodes": 99999,
			"max_chars": 99999, "depth": 0, "from": 0, "scrollback": false}));
		assert_eq!(
			(caps.lines, caps.rows, caps.nodes, caps.chars, caps.depth),
			(1, 500, 5000, 64000, 0)
		);
		assert_eq!(caps.from, Some(1));
		assert!(!caps.scrollback);
	}

	#[test]
	fn board_text_keeps_inline_metadata_once() {
		let value = json!({"lanes": [{"title": "Groceries", "cards": [{
			"text": "Lemons #produce due:2026-10-03", "done": false,
			"tags": ["produce"], "due": "2026-10-03", "cursor": false,
		}]}]});
		let rendered = text("board", &value, 1000);
		assert_eq!(rendered.matches("#produce").count(), 1);
		assert_eq!(rendered.matches("2026-10-03").count(), 1);
	}

	/// A selection source's range as plugins read it: the node, its byte
	/// offsets and which text they count, the message and whose it is.
	#[test]
	fn selection_source_ranges_cross_as_plugins_read_them() {
		use stencil_term::surface::part::Chat;
		use tern_surface::notes::{Of, Selected, TextRange};
		let part = |text: &str, message: Option<&str>, part: Option<Chat>, thought: bool| Selected {
			range: TextRange { node: "m2".into(), from: 6, to: 6 + text.len(), of: Of::Source },
			kind: "md",
			text: text.into(),
			message: message.map(str::to_owned),
			part,
			thought,
		};
		assert_eq!(
			source_range(part("**héllo**", Some("r1"), Some(Chat::Reply), true), 4),
			json!({"node": "m2", "kind": "md", "from": 6, "to": 16, "of": "source",
				"text": "**hé", "chars_clipped": true, "message": "r1", "role": "assistant",
				"thought": true})
		);
		assert_eq!(
			source_range(part("ask", Some("p1"), Some(Chat::Prompt), false), 100),
			json!({"node": "m2", "kind": "md", "from": 6, "to": 9, "of": "source", "text": "ask",
				"message": "p1", "role": "user"})
		);
		assert_eq!(
			source_range(part("x", None, None, false), 100),
			json!({"node": "m2", "kind": "md", "from": 6, "to": 7, "of": "source", "text": "x"})
		);
	}

	#[test]
	fn markers_name_options_and_unicode_respects_character_cap() {
		let value = json!({"lines": ["hello"], "more": 12});
		assert!(text("terminal", &value, 100).contains("increase lines"));
		let clipped = clip(&"é".repeat(100), 50);
		assert_eq!(clipped.chars().count(), 50);
		assert!(clipped.contains("increase max_chars"));
		assert!(text("database", &json!({"more": 4}), 100).contains("increase rows"));
		assert!(text("file", &json!({"chars_clipped": true}), 100).contains("increase max_chars"));
		assert_eq!(prefix("héllo", 2), "hé");
		assert_eq!(prefix("héllo", 0), "");
	}
}
