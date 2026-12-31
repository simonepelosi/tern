//! DOM listeners: pointer, wheel, Safari gesture, keyboard, focus, text
//! input and IME, clipboard, fullscreen and media-query changes, each
//! translated to the [`Event`] the macOS host delivers for the same
//! interaction, the accessibility mirror's screen-reader activation and
//! focus, and drag and drop (see `drag`).

use std::rc::Rc;

use wasm_bindgen::JsCast;
use web_sys::{
	ClipboardEvent, CompositionEvent, FocusEvent, InputEvent, KeyboardEvent, MediaQueryList,
	MouseEvent, PointerEvent, WheelEvent,
};

#[cfg(feature = "reduce-transparency")]
use super::shared::REDUCE_TRANSPARENCY_QUERY;
use super::{
	a11y, clipboard, drag,
	input::{self, GestureEvent},
	shared::{DARK_QUERY, Handler, INCREASE_CONTRAST_QUERY, REDUCE_MOTION_QUERY, Shared},
	system,
};
use crate::{
	EditCommand, Event, Key, Modifiers, Pointer, PointerButton, PointerType, Role, ScrollPhase,
	conventions::{self, Binding, MultiClick, Press, TextInput},
	input::{LINE_PIXELS, latin_key, utf16_to_byte},
	menu::{self, Command},
};

/// Multi-click limits: AppKit's default double-click interval and a 4 pt
/// slop.
pub const MULTI_CLICK: MultiClick = MultiClick { interval: 0.5, slop: 4.0 };
/// `KeyboardEvent.keyCode` of keys the IME is processing.
const IME_KEY_CODE: u32 = 229;

/// A Safari trackpad gesture in progress: its cumulative scale and
/// rotation as last delivered.
#[derive(Clone, Copy, Debug)]
pub struct Gesture {
	/// `GestureEvent.scale` last delivered.
	scale:    f64,
	/// `GestureEvent.rotation` last delivered, in degrees.
	rotation: f64,
	/// A [`Event::Rotate`] began (on the first change that rotated).
	rotating: bool,
}

/// Registers every listener of the host.
pub fn install(shared: &Rc<Shared>) {
	let canvas: &web_sys::EventTarget = &shared.canvas;
	shared.listen(canvas, "pointerdown", pointer_down);
	shared.listen(canvas, "pointerup", pointer_up);
	shared.listen(canvas, "pointermove", pointer_move);
	shared.listen(canvas, "pointerleave", pointer_leave);
	shared.listen(canvas, "pointercancel", pointer_cancel);
	shared.listen(canvas, "mousedown", mouse_down);
	shared.listen(canvas, "contextmenu", prevent_default);
	shared.listen(canvas, "wheel", wheel);
	shared.listen(canvas, "gesturestart", gesture_start);
	shared.listen(canvas, "gesturechange", gesture_change);
	shared.listen(canvas, "gestureend", gesture_end);
	shared.listen(canvas, "dragenter", drag::drag_enter);
	shared.listen(canvas, "dragover", drag::drag_over);
	shared.listen(canvas, "dragleave", drag::drag_leave);
	shared.listen(canvas, "drop", drag::drop);
	shared.listen(canvas, "dragstart", drag::drag_start);
	shared.listen(canvas, "dragend", drag::drag_end);
	let textarea: &web_sys::EventTarget = &shared.textarea;
	for target in [canvas, textarea] {
		shared.listen(target, "keydown", key_down);
		shared.listen(target, "keyup", key_up);
		shared.listen(target, "focus", focus);
		shared.listen(target, "blur", blur);
	}
	shared.listen(textarea, "input", text_input);
	shared.listen(textarea, "compositionstart", composition_start);
	shared.listen(textarea, "compositionend", composition_end);
	// A screen reader may put DOM focus on a mirror element: keys pressed
	// there reach the app as on the canvas, and focus moving in and out of
	// the mirror counts as the canvas's.
	let mirror: &web_sys::EventTarget = shared.a11y.element();
	shared.listen(mirror, "keydown", key_down);
	shared.listen(mirror, "keyup", key_up);
	shared.listen(mirror, "focusin", focus);
	shared.listen(mirror, "focusout", blur);
	shared.listen(mirror, "focusin", a11y::focus_in);
	shared.listen(mirror, "click", a11y::click);
	let document: &web_sys::EventTarget = &shared.document;
	shared.listen(document, "copy", copy);
	shared.listen(document, "cut", cut);
	shared.listen(document, "paste", paste);
	shared.listen(document, "fullscreenchange", fullscreen_change);
	#[cfg(feature = "webview")]
	shared.listen(&shared.window, "blur", super::webview::focused);
	shared.listen(&shared.window, "languagechange", |shared, _| {
		shared.dispatch(Event::LanguagesChanged);
	});
	let queries: &[(&str, Handler)] = &[
		(DARK_QUERY, appearance_change),
		(REDUCE_MOTION_QUERY, reduce_motion_change),
		#[cfg(feature = "reduce-transparency")]
		(REDUCE_TRANSPARENCY_QUERY, reduce_transparency_change),
		(INCREASE_CONTRAST_QUERY, increase_contrast_change),
	];
	for &(query, handler) in queries {
		if let Some(list) = shared.window.match_media(query).ok().flatten() {
			shared.listen(&list, "change", handler);
		}
	}
	system::install(shared);
}

