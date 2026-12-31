//! `trace` (`docs/src/elements/work.md`): an agent's steps as data: a
//! trace, a chain of thought, a reasoning block with its sources, a queue.
//!
//! Each of `lines` is one step (icon, title, target, detail, status,
//! time, sources). A child whose `key` (else id) is a line's `id` is that
//! line's expanded content: the kind places it under the line, shown while
//! the line is open. Other children are the body: the prose of a `card`,
//! below the lines in the other variants.
//!
//! DOM: `div.sf-trace.{rail|summary|card}.st-<status>[.open] >
//! [div.sf-trace-head (summary and card, and a rail with a `title`) >
//! [span.sf-trace-g, span.sf-trace-title, span.sf-trace-n, span.sf-trace-sp,
//! span.sf-trace-time, span.sf-chev], div.sf-trace-fold > div.sf-trace-in >
//! [div.sf-trace-lines > div.sf-trace-line.st-<status>[.has-body][.open]
//! [.last] > [div.sf-trace-row > [span.sf-trace-g, span.sf-trace-t >
//! (span.sf-trace-title, span.sf-trace-target), span.sf-trace-time,
//! span.sf-chev], div.sf-trace-detail, div.sf-trace-srcs, div.sf-trace-body >
//! div.sf-trace-in (the line's children)], div.sf-trace-prose (the body),
//! div.sf-trace-srcs]]`. A source chip is `button.sf-trace-src[data-hue]`.
//!
//! Open state is local and immediate, like a card's fold: a click on the
//! head or on a line with content flips it, remembers it by line id (the
//! head under no id) and sends `toggle` with `item` (the line id, absent for
//! the head) and `open`; a program `open` that changes from what was last
//! drawn wins again. Source chips open their `href` ([`Output::Open`]).
//! Inert surfaces draw but neither flip nor send.

use std::collections::HashMap;

use serde_json::{Value, json};
use stencil_i18n::tr;
use stencil_term::{Node, surface::Derived};
use stencil_ui::{Document, EventKind, NodeId, Tag};
use tern_icons::Icon;

use crate::{
	clock::{self, Format, Timer},
	icons,
	kinds::chips,
	props::Props,
	text::{self, Span},
	view::{self, Cx, Mounted, Output, Pass, State},
};

/// Statuses a line and the trace know.
const STATUSES: &[&str] = &["pending", "running", "done", "error"];

/// Variants, the default first.
const VARIANTS: &[&str] = &["rail", "summary", "card"];

/// Hues a source chip's dot takes (`data-hue`), picked by its site.
const HUES: u64 = 6;

/// A drawn trace.
#[derive(Default)]
struct Trace {
	/// The fold holding lines, body and sources.
	fold:      Option<NodeId>,
	/// The head (when drawn).
	head:      Option<NodeId>,
	/// The prose slot (children not keyed to a line).
	prose:     Option<NodeId>,
	/// Line id → its element, its row and its content slot.
	lines:     HashMap<String, (NodeId, NodeId, NodeId)>,
	/// Local open choices by line id (`""`: the head).
	local:     HashMap<String, bool>,
	/// The program's `open` last drawn, by line id (`""`: the head).
	prop:      HashMap<String, Option<bool>>,
	/// Line id → (sent `age`, surface clock it arrived at): a resent equal
	/// age keeps counting.
	anchors:   HashMap<String, (f64, u64)>,
	/// The timer keys this trace holds in the view's table.
	timers:    Vec<String>,
	/// Children placed, by slot, in the last pass.
	kids:      Vec<String>,
	/// Whether the head folds the trace.
	folds:     bool,
	/// The variant's open default for the head.
	open_by:   bool,
	/// Props epoch last built.
	props:     Derived<()>,
	/// Monotonic build generation so `reconcile_children` replaces `el_`'s
	/// parts.
	build_seq: u64,
}

impl Trace {
	/// Whether item `item` (`""`: the head) is open.
	fn open(&self, item: &str, default: bool) -> bool {
		self
			.local
			.get(item)
			.copied()
			.or_else(|| self.prop.get(item).copied().flatten())
			.unwrap_or(default)
	}
}

