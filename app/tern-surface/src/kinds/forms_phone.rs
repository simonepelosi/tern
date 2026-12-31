//! omp's forms on a phone ([`crate::Env::phone`]): the settings sheet, the
//! hook prompt and the hook editor take the phone's grammar. Styles:
//! `omp-phone-forms.css`; the desktop never reaches this module.
//!
//! - **Settings** (`prefs` in the layer, [`prefs`]): no side dock (the host
//!   reserves no aside on a phone) but a full-width sheet at the large detent
//!   (`.pf.ph`): a grabber (`.ph-grab`) a drag on which, or on the head,
//!   follows the finger and closes past [`super::phone_sheet::DISMISS`], the
//!   title and a Done capsule (`.ph-done`) in a 54px head, the pages as a strip
//!   of labelled chips, and a footer (`.ph-foot`) with one white pill for the
//!   page's `save` action and a quiet one for its `delete`. An editor omp opens
//!   over the page (a picker, a card, a hook editor) is a page pushed over it
//!   (`.pf-editor`), with a back capsule (`.ph-pbar`, Escape for the program as
//!   the keyboard's would). A row's whole width presses its one action (a
//!   model's `edit`), an unordered many-option multi row shows a summary that
//!   opens omp's own editor for it (`activate`), and a stepper ticks a
//!   selection haptic per step, a rigid one at its ends.
//! - **Hook prompt** (`omp.overlay.hook-input`, [`fit`]): docked on the
//!   keyboard, the dock's status strip hidden under it ([`sync`]: `.ph-hook` on
//!   the dock), and omp's rows around it while it is typed in or the pane is
//!   short ([`sync_prompt`]: `.ph-prompt`, `.ph-prompt-typed`), compact and
//!   then smaller where the pane has no room for it ([`fit_prompt`]); a clear
//!   button in its field (`.ph-clear`), an error haptic and one shake as omp
//!   refuses a submit.
//! - **Hook editor** (`omp.overlay.hook-editor`): full height, Cancel and
//!   Submit in its head; the detail's file list as a collapsible bar
//!   (`.ph-staged`), a subject counter for a commit message (`.ph-subject`,
//!   [`SUBJECT`]), and chips inserting the files' names at the caret
//!   (`.ph-insert`); Open in editor hides.

use std::{cell::Cell, rc::Rc};

use serde_json::Value;
use stencil_i18n::tr;
use stencil_term::{Document, Kind, Node};
use stencil_ui::{
	Document as UiDoc, EditCommand, Event, EventKind, NodeId, PointerButton, Tag, css::Length,
};
use tern_icons::Icon;

use super::{chips::append_icon, editing::Op, editor, phone_sheet};
use crate::{
	Haptic,
	props::Props,
	view::{Cx, FitWhen, Mounted, Output, State},
};

/// The hook prompt's role.
const HOOK_INPUT: &str = "omp.overlay.hook-input";
/// The hook editor's role.
const HOOK_EDITOR: &str = "omp.overlay.hook-editor";
/// A commit subject's conventional length: the counter warns past it.
pub const SUBJECT: usize = 72;
/// Most options an unordered multi row shows inline on a phone; more open
/// the program's editor for it from a summary row.
const MULTI_INLINE: usize = 6;
/// Pane height (design px) under which the hook prompt needs the room of
/// omp's rows around it and of the clear band over it.
const PROMPT_SHORT: f32 = 410.0;
/// What the hook prompt takes with each part as short as it gets
/// (`omp-phone-forms.css`): two lines of title, the timer, a line each of the
/// hint and the reason, the field, Submit, and a chat style's insets.
const PROMPT_ROOMY: f32 = 320.0;
/// The same of the compact prompt.
const PROMPT_COMPACT: f32 = 179.0;
/// The narrowest pane the hook prompt's head and buttons fit side by side.
const PROMPT_WIDTH: f32 = 260.0;
/// Down speed (px/ms) past which a released drag closes the sheet.
const FLING: f32 = 0.8;

/// Whether `el` is one of omp's hook sheets (prompt or editor).
fn hook_role(ui: &UiDoc, el: NodeId) -> Option<&'static str> {
	let role = ui.attr(el, "data-role").and_then(|v| v.text())?;
	[HOOK_INPUT, HOOK_EDITOR].into_iter().find(|r| *role == **r)
}