/// Cancels the default action (the context menu): the canvas behaves like
/// the macOS view, which consumes all clicks.
fn prevent_default(_shared: &Shared, event: &web_sys::Event) {
	event.prevent_default();
}

/// Cancels the press's default action (focus and selection) like
/// [`pointer_down`], unless the press is armed for the app's drag.
fn mouse_down(shared: &Shared, event: &web_sys::Event) {
	if !shared.drag.armed() {
		event.prevent_default();
	}
}

/// Mouse button of a DOM `button` value (the native hosts know no buttons
/// past forward).
const fn mouse_button(button: i16) -> Option<PointerButton> {
	match button {
		0 => Some(PointerButton::Primary),
		1 => Some(PointerButton::Auxiliary),
		2 => Some(PointerButton::Secondary),
		3 => Some(PointerButton::Back),
		4 => Some(PointerButton::Forward),
		_ => None,
	}
}

/// DOM `buttons` bit of a DOM `button` value.
const fn buttons_bit(button: i16) -> u16 {
	match button {
		1 => 4,
		2 => 2,
		3 => 8,
		4 => 16,
		_ => 1,
	}
}

/// First mouse button press, or a pen or finger touching down: focus,
/// pointer capture for the drag, then [`Event::PointerDown`], during which a
/// mouse primary-button or pen press can be armed for the app's drag
/// ([`Host::start_drag`](crate::Host::start_drag); touches can't: the
/// browser's touch drags need its own long press). The default action
/// (focus, selection, compatibility mouse events) is canceled unless the
/// press is armed: browsers start drags only from presses that keep it.
fn pointer_down(shared: &Shared, event: &web_sys::Event) {
	let event: &PointerEvent = event.unchecked_ref();
	drag::abandon(shared);
	let pointer = input::pointer(event);
	if pointer.kind == PointerType::Touch {
		// A finger may be starting a pan or a scrollbar drag: only its tap
		// focuses the text-input element, as it lifts (`touch_lifted`), so
		// the software keyboard stays down while scrolling.
		shared.touch_tapped.set(false);
		if !shared.is_active(&shared.textarea) {
			super::shared::focus(&shared.canvas);
		}
	} else {
		shared.focus_input();
	}
	shared.dismissed_press.set(None);
	shared.pointer_id.set(Some(event.pointer_id()));
	let _ = shared.canvas.set_pointer_capture(event.pointer_id());
	match pointer.kind {
		PointerType::Mouse => {
			let primary = (event.button() == 0).then(|| event.pointer_id());
			shared.drag.pressing(primary, || press(shared, event));
		},
		PointerType::Pen => {
			shared
				.drag
				.pressing(Some(event.pointer_id()), || contact_down(shared, event, pointer));
		},
		PointerType::Touch => contact_down(shared, event, pointer),
	}
	if !shared.drag.armed() {
		event.prevent_default();
	}
}

