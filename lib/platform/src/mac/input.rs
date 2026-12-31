//! AppKit → Stencil input translation: `NSEvent` modifiers, pointers (mouse
//! or tablet pen), gesture phases, scroll deltas, swipe directions, key
//! codes, and key-binding selectors.

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2_app_kit::{
	NSEvent, NSEventModifierFlags, NSEventPhase, NSEventSubtype, NSEventType, NSPointingDeviceType,
};
use objc2_foundation::{NSRange, NSString, NSUInteger};

use crate::{
	Code, DVec2, EditCommand, Event, Key, Keymap, Modifiers, Pointer, PointerButton, PointerType,
	ScrollPhase, SwipeDirection, Vec2,
	conventions::{self, Binding},
	input::{LINE_PIXELS, utf16_to_byte},
	keycodes,
	keycodes::vk,
};

/// `NX_DEVICERALTKEYMASK`: the device-dependent bit of the right Option key
/// in `NSEvent.modifierFlags`.
const DEVICE_RIGHT_ALT: NSUInteger = 0x40;
/// Device-dependent Option and target-modifier bits from `IOLLEvent.h`.
const DEVICE_LEFT_ALT: NSUInteger = 0x20;
const DEVICE_RIGHT_CONTROL: NSUInteger = 0x2000;
const DEVICE_RIGHT_COMMAND: NSUInteger = 0x10;

/// Lowest pen [`Pointer::id`]: tablet device ids are offset past the
/// mouse's 1.
const PEN_ID_BASE: u32 = 2;

thread_local! {
	/// The `deviceID`s of the tablet pointers in proximity by their eraser
	/// end (their proximity event's `pointingDeviceType` was `eraser`).
	static ERASERS: RefCell<Vec<NSUInteger>> = const { RefCell::new(Vec::new()) };
}

/// Notes a tablet proximity event (`tabletProximity:`, or a mouse event of
/// subtype `TabletProximity`): a pointer entering by its eraser end makes
/// that device's later pointers [`Pointer::eraser`] until it leaves.
pub fn proximity(event: &NSEvent) {
	let device = event.deviceID();
	let eraser =
		event.isEnteringProximity() && event.pointingDeviceType() == NSPointingDeviceType::Eraser;
	ERASERS.with_borrow_mut(|erasers| {
		erasers.retain(|&d| d != device);
		if eraser {
			erasers.push(device);
		}
	});
}

/// Modifier state from `NSEvent.modifierFlags`.
pub const fn modifiers(flags: NSEventModifierFlags) -> Modifiers {
	Modifiers {
		shift:     flags.contains(NSEventModifierFlags::Shift),
		secondary: flags.contains(NSEventModifierFlags::Control),
		alt:       flags.contains(NSEventModifierFlags::Option),
		primary:   flags.contains(NSEventModifierFlags::Command),
		alt_right: flags.contains(NSEventModifierFlags::Option) && flags.0 & DEVICE_RIGHT_ALT != 0,
	}
}

/// The button of an `otherMouse…` event: AppKit numbers the middle button 2
/// and the back and forward side buttons 3 and 4; `None` past those.
pub fn other_button(event: &NSEvent) -> Option<PointerButton> {
	match event.buttonNumber() {
		2 => Some(PointerButton::Auxiliary),
		3 => Some(PointerButton::Back),
		4 => Some(PointerButton::Forward),
		_ => None,
	}
}