/// Marks the dock `.ph-hook` while it holds a hook sheet on a phone: the
/// status strip under it hides, the sheet sits on the keyboard (after the
/// dock's sync).
pub fn sync(cx: &mut Cx<'_>) {
	let dock = cx.st.regions[1];
	let ui = &*cx.ui;
	let on = cx.env.phone
		&& cx.st.nodes.values().any(|m| {
			m.kind == Kind::Col
				&& ui.contains(m.el)
				&& hook_role(ui, m.el).is_some()
				&& ui.ancestors(m.el).any(|a| a == dock)
		});
	if cx.ui.has_class(dock, "ph-hook") != on {
		cx.ui.toggle_class(dock, "ph-hook", on);
	}
}

// ------------------------------------------------------------- settings

/// The settings sheet's phone parts ([`prefs`]).
#[derive(Clone, Copy, Debug)]
pub struct Sheet {
	/// The page (`.pf`).
	root:   NodeId,
	/// The pushed editor's back capsule's label.
	back:   NodeId,
	/// The footer, its white pill and quiet action.
	foot:   NodeId,
	save:   NodeId,
	quiet:  NodeId,
	/// The search pill (shown while a query is typed).
	search: NodeId,
}

/// Builds the phone parts of settings page `root`: the grabber and its
/// drag, Done in the head `brand`, the pushed editor's bar last and the
/// footer after `scroll`.
pub fn prefs(
	cx: &mut Cx<'_>,
	root: NodeId,
	brand: NodeId,
	search: NodeId,
	scroll: NodeId,
) -> Sheet {
	let ui = &mut *cx.ui;
	ui.add_class(root, "ph");
	let grab = ui.create(Tag::Div);
	ui.add_class(grab, "ph-grab");
	ui.set_attr(grab, "aria-hidden", "true");
	let first = ui.children(root).first().copied();
	ui.insert_before(root, grab, first);
	let done = button(ui, "ph-done", &tr!("forms_phone.done"));
	ui.set_attr(done, "data-act", "close");
	ui.append(brand, done);
	let bar = ui.create(Tag::Div);
	ui.add_class(bar, "ph-pbar");
	let back = ui.create(Tag::Button);
	for c in ["ph-back", "tp-press", "tp-btn"] {
		ui.add_class(back, c);
	}
	append_icon(ui, back, Icon::Back);
	let label = ui.create(Tag::Span);
	ui.append(back, label);
	ui.append(bar, back);
	ui.append(root, bar);
	let foot = ui.create(Tag::Div);
	ui.add_class(foot, "ph-foot");
	ui.add_class(foot, "sf-hidden");
	let quiet = button(ui, "ph-quiet", "");
	let save = button(ui, "ph-save", &tr!("forms_phone.save_changes"));
	ui.append(foot, quiet);
	ui.append(foot, save);
	let kids = ui.children(root);
	let after = kids
		.iter()
		.position(|&k| k == scroll)
		.and_then(|i| kids.get(i + 1).copied());
	ui.insert_before(root, foot, after);
	cx.on(back, EventKind::Click, |st: &mut State, _ui, ev: &mut Event| {
		ev.stop();
		st.out.push(Output::Escape);
	});
	for el in [grab, brand] {
		drag(cx, root, el);
	}
	Sheet { root, back: label, foot, save, quiet, search }
}

/// A pressable text button with class `class`.
fn button(ui: &mut UiDoc, class: &str, text: &str) -> NodeId {
	let b = ui.create(Tag::Button);
	for c in [class, "tp-press", "tp-btn"] {
		ui.add_class(b, c);
	}
	ui.set_text(b, text);
	b
}

