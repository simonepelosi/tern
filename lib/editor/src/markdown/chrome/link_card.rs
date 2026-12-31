//! The link card: a link's target with Edit, Open and Copy, under the link.
//!
//! It shows once the pointer has rested on a link for [`HOVER_MS`] and
//! hides when the pointer has been off both the link and the card for
//! [`AWAY_MS`]; on its way to the card, the link stays hovered
//! ([`Document::set_aim_host`]: the safe triangle). ⇧⌘K (the editor's
//! [`EditorEvent::LinkCard`](stencil_markdown::edit::EditorEvent::LinkCard)),
//! the bubble bar's Link ([`open`]) and the card's Edit show it as a
//! field: ⏎ links the whole link (or the selection) to what was typed, an
//! empty field unlinks, Esc cancels. While read-only, ⇧⌘K focuses Open
//! on an existing link instead. Open asks the host to open the
//! target; Copy puts it on the clipboard. Input outside the card closes it
//! ([`Document::set_layer_light_dismiss`]).

use stencil_markdown::edit::{
	Cx, MarkAttrs, MarkType, Selection,
	commands::{
		blocks::{set_link, unset_link},
		core::{extend_mark_range, set_text_selection},
	},
};
use stencil_ui::{
	Document, Event, EventKind, Key, KeyPress, Modifiers, NodeId, Tag,
	top_layer::{InputTrap, LayerTier},
	ui,
};

use super::source::{inside, put};
use crate::{
	host::{EditorAction, policy_markdown_keys},
	markdown::{
		MarkdownEditor, MarkdownHandle,
		input::{report, target_of, with},
		keys::Chord,
	},
};

/// How long the pointer rests on a link before its card shows (ms).
pub(in crate::markdown) const HOVER_MS: f64 = 400.0;
/// How long the pointer may be off the link and the card before the card
/// hides (ms).
pub(in crate::markdown) const AWAY_MS: f64 = 200.0;

/// The link under the pointer, waiting for its card.
#[derive(Clone, Copy, Debug)]
struct Hover {
	/// The link's element.
	a:     NodeId,
	/// Since when the pointer rests on it.
	since: f64,
}

/// The card on screen.
struct Card {
	/// `div.mde-card`.
	pop:   NodeId,
	/// The field while editing.
	input: Option<NodeId>,
	/// The link's target (empty: the selection is not linked).
	href:  String,
	/// The link's title, kept by an edit.
	title: Option<String>,
	/// A position at the hovered link's start (`None`: the link at the
	/// selection, or the selection to link).
	at:    Option<usize>,
	/// The hovered link's element; otherwise use the editor selection.
	under: Option<NodeId>,
}

/// The link card's state.
#[derive(Default)]
pub(in crate::markdown) struct LinkCard {
	/// A link the pointer rests on.
	hover: Option<Hover>,
	/// Since when the pointer is off the link and the card.
	away:  Option<f64>,
	/// The card.
	card:  Option<Card>,
}

impl LinkCard {
	/// Whether the card shows.
	pub(in crate::markdown) const fn is_open(&self) -> bool {
		self.card.is_some()
	}

	/// Whether it shows as a field.
	pub(in crate::markdown) const fn is_editing(&self) -> bool {
		matches!(&self.card, Some(Card { input: Some(_), .. }))
	}

	/// Only a card opened by hovering follows the pointer. A keyboard
	/// action must stay available while the pointer moves away.
	fn follows_pointer(&self) -> bool {
		self
			.card
			.as_ref()
			.is_some_and(|c| c.under.is_some() && c.input.is_none())
	}

	/// The card's element.
	pub(in crate::markdown) fn pop(&self) -> Option<NodeId> {
		self.card.as_ref().map(|c| c.pop)
	}
}

