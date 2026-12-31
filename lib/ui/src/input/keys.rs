//! Keyboard: key events to the focused element (or body), their default
//! actions (Tab navigation, button activation, a line break in a textarea,
//! copying the document selection), and routing of committed text, IME
//! composition and editing commands to the focused edit context (as
//! [`super::EventKind::BeforeInput`]) or text field.

use stencil_textbuf::segment;

use super::{
	BeforeInput, EditCommand, Event, EventKind, FieldBehavior, Key, KeyPress, Modifiers, Physical,
	Preedit, assist, dispatch::dispatch, edit, field, focus, handles, select,
};
use crate::{Document, NodeId, Tag};

/// The focused `<button>`, if any.
fn focused_button(doc: &Document) -> Option<NodeId> {
	doc.focused()
		.filter(|&n| doc.node(n).tag() == Some(Tag::Button))
}

/// A key event of `kind` at the focused element (or body).
fn key_event(doc: &Document, kind: EventKind, key: Key, mods: Modifiers) -> Event {
	let mut event = Event::new(
		kind,
		doc.focused()
			.filter(|&n| doc.layer_allows(n))
			.or_else(|| doc.modal_root())
			.unwrap_or_else(|| doc.body()),
	);
	event.key = Some(key);
	event.mods = mods;
	event
}

/// Activates `button` from the keyboard (a Click with `clicks == 0`).
fn activate(doc: &mut Document, button: NodeId) {
	dispatch(doc, &mut Event::new(EventKind::Click, button));
}

/// Whether the focused edit context's or field's IME composition is open.
fn composing(doc: &Document) -> bool {
	focus::edit_context(doc).is_some_and(|node| edit::composing(doc, node))
		|| focus::focused_field(doc)
			.is_some_and(|node| doc.node(node).input.field().preedit.is_some())
}

/// Key pressed. Consumed when a handler prevented it or a default action ran;
/// with a text field or an edit context focused, handlers that do not
/// prevent leave the key to the host's text input (so typing still reaches
/// it). While a native view has the keyboard
/// ([`NativeSlot::keyboard`](crate::NativeSlot::keyboard)) they leave it to
/// the view and the menu bar (⌘C copies a page's selection), and no
/// default action runs. While the focused field's or edit context's IME
/// composition is open, keys without ⌘ or ⌃ belong to the IME and are not
/// dispatched; chords go to handlers first and, when they leave them, on
/// to the IME. Either way the IME may pass the key back ([`command`]).
/// `repeat` for the host's auto-repeat.
pub(super) fn down(doc: &mut Document, press: KeyPress, repeat: bool) -> bool {
	let mods = press.mods;
	focus::key_pressed(doc, mods.secondary, mods.alt, mods.primary);
	if !composing(doc) {
		return pressed(doc, &press, repeat);
	}
	if !mods.primary && !mods.secondary {
		doc.input.ime_key = Some((press, repeat));
		return false;
	}
	let handled = pressed(doc, &press, repeat);
	if !handled {
		doc.input.ime_key = Some((press, repeat));
	}
	handled
}

/// Dispatches key press `press` and runs its default action ([`down`]).
fn pressed(doc: &mut Document, press: &KeyPress, repeat: bool) -> bool {
	let mods = press.mods;
	let editing = focus::edit_context(doc);
	let mut event = key_event(doc, EventKind::KeyDown, press.key, mods);
	event.physical = press.physical;
	event.repeat = repeat;
	let ran = dispatch(doc, &mut event);
	if event.is_prevented() {
		return true;
	}
	if doc.holds_key() {
		return false;
	}
	if press.key == Key::Escape && mods == Modifiers::default() && doc.top_layer().is_some() {
		return doc.dismiss_top_layer();
	}
	if doc.native_keyboard() {
		return false;
	}
	// The handlers may have moved focus.
	let editing = editing.filter(|&node| doc.focused() == Some(node));
	let focused = focus::focused_field(doc);
	let in_field = focused.is_some() || editing.is_some();
	let plain = !mods.primary && !mods.secondary && !mods.alt;
	// An editable multi-line context takes Tab as text (`insertTab:`).
	let tab_is_text = editing.is_some_and(|node| edit::takes_tab(doc, node));
	let button = focused_button(doc).filter(|_| plain);
	let textarea = focused.filter(|&n| plain && doc.node(n).tag() == Some(Tag::Textarea));
	// ⌘C copies on any layout: a non-Latin letter reads as its US key.
	let default = match press.latin_key() {
		Key::Tab if plain && !tab_is_text => focus::move_focus(doc, !mods.shift),
		Key::Enter if textarea.is_some() => {
			textarea.is_some_and(|node| field::command(doc, node, EditCommand::InsertNewline))
		},
		Key::Enter if let Some(button) = button => {
			activate(doc, button);
			true
		},
		// Space activates on release; swallow the press.
		Key::Space if button.is_some() => true,
		Key::Char('c') if mods.primary && !in_field => select::copy(doc),
		_ => false,
	};
	default || ((ran || doc.modal_root().is_some()) && !in_field)
}

