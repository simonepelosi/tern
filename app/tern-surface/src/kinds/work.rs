//! `checklist` and `agent` (`docs/src/elements/work.md`): omp's todo list
//! and subagent rows as live data.
//!
//! `checklist` DOM, by `mode`:
//! - `full` (default): `div.sf-checklist.full > div.sf-ck-phase[.done]
//!   [.folded] > [div.sf-ck-ph(role=button) > svg.sf-ring + span.t + span.n] +
//!   div.sf-ck-items > div.sf-ck-item.st-<status>[.fresh] > [span.sf-ck-g,
//!   span.sf-ck-t, div.sf-ck-note]`. A lone untitled phase drops its phase row.
//!   Completed phases fold to their row; a click on the row unfolds it (local
//!   state by phase id).
//! - `hud`: `div.sf-checklist.hud[.open] > button.sf-ck-pill > svg.sf-ring +
//!   span.t (the active item) + span.n` over a glass `div.sf-ck-pop` holding
//!   the `full` list; a click opens or closes the popover and tells the program
//!   (`activate`, item `hud`), as input outside the checklist closing it does
//!   ([`stencil_ui::Document::show_top_layer`]). The pill stays between draws:
//!   a new active item swaps in where the CSS asks (`--sf-swap`,
//!   `view::swap_text`), the count changes as text (so a CSS text effect can
//!   roll it) and the ring's fill moves on by its transition.
//! - `reminder`: `div.sf-checklist.reminder[.open] > [div.sf-ck-rh` (role
//!   button: icon, `span.t` "4 todos still open", `span.n` with the `note`,
//!   chevron) `+ div.sf-ck-items]` (the open items only, disclosed on click).
//!
//! Items that turned `done` since the last draw get `.fresh`: the check
//! scales in and the strike draws once, never again on redraws.
//!
//! `agent` DOM: `div.sf-agent.st-<status>[.collapsible][.collapsed] >
//! [div.sf-agent-row(role=button when collapsible) > span.sf-agent-g +
//! span.sf-agent-name + span.sf-badge… + span.sf-agent-task + span.sf-sp +
//! span.sf-agent-stats > (span.tools, span.req, span.sf-agent-meter,
//! span.cost, span.time)] + div.sf-agent-now (running: tool icon, name,
//! shimmering intent, the tool's timer; or the retry countdown) +
//! div.sf-agent-kids (children)]`. The row's timer runs in the view's table
//! under the node id; the tool/retry timer under [`sub_timer`]. Each starts
//! from its nested `age` advanced since that age last changed
//! (`Node::nested_age_at`), so redraws for other props keep counting. The
//! node's hover card opens over the row only ([`card_host`]), not over its
//! children; the task then shows no `title` tooltip of its own.
//!
//! A status draws its fleet glyph ([`crate::fleet`]): `failed` ▲,
//! `aborted` ■, `running` ● (pulsing), `done` ✓, `pending` ○; one at rest
//! (`idle`, `parked`) a quiet ring.
//!
//! An unfolded agent (`open`, its thread) is `.open`: its row heads a card
//! (the glyph becomes a pill with the state's word) over its children,
//! omp's `omp.agent.tail` (`omp.agent.ev` rows by `state`), `.out` and
//! `.acts` (buttons, each `[data-click]` with its click action's name, so
//! the sheet puts Fold in the head and Kill at the end). Kill asks to be
//! pressed again within [`KILL_GUARD_MS`] before its action goes
//! (`.armed[data-confirm]`). A bumped `reveal` asks the host to scroll the
//! row into view ([`Output::Reveal`]) and focuses it; Escape there folds
//! the thread (its Fold button's action) and gives focus back.

use std::collections::HashSet;

use serde_json::Value;
use stencil_i18n::tr;
use stencil_term::{Kind, Node, RevealAt, surface::Derived};
use stencil_ui::{
	Document, EventKind, Key, NodeId, SvgElement, Tag,
	css::{Length, Property as P, Value as CssValue},
	top_layer::{InputTrap, LayerTier},
};
use tern_icons::Icon;

use crate::{
	clock::{Format, Timer},
	fleet::Status,
	icons,
	kinds::{chips, layout, meter},
	props::Props,
	text::{self, Span},
	view::{self, Cx, FitWhen, LocalKey, Mounted, Output, Pass, State, local_key},
};

/// Builds or patches a `checklist` or `agent`.
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	match node.kind() {
		Kind::Checklist => checklist(cx, node, m),
		Kind::Agent => agent(cx, node, m, pass),
		_ => {},
	}
}

/// Creates a `tag` element with `class` under `parent`.
fn el(ui: &mut Document, parent: NodeId, tag: Tag, class: &str) -> NodeId {
	let e = ui.create(tag);
	ui.add_class(e, class);
	ui.append(parent, e);
	e
}

/// A 14px progress ring for `done` of `total` (`success` fill): the `svg`
/// and its fill circle.
fn ring(ui: &mut Document, parent: NodeId, done: usize, total: usize) -> [NodeId; 2] {
	let svg = el(ui, parent, Tag::Svg, "sf-ring");
	ui.set_attr(svg, "viewBox", "0 0 16 16");
	ui.set_attr(svg, "aria-hidden", "true");
	let track = el(ui, svg, Tag::SvgElement(SvgElement::Circle), "tr");
	let fill = el(ui, svg, Tag::SvgElement(SvgElement::Circle), "fl");
	for c in [track, fill] {
		ui.set_attr(c, "cx", "8");
		ui.set_attr(c, "cy", "8");
		ui.set_attr(c, "r", "6");
		ui.set_attr(c, "fill", "none");
	}
	ui.set_attr(fill, "pathLength", "1");
	ui.set_attr(fill, "transform", "rotate(-90 8 8)");
	fill_ring(ui, [svg, fill], done, total);
	[svg, fill]
}

/// Fills [`ring`] `[svg, fill]` to `done` of `total`; a ring drawn before
/// moves there by its CSS transition.
fn fill_ring(ui: &mut Document, [svg, fill]: [NodeId; 2], done: usize, total: usize) {
	#[expect(clippy::cast_precision_loss, reason = "small counts")]
	let frac = if total == 0 {
		0.0
	} else {
		done as f32 / total as f32
	};
	ui.style(fill)
		.set(P::StrokeDasharray, CssValue::Dashes([Length::Px(frac), Length::Px(1.0)].into()));
	ui.toggle_class(svg, "full", total > 0 && done == total);
}

// ─── checklist ─────────────────────────────────────────────────────────────