/// Patches the phone parts to the page.
///
/// The back capsule names the page (`title`, less omp's `· unsaved`), the
/// footer offers the current page's `save` and `delete` actions (rows
/// `sections` hold), and the search pill shows while `query` is typed.
pub fn prefs_patch(ui: &mut UiDoc, sheet: Sheet, title: &str, sections: &[Value], query: &str) {
	let name = title.split(" \u{b7} ").next().unwrap_or(title).trim();
	ui.set_text(sheet.back, name);
	ui.toggle_class(sheet.search, "ph-on", !query.is_empty());
	let rows = sections.iter().flat_map(|s| {
		s.get("rows")
			.and_then(Value::as_array)
			.into_iter()
			.flatten()
	});
	let (mut save, mut delete) = (None, None);
	for row in rows {
		let r = Props(row.as_object().unwrap_or(&*EMPTY_MAP));
		let Some(c) = r.obj("control").filter(|c| c.str("k") == Some("action")) else {
			continue;
		};
		let Some(id) = r.str("id") else { continue };
		match c.str("act") {
			Some("save") if save.is_none() => save = Some(id),
			Some("delete") if delete.is_none() => {
				delete = Some((id, r.str("label")));
			},
			_ => {},
		}
	}
	ui.toggle_class(sheet.foot, "sf-hidden", save.is_none());
	if let Some(id) = save {
		action(ui, sheet.save, id, "save");
	}
	ui.toggle_class(sheet.quiet, "sf-hidden", delete.is_none());
	if let Some((id, label)) = delete {
		action(ui, sheet.quiet, id, "delete");
		ui.set_text(
			sheet.quiet,
			&label.map_or_else(|| tr!("forms_phone.delete"), std::borrow::Cow::Borrowed),
		);
	}
}

/// An empty map for rows that aren't objects.
static EMPTY_MAP: std::sync::LazyLock<serde_json::Map<String, Value>> =
	std::sync::LazyLock::new(serde_json::Map::new);

/// Makes `b` run action `act` of row `row` (the page's click handler sends
/// it, as the row's own button would).
fn action(ui: &mut UiDoc, b: NodeId, row: &str, act: &str) {
	ui.set_attr(b, "data-row", row.to_owned());
	ui.set_attr(b, "data-act", "act");
	ui.set_attr(b, "data-a", act.to_owned());
}

/// Tells the sheet what its pushed editor holds (`kid`, the first editor
/// child, or none): a hook editor brings its own head (Cancel and Submit),
/// so the back bar hides under it (`.ph-own` on the page).
pub fn prefs_editor(ui: &mut UiDoc, sheet: Sheet, doc: &Document, kid: Option<&str>) {
	let own_head = kid.and_then(|id| doc.get(id)).is_some_and(|n| {
		std::iter::once(n)
			.chain(doc.children(n))
			.any(|n| n.prop("role").and_then(Value::as_str) == Some(HOOK_EDITOR))
	});
	if ui.has_class(sheet.root, "ph-own") != own_head {
		ui.toggle_class(sheet.root, "ph-own", own_head);
	}
}

/// The control a press on row `row` (off its controls) runs on a phone.
///
/// Its `edit` action (a model) or multi summary, so the row presses as a whole,
/// as the grammar's disclosure rows do. Other actions (Delete, Save) keep to
/// their buttons.
pub fn row_target(ui: &UiDoc, row: NodeId) -> Option<NodeId> {
	let text = |n: NodeId, name: &str| ui.attr(n, name).and_then(|v| v.text());
	below(ui, row, &|_, n| match text(n, "data-act").as_deref() {
		Some("ph-more") => true,
		Some("act") => text(n, "data-a").as_deref() == Some("edit"),
		_ => false,
	})
}

/// The first element under `el` (depth first) `f` accepts.
fn below(ui: &UiDoc, el: NodeId, f: &dyn Fn(&UiDoc, NodeId) -> bool) -> Option<NodeId> {
	for &kid in ui.children(el) {
		if ui.node(kid).is_text() {
			continue;
		}
		if f(ui, kid) {
			return Some(kid);
		}
		if let Some(hit) = below(ui, kid, f) {
			return Some(hit);
		}
	}
	None
}

/// Whether multi control `c` draws as a summary on a phone ([`multi`]): it
/// is unordered and has more than [`MULTI_INLINE`] options.
pub fn summarizes(c: Props<'_>) -> bool {
	!c.flag("ordered") && c.arr("options").len() > MULTI_INLINE
}