/// Creates a `tag` element with `class` under `parent`.
fn el(ui: &mut Document, parent: NodeId, tag: Tag, class: &str) -> NodeId {
	let e = ui.create(tag);
	ui.add_class(e, class);
	ui.append(parent, e);
	e
}

/// The status named by `p`'s `status`, `pending` when unknown.
fn status(p: Props<'_>) -> &'static str {
	let s = p.str("status").unwrap_or_default();
	STATUSES
		.iter()
		.copied()
		.find(|st| *st == s)
		.unwrap_or("pending")
}

/// Builds or patches a trace (see the module docs).
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	let epoch = cx.doc().node_epoch(node);
	let force = cx.st.look.force;
	let props_due = pass.first || {
		let s = m.state::<Trace>();
		if force {
			s.props.clear();
		}
		if s.props.get(epoch).is_none() {
			s.props.set(epoch, ());
			true
		} else {
			false
		}
	};
	if props_due {
		build(cx, node, m, pass.first);
	}
	place(cx, node, m);
}

/// Releases the trace's timers.
pub fn unmount(st: &mut State, m: &Mounted) {
	if let Some(s) = m.get::<Trace>() {
		for key in &s.timers {
			st.clocks.timers.remove(key);
		}
	}
}

/// A line read from `lines`.
struct Line<'a> {
	/// Its `id` (else its index).
	id:     String,
	/// Its props.
	p:      Props<'a>,
	/// Its known status.
	status: &'static str,
}