/// One item as drawn.
struct Item {
	/// Its id.
	id:     String,
	/// Its text.
	text:   Vec<Span>,
	/// `pending`, `active`, `done`, `dropped` or `blocked`.
	status: String,
	/// The note under it.
	note:   Vec<Span>,
}

/// One phase as read.
struct Phase {
	/// Its id.
	id:        String,
	/// Its title.
	title:     Vec<Span>,
	/// Its items.
	items:     Vec<Item>,
	/// The program folds it.
	collapsed: Option<bool>,
}

impl Phase {
	/// Items done or dropped, and the total.
	fn progress(&self) -> (usize, usize) {
		let done = self
			.items
			.iter()
			.filter(|i| matches!(i.status.as_str(), "done" | "dropped"))
			.count();
		(done, self.items.len())
	}
}

/// A drawn checklist.
#[derive(Default)]
struct Checklist {
	/// Items drawn done (freshly done ones animate once).
	done:  HashSet<String>,
	/// Whether it was drawn before.
	drawn: bool,
	/// Phase folds the user flipped (id → folded).
	folds: Vec<(String, bool)>,
	/// Reminder or HUD popover open.
	open:  bool,
	/// The props last drawn (redraws after a local flip).
	last:  Option<Value>,
	/// The HUD pill, kept between draws: its text and count change in place
	/// (as the CSS asks: a swap, a roll) and its ring fills on.
	pill:  Option<Pill>,
	/// The text the pill shows.
	shown: Vec<Span>,
}

/// A HUD checklist's drawn pill.
#[derive(Clone, Copy)]
struct Pill {
	/// `button.sf-ck-pill`.
	el:   NodeId,
	/// [`ring`]'s `svg` and fill.
	ring: [NodeId; 2],
	/// `span.t`, the active item.
	t:    NodeId,
	/// `span.n`, the count.
	n:    NodeId,
}

/// Reads the `phases` prop.
fn phases(p: Props<'_>) -> Vec<Phase> {
	p.arr("phases")
		.iter()
		.filter_map(|ph| {
			let ph = Props(ph.as_object()?);
			let items = ph
				.arr("items")
				.iter()
				.filter_map(|it| {
					let it = Props(it.as_object()?);
					Some(Item {
						id:     it.str("id")?.to_owned(),
						text:   it.text("text"),
						status: it.str("status").unwrap_or("pending").to_owned(),
						note:   it.text("note"),
					})
				})
				.collect();
			Some(Phase {
				id: ph.str("id").unwrap_or_default().to_owned(),
				title: ph.text("title"),
				items,
				collapsed: ph.bool("collapsed"),
			})
		})
		.collect()
}

/// Draws a checklist (see the module docs).
fn checklist(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	// A HUD's popover is bounded by the pane ([`fit`]).
	let hud = Props(node.props()).str("mode") == Some("hud");
	m.fit = hud.then_some(FitWhen { resize: true, ..FitWhen::default() });
	let value = Value::Object(node.props().clone());
	m.state::<Checklist>().last = Some(value);
	draw_checklist(cx.ui, m, node.id(), cx.rc);
}

/// (Re)draws a checklist from its last props; the old text a HUD pill
/// swaps out leaves on its own ([`view::swap_text`]).
fn draw_checklist(
	ui: &mut Document,
	m: &mut Mounted,
	id: &str,
	rc: &std::rc::Rc<std::cell::RefCell<State>>,
) {
	let root = m.el;
	let s = m.state::<Checklist>();
	let Some(Value::Object(props)) = s.last.clone() else {
		return;
	};
	let p = Props(&props);
	let mode = p.str("mode").unwrap_or("full");
	for m in ["full", "hud", "reminder"] {
		ui.toggle_class(root, m, m == mode);
	}
	let phases = phases(p);
	let fresh: HashSet<String> = phases
		.iter()
		.flat_map(|ph| ph.items.iter())
		.filter(|i| i.status == "done" && s.drawn && !s.done.contains(&i.id))
		.map(|i| i.id.clone())
		.collect();
	s.done = phases
		.iter()
		.flat_map(|ph| ph.items.iter())
		.filter(|i| i.status == "done")
		.map(|i| i.id.clone())
		.collect();
	s.drawn = true;
	let folds = s.folds.clone();
	let open = s.open;
	// A HUD keeps its pill; everything else is drawn anew.
	let pill = s
		.pill
		.filter(|p| mode == "hud" && ui.parent(p.el) == Some(root));
	s.pill = pill;
	// What a kept pill shows; a new one shows nothing yet.
	let shown = std::mem::take(&mut s.shown);
	let shown = if pill.is_some() { shown } else { Vec::new() };
	for kid in ui.children(root).to_vec() {
		if pill.is_none_or(|p| p.el != kid) && ui.node(kid).pseudo.is_none() {
			ui.remove(kid);
		}
	}
	let (done, total) = phases.iter().fold((0, 0), |(d, t), ph| {
		let (a, b) = ph.progress();
		(d + a, t + b)
	});
	match mode {
		"hud" => {
			let pill = pill.unwrap_or_else(|| {
				let pill = el(ui, root, Tag::Button, "sf-ck-pill");
				let ring = ring(ui, pill, done, total);
				let t = el(ui, pill, Tag::Span, "t");
				let n = el(ui, pill, Tag::Span, "n");
				let (key, own) = (id.to_owned(), std::rc::Rc::clone(rc));
				on(ui, rc, pill, move |st, ui| {
					flip_open(st, ui, &key, &own);
					st.event(serde_json::json!({ "ev": "activate", "id": key, "item": "hud" }));
				});
				let pill = Pill { el: pill, ring, t, n };
				m.state::<Checklist>().pill = Some(pill);
				pill
			});
			fill_ring(ui, pill.ring, done, total);
			let active = phases
				.iter()
				.flat_map(|ph| ph.items.iter())
				.find(|i| i.status == "active")
				.or_else(|| {
					phases
						.iter()
						.flat_map(|ph| ph.items.iter())
						.find(|i| i.status == "pending")
				});
			let words = active.map_or_else(
				|| {
					vec![Span::plain(&if total > 0 && done == total {
						tr!("work.all_done")
					} else {
						tr!("work.todos")
					})]
				},
				|item| item.text.clone(),
			);
			// A new active item blur-replaces the old where the CSS asks.
			if words != shown {
				if shown.is_empty() || !view::swap_text(ui, pill.t) {
					text::render(ui, pill.t, &words);
				} else {
					text::append(ui, pill.t, &words);
				}
			}
			m.state::<Checklist>().shown = words;
			// The count changes as text, so a CSS text effect can roll it.
			ui.set_text(pill.n, &format!("{done}/{total}"));
			ui.set_attr(pill.el, "aria-expanded", if open { "true" } else { "false" });
			ui.set_attr(
				pill.el,
				"aria-label",
				tr!("work.completed_todos", done = done, total = total),
			);
			let pop = el(ui, root, Tag::Div, "sf-ck-pop");
			ui.toggle_class(pop, "sf-hidden", !open);
			let (pop_rc, pop_id) = (std::rc::Rc::clone(rc), id.to_owned());
			let pop_own = std::rc::Rc::clone(rc);
			view::on_doc(ui, &pop_rc, pop, EventKind::Dismiss, move |st, ui, ev| {
				if ev.target == pop {
					ev.prevent();
					if st
						.nodes
						.get(&pop_id)
						.is_some_and(|m| open_pop(ui, m).is_some())
					{
						flip_open(st, ui, &pop_id, &pop_own);
						st.event(serde_json::json!({ "ev": "activate", "id": pop_id, "item": "hud" }));
					}
				}
			});
			if open {
				present_pop(ui, pop, pill.el);
				full(ui, pop, &phases, &folds, &fresh, id, rc);
			}
		},
		"reminder" => {
			let open_items: Vec<&Item> = phases
				.iter()
				.flat_map(|ph| ph.items.iter())
				.filter(|i| matches!(i.status.as_str(), "pending" | "active" | "blocked"))
				.collect();
			let head = el(ui, root, Tag::Div, "sf-ck-rh");
			ui.set_attr(head, "role", "button");
			ui.set_attr(head, "tabindex", "0");
			ui.set_attr(head, "aria-expanded", if open { "true" } else { "false" });
			let ic = el(ui, head, Tag::Span, "ic");
			chips::append_icon(ui, ic, Icon::Warn);
			let t = el(ui, head, Tag::Span, "t");
			let n = open_items.len();
			ui.append_text(t, &tr!("work.todos_open", count = n));
			let note = p.text("note");
			if !note.is_empty() {
				let nn = el(ui, head, Tag::Span, "n");
				text::append(ui, nn, &note);
			}
			let chev = el(ui, head, Tag::Span, "sf-chev");
			chips::append_icon(ui, chev, Icon::Chev);
			let items = el(ui, root, Tag::Div, "sf-ck-items");
			ui.toggle_class(root, "open", open);
			if open {
				for item in open_items {
					item_row(ui, items, item, false);
				}
			}
			let (key, own) = (id.to_owned(), std::rc::Rc::clone(rc));
			on(ui, rc, head, move |st, ui| {
				flip_open(st, ui, &key, &own);
			});
		},
		_ => full(ui, root, &phases, &folds, &fresh, id, rc),
	}
	ui.set_attr(root, "role", "group");
	ui.set_attr(root, "aria-label", tr!("work.completed_todos", done = done, total = total));
}