/// A multi row's summary on a phone ([`summarizes`]): the values on and
/// "4 of 12", a press on which opens the program's own editor for it
/// (`activate`), as a pushed page.
pub fn multi(ui: &mut UiDoc, slot: NodeId, c: Props<'_>) {
	let total = c.arr("options").len();
	let on: Vec<&str> = c.arr("values").iter().filter_map(Value::as_str).collect();
	let b = ui.create(Tag::Button);
	for class in ["ph-more", "tp-press"] {
		ui.add_class(b, class);
	}
	ui.set_attr(b, "data-act", "ph-more");
	let list = ui.create(Tag::Span);
	ui.add_class(list, "ph-more-v");
	ui.set_text(list, &on.join(", "));
	let count = ui.create(Tag::Span);
	ui.add_class(count, "ph-more-n");
	ui.set_text(count, &format!("{} of {total}", on.len()));
	ui.append(b, list);
	ui.append(b, count);
	append_icon(ui, b, Icon::ChevR);
	ui.append(slot, b);
}

/// The haptic a press on a stepper's button gives on a phone: a selection
/// tick per step, rigid at an end (a disabled button, or the step that
/// reaches it).
pub fn step_haptic(st: &mut State, ui: &UiDoc, target: NodeId) {
	let Some(b) = ui.closest(target, ".pf-step button") else {
		return;
	};
	let end = ui.attr(b, "disabled").is_some() || ui.attr(b, "data-end").is_some();
	st.out.push(Output::Haptic(if end {
		Haptic::Rigid
	} else {
		Haptic::Selection
	}));
}

/// A drag in progress on the settings sheet.
#[derive(Clone, Copy, Debug, Default)]
struct Drag {
	/// Where it started and where it is (window px, y).
	from: f32,
	at:   f32,
	/// When it last moved (document ms) and its speed then (px/ms).
	t:    f64,
	v:    f32,
	held: bool,
}

/// Hooks the sheet drag on `el` (the grabber or the head) of page `root`:
/// it follows the finger (`--ph-dy`) and, released past
/// [`phone_sheet::DISMISS`] or flung, asks the program to close (Escape).
fn drag(cx: &mut Cx<'_>, root: NodeId, el: NodeId) {
	let d = Rc::new(Cell::new(Drag::default()));
	let down = Rc::clone(&d);
	cx.on(el, EventKind::PointerDown, move |_st, ui, ev| {
		if ev.button != PointerButton::Primary
			|| ui.closest(ev.target, "button").is_some_and(|b| b != el)
		{
			return;
		}
		down.set(Drag { from: ev.y, at: ev.y, t: ui.now, v: 0.0, held: true });
		ev.prevent();
	});
	let moving = Rc::clone(&d);
	cx.on(el, EventKind::PointerMove, move |st, ui, ev| {
		let mut g = moving.get();
		if !g.held {
			return;
		}
		ev.prevent();
		let dt = (ui.now - g.t).max(1.0);
		#[expect(clippy::cast_possible_truncation, reason = "ms")]
		let v = (ev.y - g.at) / dt as f32;
		g.v = v;
		g.at = ev.y;
		g.t = ui.now;
		moving.set(g);
		follow(ui, root, (g.at - g.from) / st.zoom.max(0.01));
	});
	for kind in [EventKind::PointerUp, EventKind::PointerCancel] {
		let up = Rc::clone(&d);
		cx.on(el, kind, move |st, ui, ev| {
			let g = up.take();
			if !g.held {
				return;
			}
			follow(ui, root, 0.0);
			let dy = (g.at - g.from) / st.zoom.max(0.01);
			if ev.kind == EventKind::PointerUp
				&& (dy > phone_sheet::DISMISS || (dy > 16.0 && g.v > FLING))
			{
				st.out.push(Output::Escape);
			}
		});
	}
}

/// Moves the sheet `dy` CSS px down (back at 0; never above its detent).
fn follow(ui: &mut UiDoc, root: NodeId, dy: f32) {
	let dy = dy.max(0.0);
	ui.toggle_class(root, "ph-held", dy > 0.0);
	ui.style(root).var("--ph-dy", Length::Px(dy));
}

// ----------------------------------------------------------------- hooks

/// Asks for [`fit`] on every pass for a hook sheet drawn on a phone (after
/// its render: a column fits only then).
pub fn mark(cx: &Cx<'_>, node: &Node, m: &mut Mounted) {
	if cx.env.phone && matches!(role(node), HOOK_INPUT | HOOK_EDITOR) {
		m.fit = Some(FitWhen { always: true, ..FitWhen::default() });
	}
}

