//! `stacktrace` (`docs/src/elements/work.md`): an error and its stack
//! frames, in three looks picked by `variant`.
//!
//! Props: `error` (`{type, message}`), `frames` (`[{fn, file, line, col,
//! app, code}]`, innermost first; `app` defaults to `true`, `code` is
//! `{start, lines, line}`: the excerpt's first line number, its lines and the
//! line to mark, default the frame's `line`), `selected` (a frame index,
//! default the first app frame), `lang` (the excerpts' grammar, default by
//! the first excerpt's file name) and `variant`:
//! - `frames` (default): the error head (icon, type, message), app frames lit
//!   (function in mono over a dim directory and a strong `file:line`), each run
//!   of library frames folded into "N library frames", which a click opens in
//!   place (local, never sent).
//! - `split`: the frame list beside (or, narrow, over) the code excerpt of the
//!   selected frame, highlighted with Tern's highlighter, the error line
//!   marked.
//! - `mono`: compact `at fn (file:line:col)` lines, the selected frame lit,
//!   library frames dim, and a Copy button.
//!
//! A click on a frame selects it at once and sends `select` with `item` (its
//! index); a double click sends `activate` and opens the file at its line
//! (`file#L42C13`, [`Output::Open`]) as a linked `path` span does. The
//! program's `selected`, once it changes, wins over the local pick. Copy (the
//! button, or the `copy` action) puts the whole trace on the clipboard as
//! text ([`text`]). On a surface that does not listen a click selects
//! nothing and sends nothing; folds and Copy still work.
//!
//! DOM: `div.sf-stacktrace[data-variant] > div.sf-st-head > (span.sf-st-ic +
//! div.sf-st-title > span.sf-st-type + span.sf-st-msg) + button.sf-button
//! (Copy, `data-act=copy`) + div.sf-st-body`, the body holding per variant:
//! - frames: `div.sf-st-frame[data-frame][.lib][.sel] > span.sf-st-fn +
//!   span.sf-st-loc > (span.dir + span.name + span.pos)` and
//!   `div.sf-st-fold[.open] > div.sf-st-fold-head(role=button, data-fold) +
//!   div.sf-st-fold-body > frames`;
//! - split: `div.sf-st-split > div.sf-st-list(role=listbox) > frames +
//!   div.sf-st-code > div.sf-st-pane[data-pane][.sf-hidden] > (div.sf-st-path +
//!   div.sf-st-ln[.err] > span.sf-st-gut + span.sf-st-lt)`;
//! - mono: `div.sf-st-frame.mono[data-frame][.lib][.sel]`.

use std::{fmt::Write as _, rc::Rc};

use serde_json::{Value, json};
use stencil_highlight::{Grammar, Spans};
use stencil_i18n::tr;
use stencil_term::Node;
use stencil_ui::{Document, EventKind, NodeId, PointerButton, Tag};

use crate::{
	Output, icons,
	kinds::{
		button::{self, Look},
		chips,
		code::{self, Hl, Lit},
	},
	props::Props,
	view::{self, Cx, Mounted, Pass, State},
};

/// The three looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Variant {
	#[default]
	Frames,
	Split,
	Mono,
}

impl Variant {
	fn parse(s: Option<&str>) -> Self {
		match s {
			Some("split") => Self::Split,
			Some("mono") => Self::Mono,
			_ => Self::Frames,
		}
	}

	const fn name(self) -> &'static str {
		match self {
			Self::Frames => "frames",
			Self::Split => "split",
			Self::Mono => "mono",
		}
	}
}

/// A frame's code excerpt.
#[derive(Clone, Debug, PartialEq)]
struct Excerpt {
	start: usize,
	lines: Vec<String>,
	mark:  Option<usize>,
}

/// One stack frame.
#[derive(Clone, Debug, PartialEq)]
struct Frame {
	func: String,
	file: String,
	line: Option<usize>,
	col:  Option<usize>,
	app:  bool,
	code: Option<Excerpt>,
}

impl Frame {
	fn parse(v: &Value) -> Option<Self> {
		let p = Props(v.as_object()?);
		let line = p.count("line");
		let code = p.obj("code").map(|c| Excerpt {
			start: c.count("start").unwrap_or(1).max(1),
			lines: c
				.arr("lines")
				.iter()
				.map(|l| l.as_str().unwrap_or_default().to_owned())
				.collect(),
			mark:  c.count("line").or(line),
		});
		Some(Self {
			func: p.str("fn").unwrap_or_default().to_owned(),
			file: p.str("file").unwrap_or_default().to_owned(),
			line,
			col: p.count("col"),
			app: p.bool("app").unwrap_or(true),
			code: code.filter(|c| !c.lines.is_empty()),
		})
	}