/// Last button release, or a pen or finger lifting: [`Event::DragEnded`]
/// with `None` when the press was armed for a drag that never started, then
/// [`Event::PointerUp`] (capture ends by itself); a finger's then raises the
/// software keyboard for the field it focused ([`Shared::touch_lifted`]).
fn pointer_up(shared: &Shared, event: &web_sys::Event) {
	let event: &PointerEvent = event.unchecked_ref();
	drag::abandon(shared);
	let id = event.pointer_id();
	let lifted = remove_contact(shared, id);
	if shared.dismissed_press.get() == Some(id) {
		shared.dismissed_press.set(None);
		return;
	}
	let pointer = input::pointer(event);
	if pointer.kind == PointerType::Mouse {
		// The side buttons are the app's, not the browser's history.
		if matches!(event.button(), 3 | 4) {
			event.prevent_default();
		}
		release(shared, event);
	} else if lifted {
		shared.dispatch(Event::PointerUp {
			pos: input::position(event).as_vec2(),
			button: PointerButton::Primary,
			pointer,
			mods: input::held_of_mouse(event).modifiers(shared.keymap),
		});
		if pointer.kind == PointerType::Touch {
			shared.touch_lifted();
		}
	}
}

/// The browser took a pointer away (`pointercancel`: its own gesture, palm
/// rejection, a drag starting): a pen or touch contact down on the canvas
/// ends with [`Event::PointerCancel`]; an armed drag is resolved (see
/// [`drag::pointer_cancel`]).
fn pointer_cancel(shared: &Shared, event: &web_sys::Event) {
	drag::pointer_cancel(shared, event);
	let id = event.unchecked_ref::<PointerEvent>().pointer_id();
	if remove_contact(shared, id) {
		shared.dispatch(Event::PointerCancel { id: id.cast_unsigned() });
	}
}

/// Forgets pen or touch contact `id`; whether it was down on the canvas.
fn remove_contact(shared: &Shared, id: i32) -> bool {
	let mut contacts = shared.contacts.borrow_mut();
	let Some(index) = contacts.iter().position(|&held| held == id) else {
		return false;
	};
	contacts.remove(index);
	true
}

/// A pen or finger touched down: [`Event::PointerDown`] with the left
/// button, the primary contact's taps counted like clicks.
fn contact_down(shared: &Shared, event: &PointerEvent, pointer: Pointer) {
	let id = event.pointer_id();
	if shared.contacts.borrow().contains(&id) {
		return;
	}
	shared.contacts.borrow_mut().push(id);
	let pos = input::position(event);
	let clicks = if pointer.primary {
		let tap = Press::next(
			shared.last_tap.get(),
			shared.now(),
			pos,
			PointerButton::Primary,
			MULTI_CLICK.for_taps(),
		);
		shared.last_tap.set(Some(tap));
		tap.clicks
	} else {
		1
	};
	let mods = input::held_of_mouse(event).modifiers(shared.keymap);
	shared.dispatch(Event::PointerDown {
		pos: pos.as_vec2(),
		button: PointerButton::Primary,
		clicks,
		pointer,
		mods,
	});
}

/// Movement, or a mouse button chorded onto a held one (pointer events
/// report those as moves with `button` set). Pens and touches move pressed
/// while in contact, a pen in range hovers; their button changes (barrel,
/// eraser) are not separate presses.
fn pointer_move(shared: &Shared, event: &web_sys::Event) {
	let event: &PointerEvent = event.unchecked_ref();
	if shared.dismissed_press.get() == Some(event.pointer_id()) && event.buttons() != 0 {
		return;
	}
	let pointer = input::pointer(event);
	if pointer.kind != PointerType::Mouse {
		let down = shared.contacts.borrow().contains(&event.pointer_id());
		let hovering = pointer.kind == PointerType::Pen && event.buttons() == 0;
		if down || hovering {
			shared.dispatch(Event::PointerMove {
				pos: input::position(event).as_vec2(),
				pressed: down,
				pointer,
				mods: input::held_of_mouse(event).modifiers(shared.keymap),
			});
		}
		return;
	}
	shared.mouse_moved(event.client_x(), event.client_y());
	let button = event.button();
	if button >= 0 {
		if event.buttons() & buttons_bit(button) == 0 {
			release(shared, event);
		} else {
			press(shared, event);
		}
		return;
	}
	shared.dispatch(Event::PointerMove {
		pos:     input::position(event).as_vec2(),
		pressed: event.buttons() & 0b111 != 0,
		pointer: Pointer::MOUSE,
		mods:    input::held_of_mouse(event).modifiers(shared.keymap),
	});
}