/// Subscribes a click and Enter/Space on `el` to `f`.
fn on(
	ui: &mut Document,
	rc: &std::rc::Rc<std::cell::RefCell<State>>,
	target: NodeId,
	f: impl Fn(&mut State, &mut Document) + 'static,
) {
	let f = std::rc::Rc::new(f);
	let (rc1, f1) = (std::rc::Rc::clone(rc), std::rc::Rc::clone(&f));
	ui.on_event(target, EventKind::Click, move |ui, ev| {
		ev.stop();
		if let Ok(mut st) = rc1.try_borrow_mut() {
			f1(&mut st, ui);
		}
	});
	let rc2 = std::rc::Rc::clone(rc);
	ui.on_event(target, EventKind::KeyDown, move |ui, ev| {
		if matches!(ev.key, Some(Key::Enter | Key::Space)) {
			ev.prevent();
			if let Ok(mut st) = rc2.try_borrow_mut() {
				f(&mut st, ui);
			}
		}
	});
}

/// Clears all non-pseudo children of `container` in place.
fn clear_children(ui: &mut Document, container: NodeId) {
	for kid in ui.children(container).to_vec() {
		if ui.node(kid).pseudo.is_none() {
			ui.remove(kid);
		}
	}
}

/// Sets a HUD or reminder checklist's open state in place, preserving its head
/// / pill element (and keyboard focus) while hydrating or clearing its lazy
/// item container.
fn set_open(
	st: &mut State,
	ui: &mut Document,
	id: &str,
	open: bool,
	rc: Option<&std::rc::Rc<std::cell::RefCell<State>>>,
) {
	let Some(m) = st.nodes.get_mut(id) else {
		return;
	};
	let root = m.el;
	let s = m.state::<Checklist>();
	s.open = open;
	let pill = s.pill.map(|p| p.el);
	let folds = s.folds.clone();
	let last = s.last.clone();
	ui.toggle_class(root, "open", open);
	if let Some(&head) = ui.children(root).first() {
		ui.set_attr(head, "aria-expanded", if open { "true" } else { "false" });
	}
	if let Some(pop) = pop_el(ui, root) {
		ui.toggle_class(pop, "sf-hidden", !open);
		clear_children(ui, pop);
		if open {
			if let Some(pill_el) = pill {
				present_pop(ui, pop, pill_el);
			}
			if let (Some(Value::Object(props)), Some(rc)) = (&last, rc) {
				let phs = phases(Props(props));
				let empty = HashSet::new();
				full(ui, pop, &phs, &folds, &empty, id, rc);
			}
		} else if pill.is_some() {
			ui.hide_top_layer(pop);
		}
	} else if let Some(items) = items_el(ui, root) {
		clear_children(ui, items);
		if open && let Some(Value::Object(props)) = &last {
			let phs = phases(Props(props));
			for item in phs
				.iter()
				.flat_map(|ph| ph.items.iter())
				.filter(|i| matches!(i.status.as_str(), "pending" | "active" | "blocked"))
			{
				item_row(ui, items, item, false);
			}
		}
	}
	if open {
		// Bounded by the pane once laid out ([`fit`]).
		st.refit.push(id.to_owned());
	}
	st.dirty = true;
	// A pill's popover floats over the flow.
	if pill.is_none() {
		st.folded(ui, id, open);
	}
}