	/// `file:line:col` (as far as known).
	fn location(&self) -> String {
		let mut s = self.file.clone();
		if let Some(line) = self.line {
			let _ = write!(s, ":{line}");
			if let Some(col) = self.col {
				let _ = write!(s, ":{col}");
			}
		}
		s
	}

	/// The `at fn (file:line:col)` line.
	fn at_line(&self) -> String {
		if self.func.is_empty() {
			format!("at {}", self.location())
		} else {
			format!("at {} ({})", self.func, self.location())
		}
	}

	/// The link that opens the file at the frame's position (`path#L12C4`),
	/// as a linked `path` span's.
	fn href(&self) -> Option<String> {
		if self.file.is_empty() {
			return None;
		}
		let mut href = String::with_capacity(self.file.len() + 12);
		for c in self.file.chars() {
			match c {
				'%' => href.push_str("%25"),
				'#' => href.push_str("%23"),
				c => href.push(c),
			}
		}
		if let Some(line) = self.line {
			let _ = write!(href, "#L{line}");
			if let Some(col) = self.col {
				let _ = write!(href, "C{col}");
			}
		}
		Some(href)
	}
}

/// The data a trace draws.
#[derive(Clone, Debug, Default, PartialEq)]
struct Data {
	kind:    String,
	message: String,
	frames:  Vec<Frame>,
}

impl Data {
	fn parse(p: Props<'_>) -> Self {
		let err = p.obj("error");
		Self {
			kind:    err
				.and_then(|e| e.str("type"))
				.unwrap_or_default()
				.to_owned(),
			message: err
				.and_then(|e| e.str("message"))
				.unwrap_or_default()
				.to_owned(),
			frames:  p.arr("frames").iter().filter_map(Frame::parse).collect(),
		}
	}

	/// `Type: message` (either alone when the other is empty).
	fn headline(&self) -> String {
		match (self.kind.is_empty(), self.message.is_empty()) {
			(false, false) => format!("{}: {}", self.kind, self.message),
			(false, true) => self.kind.clone(),
			_ => self.message.clone(),
		}
	}

	/// The first app frame (else the first frame).
	fn first_app(&self) -> usize {
		self.frames.iter().position(|f| f.app).unwrap_or(0)
	}

	fn text(&self) -> String {
		let mut out = self.headline();
		for f in &self.frames {
			if !out.is_empty() {
				out.push('\n');
			}
			out.push_str("    ");
			out.push_str(&f.at_line());
		}
		out
	}
}

/// The whole trace as text (what Copy puts on the clipboard): the
/// `Type: message` line, then one `    at fn (file:line:col)` line per frame.
pub fn text(node: &Node) -> String {
	Data::parse(Props(node.props())).text()
}

/// The parts built once.
#[derive(Clone, Copy, Debug)]
struct Dom {
	head: NodeId,
	icon: NodeId,
	kind: NodeId,
	msg:  NodeId,
	copy: NodeId,
	body: NodeId,
	foot: NodeId,
}

/// A drawn trace.
#[derive(Default)]
struct Trace {
	dom:    Option<Dom>,
	/// What was last drawn, to skip identical redraws.
	drawn:  Option<(Data, Variant)>,
	/// The program's `selected` as last seen.
	prop:   Option<usize>,
	/// The frame drawn selected.
	sel:    usize,
	/// Open library folds, by their first frame.
	open:   Vec<usize>,
	/// Frame rows by frame index (more than one per frame never).
	rows:   Vec<Option<NodeId>>,
	/// The split's "no source" placeholder.
	nocode: Option<NodeId>,
	/// Split excerpt panes by frame index.
	panes:  Vec<Option<NodeId>>,
	/// Excerpt line text holders in highlight order, with their text.
	lit:    Vec<(NodeId, String)>,
	/// The excerpts' highlight.
	hl:     Option<Hl>,
	/// The trace as text, for Copy.
	text:   String,
	/// The open link per frame.
	hrefs:  Vec<Option<String>>,
}

impl Lit for Trace {
	fn hl(&mut self) -> &mut Option<Hl> {
		&mut self.hl
	}

