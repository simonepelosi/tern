//! The bubble editor bar: a small glass toolbar over a text selection with
//! Turn into (the block kind of the selection, as a menu), Bold, Italic,
//! Strikethrough, Code and Link (the link card's field, [`link_card::open`]),
//! and Comment where the host takes them ([`EditorPolicy::comments`]).
//!
//! It is for a non-empty text selection (or everything selected) holding
//! text while the editor is editable and focused (or focus is in the bar or
//! its menu). It hides at once otherwise: a caret, a selected node, a gap
//! cursor, picked blocks, a selection in a code block, focus elsewhere (a
//! press on the bar keeps the editor's), a drag selecting text or moving
//! blocks, the link card's field, the selection scrolled out of view, or
//! Esc (until the selection changes). Its rules are checked after every
//! handler the adapter routes (`chrome::after`), every editor event and
//! every frame. A selection that changed while it was hidden shows it once
//! it has been still for [`SHOW_DELAY_MS`] (a drag or ⇧-arrows selecting do
//! not flash it); a shown bar follows the selection at once. During an IME
//! composition it stays as it is. It sits [`GAP`] px above the selection,
//! centered on it; below when there is no room above; shifted to stay inside
//! the pane, and over the selection when it fills the pane.
//!
//! Buttons show their mark as pressed (`.on`, `aria-pressed`) while it is
//! active in the selection and are dimmed (`aria-disabled`) when their
//! command does not apply. Pressing the bar keeps the editor's focus and
//! selection.
//!
//! Keys: ⌥Tab in the editor moves focus into the bar (a `role="toolbar"`
//! with one Tab stop); there ←/→ move between buttons (stopping at the
//! ends), Home/End jump to them, ⏎/Space press, ↓ or ⏎ on Turn into opens
//! its menu, Esc and Tab go back to the editor. ⌘/⌃ chords (⌘B, ⇧⌘K, …)
//! still reach the editor.

use smallvec::SmallVec;
use stencil_icons::{Icon, IconHandle};
use stencil_kit::{IconButton, Menu, MenuHandle, MenuItem};
use stencil_markdown::{
	CalloutKind,
	edit::{
		Attrs, Cx, Editor, MarkType, Node, NodeType, Selection,
		commands::{blocks, core, core::Active, list},
	},
};
use stencil_math::Size;
use stencil_platform::{AccelMods, Accelerator};
use stencil_ui::{
	Document, Event, EventKind, Key, KeyPress, NodeId, Tag,
	css::Property as P,
	gfx::Rect,
	placement::{Placement, Side, place},
	top_layer::{Anchor, AnchorPlacement, AnchorSizing},
};

use super::{
	handle, link_card,
	source::{inside, run},
};
use crate::{
	host::EditorPolicy,
	markdown::{
		MarkdownEditor, MarkdownHandle,
		input::{Did, report, with},
	},
};

/// The bar's distance from the selection (px).
const GAP: f32 = 8.0;
/// The room kept between the bar (and its menu) and the pane's edges (px).
const MARGIN: f32 = 8.0;
/// The Turn into menu's distance from its button (px).
const MENU_GAP: f32 = 4.0;
/// How long a changed selection stays still before the bar shows (ms): a
/// drag or ⇧-arrows selecting do not flash it on the way.
const SHOW_DELAY_MS: f64 = 250.0;

/// A block kind Turn into makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
	/// A paragraph, out of every wrapper.
	Text,
	/// A heading of the level.
	Heading(u8),
	/// A bulleted list.
	Bullet,
	/// A numbered list.
	Numbered,
	/// A to-do list.
	Todo,
	/// A quote.
	Quote,
	/// A Note callout.
	Callout,
	/// A code block.
	Code,
}

/// The kinds in menu order. When several are active, the last one names the
/// selection's kind (a to-do list is also a bulleted list, a list in a
/// quote is quoted).
const TURNS: [Turn; 10] = [
	Turn::Text,
	Turn::Heading(1),
	Turn::Heading(2),
	Turn::Heading(3),
	Turn::Bullet,
	Turn::Numbered,
	Turn::Todo,
	Turn::Quote,
	Turn::Callout,
	Turn::Code,
];