/// The pointer behind a mouse or `tabletPoint:` event: a tablet pen when
/// the event carries tablet data (mouse events of subtype `TabletPoint` or
/// `TabletProximity`, and `NSEventType::TabletPoint`), the mouse otherwise.
///
/// Pen pressure is `NSEvent.pressure` (0 while hovering), tilt is
/// `NSEvent.tilt` scaled from `-1..=1` to degrees (AppKit's +x right and
/// +y toward the bottom match DOM `tiltX`/`tiltY`), and the id is the
/// device's `deviceID`, stable while it stays in proximity. The pen is an
/// eraser while its device came into proximity by its eraser end
/// ([`proximity`]). AppKit raises when these are read from events that lack
/// them, so each is only read where its documentation allows.
pub fn pointer(event: &NSEvent) -> Pointer {
	use NSEventType as T;
	let kind = event.r#type();
	let subtype = match kind {
		T::TabletPoint => NSEventSubtype::TabletPoint,
		T::LeftMouseDown
		| T::LeftMouseUp
		| T::LeftMouseDragged
		| T::RightMouseDown
		| T::RightMouseUp
		| T::RightMouseDragged
		| T::OtherMouseDown
		| T::OtherMouseUp
		| T::OtherMouseDragged
		| T::MouseMoved => event.subtype(),
		_ => return Pointer::MOUSE,
	};
	let point = subtype == NSEventSubtype::TabletPoint;
	if !point && subtype != NSEventSubtype::TabletProximity {
		return Pointer::MOUSE;
	}
	// A mouse event of subtype `TabletProximity` carries proximity data.
	if !point {
		proximity(event);
	}
	// `pressure` is valid for presses, releases, drags and tablet points;
	// a hovering pen (mouse-moved) presses nothing.
	let pressure = if point && kind != T::MouseMoved {
		event.pressure().clamp(0.0, 1.0)
	} else {
		0.0
	};
	// `tilt` is only valid for tablet points.
	let tilt = if point {
		let tilt = event.tilt();
		let tilt = DVec2::new(tilt.x, tilt.y).clamp(DVec2::splat(-1.0), DVec2::splat(1.0));
		(tilt * 90.0).as_vec2()
	} else {
		Vec2::ZERO
	};
	let device = event.deviceID();
	Pointer {
		kind: PointerType::Pen,
		id: pen_id(device),
		pressure,
		tilt,
		primary: true,
		eraser: ERASERS.with_borrow(|erasers| erasers.contains(&device)),
		activating: false,
	}
}

/// [`Pointer::id`] of the tablet device `device` (`NSEvent.deviceID`),
/// never the mouse's.
const fn pen_id(device: NSUInteger) -> u32 {
	PEN_ID_BASE.saturating_add(device as u32)
}

/// Direction the fingers moved in a `swipeWithEvent:` from its `deltaX` /
/// `deltaY`. AppKit documents `deltaX` 1.0 as a swipe left and -1.0 as a
/// swipe right, `deltaY` 1.0 as up and -1.0 as down, named after the way
/// the fingers move (a swipe starting mid-trackpad and moving left reports
/// `deltaX` 1.0): the signs are the reverse of the DOM wheel convention.
/// `None` for a zero delta.
pub fn swipe_direction(dx: f64, dy: f64) -> Option<SwipeDirection> {
	if dx > 0.0 {
		Some(SwipeDirection::Left)
	} else if dx < 0.0 {
		Some(SwipeDirection::Right)
	} else if dy > 0.0 {
		Some(SwipeDirection::Up)
	} else if dy < 0.0 {
		Some(SwipeDirection::Down)
	} else {
		None
	}
}

/// Gesture phase (scroll, magnify, rotate) from an `NSEventPhase` bit set.
pub const fn scroll_phase(phase: NSEventPhase) -> ScrollPhase {
	if phase.contains(NSEventPhase::Began) {
		ScrollPhase::Began
	} else if phase.contains(NSEventPhase::Changed) || phase.contains(NSEventPhase::Stationary) {
		ScrollPhase::Changed
	} else if phase.contains(NSEventPhase::Ended) {
		ScrollPhase::Ended
	} else if phase.contains(NSEventPhase::Cancelled) {
		ScrollPhase::Canceled
	} else if phase.contains(NSEventPhase::MayBegin) {
		ScrollPhase::Began
	} else {
		ScrollPhase::None
	}
}

/// Scroll deltas in points with DOM sign (positive = toward the end).
pub fn scroll_delta(event: &NSEvent) -> (f64, f64, bool) {
	let precise = event.hasPreciseScrollingDeltas();
	let factor = if precise { 1.0 } else { LINE_PIXELS };
	(-event.scrollingDeltaX() * factor, -event.scrollingDeltaY() * factor, precise)
}

/// Logical key for a key event: named keys by key code, printable keys by
/// `charactersIgnoringModifiers`, everything else by its [`Code`].
fn key_for(event: &NSEvent, code: Code) -> Key {
	match code {
		Code::Enter | Code::NumpadEnter => return Key::Enter,
		Code::Escape => return Key::Escape,
		Code::Tab => return Key::Tab,
		Code::Backspace => return Key::Backspace,
		Code::Delete => return Key::Delete,
		Code::ArrowLeft => return Key::Left,
		Code::ArrowRight => return Key::Right,
		Code::ArrowUp => return Key::Up,
		Code::ArrowDown => return Key::Down,
		Code::Home => return Key::Home,
		Code::End => return Key::End,
		Code::PageUp => return Key::PageUp,
		Code::PageDown => return Key::PageDown,
		Code::Space => return Key::Space,
		_ => {},
	}
	printable(event.charactersIgnoringModifiers()).map_or_else(|| Key::from(code), Key::Char)
}

