//! Assistive-technology actions (AccessKit requests, see [`crate::a11y`])
//! performed through the paths user input takes: presses dispatch the
//! pointer events a click or a secondary press would, edits go through the
//! text field's edit path (an edit context's app gets them as
//! [`super::BeforeInput`]), scrolling through the programmatic scroll API.

use accesskit::{Action, ActionData, ActionRequest, ScrollHint, ScrollUnit};

use super::{
	BeforeInput, ChainKind, Event, EventKind, Key, Pointer, PointerButton,
	dispatch::{dispatch, flush_pending},
	edit, field, focus, set_chain,
};
use crate::{Document, NodeId, ScrollBehavior, ScrollBlock, Tag, a11y, gfx};

/// Distance of an item scroll (`ScrollUnit::Item`), CSS px: an arrow key's
/// line.
const ITEM_SCROLL: f32 = 40.0;

/// Performs `request` (see [`Document::accessibility_action`]).
pub fn perform(doc: &mut Document, request: &ActionRequest) -> bool {
	let Some(target) = a11y::element(doc, request.target_node).filter(|&n| doc.layer_allows(n))
	else {
		return false;
	};
	doc.flush();
	let disabled = disabled(doc, target);
	let data = request.data.as_ref();
	let handled = match request.action {
		Action::Click | Action::Expand | Action::Collapse if !disabled => {
			click(doc, target);
			true
		},
		Action::Focus if focus::focusable(doc, target) => {
			focus::set_focus(doc, Some(target), focus::FocusType::Keyboard);
			true
		},
		Action::Blur if doc.focused() == Some(target) => {
			focus::set_focus(doc, None, focus::FocusType::Script);
			true
		},
		Action::ScrollIntoView => {
			let block = match data {
				Some(ActionData::ScrollHint(ScrollHint::TopEdge | ScrollHint::TopLeft)) => {
					ScrollBlock::Start
				},
				Some(ActionData::ScrollHint(ScrollHint::BottomEdge | ScrollHint::BottomRight)) => {
					ScrollBlock::End
				},
				_ => ScrollBlock::Nearest,
			};
			doc.scroll_into_view(target, block);
			true
		},
		Action::ScrollUp | Action::ScrollDown | Action::ScrollLeft | Action::ScrollRight => {
			scroll_by(doc, target, request.action, data)
		},
		Action::SetScrollOffset => match data {
			Some(ActionData::SetScrollOffset(p)) if super::scroll_range(doc, target).is_some() => {
				doc.scroll_to(target, p.x as f32, p.y as f32, ScrollBehavior::Auto);
				true
			},
			_ => false,
		},
		Action::ReplaceSelectedText if !disabled && edit_writable(doc, target) => match data {
			Some(ActionData::Value(value)) => {
				edit::deliver(doc, target, BeforeInput::Insert(value.to_string()));
				true
			},
			_ => false,
		},
		Action::SetTextSelection if !disabled && edit::is_edit(doc, target) => match data {
			Some(ActionData::SetTextSelection(selection)) => {
				edit_select(doc, target, selection.anchor, selection.focus)
			},
			_ => false,
		},
		Action::SetValue | Action::ReplaceSelectedText if !disabled && editable(doc, target) => {
			match data {
				Some(ActionData::Value(value)) => {
					let replace_all = request.action == Action::SetValue;
					edit(doc, target, value, replace_all);
					true
				},
				_ => false,
			}
		},
		Action::SetTextSelection if !disabled => match data {
			Some(ActionData::SetTextSelection(selection)) => {
				select(doc, target, selection.anchor, selection.focus)
			},
			_ => false,
		},
		Action::ShowContextMenu => {
			let rect = doc.rect_now(target).raw();
			let center = rect.center();
			context_menu(doc, target, center, Pointer::MOUSE).ran
		},
		Action::Increment if !disabled && a11y::adjustable(doc, target) => {
			let up = if a11y::horizontal(doc, target) {
				Key::Right
			} else {
				Key::Up
			};
			key(doc, target, up)
		},
		Action::Decrement if !disabled && a11y::adjustable(doc, target) => {
			let down = if a11y::horizontal(doc, target) {
				Key::Left
			} else {
				Key::Down
			};
			key(doc, target, down)
		},
		_ => false,
	};
	flush_pending(doc);
	field::flush_reveal(doc);
	handled
}