impl Turn {
	/// Its name.
	fn label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Text => stencil_i18n::tr!("markdown_block.text"),
			Self::Heading(1) => stencil_i18n::tr!("markdown_block.heading_1"),
			Self::Heading(2) => stencil_i18n::tr!("markdown_block.heading_2"),
			Self::Heading(_) => stencil_i18n::tr!("markdown_block.heading_3"),
			Self::Bullet => stencil_i18n::tr!("markdown_block.bulleted_list"),
			Self::Numbered => stencil_i18n::tr!("markdown_block.numbered_list"),
			Self::Todo => stencil_i18n::tr!("markdown_block.to_do_list"),
			Self::Quote => stencil_i18n::tr!("markdown_block.quote"),
			Self::Callout => stencil_i18n::tr!("markdown_block.callout"),
			Self::Code => stencil_i18n::tr!("markdown_block.code"),
		}
	}

	/// Its icon (the slash menu's).
	const fn icon(self) -> Icon {
		match self {
			Self::Text => Icon::Type,
			Self::Heading(1) => Icon::Heading1,
			Self::Heading(2) => Icon::Heading2,
			Self::Heading(_) => Icon::Heading3,
			Self::Bullet => Icon::List,
			Self::Numbered => Icon::ListOrdered,
			Self::Todo => Icon::ListChecks,
			Self::Quote => Icon::TextQuote,
			Self::Callout => Icon::Info,
			Self::Code => Icon::Code,
		}
	}

	/// Whether the selection is of this kind.
	fn active(self, ed: &Editor) -> bool {
		let node = |kind, attrs| ed.is_active(Active::Node(kind, attrs));
		match self {
			Self::Text => node(NodeType::Paragraph, None),
			Self::Heading(level) => {
				node(NodeType::Heading, Some(Attrs::Heading { level, setext: false }))
			},
			Self::Bullet => node(NodeType::BulletList, None),
			Self::Numbered => node(NodeType::OrderedList, None),
			Self::Todo => [false, true].into_iter().any(|checked| {
				node(NodeType::ListItem, Some(Attrs::ListItem { checked: Some(checked) }))
			}),
			Self::Quote => node(NodeType::Blockquote, None),
			Self::Callout => node(NodeType::Callout, None),
			Self::Code => node(NodeType::CodeBlock, None),
		}
	}

	/// Turns the selected blocks into this kind: out of their wrappers into
	/// paragraphs first, then into the kind.
	fn command(self) -> impl Fn(&mut Cx<'_>) -> bool {
		move |cx| {
			core::clear_nodes(cx)
				&& match self {
					Self::Text => true,
					Self::Heading(level) => blocks::set_heading(level)(cx),
					Self::Bullet => list::toggle_bullet_list(cx),
					Self::Numbered => list::toggle_ordered_list(cx),
					Self::Todo => list::toggle_task_list(cx),
					Self::Quote => blocks::toggle_blockquote(cx),
					Self::Callout => blocks::set_callout(CalloutKind::Note)(cx),
					Self::Code => blocks::set_code_block("")(cx),
				}
		}
	}
}

/// The kind naming the selection (see [`TURNS`]), if any.
fn current(ed: &Editor) -> Option<Turn> {
	TURNS.into_iter().rev().find(|t| t.active(ed))
}

/// A mark button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
	/// Strong emphasis.
	Bold,
	/// Emphasis.
	Italic,
	/// Strikethrough.
	Strike,
	/// Inline code.
	Code,
}

/// The mark buttons in bar order.
const MARKS: [Mark; 4] = [Mark::Bold, Mark::Italic, Mark::Strike, Mark::Code];

impl Mark {
	/// Its mark.
	const fn kind(self) -> MarkType {
		match self {
			Self::Bold => MarkType::Strong,
			Self::Italic => MarkType::Em,
			Self::Strike => MarkType::Strike,
			Self::Code => MarkType::Code,
		}
	}

