//! Collapsing the question docked over the composer.
//!
//! A question the program docks over its composer (omp's ask tool, an ACP
//! agent's form, plan or sign-in: a sheet of [`ASKS`] in `omp.dock.dialog`)
//! can cover the reply it asks about. The user collapses it to a one-line bar
//! and opens it again. That is the view's alone: the program hears nothing,
//! the sheet's nodes stay drawn (hidden) and keep their answers, and a new
//! question opens whole.
//!
//! The parts [`sync_ask`] keeps:
//! - `button.sf-deco.sf-ask-fold` leads the sheet's footer and collapses it;
//! - `button.sf-deco.sf-ask-peek`, the dialog's last child, is the bar: the
//!   open question, how many are answered, and a chevron. A press opens the
//!   sheet, as does dragging it up on a phone;
//! - `div.sf-deco.ph-ask-grab`, the dialog's first child on a phone: dragging
//!   it down collapses the sheet ([`phone_sheet::hook`]).
//!
//! The dialog is `.sf-ask-collapsed` while collapsed and `.sf-ask-expanded`
//! once opened again. While the question holds the program's keys, a key
//! would answer or cancel what the user cannot see: it opens the sheet instead
//! ([`View::expand_ask`]). Typing and edits in the question's field open it
//! too, and go on to the field ([`View::edit`]). Styles: `omp-panels.css`,
//! `omp-phone.css`.

use super::*;
use crate::{Haptic, kinds::phone_sheet};

/// The sheets that collapse.
const ASKS: [&str; 2] = ["omp.ask.card", FORM];
/// An ACP agent's sheet, patched in place when its next question comes.
const FORM: &str = "omp.overlay.ask";

/// How far up (px) a finger drags the bar to open the sheet.
const OPEN_DRAG: f32 = 16.0;

/// The question docked over the composer ([`sync_ask`]).
#[derive(Default)]
pub(super) struct DockedAsk {
	parts:     Option<Parts>,
	question:  Option<Question>,
	collapsed: bool,
	/// The program's keys go to the question, not to the composer.
	keys:      bool,
}

impl DockedAsk {
	/// Whether the program's keys go to a question out of sight.
	pub(super) const fn hides_keys(&self) -> bool {
		self.collapsed && self.keys
	}
}

/// What tells one question from the next.
#[derive(PartialEq, Eq)]
struct Question {
	/// When its sheet was added.
	birth: EpochId,
	/// What a [`FORM`] asks.
	asks:  Option<String>,
}

/// The elements [`sync_ask`] adds.
#[derive(Clone, Copy)]
struct Parts {
	dialog: NodeId,
	peek:   NodeId,
	title:  NodeId,
	count:  NodeId,
	grab:   Option<NodeId>,
	fold:   Option<NodeId>,
}

impl Parts {
	fn build(cx: &mut Cx<'_>, dialog: NodeId) -> Self {
		let ui = &mut *cx.ui;
		let peek = button(ui, "sf-ask-peek");
		ui.set_attr(peek, "aria-expanded", "false");
		let title = ui.create(Tag::Span);
		ui.add_class(title, "sf-ask-peek-title");
		ui.append(peek, title);
		let count = ui.create(Tag::Span);
		ui.add_class(count, "sf-ask-peek-count");
		ui.append(peek, count);
		chips::append_icon(ui, peek, Icon::ChevUp);
		ui.append(dialog, peek);
		cx.on(peek, EventKind::Click, |st, ui, ev| {
			ev.stop();
			collapse(st, ui, false);
		});
		let grab = cx.env.phone.then(|| {
			drag_open(cx, peek);
			let ui = &mut *cx.ui;
			let grab = ui.create(Tag::Div);
			ui.add_class(grab, "sf-deco");
			ui.add_class(grab, "ph-ask-grab");
			ui.set_attr(grab, "aria-hidden", "true");
			let first = ui.children(dialog).first().copied();
			ui.insert_before(dialog, grab, first);
			phone_sheet::hook(cx, grab, dialog, |st, ui| collapse(st, ui, true));
			grab
		});
		cx.on(peek, EventKind::PointerDown, |_, _, ev| ev.keep_focus());
		Self { dialog, peek, title, count, grab, fold: None }
	}