/// [`Event::PointerLeave`] for the mouse or a hovering pen (touches never
/// hover; their `pointerleave` follows the lift).
fn pointer_leave(shared: &Shared, event: &web_sys::Event) {
	let event: &PointerEvent = event.unchecked_ref();
	if input::pointer(event).kind == PointerType::Touch
		|| shared.contacts.borrow().contains(&event.pointer_id())
	{
		return;
	}
	shared.dispatch(Event::PointerLeave);
}

/// [`Event::PointerDown`] with a click count like AppKit's.
fn press(shared: &Shared, event: &MouseEvent) {
	let Some(button) = mouse_button(event.button()) else {
		return;
	};
	let pos = input::position(event);
	let press = Press::next(shared.last_press.get(), shared.now(), pos, button, MULTI_CLICK);
	shared.last_press.set(Some(press));
	let clicks = press.clicks;
	let mods = input::held_of_mouse(event).modifiers(shared.keymap);
	let pos = pos.as_vec2();
	shared.dispatch(Event::PointerDown { pos, button, clicks, pointer: Pointer::MOUSE, mods });
}

/// [`Event::PointerUp`].
fn release(shared: &Shared, event: &MouseEvent) {
	let Some(button) = mouse_button(event.button()) else {
		return;
	};
	let mods = input::held_of_mouse(event).modifiers(shared.keymap);
	let pos = input::position(event).as_vec2();
	shared.dispatch(Event::PointerUp { pos, button, pointer: Pointer::MOUSE, mods });
}

/// Wheel: [`Event::Scroll`] in DOM sign and pixels, or a phaseless
/// [`Event::Magnify`] for Ctrl+wheel (Chrome and Firefox report trackpad
/// pinches that way). The page scrolls or zooms when the app does not
/// consume it.
fn wheel(shared: &Shared, event: &web_sys::Event) {
	let event: &WheelEvent = event.unchecked_ref();
	let pos = input::position(event).as_vec2();
	let factor = match event.delta_mode() {
		WheelEvent::DOM_DELTA_PIXEL => 1.0,
		WheelEvent::DOM_DELTA_LINE => LINE_PIXELS,
		_ => shared.size().h,
	};
	let (dx, dy) = (event.delta_x() * factor, event.delta_y() * factor);
	let held = input::held_of_mouse(event);
	let translated = if held.ctrl {
		Event::Magnify { pos, delta: conventions::wheel_magnification(dy), phase: ScrollPhase::None }
	} else {
		Event::Scroll {
			pos,
			dx,
			dy,
			precise: event.delta_mode() == WheelEvent::DOM_DELTA_PIXEL,
			phase: ScrollPhase::None,
			momentum: ScrollPhase::None,
			mods: held.modifiers(shared.keymap),
		}
	};
	if shared.dispatch(translated) {
		event.prevent_default();
	}
}

/// `gesturestart`: see [`gesture`].
fn gesture_start(shared: &Shared, event: &web_sys::Event) {
	gesture(shared, event, ScrollPhase::Began);
}

/// `gesturechange`: see [`gesture`].
fn gesture_change(shared: &Shared, event: &web_sys::Event) {
	gesture(shared, event, ScrollPhase::Changed);
}

/// `gestureend`: see [`gesture`].
fn gesture_end(shared: &Shared, event: &web_sys::Event) {
	gesture(shared, event, ScrollPhase::Ended);
}