/// Draws everything from props (children are placed after, by [`place`]).
#[expect(clippy::too_many_lines, reason = "one pass over the trace's parts")]
fn build(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, first: bool) {
	let p = Props(node.props());
	let id = node.id().to_owned();
	let variant = p
		.str("variant")
		.filter(|v| VARIANTS.contains(v))
		.unwrap_or("rail");
	let st = status(p);
	let lines: Vec<Line<'_>> = p
		.arr("lines")
		.iter()
		.enumerate()
		.filter_map(|(i, v)| {
			let lp = Props(v.as_object()?);
			let id = lp.str("id").map_or_else(|| i.to_string(), str::to_owned);
			Some(Line { id, p: lp, status: status(lp) })
		})
		.collect();
	let el_ = m.el;
	let now = cx.env.now;
	let clock_ms = cx.env.surfaces.clock();
	// Children keyed to lines.
	let keyed: Vec<String> = child_keys(cx, node)
		.into_iter()
		.filter_map(|(_, key)| key)
		.collect();

	// Free the slots' children before the rebuild drops the slots.
	let s = m.state::<Trace>();
	for kid in std::mem::take(&mut s.kids) {
		if let Some(k) = cx.st.nodes.get(&kid) {
			cx.ui.lift(k.el);
		}
	}
	for key in std::mem::take(&mut s.timers) {
		cx.st.clocks.timers.remove(&key);
	}
	// The program's `open`s: one that changed from what was drawn wins.
	let mut props: Vec<(String, Option<bool>)> = vec![(String::new(), p.bool("open"))];
	props.extend(lines.iter().map(|l| (l.id.clone(), l.p.bool("open"))));
	for (item, open) in props {
		let was = s.prop.insert(item.clone(), open);
		if !first && was.is_some_and(|w| w != open) {
			s.local.remove(&item);
		}
	}
	s.folds = variant != "rail";
	s.open_by = variant != "summary";
	s.lines.clear();
	s.build_seq = s.build_seq.wrapping_add(1);
	let build_seq = s.build_seq;
	let (folds, open_by) = (s.folds, s.open_by);
	let head_open = !folds || s.open("", open_by);

	let ui = &mut *cx.ui;
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	enum TopPart {
		Head(u64),
		Fold(u64),
	}
	let has_head = !(variant == "rail" && p.text("title").is_empty());
	let mut top_rows = Vec::with_capacity(2);
	if has_head {
		top_rows.push((el_, TopPart::Head(build_seq), ()));
	}
	top_rows.push((el_, TopPart::Fold(build_seq), ()));
	let mut head = None;
	let mut fold_el = None;
	ui.reconcile_children(
		el_,
		top_rows,
		|ui, parent, part, _| {
			let node = ui.create(Tag::Div);
			match part {
				TopPart::Head(_) => {
					ui.add_class(node, "sf-trace-head");
					head = Some(node);
				},
				TopPart::Fold(_) => {
					ui.add_class(node, "sf-trace-fold");
					fold_el = Some(node);
				},
			}
			ui.append(parent, node);
			node
		},
		|_, _, _, _| {},
	);
	for v in VARIANTS {
		ui.toggle_class(el_, v, *v == variant);
	}
	for x in STATUSES {
		ui.toggle_class(el_, &format!("st-{x}"), *x == st);
	}
	ui.toggle_class(el_, "open", head_open);
	// `title` is the card's head here, not the common tooltip.
	ui.remove_attr(el_, "title");
	ui.set_attr(el_, "role", "group");

	let mut timers: Vec<(String, NodeId, Timer)> = Vec::new();
	// Trace-level time: live while running, else what it took.
	#[expect(clippy::cast_precision_loss, reason = "ms ages far below 2^52")]
	let age = node.age_at(clock_ms).map(|a| a as f64);
	let took = p.num("took");
	let live = matches!(st, "running" | "pending");
	let head_fmt = if variant == "card" {
		Format::Clock
	} else {
		Format::Short
	};
	let head_timer = match (live, age, took) {
		(true, Some(a), _) => Some(Timer::new(now, a, None, head_fmt)),
		(false, _, Some(t)) | (false, Some(t), None) => Some(Timer::new(now, t, Some(t), head_fmt)),
		_ => None,
	};

	// Head.
	let title = p.text("title");
	let head = head.map(|h| {
		let g = el(ui, h, Tag::Span, "sf-trace-g");
		ui.set_attr(g, "aria-hidden", "true");
		let t = el(ui, h, Tag::Span, "sf-trace-title");
		let summary = p.text("summary");
		let words: Vec<Span> = match variant {
			"summary" if !summary.is_empty() => summary,
			"summary" => vec![Span::plain(&derived(st, took.or(age)))],
			_ if !title.is_empty() => title,
			_ if !live => match took.or(age) {
				Some(ms) => vec![Span::plain(&tr!("trace.thought_for", duration = human(ms)))],
				None => vec![Span::plain(&tr!("trace.reasoning"))],
			},
			_ => vec![Span::plain(&tr!("trace.reasoning"))],
		};
		if st == "running" {
			text::effect(ui, t, "shimmer");
		}
		text::append(ui, t, &words);
		match variant {
			"summary" => {
				status_glyph(ui, g, st, None);
				if !lines.is_empty() {
					let n = el(ui, h, Tag::Span, "sf-trace-n");
					ui.append_text(n, &tr!("trace.steps", count = lines.len()));
				}
			},
			"card" => {
				let icon = p
					.str("icon")
					.and_then(icons::named)
					.unwrap_or(Icon::Lightbulb);
				status_glyph(ui, g, st, Some(icon));
			},
			_ => {
				let icon = p.str("icon").and_then(icons::named);
				status_glyph(ui, g, st, icon);
			},
		}
		el(ui, h, Tag::Span, "sf-trace-sp");
		if (variant == "rail" || live)
			&& let Some(t) = &head_timer
		{
			let te = el(ui, h, Tag::Span, "sf-trace-time");
			ui.set_text(te, &t.text(now));
			ui.set_attr(te, "role", "timer");
			if t.stopped.is_none() {
				timers.push((id.clone(), te, *t));
			}
		}
		if folds {
			let chev = el(ui, h, Tag::Span, "sf-chev");
			ui.set_attr(chev, "aria-hidden", "true");
			chips::set_icon(ui, chev, Some(Icon::Chev));
			ui.set_attr(h, "role", "button");
			ui.set_attr(h, "aria-expanded", if head_open { "true" } else { "false" });
		}
		h
	});

	// Fold: lines, prose, sources.
	let fold = fold_el.expect("fold element");
	let inner = el(ui, fold, Tag::Div, "sf-trace-in");
	let mut drawn: Vec<(String, NodeId, NodeId, NodeId)> = Vec::with_capacity(lines.len());
	let mut chips_out: Vec<(NodeId, String)> = Vec::new();
	if !lines.is_empty() {
		let list = el(ui, inner, Tag::Div, "sf-trace-lines");
		ui.set_attr(list, "role", "list");
		let s = m.state::<Trace>();
		let mut anchors = HashMap::with_capacity(lines.len());
		for (i, line) in lines.iter().enumerate() {
			let lp = line.p;
			let has_body = keyed.contains(&line.id);
			let open = has_body && s.open(&line.id, false);
			let le = el(ui, list, Tag::Div, "sf-trace-line");
			ui.set_attr(le, "role", "listitem");
			ui.add_class(le, &format!("st-{}", line.status));
			ui.toggle_class(le, "has-body", has_body);
			ui.toggle_class(le, "open", open);
			ui.toggle_class(le, "last", i + 1 == lines.len());
			let row = el(ui, le, Tag::Div, "sf-trace-row");
			let g = el(ui, row, Tag::Span, "sf-trace-g");
			ui.set_attr(g, "aria-hidden", "true");
			status_glyph(ui, g, line.status, lp.str("icon").and_then(icons::named));
			let t = el(ui, row, Tag::Span, "sf-trace-t");
			let title = lp.text("title");
			if !title.is_empty() {
				let te = el(ui, t, Tag::Span, "sf-trace-title");
				if line.status == "running" {
					text::effect(ui, te, "shimmer");
				}
				text::append(ui, te, &title);
			}
			let target = lp.text("target");
			if !target.is_empty() {
				let te = el(ui, t, Tag::Span, "sf-trace-target");
				text::append(ui, te, &target);
				ui.set_attr(te, "title", text::plain(&target));
			}
			// Time: the running line's live timer, a settled one's took.
			let sent_age = lp.num("age");
			let timer = match (line.status, sent_age, lp.num("took")) {
				("running", Some(a), _) => {
					let at = match s.anchors.get(&line.id) {
						Some(&(was, at)) if was.to_bits() == a.to_bits() => at,
						_ => clock_ms,
					};
					anchors.insert(line.id.clone(), (a, at));
					#[expect(clippy::cast_precision_loss, reason = "ms far below 2^52")]
					let aged = a + clock_ms.saturating_sub(at) as f64;
					Some(Timer::new(now, aged, None, Format::Short))
				},
				("running" | "pending", ..) => None,
				(_, _, Some(t)) | (_, Some(t), None) => {
					Some(Timer::new(now, t, Some(t), Format::Short))
				},
				_ => None,
			};
			if let Some(timer) = timer {
				let te = el(ui, row, Tag::Span, "sf-trace-time");
				ui.set_text(te, &timer.text(now));
				ui.set_attr(te, "role", "timer");
				if timer.stopped.is_none() {
					timers.push((format!("{id}\u{1f}{i}"), te, timer));
				}
			}
			ui.set_attr(
				row,
				"aria-label",
				format!("{}{}, {}", text::plain(&title), spaced(&text::plain(&target)), line.status),
			);
			if has_body {
				let chev = el(ui, row, Tag::Span, "sf-chev");
				ui.set_attr(chev, "aria-hidden", "true");
				chips::set_icon(ui, chev, Some(Icon::Chev));
				ui.set_attr(row, "role", "button");
				ui.set_attr(row, "aria-expanded", if open { "true" } else { "false" });
			}
			let detail = lp.text("detail");
			if !detail.is_empty() {
				let d = el(ui, le, Tag::Div, "sf-trace-detail");
				text::append(ui, d, &detail);
			}
			chips_out.extend(sources(ui, le, lp.arr("sources"), false));
			let body = el(ui, le, Tag::Div, "sf-trace-body");
			let slot = el(ui, body, Tag::Div, "sf-trace-in");
			drawn.push((line.id.clone(), le, row, slot));
		}
		s.anchors = anchors;
	}
	let prose = el(ui, inner, Tag::Div, "sf-trace-prose");
	chips_out.extend(sources(ui, inner, p.arr("sources"), true));

	// Handlers.
	if let Some(h) = head.filter(|_| folds) {
		on_toggle(cx, h, &id, None);
	}
	for (item, _, row, _) in &drawn {
		if keyed.iter().any(|k| k == item) {
			on_toggle(cx, *row, &id, Some(item.clone()));
		}
	}
	for (chip, href) in chips_out {
		cx.on(chip, EventKind::Click, move |st: &mut State, _, ev| {
			st.out
				.push(Output::Open { target: href.clone(), mods: ev.mods });
			st.dirty = true;
			ev.stop();
		});
	}
	let s = m.state::<Trace>();
	s.fold = Some(fold);
	s.head = head;
	s.prose = Some(prose);
	s.lines = drawn
		.into_iter()
		.map(|(item, le, row, slot)| (item, (le, row, slot)))
		.collect();
	for (key, te, t) in timers {
		s.timers.push(key.clone());
		cx.st.clocks.timers.insert(key, (te, t));
	}
}