/// The first character of `chars` when it is a printable key's: control
/// characters and the `NSFunctionKey` private-use block (U+F700–U+F8FF:
/// arrows, F-keys, …) are not.
fn printable(chars: Option<Retained<NSString>>) -> Option<char> {
	chars
		.and_then(|chars| chars.to_string().chars().next())
		.filter(|&ch| is_printable(ch))
}

/// Whether `ch` is text: neither a control character nor one of AppKit's
/// function-key code points.
fn is_printable(ch: char) -> bool {
	!ch.is_control() && !('\u{f700}'..='\u{f8ff}').contains(&ch)
}

/// The text a repeating key-down with `flags` and `characters` types: `None`
/// for chords and keys that type nothing (arrows, Return, dead keys), which
/// stay with the input system.
pub fn repeated_text(flags: NSEventModifierFlags, characters: String) -> Option<String> {
	let chord = NSEventModifierFlags::Command | NSEventModifierFlags::Control;
	if flags.intersects(chord) || !characters.chars().next().is_some_and(is_printable) {
		return None;
	}
	Some(characters)
}

/// Whether the modifier key behind a `flagsChanged:` event is now down.
pub const fn modifier_key_down(code: u16, flags: NSEventModifierFlags) -> bool {
	// The aggregate Option flag stays set when either side stays down.
	// Retain the aggregate fallback for synthesized events without side bits.
	if flags.0 & (DEVICE_LEFT_ALT | DEVICE_RIGHT_ALT) != 0 {
		match code {
			vk::OPTION => return flags.0 & DEVICE_LEFT_ALT != 0,
			vk::RIGHT_OPTION => return flags.0 & DEVICE_RIGHT_ALT != 0,
			_ => {},
		}
	}
	let flag = match code {
		vk::SHIFT | vk::RIGHT_SHIFT => NSEventModifierFlags::Shift,
		vk::CONTROL | vk::RIGHT_CONTROL => NSEventModifierFlags::Control,
		vk::OPTION | vk::RIGHT_OPTION => NSEventModifierFlags::Option,
		vk::COMMAND | vk::RIGHT_COMMAND => NSEventModifierFlags::Command,
		vk::CAPS_LOCK => NSEventModifierFlags::CapsLock,
		vk::FUNCTION => NSEventModifierFlags::Function,
		_ => return false,
	};
	flags.contains(flag)
}

/// Effective flags with only the right Option key moved to the Control
/// role. Physical Control/Command and left Option keep all their bits.
pub fn right_option_flags(
	flags: NSEventModifierFlags,
	on: bool,
	pc_keys: bool,
) -> NSEventModifierFlags {
	if !on || flags.0 & DEVICE_RIGHT_ALT == 0 {
		return flags;
	}
	let mut flags = flags;
	flags.0 &= !DEVICE_RIGHT_ALT;
	if flags.0 & DEVICE_LEFT_ALT == 0 {
		flags &= !NSEventModifierFlags::Option;
	}
	if pc_keys {
		flags |= NSEventModifierFlags::Command;
		flags.0 |= DEVICE_RIGHT_COMMAND;
	} else {
		flags |= NSEventModifierFlags::Control;
		flags.0 |= DEVICE_RIGHT_CONTROL;
	}
	flags
}

/// Native modifier key code for a remapped right Option transition.
fn right_option_code(code: u16, on: bool, pc_keys: bool) -> u16 {
	if on && code == vk::RIGHT_OPTION {
		if pc_keys {
			vk::RIGHT_COMMAND
		} else {
			vk::RIGHT_CONTROL
		}
	} else {
		code
	}
}

/// Builds a modifier transition from its physical direction and effective
/// flags. A target modifier held physically must not turn a release into
/// another press.
pub fn modifier_event(event: &NSEvent, on: bool, pc_keys: bool) -> Event {
	let code = event.keyCode();
	let flags = event.modifierFlags();
	let at = keycodes::from_mac(right_option_code(code, on, pc_keys));
	Event::Key {
		key:       Key::from(at),
		code:      at,
		unshifted: None,
		chars:     String::new(),
		mods:      modifiers(right_option_flags(flags, on, pc_keys)),
		repeat:    false,
		down:      modifier_key_down(code, flags),
	}
}