/// The target and title of the link drawn by `a`, and the position at its
/// start.
fn link_at(
	ed: &MarkdownEditor,
	ui: &Document,
	a: NodeId,
) -> Option<(String, Option<String>, usize)> {
	let pos = ed.editor.view().pos_from_dom(ui, a, 0, 1)?;
	let node = ed.editor.state().doc.resolve(pos).node_after()?;
	match &node.marks().get(MarkType::Link)?.attrs {
		MarkAttrs::Link { href, title } => {
			Some((href.to_string(), title.as_ref().map(ToString::to_string), pos))
		},
		MarkAttrs::None => None,
	}
}

/// The pointer is over `target`: a link starts its card's delay; off the
/// link and the card, a showing card starts hiding.
pub(super) fn hover(ed: &mut MarkdownEditor, ui: &mut Document, target: NodeId) {
	let st = &ed.chrome.card;
	if st
		.card
		.as_ref()
		.is_some_and(|c| c.under.is_none() || inside(ui, target, c.pop))
	{
		ed.chrome.card.away = None;
		return;
	}
	let root = ed.editor.root();
	let a = ui
		.closest(target, "a")
		.filter(|&a| inside(ui, a, root) && link_at(ed, ui, a).is_some());
	let now = ui.now;
	let st = &mut ed.chrome.card;
	if let Some(a) = a {
		st.away = None;
		if st.hover.is_none_or(|h| h.a != a) {
			st.hover = Some(Hover { a, since: now });
			ui.wake_at(now + HOVER_MS);
		}
	} else {
		st.hover = None;
		if st.follows_pointer() && st.away.is_none() {
			st.away = Some(now);
			ui.wake_at(now + AWAY_MS);
		}
	}
}

/// The pointer left the document: a card waiting shows no more, one
/// showing hides.
pub(super) fn leave(ed: &mut MarkdownEditor, ui: &mut Document) {
	let now = ui.now;
	let st = &mut ed.chrome.card;
	st.hover = None;
	if st.follows_pointer() && st.away.is_none() {
		st.away = Some(now);
		ui.wake_at(now + AWAY_MS);
	}
}

/// Per frame: the rest delay and the hide delay; whether either still
/// waits.
pub(super) fn tick(ed: &mut MarkdownEditor, ui: &mut Document, now: f64) -> bool {
	if let Some(t) = ed.chrome.card.away
		&& now - t >= AWAY_MS
	{
		close(ed, ui);
	}
	if let Some(h) = ed.chrome.card.hover
		&& !ed.chrome.card.is_editing()
		&& now - h.since >= HOVER_MS
	{
		ed.chrome.card.hover = None;
		show_hovered(ed, ui, h.a);
	}
	ed.chrome.card.hover.is_some() || ed.chrome.card.away.is_some()
}

/// Shows the card of the link drawn by `a`.
fn show_hovered(ed: &mut MarkdownEditor, ui: &mut Document, a: NodeId) {
	if !ui.contains(a) {
		return;
	}
	let Some((href, title, at)) = link_at(ed, ui, a) else {
		return;
	};
	show(ed, ui, Shown { href, title, at: Some(at), under: Some(a) }, false);
}

/// The editor asks for the link card (⇧⌘K): consumed.
pub(super) fn event(ed: &mut MarkdownEditor, ui: &mut Document) -> bool {
	open(ed, ui);
	true
}

/// Opens the link field under the selection (⇧⌘K, the bubble bar's Link).
/// While read-only, only an existing link offers Open and Copy.
pub(in crate::markdown) fn open(ed: &mut MarkdownEditor, ui: &mut Document) {
	let editing = ed.editor.editable();
	let (href, title) = match ed.editor.mark_attributes(MarkType::Link) {
		Some(MarkAttrs::Link { href, title }) => (href.to_string(), title.map(|t| t.to_string())),
		_ if editing => (String::new(), None),
		_ => return,
	};
	show(ed, ui, Shown { href, title, at: None, under: None }, editing);
}

/// What a card shows.
struct Shown {
	/// See [`Card::href`].
	href:  String,
	/// See [`Card::title`].
	title: Option<String>,
	/// See [`Card::at`].
	at:    Option<usize>,
	/// See [`Card::under`].
	under: Option<NodeId>,
}