/// `(child id, its line id when keyed to a line of `node`)`, in order.
fn child_keys(cx: &Cx<'_>, node: &Node) -> Vec<(String, Option<String>)> {
	let line_ids: Vec<String> = Props(node.props())
		.arr("lines")
		.iter()
		.enumerate()
		.filter_map(|(i, v)| {
			let o = v.as_object()?;
			Some(
				o.get("id")
					.and_then(Value::as_str)
					.map_or_else(|| i.to_string(), str::to_owned),
			)
		})
		.collect();
	let doc = cx.doc();
	node
		.children()
		.iter()
		.map(|c| {
			let c: &str = c;
			let key = doc
				.get(c)
				.and_then(|n| Props(n.props()).str("key"))
				.unwrap_or(c);
			let line = line_ids.iter().any(|l| l == key).then(|| key.to_owned());
			(c.to_owned(), line)
		})
		.collect()
}

/// Places the children: those keyed to a line under it, the rest in the
/// prose slot.
fn place(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	let keys = child_keys(cx, node);
	let s = m.state::<Trace>();
	let slots: Vec<(String, NodeId)> = s
		.lines
		.iter()
		.map(|(k, (_, _, slot))| (k.clone(), *slot))
		.collect();
	let prose = s.prose;
	let mut kids = Vec::with_capacity(keys.len());
	for (item, slot) in slots {
		let ids: Vec<&str> = keys
			.iter()
			.filter(|(_, line)| line.as_deref() == Some(&item))
			.map(|(c, _)| c.as_str())
			.collect();
		kids.extend(cx.place_children(slot, &ids));
	}
	if let Some(prose) = prose {
		let ids: Vec<&str> = keys
			.iter()
			.filter(|(_, line)| line.is_none())
			.map(|(c, _)| c.as_str())
			.collect();
		let placed = cx.place_children(prose, &ids);
		cx.ui.toggle_class(prose, "sf-hidden", placed.is_empty());
		kids.extend(placed);
	}
	m.state::<Trace>().kids.clone_from(&kids);
	m.kids = kids;
	m.slot = prose;
}