	fn land(&mut self, ui: &mut Document, stream: usize, line: usize, spans: Spans) {
		if stream != 0 {
			return;
		}
		if let Some((el, text)) = self.lit.get(line) {
			code::paint_line(ui, *el, text, Some(&spans), &[]);
		}
	}
}

impl Trace {
	/// Draws frame `i` selected (rows, and the split's pane).
	fn select(&mut self, ui: &mut Document, i: usize) {
		self.sel = i;
		for (k, row) in self.rows.iter().enumerate() {
			if let Some(row) = *row {
				ui.toggle_class(row, "sel", k == i);
				ui.set_attr(row, "aria-selected", if k == i { "true" } else { "false" });
			}
		}
		for (k, pane) in self.panes.iter().enumerate() {
			if let Some(pane) = *pane {
				ui.toggle_class(pane, "sf-hidden", k != i);
			}
		}
		if let Some(empty) = self.nocode {
			let has = self.panes.get(i).copied().flatten().is_some();
			ui.toggle_class(empty, "sf-hidden", has);
		}
	}
}

/// Builds or patches a `stacktrace` node.
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	if pass.first {
		build(cx, node, m);
	}
	let p = Props(node.props());
	let data = Data::parse(p);
	let variant = Variant::parse(p.str("variant"));
	let prop = p.count("selected");
	let lang = p.str("lang").filter(|l| !l.is_empty()).map(str::to_owned);
	let el = m.el;
	let s = m.state::<Trace>();
	let Some(dom) = s.dom else { return };
	let ui = &mut *cx.ui;
	let n = data.frames.len();
	// The program's word wins once it changes; else the local pick stays.
	if prop != s.prop || pass.first {
		s.prop = prop;
		s.sel = prop.unwrap_or_else(|| data.first_app());
	}
	if n > 0 && s.sel >= n {
		s.sel = data.first_app();
	}
	let redraw = s
		.drawn
		.as_ref()
		.is_none_or(|(d, v)| *d != data || *v != variant);
	if !redraw {
		let sel = s.sel;
		s.select(ui, sel);
		return;
	}
	ui.set_attr(el, "data-variant", variant.name());
	// Head.
	ui.set_attr(dom.head, "data-variant", variant.name());
	if variant == Variant::Mono {
		ui.set_text(dom.kind, "");
		ui.set_text(dom.msg, &data.headline());
		ui.add_class(dom.icon, "sf-hidden");
		ui.add_class(dom.kind, "sf-hidden");
	} else {
		ui.remove_class(dom.icon, "sf-hidden");
		ui.toggle_class(dom.kind, "sf-hidden", data.kind.is_empty());
		ui.set_text(dom.kind, &data.kind);
		ui.set_text(dom.msg, &data.message);
	}
	let no_msg = ui.text_content(dom.msg).is_empty();
	ui.toggle_class(dom.msg, "sf-hidden", no_msg);
	// Mono keeps Copy in a foot, labeled; the others in the head, icon-only.
	let mono = variant == Variant::Mono;
	ui.append(if mono { dom.foot } else { dom.head }, dom.copy);
	ui.toggle_class(dom.foot, "sf-hidden", !mono);
	ui.toggle_class(dom.copy, "big", mono);
	let copy = if variant == Variant::Mono { "Copy" } else { "" };
	button::draw(ui, dom.copy, &Look {
		text: copy,
		icon: icons::named("copy"),
		variant: "quiet",
		size: "sm",
		..Look::default()
	});
	ui.set_attr(dom.copy, "title", tr!("stacktrace.copy_trace"));
	ui.set_attr(dom.copy, "aria-label", tr!("stacktrace.copy_trace"));
	// Body.
	s.rows = vec![None; n];
	s.panes = vec![None; n];
	s.lit.clear();
	s.hl = None;
	if variant != Variant::Split {
		s.nocode = None;
	}
	s.hrefs = data.frames.iter().map(Frame::href).collect();
	s.text = data.text();
	let sel = s.sel;
	if n > 0 && sel < n && !data.frames[sel].app {
		// A selected library frame shows: its fold opens.
		let first = (0..=sel)
			.rev()
			.take_while(|&k| !data.frames[k].app)
			.last()
			.unwrap_or(sel);
		if !s.open.contains(&first) {
			s.open.push(first);
		}
	}
	let roots = match variant {
		Variant::Mono => data
			.frames
			.iter()
			.enumerate()
			.map(|(i, f)| (Some(f.at_line()), i))
			.collect(),
		_ => vec![(None, 0)],
	};
	let roots = view::keyed_rows(
		ui,
		dom.body,
		roots.into_iter().map(|(id, i)| ((variant.name(), id), i)),
		|ui, _| {
			let root = ui.create(Tag::Div);
			ui.add_class(root, match variant {
				Variant::Frames => "sf-st-frames",
				Variant::Mono => "sf-st-frame",
				Variant::Split => "sf-st-split",
			});
			root
		},
	);
	for (root, i) in roots {
		match variant {
			Variant::Frames => draw_frames(ui, root, &data, s),
			Variant::Mono => {
				let f = &data.frames[i];
				ui.add_class(root, "mono");
				frame_attrs(ui, root, i, f);
				ui.set_text(root, &f.at_line());
				s.rows[i] = Some(root);
			},
			Variant::Split => draw_split(ui, root, &data, s),
		}
	}
	ui.toggle_class(dom.body, "sf-hidden", n == 0);
	s.select(ui, sel);
	// Highlight the split's excerpts as one run each.
	let mut started = None;
	if variant == Variant::Split && !s.lit.is_empty() {
		let grammar = lang.map(Grammar::Name).or_else(|| {
			data
				.frames
				.iter()
				.find(|f| f.code.is_some() && !f.file.is_empty())
				.map(|f| Grammar::Path(f.file.clone()))
		});
		if let Some(g) = grammar {
			let runs: Vec<Vec<String>> = data
				.frames
				.iter()
				.filter_map(|f| f.code.as_ref())
				.map(|c| c.lines.iter().map(|l| code::drawn(l).to_owned()).collect())
				.collect();
			let hl = Hl::start(g, [runs, Vec::new()]);
			started = Some(hl.generation());
			s.hl = Some(hl);
		}
	}
	s.drawn = Some((data, variant));
	if let Some(epoch) = started {
		code::poll::<Trace>(cx.ui, Rc::downgrade(cx.rc), el, node.id().to_owned(), epoch);
	}
}

