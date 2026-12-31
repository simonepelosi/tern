//! Breadcrumbs (`docs/src/elements/lists.md`): `breadcrumb`, the trail from
//! a root to where the user is, each step a crumb that takes them back.
//!
//! DOM: `div.sf.sf-breadcrumb[data-variant=chevron|path](role=navigation,
//! aria-label="Breadcrumb") > ol.bc-list > li.bc-it[.bc-fold][.open]… >
//! [span.bc-sep(aria-hidden) > (svg.ico | "/")], (button.bc-crumb
//! [data-item][data-href][.cur](aria-current=page) > [span.bc-ic > svg.ico],
//! span.bc-lbl | button.bc-more(aria-haspopup=menu, aria-expanded) > svg.ico,
//! div.sf-menu-pop…)`; the popover is the `menu` kind's ([`menu::open`]),
//! shown while its `li.bc-fold` is `.open`.
//!
//! `chevron` (default) draws sans crumbs with an optional leading icon,
//! chevrons between them and a hover pill; `path` draws a path, `/`
//! between dim parents and a strong leaf (no icons). The last crumb is where
//! the user is: strong, `aria-current="page"`, and inert. With `max`, a trail
//! longer than `max` crumbs keeps the first and the last `max - 1` (only the
//! last when `max` is 1) and folds the middle into a "…" button whose menu
//! lists the hidden crumbs ([`collapse`]).
//!
//! A click on a crumb, or on a folded one in the menu, sends `select` with
//! the crumb's `id` as `item`; ⌘-click on a crumb with an `href` opens the
//! link instead, as the common `href` does. The menu opens and closes
//! locally (a click on "…", a press outside, a pick), remembered until the
//! `open` prop changes, which wins. Keys stay with the program: it drives
//! `open` and `active` (the highlighted crumb, or menu row when folded). A
//! closed or `listen:false` surface draws the trail but neither opens the
//! menu nor sends anything. Labels too long for their crumb lose their middle
//! (`infra-…-eu-west`), cut in [`fit`] from the width the label gets; the
//! full label is then the crumb's tooltip.
//!
//! The fold's layout plan is kit's canonical one ([`stencil_kit::crumb_fold`],
//! [`stencil_kit::crumb_plan`]), shared with kit's retained
//! [`stencil_kit::Breadcrumbs`]; the markup stays this kind's wire shape
//! (`ol > li.bc-it`, the separator inside the item, `bc-*` classes) where kit
//! draws sibling separators and `part`-exported crumbs, the overflow menu
//! stays the `menu` kind's popup (not kit's canonical menu), and `max` counts
//! crumbs with the "…" button drawn in addition (kit counts the button).

use std::{cell::Cell, ops::Range, rc::Rc};

use serde_json::{Value, json};
use stencil_i18n::tr;
use stencil_kit::{CrumbLimit, CrumbSlot, crumb_fold, crumb_plan};
use stencil_term::Node;
use stencil_ui::{
	Document, Event, EventKind, NodeId, PointerButton, Tag,
	top_layer::{InputTrap, LayerTier},
};
use tern_icons::Icon;

use crate::{
	icons,
	kinds::{chips, menu},
	props::Props,
	text::{self, Span, Truncate},
	view::{Cx, FitWhen, Mounted, Pass, State},
};

/// One step of the trail (an `items` entry).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Crumb {
	/// What `select` names.
	id:    String,
	/// What it shows.
	label: String,
	/// Its leading icon's name (`chevron` only).
	icon:  Option<String>,
	/// A link ⌘-click opens.
	href:  Option<String>,
}

impl Crumb {
	/// Reads an `items` entry; `None` without an `id`. A missing label
	/// shows the id.
	fn parse(v: &Value) -> Option<Self> {
		let p = Props(v.as_object()?);
		let id = match p.get("id")? {
			Value::String(s) => s.clone(),
			Value::Number(n) => n.to_string(),
			_ => return None,
		};
		Some(Self {
			label: p.str("label").map_or_else(|| id.clone(), str::to_owned),
			icon: p.str("icon").filter(|i| !i.is_empty()).map(str::to_owned),
			href: p.str("href").filter(|h| !h.is_empty()).map(str::to_owned),
			id,
		})
	}
}

/// What a breadcrumb draws.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Look {
	/// `path` instead of `chevron`.
	path:   bool,
	/// The trail, root first.
	items:  Vec<Crumb>,
	/// Most crumbs shown before the middle folds.
	max:    Option<usize>,
	/// The program's `open` for the fold's menu.
	open:   Option<bool>,
	/// The program's keyboard cursor: a crumb's id, drawn highlighted (in
	/// the menu when folded).
	active: Option<String>,
}