/// Flips a checklist's popover/reminder disclosure in place, keeping keyboard
/// focus on its head or pill.
fn flip_open(
	st: &mut State,
	ui: &mut Document,
	id: &str,
	rc: &std::rc::Rc<std::cell::RefCell<State>>,
) {
	let Some(open) = st
		.nodes
		.get(id)
		.and_then(|m| m.get::<Checklist>())
		.map(|s| !s.open)
	else {
		return;
	};
	set_open(st, ui, id, open, Some(rc));
}

/// The open HUD checklist whose popover `m` draws: its `div.sf-ck-pop`.
fn open_pop(ui: &Document, m: &Mounted) -> Option<NodeId> {
	let s = m.get::<Checklist>()?;
	if !s.open || s.pill.is_none() {
		return None;
	}
	pop_el(ui, m.el)
}

fn pop_el(ui: &Document, root: NodeId) -> Option<NodeId> {
	ui.children(root)
		.iter()
		.copied()
		.find(|&c| ui.has_class(c, "sf-ck-pop"))
}

fn items_el(ui: &Document, root: NodeId) -> Option<NodeId> {
	ui.children(root)
		.iter()
		.copied()
		.find(|&c| ui.has_class(c, "sf-ck-items"))
}

/// Presents HUD checklist popover `pop` in the top layer with light-dismiss
/// excluding its invoking `pill`.
fn present_pop(ui: &mut Document, pop: NodeId, pill: NodeId) {
	ui.show_top_layer(pop, LayerTier::Popover, InputTrap::None);
	ui.set_layer_light_dismiss(pop, Some(pill));
}

/// Whether a HUD checklist's popover is open.
pub fn popover_open(st: &State, ui: &Document) -> bool {
	st.nodes
		.of_kind(Kind::Checklist)
		.any(|m| open_pop(ui, m).is_some())
}

/// Closes every open HUD popover (Escape), as a click on its pill does;
/// whether any closed.
pub fn dismiss(st: &mut State, ui: &mut Document) -> bool {
	let open: Vec<String> = st
		.nodes
		.entries_of_kind(Kind::Checklist)
		.filter(|(_, m)| open_pop(ui, m).is_some())
		.map(|(id, _)| id.clone())
		.collect();
	for id in &open {
		set_open(st, ui, id, false, None);
		st.event(serde_json::json!({ "ev": "activate", "id": id, "item": "hud" }));
	}
	!open.is_empty()
}

/// Bounds an open HUD popover by its pane.
///
/// Bounds an open HUD popover by the pane: it opens up from the pill and
/// ends [`POP_MARGIN`] under the top of the layer region (which covers the
/// pane), so a long list scrolls inside it instead of running off the pane
/// (`--sf-ck-room`, which its CSS `max-height` reads).
pub fn fit(cx: &mut Cx<'_>, _node: &Node, m: &mut Mounted) {
	let ui = &mut *cx.ui;
	let Some(pop) = open_pop(ui, m) else {
		return;
	};
	let (layer, pop_r) = (ui.rect_now(cx.st.regions[2]).raw(), ui.rect_now(pop).raw());
	if layer.h <= 0.0 || pop_r.h <= 0.0 {
		return;
	}
	let room = (cx.st.css(pop_r.y + pop_r.h - layer.y) - POP_MARGIN)
		.floor()
		.max(0.0);
	ui.style(pop).var("--sf-ck-room", Length::Px(room));
}

/// The least gap between a HUD popover and the pane's top (CSS px).
const POP_MARGIN: f32 = 8.0;

/// Draws the `full` list into `parent`.
fn full(
	ui: &mut Document,
	parent: NodeId,
	phases: &[Phase],
	folds: &[(String, bool)],
	fresh: &HashSet<String>,
	id: &str,
	rc: &std::rc::Rc<std::cell::RefCell<State>>,
) {
	let lone = phases.len() == 1 && text::plain(&phases[0].title).trim().is_empty();
	for ph in phases {
		let (done, total) = ph.progress();
		let complete = total > 0 && done == total;
		let folded = folds
			.iter()
			.find(|(p, _)| *p == ph.id)
			.map_or_else(|| ph.collapsed.unwrap_or(complete), |(_, f)| *f);
		let box_ = el(ui, parent, Tag::Div, "sf-ck-phase");
		ui.toggle_class(box_, "done", complete);
		ui.toggle_class(box_, "folded", folded && !lone);
		if !lone {
			let head = el(ui, box_, Tag::Div, "sf-ck-ph");
			ring(ui, head, done, total);
			let t = el(ui, head, Tag::Span, "t");
			text::append(ui, t, &ph.title);
			let n = el(ui, head, Tag::Span, "n");
			ui.append_text(n, &format!("{done}/{total}"));
			ui.set_attr(head, "role", "button");
			ui.set_attr(head, "tabindex", "0");
			ui.set_attr(head, "aria-expanded", if folded { "false" } else { "true" });
			let (key, phase, own) = (id.to_owned(), ph.id.clone(), std::rc::Rc::clone(rc));
			on(ui, rc, head, move |st, ui| {
				let Some(m) = st.nodes.get_mut(&key) else {
					return;
				};
				let s = m.state::<Checklist>();
				let open = match s.folds.iter_mut().find(|(p, _)| *p == phase) {
					Some((_, folded)) => {
						*folded = !*folded;
						!*folded
					},
					None => {
						s.folds.push((phase.clone(), !folded));
						folded
					},
				};
				let floats = s.pill.is_some();
				// A fold redraws the same pill text: nothing is swapped out.
				draw_checklist(ui, m, &key, &own);
				// The redrawn popover is bounded again ([`fit`]).
				st.refit.push(key.clone());
				st.dirty = true;
				if !floats {
					st.folded(ui, &key, open);
				}
			});
		}
		let items = el(ui, box_, Tag::Div, "sf-ck-items");
		if !(folded && !lone) {
			for item in &ph.items {
				item_row(ui, items, item, fresh.contains(&item.id));
			}
		}
	}
}

/// One item row.
fn item_row(ui: &mut Document, parent: NodeId, item: &Item, fresh: bool) {
	let row = el(ui, parent, Tag::Div, "sf-ck-item");
	let status = match item.status.as_str() {
		s @ ("active" | "done" | "dropped" | "blocked") => s,
		_ => "pending",
	};
	ui.add_class(row, &format!("st-{status}"));
	ui.toggle_class(row, "fresh", fresh);
	let g = el(ui, row, Tag::Span, "sf-ck-g");
	ui.set_attr(g, "aria-hidden", "true");
	match status {
		"done" => {
			chips::append_icon(ui, g, Icon::Check);
		},
		"dropped" => {
			chips::append_icon(ui, g, Icon::Minus);
		},
		"blocked" => {
			chips::append_icon(ui, g, Icon::Warn);
		},
		"active" => {
			el(ui, g, Tag::I, "dot");
		},
		_ => {},
	}
	let t = el(ui, row, Tag::Span, "sf-ck-t");
	text::append(ui, t, &item.text);
	ui.set_attr(row, "aria-label", format!("{}, {status}", text::plain(&item.text)));
	if !item.note.is_empty() {
		let n = el(ui, row, Tag::Div, "sf-ck-note");
		text::append(ui, n, &item.note);
	}
}