/// Appends a `div.<class>` to `parent`.
fn div(ui: &mut Document, parent: NodeId, class: &str) -> NodeId {
	let el = ui.create(Tag::Div);
	ui.add_class(el, class);
	ui.append(parent, el);
	el
}

/// Appends a `span.<class>` with `text` to `parent`.
fn span(ui: &mut Document, parent: NodeId, class: &str, text: &str) -> NodeId {
	let el = ui.create(Tag::Span);
	ui.add_class(el, class);
	if !text.is_empty() {
		ui.append_text(el, text);
	}
	ui.append(parent, el);
	el
}

/// Marks `row` as frame `i`.
fn frame_attrs(ui: &mut Document, row: NodeId, i: usize, f: &Frame) {
	ui.set_attr(row, "data-frame", i.to_string());
	ui.set_attr(row, "role", "option");
	ui.toggle_class(row, "lib", !f.app);
	ui.set_attr(row, "title", f.location());
}

/// The location `dir/` `name` `:line` into `parent`.
fn location(ui: &mut Document, parent: NodeId, f: &Frame, col: bool) {
	let loc = span(ui, parent, "sf-st-loc", "");
	let (dir, name) = f
		.file
		.rsplit_once('/')
		.map_or(("", f.file.as_str()), |(d, n)| (d, n));
	if !dir.is_empty() {
		span(ui, loc, "dir", &format!("{dir}/"));
	}
	span(ui, loc, "name", name);
	if let Some(line) = f.line {
		let pos = match f.col.filter(|_| col) {
			Some(c) => format!(":{line}:{c}"),
			None => format!(":{line}"),
		};
		span(ui, loc, "pos", &pos);
	}
}

/// One `frames`-look row.
fn frame_row(ui: &mut Document, parent: NodeId, i: usize, f: &Frame) -> NodeId {
	let row = div(ui, parent, "sf-st-frame");
	frame_attrs(ui, row, i, f);
	let name = if f.func.is_empty() {
		"<anonymous>"
	} else {
		&f.func
	};
	span(ui, row, "sf-st-fn", name);
	location(ui, row, f, false);
	row
}