impl Look {
	/// Reads a breadcrumb's props.
	fn of(p: Props<'_>) -> Self {
		Self {
			path:   p.str("variant") == Some("path"),
			items:  p.arr("items").iter().filter_map(Crumb::parse).collect(),
			max:    p.count("max").filter(|&n| n > 0),
			open:   p.get("open").and_then(Value::as_bool),
			active: p.str("active").map(str::to_owned),
		}
	}
}

/// The crumbs `max` folds out of a trail of `len`: none while it fits (or
/// without a `max`), else the middle, keeping the first crumb and the last
/// `max - 1` (with `max` 1, only the last).
///
/// The plan is kit's canonical [`stencil_kit::crumb_fold`]; the button is
/// drawn in addition here, so it does not take one of the `max` places.
fn collapse(len: usize, max: Option<usize>) -> Range<usize> {
	max.map_or(0..0, |max| crumb_fold(len, CrumbLimit::Crumbs(max)))
}

/// A label drawn, with its full and shown text.
struct Label {
	/// The `span.bc-lbl`.
	el:    NodeId,
	/// The crumb holding it.
	crumb: NodeId,
	/// The label.
	full:  String,
	/// What it shows (cut in the middle when it did not fit).
	shown: String,
	/// Original room and column budget for the cut awaiting measurement.
	cut:   Option<(f32, usize)>,
}

/// A breadcrumb's view state.
#[derive(Default)]
struct BcState {
	/// The surface node to remeasure when a proportional cut may still clip.
	id:       String,
	/// The `ol.bc-list`.
	list:     Option<NodeId>,
	/// What is drawn.
	shown:    Option<Look>,
	/// The labels drawn, in order.
	labels:   Vec<Label>,
	/// The pointer's open or close of the fold's menu, until the `open`
	/// prop changes.
	local:    Rc<Cell<Option<bool>>>,
	/// Generation counter for `draw`.
	draw_seq: u64,
}

/// Builds or patches a `breadcrumb` node.
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	let el = m.el;
	if pass.first {
		cx.ui.set_attr(el, "role", "navigation");
		let list = cx.ui.create(Tag::Ol);
		cx.ui.add_class(list, "bc-list");
		cx.ui.append(el, list);
		let st = m.state::<BcState>();
		st.list = Some(list);
		node.id().clone_into(&mut st.id);
		let local = Rc::clone(&st.local);
		bind(cx, node.id(), list, local);
	}
	let p = Props(node.props());
	// The common props just set (or cleared) `aria-label` from `aria`.
	if p.str("aria").is_none() {
		cx.ui
			.set_attr(el, "aria-label", tr!("breadcrumb.breadcrumb"));
	}
	let look = Look::of(p);
	let st = m.state::<BcState>();
	if st.shown.as_ref() == Some(&look) {
		return;
	}
	let list = st.list.expect("built on the first pass");
	// A changed `open` prop takes over from the pointer.
	if st.shown.as_ref().is_none_or(|s| s.open != look.open) {
		st.local.set(None);
	}
	st.draw_seq = st.draw_seq.wrapping_add(1);
	let seq = st.draw_seq;
	let local = Rc::clone(&st.local);
	st.labels = draw(cx, node.id(), el, list, &look, &local, seq);
	st.shown = Some(look);
	m.fit = Some(FitWhen { resize: true, ..FitWhen::default() });
}

/// Draws `look` into `list` (breadcrumb `id`'s) and returns its labels;
/// the fold's menu shows as `local` (else the `open` prop) says.
fn draw(
	cx: &mut Cx<'_>,
	id: &str,
	el: NodeId,
	list: NodeId,
	look: &Look,
	local: &Rc<Cell<Option<bool>>>,
	seq: u64,
) -> Vec<Label> {
	cx.ui
		.set_attr(el, "data-variant", if look.path { "path" } else { "chevron" });
	let len = look.items.len();
	let fold = collapse(len, look.max);
	let mut labels = Vec::with_capacity(len - fold.len());
	let mut lis = Vec::with_capacity(len - fold.len() + usize::from(!fold.is_empty()));
	let mut fold_pop = None;
	let mut first = true;
	for slot in crumb_plan(len, fold.clone()) {
		let CrumbSlot::Crumb(i) = slot else {
			let li = item_detached(cx.ui, look.path, first);
			first = false;
			fold_pop = Some(fold_menu(cx, id, li, look, &look.items[fold.clone()], local));
			lis.push(li);
			continue;
		};
		let crumb = &look.items[i];
		let ui = &mut *cx.ui;
		let li = item_detached(ui, look.path, first);
		first = false;
		let cur = i + 1 == len;
		let b = ui.create(Tag::Button);
		ui.add_class(b, "bc-crumb");
		ui.toggle_class(b, "cur", cur);
		ui.toggle_class(b, "active", !cur && look.active.as_deref() == Some(crumb.id.as_str()));
		ui.set_attr(b, "data-item", crumb.id.clone());
		if cur {
			ui.set_attr(b, "aria-current", "page");
		}
		if let Some(href) = &crumb.href {
			ui.set_attr(b, "data-href", href.clone());
		}
		if let Some(icon) = crumb
			.icon
			.as_deref()
			.and_then(icons::named)
			.filter(|_| !look.path)
		{
			let ic = span(ui, b, "bc-ic");
			ui.set_attr(ic, "aria-hidden", "true");
			chips::append_icon(ui, ic, icon);
		}
		let lbl = span(ui, b, "bc-lbl");
		ui.append_text(lbl, &crumb.label);
		ui.append(li, b);
		labels.push(Label {
			el:    lbl,
			crumb: b,
			full:  crumb.label.clone(),
			shown: crumb.label.clone(),
			cut:   None,
		});
		lis.push(li);
	}
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	struct ListRow(u64, usize);
	cx.ui.reconcile_children(
		list,
		lis.into_iter()
			.enumerate()
			.map(|(i, li)| (list, ListRow(seq, i), li)),
		|doc, parent, _, &li| {
			doc.append(parent, li);
			li
		},
		|_, _, _, _| {},
	);
	if let Some((li, more, pop, open)) = fold_pop {
		show(cx.ui, li, Some(pop), more, open, cx.st.host.listens);
	}
	labels
}