	/// Takes the parts out of a dialog still drawn. One that left keeps them
	/// while it fades, so a collapsed sheet does not show again.
	fn remove(self, ui: &mut stencil_ui::Document) {
		if !ui.contains(self.dialog) || ui.attr(self.dialog, "data-id").is_none() {
			return;
		}
		for el in [Some(self.peek), self.grab, self.fold]
			.into_iter()
			.flatten()
		{
			if ui.contains(el) {
				ui.remove(el);
			}
		}
		ui.remove_class(self.dialog, "sf-ask-collapsed");
		ui.remove_class(self.dialog, "sf-ask-expanded");
	}
}

/// A decoration button with class `class`.
fn button(ui: &mut stencil_ui::Document, class: &str) -> NodeId {
	let el = ui.create(Tag::Button);
	ui.add_class(el, "sf-deco");
	ui.add_class(el, class);
	el
}

/// Opens the sheet once a finger drags its bar `peek` up.
fn drag_open(cx: &mut Cx<'_>, peek: NodeId) {
	let from = Rc::new(Cell::new(None::<f32>));
	let start = Rc::clone(&from);
	cx.on(peek, EventKind::PointerDown, move |_, _, ev| {
		if ev.button == PointerButton::Primary {
			start.set(Some(ev.y));
			ev.prevent();
		}
	});
	let at = Rc::clone(&from);
	cx.on(peek, EventKind::PointerMove, move |st, ui, ev| {
		let Some(y) = at.get() else {
			return;
		};
		ev.prevent();
		if st.css(y - ev.y) > OPEN_DRAG {
			at.set(None);
			collapse(st, ui, false);
		}
	});
	for kind in [EventKind::PointerUp, EventKind::PointerCancel] {
		let from = Rc::clone(&from);
		cx.on(peek, kind, move |_, _, _| from.set(None));
	}
}

/// Collapses the docked question to its bar (`on`) or opens it; what stands
/// over it glides.
pub(super) fn collapse(st: &mut State, ui: &mut stencil_ui::Document, on: bool) {
	let Some(dialog) = st.composer.ask.parts.map(|p| p.dialog) else {
		return;
	};
	if st.composer.ask.collapsed == on || !ui.contains(dialog) {
		return;
	}
	st.composer.ask.collapsed = on;
	arm_flip(ui, st, Some(FOLD_MS));
	ui.toggle_class(dialog, "sf-ask-collapsed", on);
	ui.toggle_class(dialog, "sf-ask-expanded", !on);
	if st.host.phone {
		st.out.push(Output::Haptic(Haptic::Light));
	}
	st.dirty = true;
}

/// `node`'s role.
fn role(node: &Node) -> &str {
	node.role().unwrap_or_default()
}

/// The dock dialog holding a question that collapses, and its sheet.
fn docked_ask<'d>(st: &State, doc: &'d Document) -> Option<(&'d Node, &'d Node)> {
	dialogs(st, doc)?.find_map(|dialog| {
		let sheet = doc.children(dialog).find(|n| ASKS.contains(&role(n)))?;
		Some((dialog, sheet))
	})
}