/// Subscribes a click on `target` to flip `item` (`None`: the head).
fn on_toggle(cx: &mut Cx<'_>, target: NodeId, id: &str, item: Option<String>) {
	let id = id.to_owned();
	cx.on(target, EventKind::Click, move |st: &mut State, ui, ev| {
		if ev.mods.primary || view::click_selected(ui) {
			return;
		}
		flip(st, ui, &id, item.as_deref());
	});
}

/// Flips `item` of trace `id` as a click does: at once, remembered, told.
fn flip(st: &mut State, ui: &mut Document, id: &str, item: Option<&str>) {
	if !st.host.listens {
		return;
	}
	let Some(m) = st.nodes.get_mut(id) else {
		return;
	};
	let el_ = m.el;
	let kids = m.kids.clone();
	let s = m.state::<Trace>();
	let key = item.unwrap_or_default();
	let open = match item {
		Some(_) => !s.open(key, false),
		None => !s.open("", s.open_by),
	};
	s.local.insert(key.to_owned(), open);
	if let Some(item) = item {
		if let Some(&(le, row, _)) = s.lines.get(item) {
			ui.toggle_class(le, "open", open);
			ui.set_attr(row, "aria-expanded", if open { "true" } else { "false" });
		}
	} else {
		ui.toggle_class(el_, "open", open);
		if let Some(h) = s.head {
			ui.set_attr(h, "aria-expanded", if open { "true" } else { "false" });
		}
	}
	let mut ev = json!({ "ev": "toggle", "id": id, "open": open });
	if let Some(item) = item {
		ev["item"] = Value::String(item.to_owned());
	}
	st.refit_below(&kids);
	st.event(ev);
	st.refit.push(id.to_owned());
	st.dirty = true;
	st.folded(ui, id, open);
}