	/// Its accessible name.
	fn label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Bold => stencil_i18n::tr!("markdown_format.bold"),
			Self::Italic => stencil_i18n::tr!("markdown_format.italic"),
			Self::Strike => stencil_i18n::tr!("markdown_format.strikethrough"),
			Self::Code => stencil_i18n::tr!("markdown_block.code"),
		}
	}

	/// Its tooltip, with the shortcut.
	fn title(self) -> String {
		let chord = match self {
			Self::Bold => mod_key('B', false),
			Self::Italic => mod_key('I', false),
			Self::Strike => mod_key('X', true),
			Self::Code => "`".to_owned(),
		};
		stencil_i18n::tr!("markdown_format.with_shortcut", label = self.label(), shortcut = chord)
	}

	/// Its icon.
	const fn icon(self) -> Icon {
		match self {
			Self::Bold => Icon::Bold,
			Self::Italic => Icon::Italic,
			Self::Strike => Icon::Strikethrough,
			Self::Code => Icon::Code,
		}
	}

	/// Toggles it over the selection.
	fn command(self) -> fn(&mut Cx<'_>) -> bool {
		match self {
			Self::Bold => blocks::toggle_bold,
			Self::Italic => blocks::toggle_italic,
			Self::Strike => blocks::toggle_strike,
			Self::Code => blocks::toggle_code,
		}
	}
}

/// `key` after the platform's command modifier, and Shift when `shift`, as
/// its menus show it (`⌘B`, `⇧⌘X`, `Ctrl+B`, `Ctrl+Shift+X`).
fn mod_key(key: char, shift: bool) -> String {
	let mods = AccelMods { shortcut: true, shift, ..AccelMods::default() };
	Accelerator::new(stencil_platform::Key::Char(key), mods).label(stencil_kit::shortcut_keymap())
}

/// What a bar button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
	/// Opens (or closes) the Turn into menu.
	Turn,
	/// Toggles a mark.
	Mark(Mark),
	/// Opens the link card's field.
	Link,
	/// Asks the host for a comment on the selection.
	Comment,
}

/// The bar's elements.
struct Bar {
	/// `div.mde-bubble` (`role="toolbar"`), a child of the column.
	root:       NodeId,
	/// The Turn into button.
	turn:       NodeId,
	/// Its label (the selection's kind).
	turn_label: NodeId,
	/// The mark buttons, in [`MARKS`] order.
	marks:      [NodeId; 4],
	/// The Link button.
	link:       NodeId,
	/// The Comment button.
	comment:    Option<NodeId>,
}

impl Bar {
	/// Every button in order (the arrow keys' path).
	fn buttons(&self) -> SmallVec<[NodeId; 7]> {
		let [b, i, s, c] = self.marks;
		[self.turn, b, i, s, c, self.link]
			.into_iter()
			.chain(self.comment)
			.collect()
	}
}

/// What the bar last checked.
#[derive(Clone, Debug)]
struct Seen {
	/// The selection.
	sel:     Selection,
	/// The document (compared by identity).
	doc:     Node,
	/// The scroller's size.
	size:    Size,
	/// Whether the editor's state allowed the bar ([`allowed`]).
	allowed: bool,
	/// Whether the selection is one the bar is for ([`shows_for`]).
	fits:    bool,
}

/// The bubble bar's state.
#[derive(Default)]
pub(in crate::markdown) struct Bubble {
	/// The bar, once first shown.
	bar:       Option<Bar>,
	/// Whether it shows.
	shown:     bool,
	/// The open Turn into menu.
	menu:      Option<MenuHandle>,
	/// What it last checked.
	seen:      Option<Seen>,
	/// When the selection, changed while the bar was hidden, will have
	/// been still for [`SHOW_DELAY_MS`].
	due:       Option<f64>,
	/// Esc hid the bar for the current selection.
	dismissed: bool,
}