// ─── agent ─────────────────────────────────────────────────────────────────

/// The timer key of an agent's tool or retry timer in the view's table (its
/// own row timer uses the node id).
pub fn sub_timer(id: &str) -> String {
	format!("{id}\u{1f}now")
}

/// A drawn agent row.
#[derive(Default)]
struct Agent {
	/// The row (line 1).
	row:         Option<NodeId>,
	/// Line 2.
	now:         Option<NodeId>,
	/// The children slot.
	kids:        Option<NodeId>,
	/// The node's sibling-scoped local-state identity.
	key:         LocalKey<'static>,
	/// Whether the row toggles.
	collapsible: bool,
	/// Collapsed now.
	collapsed:   bool,
	/// The `collapsed` prop last seen.
	prop:        Option<bool>,
	/// Unfolded (`open`).
	open:        bool,
	/// The `reveal` prop last seen.
	reveal:      Option<f64>,
	/// Whether this draw's `reveal` is a new request.
	revealing:   bool,
	/// The thread's Fold button node and its click action.
	fold:        Option<(String, String)>,
	/// Where focus was before a reveal took it.
	restore:     Option<NodeId>,
	/// Props epoch last drawn.
	props:       Derived<()>,
	/// Monotonic generation for reconciling agent row parts.
	build_seq:   u64,
}

/// Statuses the row knows.
const AGENT_STATUSES: &[&str] =
	&["pending", "running", "done", "failed", "aborted", "idle", "parked"];

/// How long a first press on an unfolded agent's Kill waits for the
/// second that kills (ms).
pub const KILL_GUARD_MS: f64 = 3000.0;

/// Builds or patches an agent row (see the module docs).
fn agent(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	let id = node.id().to_owned();
	if pass.first {
		let ui = &mut *cx.ui;
		let row = el(ui, m.el, Tag::Div, "sf-agent-row");
		let now = el(ui, m.el, Tag::Div, "sf-agent-now");
		let kids = el(ui, m.el, Tag::Div, "sf-agent-kids");
		m.state = Some(Box::new(Agent {
			row: Some(row),
			now: Some(now),
			kids: Some(kids),
			..Agent::default()
		}));
		let key = id.clone();
		cx.on(row, EventKind::Click, move |st: &mut State, ui, ev| {
			if crate::agents::enter(st, ui, row, ev) {
				return;
			}
			let collapsible = st
				.nodes
				.get(&key)
				.and_then(|m| m.get::<Agent>())
				.is_some_and(|s| s.collapsible);
			if collapsible && !ev.mods.primary && !view::click_selected(ui) {
				st.toggle(ui, &key);
			}
		});
		let key = id.clone();
		cx.on(row, EventKind::PointerDown, move |st: &mut State, ui, ev| {
			crate::agents::row_menu(st, ui, &key, row, ev);
		});
		let key = id.clone();
		cx.on(row, EventKind::KeyDown, move |st: &mut State, ui, ev| {
			if matches!(ev.key, Some(Key::Enter | Key::Space)) {
				ev.prevent();
				// Taken here: a host passing on what a thread leaves
				// ([`thread_focused`]) must not send it to the program too.
				ev.stop();
				st.toggle(ui, &key);
			} else if ev.key == Some(Key::Escape)
				&& !(ev.mods.shift || ev.mods.alt || ev.mods.primary || ev.mods.secondary)
				&& !ui.layer_owns_back()
			{
				fold(st, ui, &key, ev);
			}
		});
		let agent_el = m.el;
		cx.on_capture(agent_el, EventKind::Click, move |_st: &mut State, ui, ev| {
			guard_kill(ui, agent_el, ev);
		});
	}
	let epoch = cx.doc().node_epoch(node);
	let force = cx.st.look.force;
	let props_due = {
		let s = m.state::<Agent>();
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
		agent_props(cx, node, m, pass.first);
	}
	let collapsed = m.get::<Agent>().is_some_and(|s| s.collapsible) && cx.collapsed(node);
	apply_agent_collapsed(cx.ui, m, collapsed);
	let kids = m.state::<Agent>().kids;
	// Collapsed agent rows hide `.sf-agent-kids` via `display: none`; leaving
	// `m.kids` empty avoids mounting nested subagent/tool DOM until expanded
	// and lets `sync_node`'s `release_missing` release them on re-collapse.
	if collapsed {
		if let Some(kids) = kids {
			cx.ui.add_class(kids, "sf-hidden");
		}
	} else if let Some(kids) = kids {
		let ids: Vec<&str> = node.children().iter().map(|c| &**c).collect();
		m.kids = cx.place_children(kids, &ids);
		cx.ui.toggle_class(kids, "sf-hidden", m.kids.is_empty());
	}
	m.slot = kids;
	thread_buttons(cx, node, m);
	let agent_el = m.el;
	let s = m.state::<Agent>();
	if std::mem::take(&mut s.revealing)
		&& let Some(row) = s.row
	{
		let was = cx.ui.focused();
		if was.is_none_or(|f| !cx.ui.inclusive_ancestors(f).any(|a| a == agent_el)) {
			s.restore = was;
		}
		cx.st
			.out
			.push(Output::Reveal { id, span: None, at: RevealAt::Nearest });
		cx.ui.focus(row);
	}
}

/// Marks the buttons of an unfolded agent's `omp.agent.acts` with their
/// click action's name (`data-click`) and
/// keeps its Fold button for Escape.
fn thread_buttons(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	let mut fold = None;
	let surface = cx.surface;
	let doc = surface.doc();
	let groups = doc
		.children(node)
		.filter(|c| Props(c.props()).str("role") == Some("omp.agent.acts"));
	for group in groups {
		let mut stack: Vec<&Node> = doc.children(group).collect();
		while let Some(b) = stack.pop() {
			if b.kind() != Kind::Button {
				stack.extend(doc.children(b));
				continue;
			}
			let Some(act) = Props(b.props()).obj("actions").and_then(|a| a.str("click")) else {
				continue;
			};
			let name = act.split_once('=').map_or(act, |(name, _)| name);
			if let Some(el_) = cx.st.nodes.get(b.id()).map(|bm| bm.el) {
				cx.ui.set_attr(el_, "data-click", name.to_owned());
			}
			if name == "agent.fold" {
				fold = Some((b.id().to_owned(), act.to_owned()));
			}
		}
	}
	m.state::<Agent>().fold = fold;
}