/// Whether `node` is disabled: a `disabled` control or `aria-disabled`.
fn disabled(doc: &Document, node: NodeId) -> bool {
	let control = matches!(doc.node(node).tag(), Some(Tag::Button | Tag::Input | Tag::Textarea));
	(control && doc.attr(node, "disabled").is_some())
		|| doc
			.attr(node, "aria-disabled")
			.and_then(crate::AttrValue::text)
			.is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

/// Whether `node` is a text field that takes edits (not `readonly`).
fn editable(doc: &Document, node: NodeId) -> bool {
	field::is_field(doc, node) && field::writable(doc, node)
}

/// Whether `node` has an edit context that takes edits (not read-only).
fn edit_writable(doc: &Document, node: NodeId) -> bool {
	doc.edit_context(node)
		.is_some_and(|context| !context.read_only)
}

/// Moves edit context `target`'s selection to the run positions `anchor`
/// and `focus`: its app gets them as a [`BeforeInput::Select`] in its text
/// window. False before the app reported a window, or for positions in
/// another node.
fn edit_select(
	doc: &mut Document,
	target: NodeId,
	anchor: accesskit::TextPosition,
	focus: accesskit::TextPosition,
) -> bool {
	let Some(window) = edit::state(doc, target).and_then(|s| s.text.as_ref()) else {
		return false;
	};
	let mut runs = Vec::new();
	a11y::text::edit_runs(window, &mut runs);
	let (value, base) = (window.text.as_str(), a11y::text::edit_base(window));
	let (Some(anchor), Some(focus)) = (
		a11y::text::byte_of(value, target, &runs, base, anchor),
		a11y::text::byte_of(value, target, &runs, base, focus),
	) else {
		return false;
	};
	edit::deliver(doc, target, BeforeInput::Select { anchor, focus });
	true
}

/// A pointer event of `kind` with `button` at the center of `target`.
fn pointer_event(doc: &Document, kind: EventKind, target: NodeId, button: PointerButton) -> Event {
	let rect = doc.rect_now(target).raw();
	let mut event = Event::new(kind, target);
	let c = rect.center();
	event.x = c.x;
	event.y = c.y;
	event.button = button;
	event.clicks = 1;
	event
}

/// A primary click on `target` without moving the pointer: `PointerDown`
/// with `:active`, focus of the nearest focusable inclusive ancestor (unless
/// prevented), `PointerUp`, `Click`.
fn click(doc: &mut Document, target: NodeId) {
	let mut down = pointer_event(doc, EventKind::PointerDown, target, PointerButton::Primary);
	set_chain(doc, ChainKind::Active, Some(target));
	dispatch(doc, &mut down);
	if !down.is_prevented() && doc.contains(target) {
		let focus_target = doc
			.inclusive_ancestors(target)
			.find(|&n| focus::focusable(doc, n));
		if let Some(node) = focus_target {
			focus::set_focus(doc, Some(node), focus::FocusType::Keyboard);
		}
	}
	set_chain(doc, ChainKind::Active, None);
	if !doc.contains(target) {
		return;
	}
	let mut up = pointer_event(doc, EventKind::PointerUp, target, PointerButton::Primary);
	dispatch(doc, &mut up);
	if doc.contains(target) {
		let mut click = pointer_event(doc, EventKind::Click, target, PointerButton::Primary);
		dispatch(doc, &mut click);
	}
}

/// A secondary press and release by `pointer` at `pos` on `target` (apps
/// open context menus on the secondary `PointerDown`): the assistive
/// `ShowContextMenu` action and a touch's long press. A text field's own
/// context menu, unless a handler prevented the press, is the system edit
/// menu ([`field_menu`]), as is a press inside the focused input's host
/// text (a composer the app edits itself, [`super::HostText`]).
pub(super) fn context_menu(
	doc: &mut Document,
	target: NodeId,
	pos: gfx::Vec2,
	pointer: Pointer,
) -> MenuPress {
	let press = |kind| {
		let mut event = Event::new(kind, target);
		event.x = pos.x;
		event.y = pos.y;
		event.button = PointerButton::Secondary;
		event.clicks = 1;
		event.pointer = pointer;
		event
	};
	let mut down = press(EventKind::PointerDown);
	let mut up = press(EventKind::PointerUp);
	let ran = dispatch(doc, &mut down);
	let ran = dispatch(doc, &mut up) || ran;
	let menu = MenuPress { ran, taken: down.is_stopped() || down.is_prevented() };
	let focused = doc
		.inclusive_ancestors(target)
		.find(|&n| field::is_field(doc, n))
		.filter(|&n| doc.focused() == Some(n) && !disabled(doc, n));
	if down.is_prevented() {
		return menu;
	}
	if let Some(node) = focused {
		let rect = doc
			.input
			.caret
			.unwrap_or_else(|| gfx::Rect::from_origin_size(pos, gfx::Size::ZERO));
		field_menu(doc, node, rect);
	} else if let Some(node) = super::touch::host_frame(doc, target, pos) {
		super::handles::show_menu(doc, super::handles::Owner::Host(node));
	}
	menu
}

/// What a [`context_menu`] press came to.
#[derive(Clone, Copy, Debug)]
pub(super) struct MenuPress {
	/// A handler ran.
	pub ran:   bool,
	/// A handler took the press (stopped or prevented its `PointerDown`), as
	/// one opening its menu does.
	pub taken: bool,
}

/// Asks the host for the edit menu of focused text field `node`, pointing
/// at `rect` (viewport CSS px): Copy and Cut over a selection (never a
/// password's), Paste where it takes edits, Select All while not all of
/// the value is selected. A Select All chosen from it shows it again
/// ([`super::InputState::menu_field`]), as `UIKit`'s fields do.
pub(super) fn field_menu(doc: &mut Document, node: NodeId, rect: gfx::Rect) {
	let input = doc.node(node).input.field();
	if input.preedit.is_some() {
		return;
	}
	let (start, end) = (input.anchor.min(input.caret), input.anchor.max(input.caret));
	let all = start == 0 && end == input.value.len();
	let copy = start != end && !doc.is_secret(node);
	let writable = editable(doc, node);
	doc.input.menu_field = Some(node);
	doc.show_edit_menu(super::EditMenu {
		rect,
		copy,
		cut: copy && writable,
		paste: writable,
		select_all: !all,
	});
}

/// `key` pressed and released on `target` (Increment / Decrement). Returns
/// whether a handler ran.
fn key(doc: &mut Document, target: NodeId, key: Key) -> bool {
	let mut down = Event::new(EventKind::KeyDown, target);
	down.key = Some(key);
	let mut up = Event::new(EventKind::KeyUp, target);
	up.key = Some(key);
	let ran = dispatch(doc, &mut down);
	dispatch(doc, &mut up) || ran
}

/// Scrolls `target` one item or page (`data`, a page by default) in the
/// direction of scroll action `action`.
fn scroll_by(
	doc: &mut Document,
	target: NodeId,
	action: Action,
	data: Option<&ActionData>,
) -> bool {
	let Some((max, user)) = super::scroll_range(doc, target) else {
		return false;
	};
	let (axis, sign) = match action {
		Action::ScrollUp => (1, -1.0),
		Action::ScrollDown => (1, 1.0),
		Action::ScrollLeft => (0, -1.0),
		_ => (0, 1.0),
	};
	if !user[axis] || max[axis] <= 0.0 {
		return false;
	}
	let amount = if matches!(data, Some(ActionData::ScrollUnit(ScrollUnit::Item))) {
		ITEM_SCROLL
	} else {
		// Chromium's page step: most of the view, keeping some overlap.
		let size = doc.client_size(target);
		let size = if axis == 0 { size.w } else { size.h };
		(size * 0.875).max(size - ITEM_SCROLL).max(ITEM_SCROLL)
	};
	let mut to = doc.node(target).scroll;
	to[axis] += sign * amount;
	doc.scroll_to(target, to[0], to[1], ScrollBehavior::Auto);
	true
}

/// Replaces text field `target`'s selection (`replace_all`: its whole value)
/// with `text` through the edit path (undo step, `Input` event).
fn edit(doc: &mut Document, target: NodeId, text: &str, replace_all: bool) {
	if replace_all {
		if doc.input_value(target) == text {
			return;
		}
		field::select_all(doc, target);
	}
	field::insert(doc, target, text, field::Group::None);
}

/// Moves text field `target`'s selection to the run positions `anchor` and
/// `focus`.
fn select(
	doc: &mut Document,
	target: NodeId,
	anchor: accesskit::TextPosition,
	focus: accesskit::TextPosition,
) -> bool {
	if !field::is_field(doc, target) {
		return false;
	}
	let mut runs = Vec::new();
	a11y::text::runs(doc, target, &mut runs);
	let value = doc.input_value(target);
	let (Some(anchor), Some(caret)) = (
		a11y::text::byte_of(value, target, &runs, 0, anchor),
		a11y::text::byte_of(value, target, &runs, 0, focus),
	) else {
		return false;
	};
	field::select(doc, target, caret, anchor);
	true
}