/// Builds the card of `shown` (a field with `editing`) in place of any
/// other.
fn show(ed: &mut MarkdownEditor, ui: &mut Document, shown: Shown, editing: bool) {
	close(ed, ui);
	let root = ed.root;
	let pop = ui.create(Tag::Div);
	ui.append(ed.col, pop);
	ui!(patch ui, pop => <div class="pop mde-card" role="dialog" aria-label={stencil_i18n::tr!("markdown_link.link")}/>);
	let Shown { href, title, at, under } = shown;
	if let Some(a) = under {
		ui.set_aim_host(pop, Some(a));
	}
	let mut card = Card { pop, input: None, href, title, at, under };
	let mut open_button = None;
	if editing {
		let input = ui.create(Tag::Input);
		ui.add_class(input, "mde-card-in");
		ui.set_attr(input, "placeholder", stencil_i18n::tr!("markdown_link.paste_or_type_a_link"));
		ui.set_attr(input, "spellcheck", "false");
		ui.set_attr(input, "aria-label", stencil_i18n::tr!("markdown_link.link_address"));
		ui.append(pop, input);
		ui.set_input_value(input, &card.href);
		card.input = Some(input);
	} else {
		let url = ui.create(Tag::Span);
		ui.append(pop, url);
		ui!(patch ui, url => <span class="mde-card-url" title={card.href.clone()}>{card.href.clone()}</span>);
		let edit_keys = policy_markdown_keys(ui, root, Chord::Link);
		for (label, title, act) in [
			(
				stencil_i18n::tr!("markdown_link.edit"),
				stencil_i18n::tr!("markdown_link.edit_title", shortcut = edit_keys),
				Act::Edit,
			),
			(
				stencil_i18n::tr!("markdown_link.open"),
				stencil_i18n::tr!("markdown_link.open_title", key = stencil_kit::keycap("cmd")),
				Act::Open,
			),
			(
				stencil_i18n::tr!("markdown_link.copy"),
				stencil_i18n::tr!("markdown_link.copy_title").into_owned(),
				Act::Copy,
			),
		] {
			if act == Act::Edit && !ed.editor.editable() {
				continue;
			}
			let b = ui.create(Tag::Button);
			ui.append(pop, b);
			ui!(patch ui, b => <button class="btn sm quiet" title={title}>{label}</button>);
			if under.is_none() && act == Act::Open {
				open_button = Some(b);
			}
			ui.on_event(b, EventKind::Click, move |ui, ev| {
				ev.prevent();
				button(ui, root, act);
			});
		}
	}
	ui.on_event(pop, EventKind::KeyDown, move |ui, ev| keydown(ui, root, ev));
	ui.show_top_layer(pop, LayerTier::Popover, InputTrap::None);
	ui.set_layer_light_dismiss(pop, None);
	ui.on_event(pop, EventKind::Dismiss, move |ui, ev| {
		if ev.target == pop {
			ev.prevent();
			let _ = with(ui, root, |ed, ui, _| close(ed, ui));
		}
	});
	let input = card.input;
	ed.chrome.card.card = Some(card);
	ed.chrome.card.away = None;
	put(ed, ui, pop, move |ui| {
		MarkdownHandle::from_root(root).with_view(ui, |ui, ed| {
			let anchor = if let Some(a) = under {
				ui.contains(a).then(|| ui.rect_now(a).raw())
			} else {
				let mut rects = Vec::new();
				ed.editor.selection_rects(ui, &mut rects);
				rects
					.into_iter()
					.reduce(|a, b| a.union(&b))
					.or_else(|| ed.editor.caret_rect(ui))
					.or_else(|| ed.editor.node_selection_rect(ui))
			};
			if anchor.is_none() {
				close(ed, ui);
			}
			anchor
		})?
	});
	if let Some(target) = input.or(open_button) {
		ui.focus(target);
	}
	tracing::debug!(editing = input.is_some(), "md_link_card");
}

/// What a card button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
	/// Show the field.
	Edit,
	/// Open the target.
	Open,
	/// Copy the target.
	Copy,
}