/// Escape on unfolded agent `key`'s row: runs its Fold button's action and
/// gives focus back to where a reveal took it from.
fn fold(st: &mut State, ui: &mut Document, key: &str, ev: &mut stencil_ui::Event) {
	let Some(s) = st
		.nodes
		.get_mut(key)
		.and_then(|m| m.state.as_mut())
		.and_then(|s| s.downcast_mut::<Agent>())
		.filter(|s| s.open)
	else {
		return;
	};
	let Some((button, act)) = s.fold.clone() else {
		return;
	};
	let back = s.restore.take();
	ev.prevent();
	ev.stop();
	view::run_action(st, ui, &button, &act, ev);
	match back.filter(|&b| ui.contains(b) && ui.is_attached(b)) {
		Some(back) => ui.focus(back),
		// The host's own place for the keys (the pane) takes them back.
		None => ui.blur(),
	}
}

/// Whether keyboard focus is on the head of an unfolded agent in the view
/// (a reveal put it there): the keys its row does not take go on to the
/// program as from the composer, as the tray's do.
pub fn thread_focused(st: &State, ui: &Document) -> bool {
	let main = st.regions[0];
	ui.focused().is_some_and(|f| {
		ui.matches(f, ".sf-agent.open > .sf-agent-row") && ui.ancestors(f).any(|a| a == main)
	})
}

/// A click on Kill inside `agent` (not a nested agent's): the first arms
/// it ("Kill? press again", [`KILL_GUARD_MS`]) and goes no further; a
/// second while armed lets the click through to the button's action.
fn guard_kill(ui: &mut Document, agent: NodeId, ev: &mut stencil_ui::Event) {
	let Some(button) = ui.closest(ev.target, "[data-click='tray.kill']") else {
		return;
	};
	if ui.closest(button, ".sf-agent") != Some(agent) {
		return;
	}
	let now = ui.now;
	let armed = ui
		.attr(button, "data-armed")
		.and_then(|v| v.text())
		.and_then(|t| t.parse::<f64>().ok());
	if armed.is_some_and(|at| now - at < KILL_GUARD_MS) {
		disarm(ui, button);
		return;
	}
	ev.stop();
	ev.prevent();
	let stamp = format!("{now}");
	ui.set_attr(button, "data-armed", stamp.clone());
	ui.set_attr(button, "data-confirm", tr!("work.kill_confirm").into_owned());
	ui.add_class(button, "armed");
	ui.after_for(button, KILL_GUARD_MS, move |ui| {
		if ui.contains(button)
			&& ui
				.attr(button, "data-armed")
				.and_then(|v| v.text())
				.is_some_and(|v| *v == *stamp)
		{
			disarm(ui, button);
		}
	});
}

/// Takes the second-press ask off Kill.
fn disarm(ui: &mut Document, button: NodeId) {
	ui.remove_attr(button, "data-armed");
	ui.remove_attr(button, "data-confirm");
	ui.remove_class(button, "armed");
}