/// Converts a key before both application dispatch and AppKit text input.
/// Unrelated keys borrow their original event, with no allocation. Right
/// Option's release is converted too, including when left Option stays held.
/// `None` leaves the event as it came: nothing to convert, or AppKit would
/// not build the new one.
pub fn right_option_event(event: &NSEvent, on: bool, pc_keys: bool) -> Option<Retained<NSEvent>> {
	if !on {
		return None;
	}
	let flags = event.modifierFlags();
	let kind = event.r#type();
	let modifier = kind == NSEventType::FlagsChanged;
	if flags.0 & DEVICE_RIGHT_ALT == 0 && !(modifier && event.keyCode() == vk::RIGHT_OPTION) {
		return None;
	}
	let flags = right_option_flags(flags, on, pc_keys);
	let (chars, bare) = if modifier {
		(NSString::from_str(""), NSString::from_str(""))
	} else {
		// AppKit re-translates the physical key using the actual layout,
		// without touching its dead-key state. Reusing the Option event's
		// strings would leak accents and other Option characters.
		let translated = |flags| {
			event
				.charactersByApplyingModifiers(flags)
				.unwrap_or_else(|| NSString::from_str(""))
		};
		let chars = translated(flags);
		let bare_flags = flags
			& !(NSEventModifierFlags::Control
				| NSEventModifierFlags::Command
				| NSEventModifierFlags::Option);
		(chars, translated(bare_flags))
	};
	NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
		kind,
		event.locationInWindow(),
		flags,
		event.timestamp(),
		event.windowNumber(),
		None,
		&chars,
		&bare,
		!modifier && event.isARepeat(),
		right_option_code(event.keyCode(), modifier, pc_keys),
	)
}

/// Builds the [`Event::Key`] for a key-down or key-up `NSEvent`.
pub fn key_event(event: &NSEvent, down: bool) -> Event {
	let code = keycodes::from_mac(event.keyCode());
	Event::Key {
		key: key_for(event, code),
		code,
		// Not `charactersIgnoringModifiers`, which keeps Shift (and acts
		// differently under Control): the key's own character.
		unshifted: printable(event.charactersByApplyingModifiers(NSEventModifierFlags::empty())),
		chars: event.characters().map_or_default(|chars| chars.to_string()),
		mods: modifiers(event.modifierFlags()),
		repeat: event.isARepeat(),
		down,
	}
}

/// Maps a Cocoa key-binding selector name (`doCommandBySelector:`) to an
/// [`EditCommand`]. User-customized bindings resolve to the same selectors.
pub fn edit_command(selector: &str) -> Option<EditCommand> {
	use EditCommand::*;
	let (base, extend) = match selector.strip_suffix("AndModifySelection:") {
		Some(base) => (base, true),
		None => (selector.strip_suffix(':').unwrap_or(selector), false),
	};
	let command = match base {
		"moveLeft" | "moveBackward" => MoveLeft { extend },
		"moveRight" | "moveForward" => MoveRight { extend },
		"moveUp" => MoveUp { extend },
		"moveDown" => MoveDown { extend },
		"moveWordLeft" | "moveWordBackward" => MoveWordLeft { extend },
		"moveWordRight" | "moveWordForward" => MoveWordRight { extend },
		"moveToBeginningOfLine" | "moveToLeftEndOfLine" | "moveToBeginningOfParagraph" => {
			MoveLineStart { extend }
		},
		"moveToEndOfLine" | "moveToRightEndOfLine" | "moveToEndOfParagraph" => MoveLineEnd { extend },
		"moveParagraphBackward" => MoveParagraphBackward { extend },
		"moveParagraphForward" => MoveParagraphForward { extend },
		"moveToBeginningOfDocument" => MoveDocStart { extend },
		"moveToEndOfDocument" => MoveDocEnd { extend },
		"pageUp" => PageUp { extend },
		"pageDown" => PageDown { extend },
		_ if extend => return None,
		"scrollPageUp" => PageUp { extend },
		"scrollPageDown" => PageDown { extend },
		"scrollToBeginningOfDocument" => ScrollToStart,
		"scrollToEndOfDocument" => ScrollToEnd,
		"deleteBackward" | "deleteBackwardByDecomposingPreviousCharacter" => DeleteBackward,
		"deleteForward" => DeleteForward,
		"deleteWordBackward" => DeleteWordBackward,
		"deleteWordForward" => DeleteWordForward,
		"deleteToBeginningOfLine" | "deleteToBeginningOfParagraph" => DeleteToLineStart,
		"deleteToEndOfLine" | "deleteToEndOfParagraph" => DeleteToLineEnd,
		"insertNewline" | "insertLineBreak" | "insertNewlineIgnoringFieldEditor" => InsertNewline,
		"insertTab" | "insertTabIgnoringFieldEditor" => InsertTab,
		"cancelOperation" => Cancel,
		"selectAll" => SelectAll,
		"copy" => Copy,
		"cut" => Cut,
		"paste" => Paste,
		"yank" => Yank,
		"undo" => Undo,
		"redo" => Redo,
		_ => return None,
	};
	Some(command)
}