/// Fits a hook sheet's phone parts (node `node`, drawn as `m`) after
/// layout: everything is in the DOM by then. Nothing for other nodes.
pub fn fit(cx: &mut Cx<'_>, node: &Node, m: &Mounted) {
	if !cx.env.phone || node.kind() != Kind::Col {
		return;
	}
	match hook_role(cx.ui, m.el) {
		Some(HOOK_INPUT) => fit_input(cx, node, m.el),
		Some(HOOK_EDITOR) => fit_editor(cx, node, m.el),
		_ => {},
	}
}

/// The first descendant of `node` (depth first) `f` accepts.
fn find<'d>(doc: &'d Document, node: &'d Node, f: &dyn Fn(&Node) -> bool) -> Option<&'d Node> {
	for kid in doc.children(node) {
		if f(kid) {
			return Some(kid);
		}
		if let Some(hit) = find(doc, kid, f) {
			return Some(hit);
		}
	}
	None
}

/// `node`'s role prop.
fn role(node: &Node) -> &str {
	node
		.prop("role")
		.and_then(Value::as_str)
		.unwrap_or_default()
}

/// The child element of `el` (depth first) with `data-role` `role`.
fn by_role(ui: &UiDoc, el: NodeId, role: &str) -> Option<NodeId> {
	below(ui, el, &|ui, n| {
		ui.attr(n, "data-role")
			.and_then(|v| v.text())
			.is_some_and(|r| *r == *role)
	})
}

/// The first child of `el` with class `class`.
fn deco(ui: &UiDoc, el: NodeId, class: &str) -> Option<NodeId> {
	ui.children(el)
		.iter()
		.copied()
		.find(|&c| ui.has_class(c, class))
}

/// Marks the dock for the hook prompt it holds on a phone, whose rows give it
/// their room over the keyboard: `.ph-prompt`, and `.ph-prompt-in` on the
/// dock's child it is in (after the dock's sync).
pub fn sync_prompt(cx: &mut Cx<'_>) {
	let dock = cx.st.regions[1];
	let ui = &*cx.ui;
	let prompt_in = if cx.env.phone {
		cx.st
			.nodes
			.values()
			.filter(|m| {
				m.kind == Kind::Col && ui.contains(m.el) && hook_role(ui, m.el) == Some(HOOK_INPUT)
			})
			.find_map(|m| {
				std::iter::once(m.el)
					.chain(ui.ancestors(m.el))
					.find(|&el| ui.parent(el) == Some(dock))
			})
	} else {
		None
	};
	if prompt_in.is_some() || ui.has_class(dock, "ph-prompt") {
		for kid in ui.children(dock).to_vec() {
			cx.ui
				.toggle_class(kid, "ph-prompt-in", prompt_in == Some(kid));
		}
		cx.ui.toggle_class(dock, "ph-prompt", prompt_in.is_some());
		if prompt_in.is_none() {
			for class in ["ph-prompt-short", "ph-prompt-tight"] {
				cx.ui.toggle_class(dock, class, false);
			}
		}
	}
	sync_typed(cx);
}

/// Marks the dock `.ph-prompt-typed` while the focus is in the hook prompt it
/// holds (after [`sync_prompt`], and as the focus moves).
pub fn sync_typed(cx: &mut Cx<'_>) {
	let dock = cx.st.regions[1];
	let ui = &*cx.ui;
	let typed = ui.has_class(dock, "ph-prompt")
		&& cx
			.doc()
			.focus()
			.and_then(|id| cx.st.nodes.get(id))
			.is_some_and(|m| {
				ui.ancestors(m.el)
					.any(|el| hook_role(ui, el) == Some(HOOK_INPUT))
			});
	if ui.has_class(dock, "ph-prompt-typed") != typed {
		cx.ui.toggle_class(dock, "ph-prompt-typed", typed);
	}
}