/// An editor event: the selection moved or the document changed under it
/// (the bar follows). Never consumes it.
pub(super) fn event(
	ed: &mut MarkdownEditor,
	ui: &mut Document,
	ev: &stencil_markdown::edit::EditorEvent,
) -> bool {
	if matches!(ev, stencil_markdown::edit::EditorEvent::SelectionChanged) {
		update(ed, ui, false);
	}
	false
}

/// The scroller scrolled: the bar follows the selection inside the pane,
/// hides once it is out of view and comes back with it; an open menu
/// closes.
pub(super) fn scrolled(ed: &mut MarkdownEditor, ui: &mut Document) {
	close_menu(ed, ui);
	update(ed, ui, true);
}

/// After every routed handler and every frame: the bar checks its rules
/// again (focus, the selection, the document, a drag, the link card, a
/// resize) and shows once a changed selection has been still for
/// [`SHOW_DELAY_MS`].
pub(super) fn sync(ed: &mut MarkdownEditor, ui: &mut Document) {
	update(ed, ui, false);
}

/// ⌥Tab in the editor while the bar shows moves focus to its first button;
/// Esc hides it until the selection changes. Whether it took the key.
pub(super) fn key(ed: &mut MarkdownEditor, ui: &mut Document, press: &KeyPress) -> bool {
	let m = press.mods;
	if !ed.chrome.bubble.shown || m.primary || m.secondary || m.shift {
		return false;
	}
	match press.key {
		Key::Escape if !m.alt => {
			ed.chrome.bubble.dismissed = true;
			hide(ed, ui);
			true
		},
		Key::Tab if m.alt => {
			let Some(bar) = &ed.chrome.bubble.bar else {
				return false;
			};
			let first = bar.turn;
			rove(ui, bar, first);
			stencil_kit::focus::focus_doc(ui, first);
			true
		},
		_ => false,
	}
}

/// Whether the editor's state allows the bar, whatever the selection:
/// editable, focused (or focus in the bar or its menu), no drag selecting
/// text or moving blocks, no link card field. Cheap enough for every frame.
fn allowed(ed: &MarkdownEditor, ui: &Document) -> bool {
	let e = &ed.editor;
	if !e.editable() || e.dragging() || ed.chrome.handle.dragging() || ed.chrome.card.is_editing() {
		return false;
	}
	let focus = ui.focused();
	focus == Some(e.root())
		|| ed.chrome.bubble.menu.is_some_and(|m| m.is_open(ui))
		|| ed
			.chrome
			.bubble
			.bar
			.as_ref()
			.is_some_and(|b| focus.is_some_and(|f| inside(ui, f, b.root)))
}

/// Whether the bar is for `sel`: a non-empty text selection (or
/// everything) holding text, with neither end in code, that is not whole
/// blocks picked.
fn shows_for(doc: &Node, sel: Selection) -> bool {
	if !matches!(sel, Selection::Text { .. } | Selection::All { .. }) || sel.empty() {
		return false;
	}
	let (from, to) = (sel.from(), sel.to());
	if [from, to]
		.into_iter()
		.any(|pos| doc.resolve(pos).parent().kind().is_code())
		|| handle::picked(doc, sel).is_some()
	{
		return false;
	}
	let mut text = false;
	doc.nodes_between(from, to, &mut |node, _, _, _| {
		text |= node.text().is_some_and(|t| !t.is_empty());
		!text
	});
	text
}