/// The editing command of a key AppKit's standard bindings leave unbound
/// (it sends `noop:` while interpreting `event`): ⌘⌦ deletes to the line's
/// end, the counterpart of ⌘⌫'s `deleteToBeginningOfLine:`.
pub fn unbound_command(event: &NSEvent) -> Option<EditCommand> {
	// `keyCode` raises on other events.
	if event.r#type() != NSEventType::KeyDown {
		return None;
	}
	unbound(event.keyCode(), modifiers(event.modifierFlags()))
}

/// The editing command of key-down `event` in a text field, for a keyboard
/// whose Ctrl and ⌘ the system swaps
/// ([`Host::set_pc_keys`](super::host::Host::set_pc_keys)): the ⌘ AppKit
/// reports is the Ctrl key, its ⌃ the Windows key. What Windows and Linux
/// bind the key to where they bind it; AppKit's binding (`appkit`) for the
/// keys they leave unbound in text (⌥← a word left, ⌃A the line's start).
pub fn pc_command(
	event: &NSEvent,
	appkit: impl FnOnce() -> Option<EditCommand>,
) -> Option<EditCommand> {
	let code = keycodes::from_mac(event.keyCode());
	pc(key_for(event, code), modifiers(event.modifierFlags()), appkit)
}

/// [`pc_command`] of `key` with `mods` as AppKit reports them.
fn pc(
	key: Key,
	mods: Modifiers,
	appkit: impl FnOnce() -> Option<EditCommand>,
) -> Option<EditCommand> {
	let held = mods.physical(Keymap::Pc);
	match conventions::binding(key, held, Keymap::Pc, conventions::TextInput::On) {
		Some(Binding::Menu(command) | Binding::Text(Some(command))) => Some(command),
		Some(Binding::Text(None)) => None,
		None => appkit(),
	}
}

/// [`unbound_command`] of key code `code` with `mods` held.
const fn unbound(code: u16, mods: Modifiers) -> Option<EditCommand> {
	if code == vk::FORWARD_DELETE && mods.primary && !mods.alt && !mods.secondary {
		Some(EditCommand::DeleteToLineEnd)
	} else {
		None
	}
}

/// Length of `text` in UTF-16 code units (`NSString.length`).
pub fn utf16_len(text: &str) -> usize {
	text.chars().map(char::len_utf16).sum()
}