/// Fits hook prompt `el` to the pane over the keyboard and the key row:
/// `.ph-prompt-short` and `.ph-prompt-tight` (the compact prompt) on the dock,
/// and `--hi-zoom` on the prompt, under 1 where even the compact one does not
/// fit at the interface's font size. Only from what these do not change.
fn fit_prompt(cx: &mut Cx<'_>, el: NodeId) {
	let dock = cx.st.regions[1];
	let zoom = cx.st.zoom;
	let ui = &mut *cx.ui;
	if !ui.has_class(dock, "ph-prompt") {
		return;
	}
	let Some(pane) = ui.closest(dock, ".tv") else {
		return;
	};
	// The dock keeps the pane's padding clear at both ends (termview.css).
	let Some(Length::Px(pad)) = ui.node(pane).style().computed.var_length("--tv-py") else {
		return;
	};
	let own = ui.node(el);
	let home = own.layout().padding.bottom / own.style().computed.zoom();
	let size = ui.client_size(pane) / zoom;
	let narrow = (size.w / PROMPT_WIDTH).min(1.0);
	let room = (size.h - 2.0 * pad / zoom) / narrow - home;
	let tight = room < PROMPT_ROOMY;
	for (class, on) in [("ph-prompt-short", room < PROMPT_SHORT), ("ph-prompt-tight", tight)] {
		if ui.has_class(dock, class) != on {
			ui.toggle_class(dock, class, on);
		}
	}
	let fit = if tight {
		narrow * (room / PROMPT_COMPACT).clamp(0.1, 1.0)
	} else {
		narrow
	};
	ui.style(el).var("--hi-zoom", fit);
}

/// The hook prompt: whether its title takes several lines (`.ph-long`), its
/// field's clear button, and the shake and error
/// haptic as omp refuses a submit (the field's `tone` turns `error`).
fn fit_input(cx: &mut Cx<'_>, node: &Node, el: NodeId) {
	fit_prompt(cx, el);
	if let Some(title) = by_role(cx.ui, el, "omp.hook-input.title") {
		let long = cx
			.ui
			.node(title)
			.layout()
			.inline
			.as_ref()
			.is_some_and(|text| text.paragraph.lines.len() > 1);
		if cx.ui.has_class(el, "ph-long") != long {
			cx.ui.toggle_class(el, "ph-long", long);
		}
	}
	let doc = cx.doc();
	let Some(input) = find(doc, node, &|n| matches!(n.kind(), Kind::Input | Kind::Editor)) else {
		return;
	};
	let text = Props(input.props())
		.str("text")
		.unwrap_or_default()
		.to_owned();
	let input_id = input.id().to_owned();
	let Some(field) = by_role(cx.ui, el, "omp.hook-input.field") else {
		return;
	};
	let clear = if let Some(b) = deco(cx.ui, field, "ph-clear") {
		b
	} else {
		let ui = &mut *cx.ui;
		let b = ui.create(Tag::Button);
		for c in ["ph-clear", "sf-deco", "sf-types", "tp-press", "tp-btn"] {
			ui.add_class(b, c);
		}
		ui.set_attr(b, "aria-label", tr!("forms_phone.clear"));
		append_icon(ui, b, Icon::X);
		ui.append(field, b);
		cx.on(b, EventKind::Click, move |st, ui, ev| {
			ev.stop();
			clear_field(st, ui, &input_id);
		});
		b
	};
	if cx.ui.has_class(clear, "sf-hidden") != text.is_empty() {
		cx.ui.toggle_class(clear, "sf-hidden", text.is_empty());
	}
	let bad = cx
		.ui
		.attr(field, "data-tone")
		.and_then(|v| v.text())
		.is_some_and(|t| *t == *"error");
	if bad != cx.ui.has_class(el, "ph-bad") {
		cx.ui.toggle_class(el, "ph-bad", bad);
		cx.ui.toggle_class(field, "ph-shake", bad);
		if bad {
			cx.st.out.push(Output::Haptic(Haptic::Error));
		}
	}
}

/// Empties field `id` as a select-all and delete would (`edit` events).
fn clear_field(st: &mut State, ui: &mut UiDoc, id: &str) {
	edit(st, ui, id, Op::Command(EditCommand::SelectAll));
	edit(st, ui, id, Op::Command(EditCommand::DeleteBackward));
}