/// Applies an agent's props.
fn agent_props(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, first: bool) {
	let p = Props(node.props());
	let id = node.id().to_owned();
	let status = p
		.str("status")
		.filter(|s| AGENT_STATUSES.contains(s))
		.unwrap_or("pending");
	let now = cx.env.now;
	let clock = cx.env.surfaces.clock();
	// Nested age `sent` of prop `key`, advanced by the screen clock since it
	// changed, so a redraw for another prop keeps the count.
	#[expect(clippy::cast_precision_loss, reason = "ms ages far below 2^52")]
	let aged = |key: &str, sent: f64| node.nested_age_at(key, clock).map_or(sent, |a| a as f64);
	let stats = p.obj("stats");
	let el_ = m.el;
	let s = m.state::<Agent>();
	s.key = local_key(node).into_owned();
	s.collapsible = p.flag("collapsible");
	let prop = p.bool("collapsed");
	if prop != s.prop {
		s.prop = prop;
		if !first {
			cx.st.local.collapsed.remove(&s.key);
		}
	}
	let (Some(row), Some(line2)) = (s.row, s.now) else {
		return;
	};
	let collapsible = s.collapsible;
	let open = p.flag("open");
	s.open = open;
	let reveal = p.num("reveal");
	if reveal != s.reveal {
		s.reveal = reveal;
		// A restored thread shows where it is: only a bump moves the view.
		s.revealing = !first && reveal.is_some();
	}
	let ui = &mut *cx.ui;
	for st in AGENT_STATUSES {
		ui.toggle_class(el_, &format!("st-{st}"), *st == status);
	}
	ui.toggle_class(el_, "collapsible", collapsible);
	ui.toggle_class(el_, "open", open);
	let depth = p.count("depth").unwrap_or(0).min(6);
	ui.style(el_).var("--sf-depth", depth);
	// Line 1.
	let seq = {
		let s = m.state::<Agent>();
		s.build_seq = s.build_seq.wrapping_add(1);
		s.build_seq
	};
	let name = p.str("name").unwrap_or_default();
	let enters = cx.env.phone && !name.is_empty();
	let fleet = Status::of_agent(status);
	let task = p.text("task");
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	enum RowPart {
		Glyph(u64),
		Name(u64),
		KindBadge(u64),
		ArrBadge(u64, usize),
		Task(u64),
		Spacer(u64),
		Stats(u64),
	}
	let mut row_items = vec![(row, RowPart::Glyph(seq), ()), (row, RowPart::Name(seq), ())];
	if p.str("agent").is_some_and(|a| !a.is_empty()) {
		row_items.push((row, RowPart::KindBadge(seq), ()));
	}
	for (i, badge) in p.arr("badges").iter().enumerate() {
		if badge
			.as_object()
			.map(Props)
			.and_then(|b| b.str("text"))
			.is_some()
		{
			row_items.push((row, RowPart::ArrBadge(seq, i), ()));
		}
	}
	if !task.is_empty() {
		row_items.push((row, RowPart::Task(seq), ()));
	}
	row_items.push((row, RowPart::Spacer(seq), ()));
	row_items.push((row, RowPart::Stats(seq), ()));
	let mut stats_el = None;
	ui.reconcile_children(
		row,
		row_items,
		|ui, parent, part, _| match *part {
			RowPart::Glyph(_) => {
				let g = el(ui, parent, Tag::Span, "sf-agent-g");
				ui.set_attr(g, "aria-hidden", "true");
				match fleet {
					Some(fleet) => {
						crate::fleet::glyph(ui, g, fleet);
					},
					None => {
						el(ui, g, Tag::I, "hollow");
					},
				}
				if open && let Some(fleet) = fleet {
					let w = el(ui, g, Tag::Span, "w");
					ui.append_text(w, &fleet.word());
					ui.set_attr(g, "data-status", fleet.name());
					ui.remove_attr(g, "aria-hidden");
				} else {
					ui.remove_attr(g, "data-status");
				}
				g
			},
			RowPart::Name(_) => {
				let n = el(ui, parent, Tag::Span, "sf-agent-name");
				ui.append_text(n, name);
				n
			},
			RowPart::KindBadge(_) => {
				let kind = p.str("agent").unwrap_or_default();
				let b = el(ui, parent, Tag::Span, "sf-badge");
				stencil_kit::Badge::new(kind).mount_into(ui, b);
				b
			},
			RowPart::ArrBadge(_, i) => {
				let b = Props(p.arr("badges")[i].as_object().expect("checked object"));
				let label = b.str("text").expect("checked text");
				let chip = el(ui, parent, Tag::Span, "sf-badge");
				stencil_kit::Badge::new(label).mount_into(ui, chip);
				if let Some(tone) = b.tone() {
					ui.set_attr(chip, "data-tone", tone.to_owned());
				}
				chip
			},
			RowPart::Task(_) => {
				let t = el(ui, parent, Tag::Span, "sf-agent-task");
				text::append(ui, t, &task);
				if node.card().is_none() {
					ui.set_attr(t, "title", text::plain(&task));
				}
				t
			},
			RowPart::Spacer(_) => el(ui, parent, Tag::Span, "sf-sp"),
			RowPart::Stats(_) => {
				let s = el(ui, parent, Tag::Span, "sf-agent-stats");
				stats_el = Some(s);
				s
			},
		},
		|_, _, _, _| {},
	);
	let stats_el = stats_el.expect("stats element");
	// On the phone a tap enters the agent ([`crate::agents::enter`]).
	ui.toggle_class(row, "ag-enter", enters);
	ui.toggle_class(row, "tp-press", enters);
	if enters {
		ui.set_attr(row, "data-agent", crate::agents::agent_id(name));
		ui.set_attr(row, "role", "button");
		ui.set_attr(row, "aria-label", tr!("work.open_named", name = name));
	} else {
		ui.remove_attr(row, "data-agent");
		ui.remove_attr(row, "aria-label");
	}
	if enters {
		let chev = el(ui, stats_el, Tag::Span, "ag-chev");
		ui.set_attr(chev, "aria-hidden", "true");
		chips::append_icon(ui, chev, Icon::ChevR);
		ui.insert_before(row, chev, Some(stats_el));
	}
	if let Some(model) = p.str("model").filter(|m| !m.is_empty()) {
		let mc = el(ui, stats_el, Tag::Span, "model");
		if let Some(tok) = p.str("thinking") {
			let dot = el(ui, mc, Tag::I, "dot");
			ui.style(dot)
				.text(P::Background, crate::tokens::fill_color(tok).unwrap_or("var(--t4)"));
		}
		ui.append_text(mc, model.rsplit('/').next().unwrap_or(model));
		ui.set_attr(mc, "title", model.to_owned());
	}
	let timer = if let Some(st) = stats {
		if let Some(tools) = st.count("tools").filter(|&n| n > 0) {
			let t = el(ui, stats_el, Tag::Span, "tools");
			chips::append_icon(ui, t, Icon::Wrench);
			ui.append_text(t, tools.format_into(&mut std::fmt::NumBuffer::new()));
			ui.set_attr(t, "title", tr!("work.tool_calls", count = tools));
		}
		if let Some(req) = st.count("requests").filter(|&n| n > 0) {
			let r = el(ui, stats_el, Tag::Span, "req");
			ui.append_text(r, &format!("{req} req"));
		}
		if let Some(done) = st.num("done").filter(|_| status == "running") {
			let pct = (done.clamp(0.0, 1.0) * 100.0).round();
			let d = el(ui, stats_el, Tag::Span, "done");
			meter::inline_ring(ui, d, pct / 100.0);
			ui.append_text(d, &format!("{pct}%"));
			ui.set_attr(d, "title", tr!("work.done_estimate", percent = pct));
			ui.set_attr(d, "role", "meter");
			ui.set_attr(d, "aria-valuenow", format!("{pct}"));
		}
		if let Some(ctx) = st.num("context") {
			let frac = if ctx > 1.0 { ctx / 100.0 } else { ctx }.clamp(0.0, 1.0);
			let meter = el(ui, stats_el, Tag::Span, "sf-agent-meter");
			ui.toggle_class(meter, "warn", frac >= 0.75);
			ui.toggle_class(meter, "bad", frac >= 0.9);
			let fill = el(ui, meter, Tag::I, "fill");
			#[expect(clippy::cast_possible_truncation, reason = "a CSS percentage")]
			let width = Length::Percent((frac * 100.0) as f32);
			ui.style(fill).set(P::Width, width);
			let label = st.str("contextLabel").map_or_else(
				|| tr!("work.context_percent", percent = format!("{:.0}", frac * 100.0)),
				str::to_owned,
			);
			ui.set_attr(meter, "title", label.clone());
			ui.set_attr(meter, "role", "meter");
			ui.set_attr(meter, "aria-label", label);
			ui.set_attr(meter, "aria-valuenow", format!("{:.0}", frac * 100.0));
		} else if let Some(tokens) = st.num("tokens").filter(|t| *t > 0.0) {
			let t = el(ui, stats_el, Tag::Span, "tok");
			ui.append_text(t, &compact(tokens));
		}
		if let Some(cost) = st.num("cost").filter(|c| *c > 0.0) {
			let c = el(ui, stats_el, Tag::Span, "cost");
			ui.append_text(
				c,
				&if cost < 0.01 {
					"<$0.01".to_owned()
				} else {
					format!("${cost:.2}")
				},
			);
		}
		let live = matches!(status, "running" | "pending");
		match (live, st.num("age"), st.num("took")) {
			(true, Some(age), _) => Some(Timer::new(now, aged("stats", age), None, Format::Short)),
			(false, _, Some(took)) | (false, Some(took), None) => {
				Some(Timer::new(now, took, Some(took), Format::Short))
			},
			_ => None,
		}
	} else {
		None
	};
	cx.st.clocks.timers.remove(&id);
	if let Some(t) = timer {
		let time = el(cx.ui, stats_el, Tag::Span, "time");
		cx.ui.set_text(time, &t.text(now));
		cx.ui.set_attr(time, "role", "timer");
		if t.stopped.is_none() {
			cx.st.clocks.timers.insert(id.clone(), (time, t));
		}
	}
	let ui = &mut *cx.ui;
	let sub = sub_timer(&id);
	cx.st.clocks.timers.remove(&sub);
	let retry = p.obj("retry");
	let tool = p.obj("tool");
	let mut sub_t = None;
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	enum Line2Part {
		Retry(u64),
		Icon(u64),
		ToolName(u64),
		Intent(u64),
		Time(u64),
	}
	let mut line2_rows = Vec::new();
	if retry.is_some() {
		line2_rows.push((line2, Line2Part::Retry(seq), ()));
	} else if let (Some(t), "running") = (tool, status) {
		line2_rows.push((line2, Line2Part::Icon(seq), ()));
		line2_rows.push((line2, Line2Part::ToolName(seq), ()));
		if !t.text("intent").is_empty() {
			line2_rows.push((line2, Line2Part::Intent(seq), ()));
		}
		if t.num("age").is_some() {
			line2_rows.push((line2, Line2Part::Time(seq), ()));
		}
	}
	ui.reconcile_children(
		line2,
		line2_rows,
		|ui, parent, part, _| match *part {
			Line2Part::Retry(_) => {
				let r = retry.expect("checked retry");
				let (attempt, max) = (r.count("attempt").unwrap_or(1), r.count("max").unwrap_or(1));
				let left =
					r.num("delay").unwrap_or(0.0) - r.num("age").map_or_default(|a| aged("retry", a));
				let w = el(ui, parent, Tag::Span, "retry");
				ui.append_text(w, &format!("\u{21bb} retry {attempt}/{max} in "));
				let t = el(ui, w, Tag::Span, "time");
				let timer = Timer::new(now, -left, None, Format::Short).counting_down();
				ui.set_text(t, &timer.text(now));
				sub_t = Some((t, timer));
				if let Some(err) = r.str("error") {
					ui.set_attr(w, "title", err.to_owned());
				}
				w
			},
			Line2Part::Icon(_) => {
				let t = tool.expect("checked tool");
				let tname = t.str("name").unwrap_or_default();
				let ic = el(ui, parent, Tag::Span, "ic");
				if let Some(icon) = icons::for_role(&format!("omp.tool.{tname}")) {
					chips::append_icon(ui, ic, icon);
				}
				ic
			},
			Line2Part::ToolName(_) => {
				let t = tool.expect("checked tool");
				let tname = t.str("name").unwrap_or_default();
				let tn = el(ui, parent, Tag::Span, "tn");
				ui.append_text(tn, tname);
				tn
			},
			Line2Part::Intent(_) => {
				let t = tool.expect("checked tool");
				let intent = t.text("intent");
				let i = el(ui, parent, Tag::Span, "intent");
				// One band across the whole intent, not one per span.
				text::effect(ui, i, "shimmer");
				text::append(ui, i, &intent);
				i
			},
			Line2Part::Time(_) => {
				let t = tool.expect("checked tool");
				let age = t.num("age").expect("checked age");
				let tt = el(ui, parent, Tag::Span, "time");
				let timer = Timer::new(now, aged("tool", age), None, Format::Short);
				ui.set_text(tt, &timer.text(now));
				sub_t = Some((tt, timer));
				tt
			},
		},
		|_, _, _, _| {},
	);
	let shown = !ui.children(line2).is_empty();
	ui.toggle_class(line2, "sf-hidden", !shown);
	if let Some((el_t, t)) = sub_t {
		cx.st.clocks.timers.insert(sub, (el_t, t));
	}
	let ui = &mut *cx.ui;
	// Accessibility.
	ui.set_attr(row, "aria-label", format!("{name}, {status}"));
	if collapsible || open {
		ui.set_attr(row, "role", "button");
		ui.set_attr(row, "tabindex", "0");
	} else {
		ui.remove_attr(row, "role");
		ui.remove_attr(row, "tabindex");
		ui.remove_attr(row, "aria-expanded");
	}
}