/// Fills `li` with the "…" button of breadcrumb `id` and the menu of the
/// crumbs `hidden` it folds, open as `local` (else `look.open`) says.
fn fold_menu(
	cx: &mut Cx<'_>,
	id: &str,
	li: NodeId,
	look: &Look,
	hidden: &[Crumb],
	local: &Rc<Cell<Option<bool>>>,
) -> (NodeId, NodeId, NodeId, bool) {
	let path = look.path;
	let ui = &mut *cx.ui;
	ui.add_class(li, "bc-fold");
	let more = ui.create(Tag::Button);
	ui.add_class(more, "bc-more");
	ui.set_attr(more, "aria-haspopup", "menu");
	let n = hidden.len();
	let name = tr!("breadcrumb.more_crumbs", count = n);
	ui.set_attr(more, "aria-label", name.clone());
	ui.set_attr(more, "title", name);
	chips::append_icon(ui, more, Icon::More);
	ui.append(li, more);
	let items: Vec<menu::Item> = hidden
		.iter()
		.map(|c| {
			let mut item = menu::Item::new(c.id.clone(), c.label.clone());
			item.icon = c.icon.clone().filter(|_| !path);
			item
		})
		.collect();
	let opts = menu::Opts {
		variant: if path {
			menu::Variant::Dense
		} else {
			menu::Variant::Default
		},
		active: look.active.as_deref(),
		..menu::Opts::default()
	};
	let (bc, picked) = (id.to_owned(), Rc::clone(local));
	let pick = move |st: &mut State, ui: &mut Document, item: &str, _| {
		picked.set(Some(false));
		let pop = ui
			.children(li)
			.iter()
			.copied()
			.find(|&c| ui.has_class(c, "sf-menu-pop"));
		show(ui, li, pop, more, false, false);
		select(st, &bc, item);
	};
	let pop = menu::open(cx, li, &items, opts, pick);
	let open = local.get().unwrap_or_else(|| look.open.unwrap_or(false));
	let dl = Rc::clone(local);
	cx.on(pop, EventKind::Dismiss, move |_, ui, ev| {
		if ev.target != pop {
			return;
		}
		ev.prevent();
		if ui.has_class(li, "open") {
			dl.set(Some(false));
			show(ui, li, Some(pop), more, false, false);
		} else {
			ui.hide_top_layer(pop);
		}
	});
	(li, more, pop, open)
}

/// Opens or closes the menu of fold `li` (its "…" button `more`).
fn show(
	ui: &mut Document,
	li: NodeId,
	pop: Option<NodeId>,
	more: NodeId,
	open: bool,
	present: bool,
) {
	ui.toggle_class(li, "open", open);
	ui.set_attr(more, "aria-expanded", if open { "true" } else { "false" });
	if let Some(pop) = pop {
		if open && present {
			ui.show_top_layer(pop, LayerTier::Popover, InputTrap::None);
			ui.set_layer_light_dismiss(pop, Some(more));
		} else {
			ui.hide_top_layer(pop);
		}
	}
}

/// Creates a detached `li.bc-it`, with a separator before all but the first.
fn item_detached(ui: &mut Document, path: bool, first: bool) -> NodeId {
	let li = ui.create(Tag::Li);
	ui.add_class(li, "bc-it");
	if !first {
		let sep = span(ui, li, "bc-sep");
		ui.set_attr(sep, "aria-hidden", "true");
		if path {
			ui.append_text(sep, "/");
		} else {
			chips::append_icon(ui, sep, Icon::ChevR);
		}
	}
	li
}