/// The `frames` look: app frames, library runs folded.
fn draw_frames(ui: &mut Document, list: NodeId, data: &Data, s: &mut Trace) {
	ui.set_attr(list, "role", "listbox");
	let mut i = 0;
	let groups = std::iter::from_fn(|| {
		let frame = data.frames.get(i)?;
		let first = i;
		i += 1;
		while !frame.app && data.frames.get(i).is_some_and(|f| !f.app) {
			i += 1;
		}
		Some(((frame.app, frame.at_line()), first..i))
	});
	let rows = view::keyed_rows(ui, list, groups, |ui, range| {
		let i = range.start;
		let f = &data.frames[i];
		if f.app {
			frame_row(ui, list, i, f)
		} else {
			div(ui, list, "sf-st-fold")
		}
	});
	for (fold, range) in rows {
		let i = range.start;
		if data.frames[i].app {
			frame_attrs(ui, fold, i, &data.frames[i]);
			s.rows[i] = Some(fold);
			continue;
		}
		let count = range.len();
		let open = s.open.contains(&i);
		ui.toggle_class(fold, "open", open);
		let mut parts =
			view::slots(ui, fold, [(Tag::Div, "sf-st-fold-head"), (Tag::Div, "sf-st-fold-body")]);
		let (head, _) = parts.next().expect("fold head");
		ui.set_attr(head, "role", "button");
		ui.set_attr(head, "data-fold", i.to_string());
		ui.set_attr(head, "aria-expanded", if open { "true" } else { "false" });
		let mut heading =
			view::slots(ui, head, [(Tag::Span, "sf-chev"), (Tag::Span, "sf-st-fold-label")]);
		let (chev, _) = heading.next().expect("fold chevron");
		ui.set_attr(chev, "aria-hidden", "true");
		chips::set_icon(ui, chev, icons::named("chev-r"));
		let label = tr!("stacktrace.library_frames", count = count);
		ui.set_text(heading.next().expect("fold label").0, &label);
		let (fold_body, _) = parts.next().expect("fold body");
		let frames = range.map(|k| (data.frames[k].at_line(), k));
		for (row, k) in view::keyed_rows(ui, fold_body, frames, |ui, &k| {
			frame_row(ui, fold_body, k, &data.frames[k])
		}) {
			frame_attrs(ui, row, k, &data.frames[k]);
			s.rows[k] = Some(row);
		}
	}
}

/// The `split` look: the frame list and the selected frame's excerpt.
fn draw_split(ui: &mut Document, split: NodeId, data: &Data, s: &mut Trace) {
	let mut parts = view::slots(ui, split, [(Tag::Div, "sf-st-list"), (Tag::Div, "sf-st-code")]);
	let (list, _) = parts.next().expect("frame list");
	let (code_el, _) = parts.next().expect("excerpts");
	ui.set_attr(list, "role", "listbox");
	let frames = data
		.frames
		.iter()
		.enumerate()
		.map(|(i, f)| (f.at_line(), (i, f)));
	for (row, (i, f)) in view::keyed_rows(ui, list, frames, |ui, &(_, f)| {
		let row = div(ui, list, "sf-st-frame");
		let name = if f.func.is_empty() {
			"<anonymous>"
		} else {
			&f.func
		};
		span(ui, row, "sf-st-fn", name);
		let (_, file) = f.file.rsplit_once('/').unwrap_or(("", f.file.as_str()));
		let at = match f.line {
			Some(l) => format!("{file}:{l}"),
			None => file.to_owned(),
		};
		span(ui, row, "sf-st-at", &at);
		row
	}) {
		frame_attrs(ui, row, i, f);
		s.rows[i] = Some(row);
	}
	let empty = *s.nocode.get_or_insert_with(|| {
		let empty = div(ui, code_el, "sf-st-nocode");
		ui.append_text(empty, &tr!("stacktrace.no_source_for_this_frame"));
		empty
	});
	let panes = data
		.frames
		.iter()
		.enumerate()
		.filter_map(|(i, f)| Some((f.at_line(), (i, f, f.code.as_ref()?))));
	for (pane, (i, _, c)) in view::keyed_rows(ui, code_el, panes, |ui, &(_, f, _)| {
		let pane = div(ui, code_el, "sf-st-pane");
		let path = div(ui, pane, "sf-st-path");
		location(ui, path, f, true);
		div(ui, pane, "sf-st-lines");
		pane
	}) {
		ui.set_attr(pane, "data-pane", i.to_string());
		let lines = ui.children(pane)[1];
		let last = c.start + c.lines.len() - 1;
		let width = code::digits(last);
		let rows = c
			.lines
			.iter()
			.enumerate()
			.map(|(k, line)| (c.start + k, (c.start + k, line)));
		for (row, (no, line)) in view::keyed_rows(ui, lines, rows, |ui, _| {
			let row = div(ui, lines, "sf-st-ln");
			span(ui, row, "sf-st-gut", "");
			span(ui, row, "sf-st-lt", "");
			row
		}) {
			ui.toggle_class(row, "err", c.mark == Some(no));
			ui.set_text(ui.children(row)[0], &format!("{no:>width$}"));
			let lt = ui.children(row)[1];
			code::paint_line(ui, lt, line, None, &[]);
			s.lit.push((lt, line.clone()));
		}
		s.panes[i] = Some(pane);
	}
	s.nocode = Some(empty);
}