/// Applies `op` to field `id` natively and sends the program its `edit`.
fn edit(st: &mut State, ui: &mut UiDoc, id: &str, op: Op<'_>) {
	if st.host.hibernated && !crate::view::replayable_field(ui, st, id) {
		st.event(serde_json::json!({ "ev": "action", "id": id }));
		return;
	}
	let Some(m) = st.nodes.get_mut(id) else {
		return;
	};
	let Some(edited) = editor::edit(ui, m, id, op, st.host.hibernated) else {
		tracing::debug!(id, "hook field: native edit refused");
		return;
	};
	if st.host.hibernated {
		st.editing.local_draft_dirty = true;
	}
	if let Some(ev) = edited.event {
		st.event(ev);
	}
	st.refit.push(id.to_owned());
	st.dirty = true;
}

/// The hook editor: the detail's file list as a collapsible bar, a commit
/// subject's counter, and chips inserting the files' names at the caret.
fn fit_editor(cx: &mut Cx<'_>, node: &Node, el: NodeId) {
	let doc = cx.doc();
	let detail = find(doc, node, &|n| role(n) == "omp.hook-editor.detail")
		.map_or_default(|n| span_text(Props(n.props())));
	let title = find(doc, node, &|n| role(n) == "omp.hook-editor.title")
		.map_or_default(|n| span_text(Props(n.props())));
	let field = find(doc, node, &|n| matches!(n.kind(), Kind::Editor | Kind::Input));
	let text = field.map_or_default(|n| Props(n.props()).str("text").unwrap_or_default().to_owned());
	let field_id = field.map(|n| n.id().to_owned());
	let files = Files::parse(&detail);
	// The detail's files: a bar, opened to the full detail by its toggle.
	if let Some(files) = &files
		&& deco(cx.ui, el, "ph-staged").is_none()
	{
		let ui = &mut *cx.ui;
		let bar = ui.create(Tag::Div);
		for c in ["ph-staged", "sf-deco"] {
			ui.add_class(bar, c);
		}
		let t = ui.create(Tag::Span);
		ui.add_class(t, "ph-staged-t");
		ui.set_text(t, &files.summary());
		let tg = button(ui, "ph-staged-tg", &tr!("forms_phone.files"));
		append_icon(ui, tg, Icon::Chev);
		ui.set_attr(tg, "aria-expanded", "false");
		let all = ui.create(Tag::Div);
		ui.add_class(all, "ph-staged-all");
		ui.set_text(all, &files.paths.join("\n"));
		ui.append(bar, t);
		ui.append(bar, tg);
		ui.append(bar, all);
		ui.append(el, bar);
		cx.on(tg, EventKind::Click, move |st, ui, ev| {
			ev.stop();
			let open = !ui.has_class(el, "ph-open");
			ui.toggle_class(el, "ph-open", open);
			ui.set_attr(tg, "aria-expanded", open.to_string());
			st.out.push(Output::Haptic(Haptic::Selection));
			st.dirty = true;
		});
	}
	if cx.ui.has_class(el, "ph-files") != files.is_some() {
		cx.ui.toggle_class(el, "ph-files", files.is_some());
	}
	// A commit message's subject: its first line against the 72 columns.
	let commit = title.to_lowercase().contains("commit");
	let count = match deco(cx.ui, el, "ph-subject") {
		Some(c) => Some(c),
		None if commit => {
			let ui = &mut *cx.ui;
			let c = ui.create(Tag::Div);
			for class in ["ph-subject", "sf-deco"] {
				ui.add_class(c, class);
			}
			ui.set_attr(c, "aria-live", "polite");
			ui.append(el, c);
			Some(c)
		},
		None => None,
	};
	if let Some(c) = count {
		let n = subject_len(&text).to_string();
		let ui = &mut *cx.ui;
		if ui
			.attr(c, "data-n")
			.and_then(|v| v.text())
			.is_none_or(|v| *v != *n)
		{
			ui.set_text(c, &tr!("forms_phone.subject_length", count = &n, max = SUBJECT));
			ui.toggle_class(c, "warn", subject_len(&text) > SUBJECT);
			ui.set_attr(c, "data-n", n);
		}
	}
	// Chips inserting the files' names.
	if let (Some(files), Some(id)) = (&files, field_id)
		&& deco(cx.ui, el, "ph-insert").is_none()
	{
		let ui = &mut *cx.ui;
		let strip = ui.create(Tag::Div);
		for c in ["ph-insert", "sf-deco"] {
			ui.add_class(strip, c);
		}
		ui.set_attr(strip, "role", "toolbar");
		ui.set_attr(strip, "aria-label", tr!("forms_phone.insert"));
		let lead = ui.create(Tag::Span);
		ui.add_class(lead, "ph-insert-l");
		ui.set_text(lead, &tr!("forms_phone.insert"));
		ui.append(strip, lead);
		let mut chips = Vec::new();
		for leaf in files.leaves() {
			let b = button(ui, "ph-chip", leaf);
			ui.add_class(b, "sf-types");
			ui.append(strip, b);
			chips.push((b, leaf.to_owned()));
		}
		ui.append(el, strip);
		for (b, leaf) in chips {
			let id = id.clone();
			cx.on(b, EventKind::Click, move |st, ui, ev| {
				ev.stop();
				edit(st, ui, &id, Op::Insert(&leaf));
				st.out.push(Output::Haptic(Haptic::Light));
			});
		}
	}
}