/// Appends a `span.<class>` to `parent`.
fn span(ui: &mut Document, parent: NodeId, class: &str) -> NodeId {
	let el = ui.create(Tag::Span);
	ui.add_class(el, class);
	ui.append(parent, el);
	el
}

/// Handles the trail's clicks: a crumb selects, ⌘ on a linked one opens the
/// link, "…" opens or closes the menu of folded crumbs.
fn bind(cx: &mut Cx<'_>, id: &str, list: NodeId, local: Rc<Cell<Option<bool>>>) {
	// Pointer-only: a press leaves focus (and keys) with the program.
	cx.on(list, EventKind::PointerDown, |_: &mut State, _ui, ev: &mut Event| {
		if ev.button == PointerButton::Primary {
			ev.keep_focus();
		}
	});
	let id = id.to_owned();
	cx.on(list, EventKind::Click, move |st: &mut State, ui, ev: &mut Event| {
		let Some(hit) = ui
			.inclusive_ancestors(ev.target)
			.take_while(|&n| n != list)
			.find(|&n| ui.has_class(n, "bc-crumb") || ui.has_class(n, "bc-more"))
		else {
			return;
		};
		if ui.has_class(hit, "bc-more") {
			ev.stop();
			let Some(li) = ui.parent(hit) else { return };
			let open = !ui.has_class(li, "open");
			if !st.host.listens && open {
				return;
			}
			local.set(Some(open));
			let pop = ui
				.children(li)
				.iter()
				.copied()
				.find(|&c| ui.has_class(c, "sf-menu-pop"));
			show(ui, li, pop, hit, open, st.host.listens);
			return;
		}
		// ⌘ on a linked crumb: the region opens the link.
		if ui.has_class(hit, "cur") || st.link_click(ui, ev).is_some() {
			return;
		}
		let Some(item) = ui
			.attr(hit, "data-item")
			.and_then(|v| v.text())
			.map(|v| v.into_owned())
		else {
			return;
		};
		ev.stop();
		select(st, &id, &item);
	});
}

/// Sends `select` naming crumb `item` of breadcrumb `id`, when its surface
/// listens.
fn select(st: &mut State, id: &str, item: &str) {
	if st.host.listens {
		st.event(json!({ "ev": "select", "id": id, "item": item }));
	}
}

/// Shows the full labels again where [`fit`] cut them, so the next layout
/// measures the width each label wants.
pub fn unfit(cx: &mut Cx<'_>, m: &mut Mounted) {
	let st = m.state::<BcState>();
	if st.labels.iter().any(|l| l.cut.is_some()) {
		return;
	}
	for l in &mut st.labels {
		if l.shown != l.full {
			cx.ui.set_text(l.el, &l.full);
			l.shown.clone_from(&l.full);
			cx.ui.remove_attr(l.crumb, "title");
		}
	}
}

/// Cuts the middle out of every label wider than the room its crumb gets.
///
/// Measured as laid out after [`unfit`]: a first cut by the share of the width
/// that fits, then a character less at a time while the cut text still
/// overflows (sans letters differ in width, so the share alone can clip a
/// glyph).
pub fn fit(cx: &mut Cx<'_>, m: &mut Mounted) {
	let st = m.state::<BcState>();
	let measuring = st.labels.iter().any(|l| l.cut.is_some());
	// Every sibling reads the same layout snapshot. Keep the original room:
	// a crumb shrinks with its text, giving space to the remaining crumbs.
	let mut again = false;
	for l in &mut st.labels {
		let (room, cols) = if measuring {
			let Some((room, cols)) = l.cut.take() else {
				continue;
			};
			if cx.ui.scroll_size(l.el).w <= room + 0.5 {
				continue;
			}
			(room, cols - 1)
		} else {
			let room = cx.ui.client_size(l.el).w;
			let natural = cx.ui.scroll_size(l.el).w;
			if room <= 0.0 || natural <= room + 0.5 {
				continue;
			}
			let total = text::width(&[Span::plain(&l.full)]).max(1);
			#[expect(
				clippy::cast_possible_truncation,
				clippy::cast_sign_loss,
				clippy::cast_precision_loss,
				reason = "a small positive character count"
			)]
			let cols = ((total as f32) * room / natural).floor().max(2.0) as usize;
			cx.ui.set_attr(l.crumb, "title", l.full.clone());
			(room, cols)
		};
		let full = [Span::plain(&l.full)];
		let shown = text::plain(&text::truncate(&full, cols, Truncate::Middle));
		if shown != l.shown {
			cx.ui.set_text(l.el, &shown);
			l.shown = shown;
		}
		if cols > 2 {
			l.cut = Some((room, cols));
			again = true;
		}
	}
	if again {
		cx.st.refit.push(st.id.clone());
	}
}