/// Builds the skeleton and its pointer handlers.
fn build(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	let ui = &mut *cx.ui;
	let el = m.el;
	let head = div(ui, el, "sf-st-head");
	let icon = span(ui, head, "sf-st-ic", "");
	ui.set_attr(icon, "aria-hidden", "true");
	chips::set_icon(ui, icon, icons::named("x-circle"));
	let title = div(ui, head, "sf-st-title");
	let kind = span(ui, title, "sf-st-type", "");
	let msg = span(ui, title, "sf-st-msg", "");
	let copy = ui.create(Tag::Button);
	ui.add_class(copy, "sf-st-copy");
	ui.set_attr(copy, "data-act", "copy");
	ui.append(head, copy);
	let body = div(ui, el, "sf-st-body");
	let foot = div(ui, el, "sf-st-foot");
	ui.add_class(foot, "sf-hidden");
	m.state::<Trace>().dom = Some(Dom { head, icon, kind, msg, copy, body, foot });
	let id = node.id().to_owned();
	// Pointer-only: a press never takes focus.
	cx.on(el, EventKind::PointerDown, |_: &mut State, _ui, ev| {
		if ev.button == PointerButton::Primary {
			ev.keep_focus();
		}
	});
	let click_id = id.clone();
	cx.on(el, EventKind::Click, move |st: &mut State, ui, ev| {
		let Some(hit) = ui
			.inclusive_ancestors(ev.target)
			.take_while(|&n| n != el)
			.find(|&n| {
				ui.attr(n, "data-frame").is_some()
					|| ui.attr(n, "data-fold").is_some()
					|| ui.attr(n, "data-act").is_some()
			})
		else {
			return;
		};
		let num = |name: &str| {
			ui.attr(hit, name)
				.and_then(|v| v.text().and_then(|t| t.parse::<usize>().ok()))
		};
		let (frame, fold) = (num("data-frame"), num("data-fold"));
		let Some(s) = st
			.nodes
			.get_mut(&click_id)
			.and_then(|m| m.state.as_mut())
			.and_then(|s| s.downcast_mut::<Trace>())
		else {
			return;
		};
		ev.stop();
		if ui.attr(hit, "data-act").is_some() {
			let text = s.text.clone();
			st.out
				.push(Output::Copy { text, node: Some(click_id.clone()) });
			return;
		}
		if let Some(first) = fold {
			let open = ui.parent(hit).is_some_and(|f| !ui.has_class(f, "open"));
			if open {
				s.open.push(first);
			} else {
				s.open.retain(|&k| k != first);
			}
			if let Some(f) = ui.parent(hit) {
				ui.toggle_class(f, "open", open);
			}
			ui.set_attr(hit, "aria-expanded", if open { "true" } else { "false" });
			st.dirty = true;
			st.folded(ui, &click_id, open);
			return;
		}
		let Some(i) = frame else { return };
		if !st.host.listens {
			return;
		}
		if s.sel != i {
			s.select(ui, i);
			st.dirty = true;
		}
		st.event(json!({ "ev": "select", "id": click_id, "item": i }));
	});
	cx.on(el, EventKind::DblClick, move |st: &mut State, ui, ev| {
		let Some(hit) = ui
			.inclusive_ancestors(ev.target)
			.take_while(|&n| n != el)
			.find(|&n| ui.attr(n, "data-frame").is_some())
		else {
			return;
		};
		let Some(i) = ui
			.attr(hit, "data-frame")
			.and_then(|v| v.text().and_then(|t| t.parse::<usize>().ok()))
		else {
			return;
		};
		let href = st
			.nodes
			.get(&id)
			.and_then(|m| m.get::<Trace>())
			.and_then(|s| s.hrefs.get(i).cloned().flatten());
		ev.stop();
		if st.host.listens {
			st.event(json!({ "ev": "activate", "id": id, "item": i }));
		}
		if let Some(target) = href {
			st.out.push(Output::Open { target, mods: ev.mods });
		}
	});
}