/// The open question of `sheet` on one line, as drawn.
fn title(cx: &Cx<'_>, sheet: &Node) -> String {
	let doc = cx.doc();
	let open = find(doc, sheet, |n| role(n) == "omp.ask.open").unwrap_or(sheet);
	let asks = |n: &Node| {
		matches!(n.kind(), Kind::Text | Kind::Md)
			&& !matches!(role(n), "omp.ask.from" | "omp.ask.fold.mark")
			&& !copy_text(doc, n).trim().is_empty()
	};
	let Some(node) = find(doc, open, asks) else {
		return String::new();
	};
	// Markdown reads as its first block, without its markup.
	let block = (node.kind() == Kind::Md)
		.then(|| cx.st.nodes.get(node.id()))
		.flatten()
		.and_then(|m| {
			let ui = &*cx.ui;
			let of = |el| ui.children(el).iter().copied();
			let md = of(m.el).find(|&c| ui.has_class(c, "md"))?;
			of(md)
				.map(|c| ui.text_content(c))
				.find(|text| !text.trim().is_empty())
		});
	let text = block.unwrap_or_else(|| copy_text(doc, node));
	text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Keeps the parts that collapse the question docked over the composer (see
/// the module docs), and opens a question that is not the one collapsed.
/// True when the DOM changed.
pub(super) fn sync_ask(cx: &mut Cx<'_>) -> bool {
	let doc = cx.doc();
	let found = docked_ask(cx.st, doc)
		.and_then(|(dialog, sheet)| Some((cx.st.nodes.get(dialog.id())?.el, sheet)));
	let Some((dialog, sheet)) = found else {
		let Some(parts) = std::mem::take(&mut cx.st.composer.ask).parts else {
			return false;
		};
		parts.remove(cx.ui);
		return true;
	};
	let mut changed = false;
	let question = Some(Question {
		birth: doc.birth_epoch(sheet),
		asks:  (role(sheet) == FORM)
			.then(|| find(doc, sheet, |n| role(n) == "omp.ask.question"))
			.flatten()
			.map(|n| copy_text(doc, n)),
	});
	let keys =
		composer_node(cx.st, doc).is_some_and(|n| Props(n.props()).bool("folded").unwrap_or(false));
	let ask = &mut cx.st.composer.ask;
	ask.keys = keys;
	if ask.question != question {
		ask.question = question;
		ask.collapsed = false;
	}
	let phone = cx.env.phone;
	let old = ask.parts.take();
	let mut parts = match old {
		Some(p) if p.dialog == dialog && p.grab.is_some() == phone => p,
		old => {
			changed = true;
			if let Some(old) = old {
				old.remove(cx.ui);
			}
			Parts::build(cx, dialog)
		},
	};
	let footer = doc
		.children(sheet)
		.filter(|n| part::ask_actions(n))
		.last()
		.and_then(|n| cx.st.nodes.get(n.id()))
		.map(|m| m.el);
	parts.fold = parts.fold.filter(|&el| cx.ui.contains(el));
	if let Some(footer) = footer {
		let fold = parts.fold.unwrap_or_else(|| fold_button(cx));
		parts.fold = Some(fold);
		let ui = &mut *cx.ui;
		let first = ui
			.children(footer)
			.iter()
			.copied()
			.find(|&c| ui.node(c).pseudo.is_none());
		if first != Some(fold) {
			ui.insert_before(footer, fold, first);
			changed = true;
		}
	}
	let count = find(doc, sheet, |n| role(n) == "omp.ask.card.progress")
		.map_or_default(|n| copy_text(doc, n));
	for (el, text) in [(parts.title, title(cx, sheet)), (parts.count, count)] {
		if cx.ui.text_content(el) != text {
			cx.ui.set_text(el, &text);
			changed = true;
		}
	}
	let ask = &mut cx.st.composer.ask;
	ask.parts = Some(parts);
	if cx.ui.has_class(dialog, "sf-ask-collapsed") != ask.collapsed {
		cx.ui
			.toggle_class(dialog, "sf-ask-collapsed", ask.collapsed);
		changed = true;
	}
	changed
}

/// The footer's button that collapses the sheet.
fn fold_button(cx: &mut Cx<'_>) -> NodeId {
	let ui = &mut *cx.ui;
	let el = button(ui, "sf-ask-fold");
	let label = tr!("view_dialog.collapse");
	ui.set_attr(el, "aria-label", label.clone());
	ui.set_attr(el, "title", label);
	ui.set_attr(el, "aria-expanded", "true");
	chips::append_icon(ui, el, Icon::Chev);
	cx.on(el, EventKind::PointerDown, |_, _, ev| ev.keep_focus());
	cx.on(el, EventKind::Click, |st, ui, ev| {
		ev.stop();
		collapse(st, ui, true);
	});
	el
}

impl View {
	/// Opens the collapsed question that has the keys of `live`, the surface
	/// drawn in `grid`, as a key (`typing`: text) is about to go to it. True
	/// when the host drops that input, which would answer a question out of
	/// sight; text for the field the question opens on goes on to it.
	pub fn expand_ask(
		ui: &mut stencil_ui::Document,
		grid: NodeId,
		live: &Surface,
		typing: bool,
	) -> bool {
		let Some(state) = Self::grid_state(ui, grid, live) else {
			return false;
		};
		let mut st = state.borrow_mut();
		if !st.composer.ask.hides_keys() {
			return false;
		}
		collapse(&mut st, ui, false);
		!(typing && focused_editor(&st).is_some())
	}
}