/// Checks the bar's rules: it hides at once when they fail; a changed
/// selection it fits shows it after [`SHOW_DELAY_MS`] of stillness; a shown
/// bar follows the selection and its active states (`moved`: the view
/// scrolled). During an IME composition it stays as it is.
fn update(ed: &mut MarkdownEditor, ui: &mut Document, moved: bool) {
	// A press in the document while the menu is open focuses the editor
	// (the menu's opener): the menu closes.
	if ed.chrome.bubble.menu.is_some_and(|m| m.is_open(ui)) && ui.focused() == Some(ed.editor.root())
	{
		close_menu(ed, ui);
	}
	if ed.editor.preedit().is_some() {
		return;
	}
	let now = ui.now;
	let allowed = allowed(ed, ui);
	let stencil_ui::gfx::Size { w, h } = ui.box_size(ed.root);
	let size = [w, h];
	let state = ed.editor.state();
	let b = &mut ed.chrome.bubble;
	let (sel_changed, changed) = match &b.seen {
		Some(s) => {
			let sel = s.sel != state.selection;
			(
				sel,
				sel || !s.doc.ptr_eq(&state.doc) || s.size != Size::from(size) || s.allowed != allowed,
			)
		},
		None => (true, true),
	};
	if changed {
		let fits = shows_for(&state.doc, state.selection);
		b.seen = Some(Seen {
			sel: state.selection,
			doc: state.doc.clone(),
			size: Size::from(size),
			allowed,
			fits,
		});
	}
	if sel_changed {
		b.dismissed = false;
	}
	if changed && !b.shown {
		b.due = Some(now + SHOW_DELAY_MS);
	}
	let fits = b.seen.as_ref().is_some_and(|s| s.fits);
	if !allowed || !fits || b.dismissed {
		hide(ed, ui);
		return;
	}
	if b.shown {
		if changed || moved {
			place_bar(ed, ui);
		}
		return;
	}
	let ready = match b.due {
		Some(t) if now < t => {
			ui.wake_at(t);
			return;
		},
		Some(_) => {
			b.due = None;
			true
		},
		None => false,
	};
	// Still for long enough, or back in view after a scroll.
	if ready || moved {
		place_bar(ed, ui);
	}
}

/// Hides the bar (and its menu); focus inside it goes back to the editor.
fn hide(ed: &mut MarkdownEditor, ui: &mut Document) {
	close_menu(ed, ui);
	let Some(bar) = &ed.chrome.bubble.bar else {
		return;
	};
	if !ed.chrome.bubble.shown {
		return;
	}
	let root = bar.root;
	let had_focus = ui.focused().is_some_and(|f| inside(ui, f, root));
	ui.set_attr(root, "hidden", "");
	ed.chrome.bubble.shown = false;
	if had_focus {
		ed.focus(ui);
	}
	tracing::trace!("md_bubble_hide");
}

/// Mounts the bar into the column (hidden).
fn mount(ui: &mut Document, col: NodeId, ed_root: NodeId) -> Bar {
	let root = ui.create(Tag::Div);
	for c in ["pop", "mde-bubble"] {
		ui.add_class(root, c);
	}
	ui.set_attr(root, "role", "toolbar");
	ui.set_attr(root, "aria-label", stencil_i18n::tr!("markdown_format.formatting"));
	ui.set_attr(root, "aria-orientation", "horizontal");
	ui.set_attr(root, "hidden", "");
	let turn = ui.create(Tag::Button);
	ui.add_class(turn, "mde-bubble-turn");
	ui.set_attr(turn, "title", stencil_i18n::tr!("markdown_format.turn_into"));
	ui.set_attr(turn, "aria-haspopup", "menu");
	ui.set_attr(turn, "aria-expanded", "false");
	let turn_label = ui.create(Tag::Span);
	ui.add_class(turn_label, "mde-bubble-kind");
	ui.append(turn, turn_label);
	let chev = IconHandle::mount(Icon::Chev, ui, turn).root;
	ui.set_attr(chev, "aria-hidden", "true");
	ui.append(root, turn);
	separator(ui, root);
	let marks = MARKS.map(|m| {
		IconButton::default()
			.icon(m.icon())
			.label(m.label())
			.title(m.title())
			.mount_in(ui, root)
	});
	separator(ui, root);
	let link = IconButton::default()
		.icon(Icon::Link)
		.label(stencil_i18n::tr!("markdown_link.link"))
		.title(stencil_i18n::tr!("markdown_link.shortcut", shortcut = mod_key('K', true)))
		.mount_in(ui, root);
	let takes_comments = ui
		.context::<EditorPolicy>(ed_root)
		.is_some_and(|p| p.comments);
	let comment = takes_comments.then(|| {
		IconButton::default()
			.icon(Icon::Message)
			.title(stencil_i18n::tr!("markdown_format.comment"))
			.mount_in(ui, root)
	});
	ui.append(col, root);
	let bar = Bar { root, turn, turn_label, marks, link, comment };
	for b in bar.buttons() {
		ui.set_attr(b, "tabindex", "-1");
	}
	ui.set_attr(turn, "tabindex", "0");
	// Pressing the bar keeps the editor's focus and selection, and never
	// reaches the editor's own press handling.
	ui.on_event(root, EventKind::PointerDown, |_, ev| {
		ev.prevent();
		ev.stop();
	});
	ui.on_event(root, EventKind::KeyDown, move |ui, ev| bar_key(ui, ed_root, ev));
	// Focus leaving the bar for anything but the editor or its menu hides
	// it (checked after the handler, `chrome::after`).
	ui.on_event(root, EventKind::FocusOut, move |ui, _| {
		let _ = with(ui, ed_root, |_, _, _| ());
	});
	ui.on_event(turn, EventKind::Click, move |ui, _| act(ui, ed_root, Action::Turn));
	for (m, b) in MARKS.into_iter().zip(marks) {
		ui.on_event(b, EventKind::Click, move |ui, _| act(ui, ed_root, Action::Mark(m)));
	}
	ui.on_event(link, EventKind::Click, move |ui, _| act(ui, ed_root, Action::Link));
	if let Some(comment) = comment {
		ui.on_event(comment, EventKind::Click, move |ui, _| act(ui, ed_root, Action::Comment));
	}
	bar
}