/// Safari's trackpad pinch and rotation (`GestureEvent`, cumulative since
/// `gesturestart`) as phased increments: [`Event::Magnify`] begins and ends
/// with the gesture and changes with its scale (`scale / previous - 1`);
/// [`Event::Rotate`] begins on the first change that rotates, then changes
/// and ends with it. Gestures starting while a pen or finger is down (iOS
/// reports touch-screen pinches too) are left to the pointer events the
/// document recognizes them from. Safari's page zoom is canceled either
/// way.
fn gesture(shared: &Shared, event: &web_sys::Event, phase: ScrollPhase) {
	event.prevent_default();
	let last = if phase == ScrollPhase::Began {
		if !shared.contacts.borrow().is_empty() {
			return;
		}
		Gesture { scale: 1.0, rotation: 0.0, rotating: false }
	} else {
		let Some(last) = shared.gesture.get() else {
			return;
		};
		last
	};
	let event: &GestureEvent = event.unchecked_ref();
	let scale = Some(event.scale())
		.filter(|scale| scale.is_finite() && *scale > 0.0)
		.unwrap_or(last.scale);
	let rotation = Some(event.rotation())
		.filter(|rotation| rotation.is_finite())
		.unwrap_or(last.rotation);
	let pos = input::gesture_position(event, &shared.canvas).as_vec2();
	let delta = scale / last.scale - 1.0;
	let magnify = (phase != ScrollPhase::Changed || delta != 0.0).then_some(Event::Magnify {
		pos,
		delta,
		phase,
	});
	let degrees = rotation - last.rotation;
	let rotate_phase = match (phase, last.rotating) {
		(ScrollPhase::Ended, true) => Some(ScrollPhase::Ended),
		(ScrollPhase::Ended, false) => None,
		(_, true) if degrees != 0.0 => Some(ScrollPhase::Changed),
		(_, false) if degrees != 0.0 => Some(ScrollPhase::Began),
		_ => None,
	};
	let rotate = rotate_phase.map(|phase| Event::Rotate { pos, degrees, phase });
	let rotating = last.rotating || rotate.is_some();
	let next = Gesture { scale, rotation, rotating };
	shared
		.gesture
		.set((phase != ScrollPhase::Ended).then_some(next));
	shared.dispatch_all([magnify, rotate].into_iter().flatten());
}

/// Whether the IME owns this key event (composition in progress).
fn composing(event: &KeyboardEvent) -> bool {
	event.is_composing() || event.key_code() == IME_KEY_CODE
}

/// Key-down: [`Event::Key`] first, then (unconsumed) the installed menu's
/// accelerators, the Edit-menu equivalents and, with text input on, the
/// text system's key bindings. Printable keys reach the text-input element;
/// everything else unconsumed falls through to the browser.
fn key_down(shared: &Shared, event: &web_sys::Event) {
	let event: &KeyboardEvent = event.unchecked_ref();
	if composing(event) {
		return;
	}
	let key = input::key(event, shared.keymap);
	let held = input::held_of_key(event);
	let mods = held.modifiers(shared.keymap);
	let code = input::code(event, shared.keymap);
	let translated = Event::Key {
		key,
		code,
		unshifted: input::unshifted(event),
		chars: input::characters(event, key),
		mods,
		repeat: event.repeat(),
		down: true,
	};
	if shared.dispatch(translated) {
		event.prevent_default();
		return;
	}
	// Chords by their US keys on non-Latin layouts (⌘Ф selects all).
	let chord = latin_key(key, code);
	if menu_accelerator(shared, event, chord, mods) {
		return;
	}
	let text_input = if shared.caret.get().is_some() {
		TextInput::On
	} else {
		TextInput::Off
	};
	match conventions::binding(chord, held, shared.keymap, text_input) {
		Some(Binding::Menu(command)) => {
			if shared.dispatch(Event::Command(command)) {
				event.prevent_default();
			}
		},
		Some(Binding::Text(command)) => {
			event.prevent_default();
			if let Some(command) = command {
				shared.dispatch(Event::Command(command));
			}
		},
		None => {},
	}
}

/// A virtual keyboard's deletion as a press and release of `key`, as iOS
/// and Android deliver theirs: a terminal sends the key to its program
/// (an editing command alone never reaches it), and a field that leaves
/// the key unconsumed edits by its text binding, as [`key_down`] does.
fn tap(shared: &Shared, key: Key) {
	let (code, _) = key.us_physical();
	let event = |down| Event::Key {
		key,
		code,
		unshifted: None,
		chars: conventions::named_characters(key).map_or_default(String::from),
		mods: Modifiers::default(),
		repeat: false,
		down,
	};
	if !shared.dispatch(event(true))
		&& let Some(Binding::Text(Some(command))) =
			conventions::binding(key, Default::default(), shared.keymap, TextInput::On)
	{
		shared.dispatch(Event::Command(command));
	}
	shared.dispatch(event(false));
}