/// A card button.
fn button(ui: &mut Document, root: NodeId, act: Act) {
	let href = with(ui, root, |ed, ui, _| {
		let card = ed.chrome.card.card.take()?;
		ui.hide_top_layer(card.pop);
		ui.remove(card.pop);
		match act {
			Act::Edit => {
				let Card { href, title, at, under, .. } = card;
				show(ed, ui, Shown { href, title, at, under }, true);
				None
			},
			Act::Open => {
				if card.under.is_none() {
					ed.focus(ui);
				}
				Some(card.href)
			},
			Act::Copy => {
				ui.copy(card.href);
				ed.focus(ui);
				None
			},
		}
	});
	if let Some(Some(href)) = href {
		ui.emit(root, EditorAction::Open {
			target: target_of(&href),
			mods:   Modifiers { primary: true, ..Modifiers::default() },
		});
	}
}

/// Keys in the card: ⏎ in the field applies it, Esc closes the card; none
/// reaches the document.
fn keydown(ui: &mut Document, root: NodeId, ev: &mut Event) {
	let Some(press) = ev.key_press() else {
		return;
	};
	ev.stop();
	match press.key {
		Key::Escape => {
			ev.prevent();
			let _ = with(ui, root, |ed, ui, _| close(ed, ui));
		},
		Key::Enter => {
			let mut out = Vec::new();
			let applied = with(ui, root, |ed, ui, doc| {
				let card = ed.chrome.card.card.as_ref()?;
				let input = card.input?;
				let url = ui.input_value(input).trim().to_owned();
				let (at, title) = (card.at, card.title.clone());
				let keep = ed.editor.state().selection;
				close(ed, ui);
				super::source::run(ed, ui, doc, &mut out, move |cx: &mut Cx<'_>| {
					relink(cx, at, &url, title.as_deref(), keep)
				});
				Some(())
			});
			if applied.flatten().is_some() {
				ev.prevent();
			}
			report(ui, root, out);
		},
		_ => {},
	}
}

/// Links the link at `at` (else the link at the selection, or the
/// selection) to `url`, or unlinks it when `url` is empty; a hovered link's
/// edit keeps the selection `keep`.
fn relink(
	cx: &mut Cx<'_>,
	at: Option<usize>,
	url: &str,
	title: Option<&str>,
	keep: Selection,
) -> bool {
	if let Some(p) = at {
		set_text_selection(p, p)(cx);
	}
	extend_mark_range(MarkType::Link, None)(cx);
	let done = if url.is_empty() {
		unset_link(cx)
	} else {
		set_link(url, title)(cx)
	};
	if done && at.is_some() && !cx.dry {
		cx.tr.set_selection(keep);
	}
	done
}

/// A key in the document while the card shows: Esc closes it.
pub(super) fn key(ed: &mut MarkdownEditor, ui: &mut Document, press: &KeyPress) -> bool {
	if press.key == Key::Escape && ed.chrome.card.is_open() {
		close(ed, ui);
		return true;
	}
	false
}

/// A press in the document: one on the card (not its controls) is the
/// card's.
pub(super) fn press(ed: &MarkdownEditor, ui: &Document, target: NodeId) -> bool {
	ed.chrome
		.card
		.pop()
		.is_some_and(|pop| inside(ui, target, pop))
}

/// The scroller scrolled: a hovered card hides, a field follows the text.
pub(super) fn scrolled(ed: &mut MarkdownEditor, ui: &mut Document) {
	ed.chrome.card.hover = None;
	if !ed.chrome.card.is_editing() {
		close(ed, ui);
	}
}

/// Closes the card (and forgets a pending one).
pub(in crate::markdown) fn close(ed: &mut MarkdownEditor, ui: &mut Document) {
	let st = &mut ed.chrome.card;
	st.hover = None;
	st.away = None;
	if let Some(c) = st.card.take() {
		let focused = ui.focused().is_some_and(|node| inside(ui, node, c.pop));
		ui.hide_top_layer(c.pop);
		ui.remove(c.pop);
		if focused {
			ed.focus(ui);
		}
	}
}

#[cfg(test)]
mod tests;