/// Key released; Space activates a focused button.
pub(super) fn up(doc: &mut Document, key: Key, mods: Modifiers, physical: Physical) -> bool {
	let mut event = key_event(doc, EventKind::KeyUp, key, mods);
	event.physical = physical;
	let ran = dispatch(doc, &mut event);
	if event.is_prevented() {
		return true;
	}
	let plain = !mods.primary && !mods.secondary && !mods.alt;
	if key == Key::Space
		&& plain
		&& let Some(button) = focused_button(doc)
	{
		activate(doc, button);
		return true;
	}
	ran
}

/// Committed (IME or typed) or pasted text for the focused edit context or
/// field.
pub(super) fn text(doc: &mut Document, text: String, paste: bool) -> bool {
	if let Some(node) = focus::edit_context(doc) {
		let input = if paste {
			BeforeInput::Paste(text)
		} else {
			BeforeInput::Insert(text)
		};
		edit::deliver(doc, node, input);
		return true;
	}
	let Some(node) = focus::focused_field(doc) else {
		return false;
	};
	let overwrite = doc.node(node).input.field().behavior.as_deref();
	if !paste && overwrite.is_some_and(FieldBehavior::overwrite) {
		field::overwrite(doc, node, &text);
		return true;
	}
	let group = if paste {
		field::Group::None
	} else {
		field::Group::Typing
	};
	field::insert(doc, node, &text, group);
	true
}

/// The last commit can start inside a grapheme in the field. Match its
/// suffix at the actual caret, independent of grapheme boundaries.
pub(super) fn replace_text(doc: &mut Document, suffix: &str, replacement: String) -> bool {
	if focus::edit_context(doc).is_some() {
		let (mut at, mut graphemes) = (suffix.len(), 0);
		while at > 0 {
			at = segment::prev_grapheme(suffix, at);
			graphemes += 1;
		}
		// One scalar each: the host's Backspace keys do the same.
		if graphemes == suffix.chars().count() {
			return false;
		}
		// An editor's Backspace takes a grapheme. The key goes first, as the
		// host sends it (Vim's repeat records it).
		doc.input.ime_key = None;
		let erase = KeyPress::new(Key::Backspace, Modifiers::default());
		for _ in 0..graphemes {
			if !pressed(doc, &erase, false) {
				command(doc, EditCommand::DeleteBackward);
			}
			doc.flush_layout();
		}
		if !replacement.is_empty() {
			text(doc, replacement, false);
		}
		return true;
	}
	let Some(node) = focus::focused_field(doc) else {
		return false;
	};
	let input = doc.node(node).input.field();
	// A terminal forwards each commit to the PTY and clears its field.
	// Only the program on the other end can erase that text.
	if input.value.is_empty() {
		return false;
	}
	let end = input.caret;
	if input.anchor == end && input.value[..end].ends_with(suffix) {
		field::replace(doc, node, end - suffix.len(), end, &replacement);
	} else if !replacement.is_empty() {
		return text(doc, replacement, false);
	}
	true
}

/// IME marked text for the focused edit context or field.
pub(super) fn preedit(doc: &mut Document, preedit: Preedit) -> bool {
	if let Some(node) = focus::edit_context(doc) {
		let Preedit { text, cursor } = preedit;
		edit::deliver(doc, node, BeforeInput::Preedit { text, cursor });
		return true;
	}
	let Some(node) = focus::focused_field(doc) else {
		return false;
	};
	field::compose(doc, node, preedit.text, preedit.cursor);
	true
}

/// An editing command: to the focused edit context (Copy copies the
/// document selection unless its handler prevents it) or field, else Copy
/// copies the document selection. Paste is the host's to answer with
/// clipboard text ([`super::InputEvent::Paste`]).
///
/// An input method that ends its composition on a key may pass the key on
/// as its key binding's command (macOS Hangul input methods commit on Enter,
/// Tab, Escape, an arrow or ⌃A, then send `insertNewline:`,
/// `moveToBeginningOfParagraph:` …): handlers get that key press first, now
/// that nothing composes, as if it went down now, so a terminal sends Return
/// or ^A and a form submits. The command applies only when they leave the
/// key.
pub(super) fn command(doc: &mut Document, command: EditCommand) -> bool {
	if let Some((press, repeat)) = doc.input.ime_key.take()
		&& !composing(doc)
		&& pressed(doc, &press, repeat)
	{
		return true;
	}
	if let Some(node) = focus::edit_context(doc) {
		if command == EditCommand::Paste {
			return false;
		}
		let event = edit::deliver(doc, node, BeforeInput::Command(command));
		return event.is_prevented() || (command == EditCommand::Copy && select::copy(doc));
	}
	let menu_field = doc.input.menu_field.take();
	match focus::focused_field(doc) {
		// Select All from the field's edit menu shows it again over the
		// selected value, offering Copy and Cut.
		Some(node) if command == EditCommand::SelectAll && menu_field == Some(node) => {
			let ran = field::command(doc, node, command);
			handles::arm_field(doc, node);
			let r = doc.rect_now(node).raw();
			assist::field_menu(doc, node, r);
			ran
		},
		// A field that keeps the keys while text outside it is selected (a
		// terminal's hidden input under its selected transcript) copies
		// that text when nothing in it is selected.
		Some(node) => {
			let ran = field::command(doc, node, command);
			if command == EditCommand::SelectAll {
				handles::arm_field(doc, node);
			}
			ran || (command == EditCommand::Copy && select::copy(doc))
		},
		None => command == EditCommand::Copy && select::copy(doc),
	}
}