/// A vertical rule between the bar's groups.
fn separator(ui: &mut Document, parent: NodeId) {
	let sep = ui.create(Tag::Span);
	ui.add_class(sep, "mde-bubble-sep");
	ui.set_attr(sep, "role", "separator");
	ui.set_attr(sep, "aria-orientation", "vertical");
	ui.append(parent, sep);
}

/// Updates the buttons to the selection: the kind's name, pressed and
/// dimmed states.
fn show_states(ed: &MarkdownEditor, ui: &mut Document, bar: &Bar) {
	let e = &ed.editor;
	let kind = current(e).map_or_else(|| stencil_i18n::tr!("markdown_format.multiple"), Turn::label);
	ui.set_text(bar.turn_label, &kind);
	ui.set_attr(
		bar.turn,
		"aria-label",
		stencil_i18n::tr!("markdown_format.turn_into_kind", kind = kind),
	);
	for (m, b) in MARKS.into_iter().zip(bar.marks) {
		let on = e.is_active(Active::Mark(m.kind(), None));
		ui.toggle_class(b, "on", on);
		ui.set_attr(b, "aria-pressed", if on { "true" } else { "false" });
		disable(ui, b, !e.can(m.command()));
	}
	let linked = e.is_active(Active::Mark(MarkType::Link, None));
	ui.toggle_class(bar.link, "on", linked);
	ui.set_attr(bar.link, "aria-pressed", if linked { "true" } else { "false" });
}

/// Dims button `b` (still focusable, as toolbar buttons stay) or not.
fn disable(ui: &mut Document, b: NodeId, off: bool) {
	if off {
		ui.set_attr(b, "aria-disabled", "true");
	} else {
		ui.remove_attr(b, "aria-disabled");
	}
}

/// The visible pane ([`super::place::pane`]) inside the window's viewport.
fn pane(ed: &MarkdownEditor, ui: &Document) -> Rect {
	let stencil_ui::gfx::Size { w, h } = ui.viewport;
	super::place::pane(ui, ed.root).intersect(&Rect::new(0.0, 0.0, w, h))
}