/// An unconsumed key-down that triggers an accelerator of the installed
/// menu: performs the item's command and keeps the key from the browser.
/// Returns whether it matched.
fn menu_accelerator(shared: &Shared, event: &KeyboardEvent, key: Key, mods: Modifiers) -> bool {
	let command = menu::find_accelerator(&shared.menu.borrow(), key, mods, shared.keymap).cloned();
	let Some(command) = command else {
		return false;
	};
	if browser_clipboard_key(&command, key, mods) {
		// The browser's `copy`/`cut` event delivers the command, with
		// clipboard access.
		return true;
	}
	event.prevent_default();
	if let Some(event) = shared.perform(command) {
		shared.dispatch(event);
	}
	true
}

/// Whether `command` is the Copy or Cut role on the browser's own shortcut
/// for it (⌘C/⌘X, Ctrl+C/X), which fires the clipboard event.
fn browser_clipboard_key(command: &Command, key: Key, mods: Modifiers) -> bool {
	let letter = match command {
		Command::Role(Role::Copy) => 'c',
		Command::Role(Role::Cut) => 'x',
		_ => return false,
	};
	matches!(key, Key::Char(ch) if ch.eq_ignore_ascii_case(&letter))
		&& mods == Modifiers { primary: true, ..Modifiers::default() }
}

/// Key-up: [`Event::Key`] with `down: false`.
fn key_up(shared: &Shared, event: &web_sys::Event) {
	let event: &KeyboardEvent = event.unchecked_ref();
	if composing(event) {
		return;
	}
	let key = input::key(event, shared.keymap);
	let translated = Event::Key {
		key,
		code: input::code(event, shared.keymap),
		unshifted: input::unshifted(event),
		chars: input::characters(event, key),
		mods: input::held_of_key(event).modifiers(shared.keymap),
		repeat: false,
		down: false,
	};
	if shared.dispatch(translated) {
		event.prevent_default();
	}
}

/// The canvas, its text-input element or an accessibility mirror element
/// gained focus: [`Event::WindowFocus`] when none of them had it.
fn focus(shared: &Shared, _event: &web_sys::Event) {
	if !shared.focused.replace(true) {
		shared.dispatch(Event::WindowFocus(true));
	}
}

/// The canvas, its text-input element or an accessibility mirror element
/// lost focus: [`Event::WindowFocus`] unless focus moves among them or into
/// the context menu.
fn blur(shared: &Shared, event: &web_sys::Event) {
	let event: &FocusEvent = event.unchecked_ref();
	let internal = event.related_target().is_some_and(|next| {
		let next: Option<&web_sys::Node> = next.dyn_ref();
		shared.canvas.is_same_node(next)
			|| shared.textarea.is_same_node(next)
			|| next.is_some_and(|next| shared.in_popup(next) || shared.a11y.contains(next))
	});
	if !internal && shared.focused.replace(false) {
		shared.dispatch(Event::WindowFocus(false));
	}
}

/// Clears the text-input element (it only ever holds the composition).
fn clear_text(shared: &Shared) {
	shared.textarea.set_value("");
}

/// Typing into the text-input element: the composition while the IME is
/// active ([`Event::Preedit`]), else committed text ([`Event::Text`]) or a
/// virtual keyboard's deletion ([`Event::Command`]).
fn text_input(shared: &Shared, event: &web_sys::Event) {
	let event: &InputEvent = event.unchecked_ref();
	if shared.caret.get().is_none() {
		clear_text(shared);
		return;
	}
	let value = shared.textarea.value();
	if event.is_composing() {
		let selection = |index: Option<u32>| {
			index.map_or(value.len(), |index| utf16_to_byte(&value, index as usize))
		};
		let start = selection(shared.textarea.selection_start().ok().flatten());
		let end = selection(shared.textarea.selection_end().ok().flatten());
		shared.marked.set(!value.is_empty());
		let cursor = (!value.is_empty()).then_some((start, end));
		shared.dispatch(Event::Preedit { text: value, cursor });
		return;
	}
	clear_text(shared);
	match event.input_type().as_str() {
		"deleteContentBackward" => tap(shared, Key::Backspace),
		"deleteContentForward" => tap(shared, Key::Delete),
		kind if kind.starts_with("insert") && !value.is_empty() => {
			shared.dispatch(Event::Text(value));
		},
		_ => {},
	}
}

/// An IME composition starts in the text-input element.
fn composition_start(shared: &Shared, _event: &web_sys::Event) {
	shared.marked.set(false);
}