/// The suffix of the last commit covered by the UTF-16 replacement range.
/// Only a range ending at the caret refers to that commit.
pub fn typed_replaced(typed: &str, replacement: NSRange) -> &str {
	if replacement.location == super::view::NOT_FOUND
		|| replacement.length == 0
		|| replacement.location.checked_add(replacement.length) != Some(utf16_len(typed))
	{
		return "";
	}
	&typed[utf16_to_byte(typed, replacement.location)..]
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Deliberately stale Option text: conversion must translate the actual
	/// layout, not reuse either string supplied by the source event.
	fn right_option_native_key(
		kind: NSEventType,
		code: u16,
		flags: NSEventModifierFlags,
		repeat: bool,
	) -> Retained<NSEvent> {
		use objc2_foundation::NSPoint;

		let stale = NSString::from_str("stale-option-text");
		NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
			kind,
			NSPoint::new(17.0, 29.0),
			flags,
			123.25,
			0,
			None,
			&stale,
			&stale,
			repeat,
			code,
		)
		.expect("a synthetic native key event")
	}

	fn right_option_held(left: bool, right: bool) -> NSEventModifierFlags {
		let mut flags = NSEventModifierFlags::empty();
		if left || right {
			flags |= NSEventModifierFlags::Option;
		}
		if left {
			flags.0 |= DEVICE_LEFT_ALT;
		}
		if right {
			flags.0 |= DEVICE_RIGHT_ALT;
		}
		flags
	}

	#[test]
	fn right_option_disabled_and_left_only_keep_native_events() {
		for flags in [
			NSEventModifierFlags::empty(),
			right_option_held(true, false),
			right_option_held(false, true),
			right_option_held(true, true),
		] {
			let event = right_option_native_key(NSEventType::KeyDown, 8, flags, false);
			assert!(right_option_event(&event, false, false).is_none());
			assert_eq!(right_option_flags(flags, false, false), flags);
			assert_eq!(
				modifier_event(
					&right_option_native_key(NSEventType::FlagsChanged, vk::RIGHT_OPTION, flags, false),
					false,
					false,
				),
				Event::Key {
					key:       Key::from(keycodes::from_mac(vk::RIGHT_OPTION)),
					code:      keycodes::from_mac(vk::RIGHT_OPTION),
					unshifted: None,
					chars:     String::new(),
					mods:      modifiers(flags),
					repeat:    false,
					down:      modifier_key_down(vk::RIGHT_OPTION, flags),
				}
			);
		}
		for flags in [NSEventModifierFlags::empty(), right_option_held(true, false)] {
			for pc_keys in [false, true] {
				let event = right_option_native_key(NSEventType::KeyDown, 8, flags, false);
				assert!(right_option_event(&event, true, pc_keys).is_none());
				assert_eq!(right_option_flags(flags, true, pc_keys), flags);
			}
		}
	}

	#[test]
	fn right_option_preserves_other_modifiers_and_pc_swap() {
		for pc_keys in [false, true] {
			for left in [false, true] {
				for extra in [
					NSEventModifierFlags::empty(),
					NSEventModifierFlags::Shift,
					NSEventModifierFlags::Command,
					NSEventModifierFlags::Control,
					NSEventModifierFlags::Shift
						| NSEventModifierFlags::Command
						| NSEventModifierFlags::Control,
				] {
					let mut expected_flags = extra;
					if left {
						expected_flags |= right_option_held(true, false);
					}
					if pc_keys {
						expected_flags |= NSEventModifierFlags::Command;
					} else {
						expected_flags |= NSEventModifierFlags::Control;
					}
					let converted =
						right_option_flags(right_option_held(left, true) | extra, true, pc_keys);
					assert_eq!(modifiers(converted), modifiers(expected_flags));
					assert!(!modifiers(converted).alt_right);
					assert_eq!(converted.0 & DEVICE_LEFT_ALT != 0, left);
					assert_eq!(converted.0 & DEVICE_RIGHT_ALT, 0);
				}
			}
		}
	}

	#[test]
	fn right_option_native_modifier_transitions_keep_both_release_orders() {
		let empty = NSEventModifierFlags::empty();
		let left = right_option_held(true, false);
		let right = right_option_held(false, true);
		let both = right_option_held(true, true);
		for pc_keys in [false, true] {
			for sequence in [
				[
					(vk::RIGHT_OPTION, right, true),
					(vk::OPTION, both, true),
					(vk::RIGHT_OPTION, left, false),
					(vk::OPTION, empty, false),
				],
				[
					(vk::OPTION, left, true),
					(vk::RIGHT_OPTION, both, true),
					(vk::OPTION, right, false),
					(vk::RIGHT_OPTION, empty, false),
				],
				[
					(vk::OPTION, left, true),
					(vk::RIGHT_OPTION, both, true),
					(vk::RIGHT_OPTION, left, false),
					(vk::OPTION, empty, false),
				],
				[
					(vk::RIGHT_OPTION, right, true),
					(vk::OPTION, both, true),
					(vk::OPTION, right, false),
					(vk::RIGHT_OPTION, empty, false),
				],
			] {
				for (code, flags, expected_down) in sequence {
					let original =
						right_option_native_key(NSEventType::FlagsChanged, code, flags, false);
					let Event::Key { code: actual_code, down, mods, .. } =
						modifier_event(&original, true, pc_keys)
					else {
						unreachable!()
					};
					let expected_code = if code == vk::RIGHT_OPTION {
						if pc_keys {
							vk::RIGHT_COMMAND
						} else {
							vk::RIGHT_CONTROL
						}
					} else {
						vk::OPTION
					};
					assert_eq!(actual_code, keycodes::from_mac(expected_code));
					assert_eq!(down, expected_down);
					let has_right = flags.0 & DEVICE_RIGHT_ALT != 0;
					assert_eq!(mods, Modifiers {
						primary: pc_keys && has_right,
						secondary: !pc_keys && has_right,
						alt: flags.0 & DEVICE_LEFT_ALT != 0,
						..Modifiers::default()
					});
					let converted = right_option_event(&original, true, pc_keys);
					if has_right || code == vk::RIGHT_OPTION {
						let converted = converted.unwrap();
						assert_eq!(converted.r#type(), NSEventType::FlagsChanged);
						assert_eq!(converted.keyCode(), expected_code);
						assert_eq!(modifiers(converted.modifierFlags()), mods);
						assert_eq!(converted.timestamp().to_bits(), original.timestamp().to_bits());
						assert_eq!(converted.locationInWindow(), original.locationInWindow());
						assert_eq!(converted.windowNumber(), original.windowNumber());
					} else {
						assert!(converted.is_none());
					}
				}
			}
			// A physical target modifier is still held when right Option is
			// released: keep that modifier, but report a release, not a press.
			for physical in [NSEventModifierFlags::Control, NSEventModifierFlags::Command] {
				let original = right_option_native_key(
					NSEventType::FlagsChanged,
					vk::RIGHT_OPTION,
					left | physical,
					false,
				);
				let Event::Key { down, mods, .. } = modifier_event(&original, true, pc_keys) else {
					unreachable!()
				};
				assert!(!down);
				assert_eq!(mods, modifiers(left | physical));
			}
			// Conversely, releasing physical Control/Command while right
			// Option stays down must not release its remapped modifier.
			for (code, physical) in [
				(vk::CONTROL, NSEventModifierFlags::Control),
				(vk::COMMAND, NSEventModifierFlags::Command),
			] {
				for expected_down in [true, false] {
					let flags = if expected_down {
						right | physical
					} else {
						right
					};
					let original =
						right_option_native_key(NSEventType::FlagsChanged, code, flags, false);
					let Event::Key { down, mods, .. } = modifier_event(&original, true, pc_keys) else {
						unreachable!()
					};
					assert_eq!(down, expected_down);
					assert_eq!(mods, Modifiers {
						primary: pc_keys || (expected_down && code == vk::COMMAND),
						secondary: !pc_keys || (expected_down && code == vk::CONTROL),
						..Modifiers::default()
					});
				}
			}
		}
	}

	#[test]
	fn only_plain_typed_text_repeats() {
		let none = NSEventModifierFlags::empty();
		let text = |flags, chars: &str| repeated_text(flags, chars.to_owned());
		assert_eq!(text(none, "j").as_deref(), Some("j"));
		assert_eq!(text(NSEventModifierFlags::Shift, "J").as_deref(), Some("J"));
		assert_eq!(text(NSEventModifierFlags::Command, "j"), None);
		assert_eq!(text(NSEventModifierFlags::Control, "j"), None);
		assert_eq!(text(none, "\u{f700}"), None, "an arrow");
		assert_eq!(text(none, "\r"), None, "Return");
		assert_eq!(text(none, ""), None, "a dead key");
	}

	#[test]
	fn selector_mapping_covers_extend_variants() {
		assert_eq!(edit_command("moveLeft:"), Some(EditCommand::MoveLeft { extend: false }));
		assert_eq!(
			edit_command("moveWordRightAndModifySelection:"),
			Some(EditCommand::MoveWordRight { extend: true })
		);
		assert_eq!(
			edit_command("moveToLeftEndOfLineAndModifySelection:"),
			Some(EditCommand::MoveLineStart { extend: true })
		);
		assert_eq!(edit_command("deleteBackward:"), Some(EditCommand::DeleteBackward));
		assert_eq!(edit_command("deleteBackwardAndModifySelection:"), None);
		assert_eq!(edit_command("scrollPageDown:"), Some(EditCommand::PageDown { extend: false }));
		assert_eq!(edit_command("pageUp:"), Some(EditCommand::PageUp { extend: false }));
		assert_eq!(
			edit_command("pageDownAndModifySelection:"),
			Some(EditCommand::PageDown { extend: true })
		);
		assert_eq!(edit_command("scrollToBeginningOfDocument:"), Some(EditCommand::ScrollToStart));
		assert_eq!(edit_command("scrollToEndOfDocument:"), Some(EditCommand::ScrollToEnd));
		assert_eq!(edit_command("noop:"), None);
		assert_eq!(edit_command("deleteToEndOfParagraph:"), Some(EditCommand::DeleteToLineEnd));
		assert_eq!(edit_command("deleteToEndOfLine:"), Some(EditCommand::DeleteToLineEnd));
		assert_eq!(edit_command("yank:"), Some(EditCommand::Yank));
	}

	#[test]
	fn command_forward_delete_deletes_to_the_line_end() {
		let cmd = Modifiers { primary: true, ..Modifiers::default() };
		assert_eq!(unbound(vk::FORWARD_DELETE, cmd), Some(EditCommand::DeleteToLineEnd));
		let alt_cmd = Modifiers { alt: true, ..cmd };
		assert_eq!(unbound(vk::FORWARD_DELETE, alt_cmd), None);
		assert_eq!(unbound(vk::DELETE, cmd), None);
	}

	#[test]
	fn swapped_ctrl_arrives_as_command_and_moves_by_word() {
		// AppKit's bindings for the keys below, which PCs override.
		let line_start = || Some(EditCommand::MoveLineStart { extend: false });
		let ctrl = modifiers(NSEventModifierFlags::Command);
		assert_eq!(
			pc(Key::Left, ctrl, line_start),
			Some(EditCommand::MoveWordLeft { extend: false })
		);
		let select = modifiers(NSEventModifierFlags::Command | NSEventModifierFlags::Shift);
		assert_eq!(
			pc(Key::Right, select, line_start),
			Some(EditCommand::MoveWordRight { extend: true })
		);
		assert_eq!(pc(Key::Backspace, ctrl, line_start), Some(EditCommand::DeleteWordBackward));
		assert_eq!(pc(Key::Char('y'), ctrl, line_start), Some(EditCommand::Redo));
		let plain = Modifiers::default();
		let doc_start = || Some(EditCommand::MoveDocStart { extend: false });
		assert_eq!(pc(Key::Home, plain, doc_start), line_start());
		// Ctrl+PageUp, which PC fields swallow, does nothing.
		assert_eq!(pc(Key::PageUp, ctrl, doc_start), None);
		// Option and the Windows key (AppKit's ⌃) bind nothing in PC text:
		// AppKit's bindings stay (⌥← a word left, ⌃A the line's start).
		let word_left = || Some(EditCommand::MoveWordLeft { extend: false });
		let option = modifiers(NSEventModifierFlags::Option);
		assert_eq!(pc(Key::Left, option, word_left), word_left());
		let win = modifiers(NSEventModifierFlags::Control);
		assert_eq!(pc(Key::Char('a'), win, line_start), line_start());
	}

	#[test]
	fn utf16_length_counts_surrogate_pairs() {
		assert_eq!(utf16_len("a😀b"), 4);
	}

	#[test]
	fn replacement_preserves_the_exact_suffix() {
		assert_eq!(typed_replaced("👍🏽", NSRange::new(2, 2)), "🏽");
		assert_eq!(typed_replaced("🇧🇨", NSRange::new(2, 2)), "🇨");
		assert_eq!(typed_replaced("🇧🇨", NSRange::new(0, 4)).chars().count(), 2);
	}

	#[test]
	fn accent_menu_replaces_the_letter_before_the_caret() {
		use super::super::view::NOT_FOUND;
		// Holding `e` types it, then picking `é` replaces it.
		assert_eq!(typed_replaced("e", NSRange::new(0, 1)), "e");
		assert_eq!(typed_replaced("😀", NSRange::new(0, 2)), "😀");
		assert_eq!(typed_replaced("ab", NSRange::new(1, 1)), "b");
		// Plain typing, an empty range, or one not ending at the caret
		// replace nothing.
		assert_eq!(typed_replaced("e", NSRange::new(NOT_FOUND, 0)), "");
		assert_eq!(typed_replaced("e", NSRange::new(0, 0)), "");
		assert_eq!(typed_replaced("ab", NSRange::new(0, 1)), "");
		assert_eq!(typed_replaced("", NSRange::new(0, 1)), "");
	}
}