/// Update the controls now, then measure the resulting bar and the
/// selection together once the text has reflowed.
fn place_bar(ed: &mut MarkdownEditor, ui: &mut Document) {
	if ed.chrome.bubble.bar.is_none() {
		ed.chrome.bubble.bar = Some(mount(ui, ed.col, ed.root));
	}
	let Some(bar) = &ed.chrome.bubble.bar else {
		return;
	};
	show_states(ed, ui, bar);
	let root = bar.root;
	ui.remove_attr(root, "hidden");
	let was = ed.chrome.bubble.shown;
	ed.chrome.bubble.shown = true;
	let handle = MarkdownHandle::from_root(ed.root);
	ui.after_layout(root, move |ui| {
		let _ = handle.with_view(ui, |ui, ed| {
			if ed.chrome.bubble.shown {
				position(ed, ui, root, was);
			}
		});
	});
}

/// Hide the bar when no part of the selection is in view.
fn position(ed: &mut MarkdownEditor, ui: &mut Document, root: NodeId, was: bool) {
	let pane = pane(ed, ui);
	let mut rects = Vec::new();
	ed.editor.selection_rects(ui, &mut rects);
	let Some(sel) = rects
		.iter()
		.filter(|r| r.bottom() > pane.y && r.y < pane.bottom())
		.map(|r| {
			let top = r.y.max(pane.y);
			Rect::new(r.x, top, r.w, r.bottom().min(pane.bottom()) - top)
		})
		.reduce(|a, b| a.union(&b))
	else {
		return hide(ed, ui);
	};
	let size = ui.box_size(root);
	let p = place_over(sel, size, pane);
	let col = ui.rect_now(ed.col).raw();
	let z = ui.node(root).style().computed.zoom();
	let stencil_ui::gfx::Vec2 { x, y } = p.local(col, z);
	ui.style(root).set(P::Left, x).set(P::Top, y);
	ui.toggle_class(root, "below", p.side == Side::Below);
	if !was {
		tracing::trace!(x = p.x, y = p.y, side = ?p.side, "md_bubble_show");
	}
}

/// Where a bar of `size` goes for the visible selection `sel` inside
/// `pane`: [`GAP`] px above it, centered (below when only that side has
/// room), shifted inside, and over the selection when neither side has
/// room.
fn place_over(sel: Rect, size: Size, pane: Rect) -> Placement {
	let (w, h) = (size.w, size.h);
	let center = sel.x + sel.w / 2.0;
	let anchor = Rect::new(center - w / 2.0, sel.y, w, sel.h);
	let p = place(anchor, size, pane, GAP, MARGIN, Side::Above);
	let (top, bottom) = (pane.y + MARGIN, pane.bottom() - MARGIN - h);
	Placement { y: p.y.min(bottom).max(top), ..p }
}

/// Makes `to` the bar's one Tab stop.
fn rove(ui: &mut Document, bar: &Bar, to: NodeId) {
	for b in bar.buttons() {
		ui.set_attr(b, "tabindex", if b == to { "0" } else { "-1" });
	}
}

/// A key on the bar: the arrow keys, Home and End move between buttons, ↓
/// on Turn into opens its menu, Esc and Tab go back to the editor; ⏎ and
/// Space press the focused button. ⌘/⌃ chords go on to the editor; other
/// keys stop here (they would edit the selection).
fn bar_key(ui: &mut Document, root: NodeId, ev: &mut Event) {
	let Some(press) = ev.key_press() else {
		return;
	};
	if press.mods.primary || press.mods.secondary {
		return;
	}
	ev.stop();
	let target = ev.target;
	let took = with(ui, root, |ed, ui, _| {
		let Some(bar) = &ed.chrome.bubble.bar else {
			return false;
		};
		let buttons = bar.buttons();
		let at = buttons.iter().position(|&b| inside(ui, target, b));
		let to = match (press.key, at) {
			(Key::Left, Some(i)) => Some(i.saturating_sub(1)),
			(Key::Right, Some(i)) => Some((i + 1).min(buttons.len() - 1)),
			(Key::Home, _) => Some(0),
			(Key::End, _) => Some(buttons.len() - 1),
			(Key::Down, Some(0)) => {
				open_menu(ed, ui, true);
				return true;
			},
			(Key::Escape | Key::Tab, _) => {
				ed.focus(ui);
				return true;
			},
			(Key::Enter | Key::Space, _) => return false,
			_ => return true,
		};
		if let Some(to) = to {
			let node = buttons[to];
			rove(ui, bar, node);
			stencil_kit::focus::focus_doc(ui, node);
		}
		true
	});
	if took == Some(true) {
		ev.prevent();
	}
}