/// The IME commits (or cancels): the composition ends
/// ([`Event::Preedit`] with empty text), then the committed
/// [`Event::Text`], like AppKit's `insertText:` during marked text.
fn composition_end(shared: &Shared, event: &web_sys::Event) {
	let event: &CompositionEvent = event.unchecked_ref();
	let text = event.data().unwrap_or_else(|| shared.textarea.value());
	clear_text(shared);
	if shared.caret.get().is_none() {
		return;
	}
	if shared.marked.replace(false) {
		shared.dispatch(Event::Preedit { text: String::new(), cursor: None });
	}
	if !text.is_empty() {
		shared.dispatch(Event::Text(text));
	}
}

/// Delivers a copy or cut as its [`EditCommand`] (the Edit menu's action on
/// macOS) while [`Host::set_clipboard_text`](crate::Host::set_clipboard_text)
/// can write through the event; the browser's own copy runs when the app
/// neither consumes it nor writes.
fn clipboard_command(shared: &Shared, event: &web_sys::Event, command: EditCommand) {
	if !shared.has_focus() {
		return;
	}
	let event: &ClipboardEvent = event.unchecked_ref();
	shared.clipboard_event.replace(Some(event.clone()));
	shared.clipboard_wrote.set(false);
	let consumed = shared.dispatch(Event::Command(command));
	shared.clipboard_event.replace(None);
	if consumed || shared.clipboard_wrote.take() {
		event.prevent_default();
	}
}

/// ⌘C / Ctrl+C / the browser's Copy menu.
fn copy(shared: &Shared, event: &web_sys::Event) {
	clipboard_command(shared, event, EditCommand::Copy);
}

/// ⌘X / Ctrl+X / the browser's Cut menu.
fn cut(shared: &Shared, event: &web_sys::Event) {
	clipboard_command(shared, event, EditCommand::Cut);
}

/// ⌘V / Ctrl+V / the browser's Paste menu: caches the pasted flavors for
/// [`Host::clipboard`](crate::Host::clipboard), then delivers
/// [`EditCommand::Paste`] (once a pasted image is decoded). The text-input
/// element never receives it.
fn paste(shared: &Shared, event: &web_sys::Event) {
	if !shared.has_focus() {
		return;
	}
	let event: &ClipboardEvent = event.unchecked_ref();
	event.prevent_default();
	clipboard::paste(shared, event.clipboard_data());
}

/// The canvas entered or left fullscreen: [`Event::Fullscreen`].
fn fullscreen_change(shared: &Shared, _event: &web_sys::Event) {
	let on = shared
		.document
		.fullscreen_element()
		.is_some_and(|element| shared.canvas.is_same_node(Some(element.as_ref())));
	if shared.fullscreen.replace(on) != on {
		shared.dispatch(Event::Fullscreen(on));
	}
}

/// The color scheme changed: [`Event::Appearance`].
fn appearance_change(shared: &Shared, event: &web_sys::Event) {
	let Some(list) = event.current_target() else {
		return;
	};
	let dark = list.unchecked_into::<MediaQueryList>().matches();
	if shared.dark.replace(dark) != dark {
		tracing::debug!(dark, "appearance changed");
		shared.dispatch(Event::Appearance { dark });
	}
}

/// The reduced-transparency preference changed.
#[cfg(feature = "reduce-transparency")]
fn reduce_transparency_change(shared: &Shared, event: &web_sys::Event) {
	let Some(list) = event.current_target() else {
		return;
	};
	let on = list.unchecked_into::<MediaQueryList>().matches();
	if shared.reduce_transparency.replace(on) != on {
		shared.dispatch(Event::ReduceTransparency(on));
	}
}

/// The higher-contrast preference changed.
fn increase_contrast_change(shared: &Shared, event: &web_sys::Event) {
	let Some(list) = event.current_target() else {
		return;
	};
	let on = list.unchecked_into::<MediaQueryList>().matches();
	if shared.increase_contrast.replace(on) != on {
		shared.dispatch(Event::IncreaseContrast(on));
	}
}

/// The reduced-motion preference changed: [`Event::ReduceMotion`].
fn reduce_motion_change(shared: &Shared, event: &web_sys::Event) {
	let Some(list) = event.current_target() else {
		return;
	};
	let on = list.unchecked_into::<MediaQueryList>().matches();
	if shared.reduce_motion.replace(on) != on {
		shared.dispatch(Event::ReduceMotion(on));
	}
}