/// The plain text of a `text` node's props (`spans` or `text`).
fn span_text(p: Props<'_>) -> String {
	if let Some(t) = p.str("text") {
		return t.to_owned();
	}
	p.arr("spans")
		.iter()
		.filter_map(|s| s.get("t").and_then(Value::as_str))
		.collect()
}

/// The characters of `text`'s first line.
pub fn subject_len(text: &str) -> usize {
	text.lines().next().unwrap_or_default().chars().count()
}

/// The file list a hook editor's detail names: `Label: a/b.rs, c/d.rs`.
#[derive(Debug, PartialEq, Eq)]
pub struct Files<'a> {
	/// The label before the colon, lower case (`staged`).
	label: String,
	/// The paths, in order.
	paths: Vec<&'a str>,
}

impl<'a> Files<'a> {
	/// Reads `detail` as a list of paths after a label; `None` when it is
	/// prose (an item with a space, or none that looks like a path).
	pub fn parse(detail: &'a str) -> Option<Self> {
		let (label, list) = detail.trim().split_once(':')?;
		let label = label.trim();
		if label.is_empty() || label.contains('\n') || label.split_whitespace().count() > 2 {
			return None;
		}
		let paths: Vec<&str> = list
			.split(',')
			.map(str::trim)
			.filter(|p| !p.is_empty())
			.collect();
		let pathy =
			|p: &&str| !p.contains(char::is_whitespace) && (p.contains('/') || p.contains('.'));
		if paths.is_empty() || !paths.iter().all(pathy) {
			return None;
		}
		Some(Self { label: label.to_lowercase(), paths })
	}

	/// The paths' last components.
	pub fn leaves(&self) -> impl Iterator<Item = &'a str> + '_ {
		self.paths.iter().map(|p| p.rsplit('/').next().unwrap_or(p))
	}

	/// `3 staged · replay.rs, session.rs, omp.rs`.
	pub fn summary(&self) -> String {
		let leaves: Vec<&str> = self.leaves().collect();
		format!("{} {} \u{b7} {}", self.paths.len(), self.label, leaves.join(", "))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn files_read_a_staged_list() {
		let f = Files::parse(
			"Staged: crates/surface/src/replay.rs, crates/surface/src/session.rs, \
			 crates/tern/src/omp.rs",
		)
		.expect("a list");
		assert_eq!(f.summary(), "3 staged \u{b7} replay.rs, session.rs, omp.rs");
		assert_eq!(f.leaves().collect::<Vec<_>>(), ["replay.rs", "session.rs", "omp.rs"]);
	}

	#[test]
	fn files_skip_prose() {
		assert_eq!(Files::parse("Match a title or an author, or jump straight to a number."), None);
		assert_eq!(Files::parse("Note: keep it short, please"), None);
		assert_eq!(Files::parse("Staged:"), None);
	}

	#[test]
	fn subject_counts_the_first_line() {
		assert_eq!(subject_len("surface: rename ReplayCursor to AckCursor\n\nbody"), 41);
		assert_eq!(subject_len(""), 0);
		assert_eq!(subject_len("ünïcode"), 7);
	}
}