/// A bar button was pressed.
fn act(ui: &mut Document, root: NodeId, action: Action) {
	let mut out = Vec::new();
	let _ = with(ui, root, |ed, ui, doc| {
		let keyboard = ed
			.chrome
			.bubble
			.bar
			.as_ref()
			.is_some_and(|b| ui.focused().is_some_and(|f| inside(ui, f, b.root)));
		match action {
			Action::Turn => {
				if ed.chrome.bubble.menu.is_some_and(|m| m.is_open(ui)) {
					close_menu(ed, ui);
				} else {
					open_menu(ed, ui, keyboard);
				}
				return;
			},
			Action::Mark(m) => {
				if !ed.editor.can(m.command()) {
					return;
				}
				tracing::debug!(mark = ?m, "md_bubble_mark");
				run(ed, ui, doc, &mut out, m.command());
			},
			Action::Link => {
				tracing::debug!("md_bubble_link");
				if keyboard {
					ed.focus(ui);
				}
				link_card::open(ed, ui);
			},
			Action::Comment => out.push(Did::Comment),
		}
		update(ed, ui, false);
	});
	report(ui, root, out);
}

/// Opens the Turn into menu under its button (inside the pane), the
/// selection's kind checked and highlighted (the first kind from the
/// keyboard when none is).
fn open_menu(ed: &mut MarkdownEditor, ui: &mut Document, keyboard: bool) {
	let Some(bar) = &ed.chrome.bubble.bar else {
		return;
	};
	let (button, root) = (bar.turn, ed.root);
	let now = current(&ed.editor);
	let items = TURNS.map(|t| {
		let on = now == Some(t);
		MenuItem::new(t.label())
			.lead(t.icon())
			.radio(on)
			.disabled(!on && !ed.editor.can(t.command()))
			.on_click(move |ui| turn(ui, root, t))
	});
	let mut menu = Menu::<()>::default()
		.label(stencil_i18n::tr!("markdown_format.turn_into"))
		.class("mde-turn")
		.invoker(button)
		.items(items)
		.on_close(move |ui| {
			let _ = with(ui, root, |ed, ui, _| close_menu(ed, ui));
		});
	match now.and_then(|t| TURNS.iter().position(|&k| k == t)) {
		Some(i) => menu = menu.select(i),
		None if keyboard => menu = menu.select(0),
		None => {},
	}
	let handle = menu.open_below(ui, button);
	ui.set_layer_anchor_sizing(
		handle.root,
		Some(AnchorPlacement {
			anchor: Anchor::Node(button),
			prefer: Side::Below,
			gap:    MENU_GAP,
			margin: MARGIN,
		}),
		AnchorSizing::Within(root),
	);
	ui.set_attr(button, "aria-expanded", "true");
	ed.chrome.bubble.menu = Some(handle);
	tracing::debug!(keyboard, "md_bubble_turn_menu");
}

/// Closes the Turn into menu (focus inside it goes back where it was).
fn close_menu(ed: &mut MarkdownEditor, ui: &mut Document) {
	if let Some(menu) = ed.chrome.bubble.menu.take() {
		menu.close(ui);
	}
	if let Some(bar) = &ed.chrome.bubble.bar {
		ui.set_attr(bar.turn, "aria-expanded", "false");
	}
}

/// Turn into `kind` was chosen: the selected blocks become that kind (the
/// selection's own kind changes nothing).
fn turn(ui: &mut Document, root: NodeId, kind: Turn) {
	let mut out = Vec::new();
	let _ = with(ui, root, |ed, ui, doc| {
		if kind.active(&ed.editor) {
			return;
		}
		tracing::debug!(?kind, "md_bubble_turn");
		run(ed, ui, doc, &mut out, kind.command());
		update(ed, ui, false);
	});
	report(ui, root, out);
}

#[cfg(test)]
mod tests;