/// `12345` → `12K`, `1234567` → `1.2M`.
pub fn compact(n: f64) -> String {
	if n >= 1_000_000.0 {
		format!("{:.1}M", n / 1_000_000.0)
	} else if n >= 1000.0 {
		format!("{:.0}K", n / 1000.0)
	} else {
		format!("{n:.0}")
	}
}

/// Shows an agent's collapse state.
fn apply_agent_collapsed(ui: &mut Document, m: &mut Mounted, collapsed: bool) {
	let el_ = m.el;
	let s = m.state::<Agent>();
	s.collapsed = collapsed;
	ui.toggle_class(el_, "collapsed", collapsed);
	if let Some(row) = s.row
		&& s.collapsible
	{
		ui.set_attr(row, "aria-expanded", if collapsed { "false" } else { "true" });
	}
}

/// The element an agent's hover card opens over: its row (line 1), so the
/// pointer on its body (the assignment, calls, report) opens none.
pub fn card_host(m: &Mounted) -> Option<NodeId> {
	m.get::<Agent>()?.row
}

/// Whether a collapsible agent is drawn collapsed; `None` for anything else.
pub fn collapsed(m: &Mounted) -> Option<bool> {
	m.get::<Agent>()
		.filter(|s| s.collapsible)
		.map(|s| s.collapsed)
}

/// Flips an agent's local collapse state (the `toggle` action); `None` for
/// anything else.
pub fn toggle(ui: &mut Document, m: &mut Mounted) -> Option<layout::Toggle> {
	let s = m.get::<Agent>()?;
	if !s.collapsible {
		return None;
	}
	let collapsed = !s.collapsed;
	let key = s.key.clone();
	apply_agent_collapsed(ui, m, collapsed);
	Some(layout::Toggle { key, collapsed })
}

#[cfg(test)]
mod tests {
	use super::compact;

	#[test]
	fn token_counts_read_compactly() {
		assert_eq!(compact(950.0), "950");
		assert_eq!(compact(19_400.0), "19K");
		assert_eq!(compact(1_250_000.0), "1.2M");
	}
}