/// Fills glyph holder `g`: the status's own glyph (running ring, error
/// cross), else `icon`, else a check or a hollow dot.
fn status_glyph(ui: &mut Document, g: NodeId, status: &str, icon: Option<Icon>) {
	match (status, icon) {
		("running", None) => {
			el(ui, g, Tag::I, "sf-trace-spin");
		},
		("error", _) => {
			chips::append_icon(ui, g, Icon::XCircle);
		},
		(_, Some(icon)) => {
			chips::append_icon(ui, g, icon);
		},
		("done", None) => {
			chips::append_icon(ui, g, Icon::Check);
			ui.add_class(g, "tick");
		},
		_ => {
			el(ui, g, Tag::I, "hollow");
		},
	}
}

/// Appends a row of source chips for `list` under `parent` (`label`: led by
/// "Sources"); returns the chips that link somewhere and their `href`.
fn sources(
	ui: &mut Document,
	parent: NodeId,
	list: &[Value],
	label: bool,
) -> Vec<(NodeId, String)> {
	let items: Vec<Props<'_>> = list
		.iter()
		.filter_map(|v| v.as_object().map(Props))
		.collect();
	let mut linked = Vec::new();
	if items.is_empty() {
		return linked;
	}
	let row = el(ui, parent, Tag::Div, "sf-trace-srcs");
	if label {
		let l = el(ui, row, Tag::Span, "sf-trace-srcs-l");
		ui.append_text(l, &tr!("trace.sources"));
	}
	for src in items {
		let href = src.str("href").unwrap_or_default();
		let site = src.str("site").map_or_else(|| site_of(href), str::to_owned);
		let title = src.str("title").unwrap_or_default();
		let chip = el(ui, row, Tag::Button, "sf-trace-src");
		let dot = el(ui, chip, Tag::I, "dot");
		ui.set_attr(dot, "aria-hidden", "true");
		ui.set_attr(chip, "data-hue", (hash(&site) % HUES).to_string());
		let name = if site.is_empty() { title } else { &site };
		ui.append_text(chip, name);
		if !href.is_empty() {
			linked.push((chip, href.to_owned()));
		}
		let tip = match (title.is_empty(), href.is_empty()) {
			(false, false) => format!("{title}\n{href}"),
			(false, true) => title.to_owned(),
			(true, false) => href.to_owned(),
			(true, true) => String::new(),
		};
		if !tip.is_empty() {
			ui.set_attr(chip, "title", tip);
		}
		ui.set_attr(chip, "aria-label", tr!("trace.open_named", name = name));
	}
	linked
}

/// `https://www.pnpm.io/x` → `pnpm.io`.
fn site_of(href: &str) -> String {
	let rest = href.split_once("://").map_or(href, |(_, r)| r);
	let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
	host.strip_prefix("www.").unwrap_or(host).to_owned()
}

/// FNV-1a of `s`.
fn hash(s: &str) -> u64 {
	stencil_hash::fnv1a_64(s.as_bytes())
}

/// " target" when `t` is not empty.
fn spaced(t: &str) -> String {
	if t.is_empty() {
		String::new()
	} else {
		format!(" {t}")
	}
}

/// A duration for prose: `12s`, `2m 05s`.
fn human(ms: f64) -> String {
	if ms < 60_000.0 {
		format!("{:.0}s", (ms / 1000.0).floor().max(1.0))
	} else {
		clock::format(ms, Format::Short)
	}
}

/// The summary line a `summary` trace derives from its status and time.
fn derived(status: &str, ms: Option<f64>) -> String {
	match (status, ms) {
		("running", _) => tr!("trace.working").into_owned(),
		("pending", _) => tr!("trace.queued").into_owned(),
		("error", Some(ms)) => tr!("trace.failed_after", duration = human(ms)),
		("error", None) => tr!("trace.failed").into_owned(),
		(_, Some(ms)) => tr!("trace.worked_for", duration = human(ms)),
		_ => tr!("trace.done").into_owned(),
	}
}
