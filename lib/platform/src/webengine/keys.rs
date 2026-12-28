//! DOM keys as the key events the engines take
//! ([`WebInput::Key`](crate::WebInput::Key)): a keysym, the evdev code of
//! the physical key (the DOM `code` when given, else the US layout's key
//! for a character) and the text a press types.

use stencil_input::Held;
use xkbcommon_dl::keysyms as sym;

use crate::{Code, EditCommand, keycodes};

/// Evdev codes of the C, X and V keys.
const KEY_C: u32 = 46;
/// See [`KEY_C`].
const KEY_X: u32 = 45;
/// See [`KEY_C`].
const KEY_V: u32 = 47;

/// The clipboard command a key press (evdev `code`, keysym `sym`, `held`)
/// gives a page by the engines' key bindings: Ctrl+C or Ctrl+Insert copy,
/// Ctrl+X or Shift+Delete cut, Ctrl+V, Ctrl+Shift+V (WebKitGTK's paste as
/// plain text) or Shift+Insert paste. A letter that is not Latin (Ctrl+С
/// on a Cyrillic layout) counts by its key.
pub fn clipboard_chord(code: u32, sym: u32, held: Held) -> Option<EditCommand> {
	if held.alt || held.meta {
		return None;
	}
	let latin = sym <= 0xff;
	let letter = |ch: u32, key: u32| {
		if latin {
			sym == ch || sym == ch - 0x20
		} else {
			code == key
		}
	};
	match (held.ctrl, held.shift) {
		(true, false) if letter(u32::from('c'), KEY_C) || sym == sym::Insert => {
			Some(EditCommand::Copy)
		},
		(true, false) if letter(u32::from('x'), KEY_X) => Some(EditCommand::Cut),
		(true, _) if letter(u32::from('v'), KEY_V) => Some(EditCommand::Paste),
		(false, true) if sym == sym::Delete => Some(EditCommand::Cut),
		(false, true) if sym == sym::Insert => Some(EditCommand::Paste),
		_ => None,
	}
}

/// What a played key event carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stroke {
	/// The evdev code (0 for characters no US key types).
	pub code: u32,
	/// The keysym.
	pub sym:  u32,
	/// What a press types.
	pub text: Option<String>,
}

/// The stroke of DOM key value `key`, at the physical key DOM `code` names
/// when given, typing `text` when given (else `key` itself when it is one
/// character, or the control character of Enter, Tab, Backspace and
/// Escape).
///
/// # Errors
/// A named key no keysym stands for, or a `code` no evdev key has.
pub fn stroke(key: &str, code: Option<&str>, text: Option<&str>) -> Result<Stroke, String> {
	let mut stroke = named(key, code)
		.or_else(|| single(key).map(character))
		.ok_or_else(|| format!("unknown key {key:?}"))?;
	if let Some(code) = code {
		stroke.code = evdev_from_dom(code).ok_or_else(|| format!("unknown key code {code:?}"))?;
		if let Some(keypad) = keypad(code) {
			stroke.sym = keypad;
		}
	}
	if let Some(text) = text {
		stroke.text = Some(text.to_owned());
	}
	Ok(stroke)
}

/// The stroke of a key event of a host that has no keysyms (macOS,
/// Windows): the key at `code`, typing `typed` (the event's character, when
/// it has a printable one). Named keys (Enter, the arrows, the modifiers,
/// F1–F35) are their own; any other key is what it types. `None` for a key
/// that is neither.
#[cfg(not(target_os = "linux"))]
pub fn host_stroke(code: Code, typed: Option<char>) -> Option<Stroke> {
	let function;
	let named = match code {
		Code::Enter | Code::NumpadEnter => "Enter",
		Code::Tab => "Tab",
		Code::Backspace => "Backspace",
		Code::Escape => "Escape",
		Code::Delete => "Delete",
		Code::Home => "Home",
		Code::End => "End",
		Code::PageUp => "PageUp",
		Code::PageDown => "PageDown",
		Code::ArrowUp => "ArrowUp",
		Code::ArrowDown => "ArrowDown",
		Code::ArrowLeft => "ArrowLeft",
		Code::ArrowRight => "ArrowRight",
		Code::CapsLock => "CapsLock",
		Code::ShiftLeft | Code::ShiftRight => "Shift",
		Code::ControlLeft | Code::ControlRight => "Control",
		Code::AltLeft | Code::AltRight => "Alt",
		Code::MetaLeft | Code::MetaRight => "Meta",
		code => match code.function() {
			Some(n) => {
				function = format!("F{n}");
				function.as_str()
			},
			None => "",
		},
	};
	if named.is_empty() {
		let mut key = [0; char::MAX_LEN_UTF8];
		return stroke(typed?.encode_utf8(&mut key), Some(code.name()), None).ok();
	}
	stroke(named, Some(code.name()), None).ok()
}

/// The only character of `key`, when it has exactly one.
fn single(key: &str) -> Option<char> {
	let mut chars = key.chars();
	let ch = chars.next()?;
	chars.next().is_none().then_some(ch)
}

/// The stroke typing `ch`: its keysym (Latin-1 characters are their own,
/// the rest Unicode keysyms) at the US key typing it.
fn character(ch: char) -> Stroke {
	let cp = u32::from(ch);
	let keysym = if (0x20..=0x7e).contains(&cp) || (0xa0..=0xff).contains(&cp) {
		cp
	} else {
		0x0100_0000 | cp
	};
	let code = if ch == ' ' {
		keycodes::to_evdev(Code::Space)
	} else {
		Code::us_key(ch).and_then(|(code, _)| keycodes::to_evdev(code))
	};
	Stroke { code: code.unwrap_or(0), sym: keysym, text: Some(ch.to_string()) }
}

/// The keypad keysym of DOM `code`, when it names a keypad key.
fn keypad(code: &str) -> Option<u32> {
	let key = code.strip_prefix("Numpad")?;
	Some(match key {
		"Enter" => sym::KP_Enter,
		"Decimal" => sym::KP_Decimal,
		"Add" => sym::KP_Add,
		"Subtract" => sym::KP_Subtract,
		"Multiply" => sym::KP_Multiply,
		"Divide" => sym::KP_Divide,
		"Equal" => sym::KP_Equal,
		digit => sym::KP_0 + digit.parse::<u32>().ok().filter(|d| *d < 10)?,
	})
}

/// The stroke of a named DOM key (`Enter`, `ArrowLeft`, `Shift`, `F5`);
/// `code` picks a modifier's side.
fn named(key: &str, code: Option<&str>) -> Option<Stroke> {
	let right = code.is_some_and(|code| code.ends_with("Right"));
	let side = |left: (&'static str, u32), right_key: (&'static str, u32)| {
		if right { right_key } else { left }
	};
	let ((dom, keysym), text) = match key {
		"Enter" => (("Enter", sym::Return), Some("\r")),
		"Tab" => (("Tab", sym::Tab), Some("\t")),
		"Backspace" => (("Backspace", sym::BackSpace), Some("\u{8}")),
		"Escape" => (("Escape", sym::Escape), Some("\u{1b}")),
		"Delete" => (("Delete", sym::Delete), None),
		"Home" => (("Home", sym::Home), None),
		"End" => (("End", sym::End), None),
		"PageUp" => (("PageUp", sym::Prior), None),
		"PageDown" => (("PageDown", sym::Next), None),
		"ArrowUp" => (("ArrowUp", sym::Up), None),
		"ArrowDown" => (("ArrowDown", sym::Down), None),
		"ArrowLeft" => (("ArrowLeft", sym::Left), None),
		"ArrowRight" => (("ArrowRight", sym::Right), None),
		"Insert" => (("Insert", sym::Insert), None),
		"Help" => (("Insert", sym::Help), None),
		"ContextMenu" => (("ContextMenu", sym::Menu), None),
		"Clear" => (("NumLock", sym::Clear), None),
		"NumLock" => (("NumLock", sym::Num_Lock), None),
		"CapsLock" => (("CapsLock", sym::Caps_Lock), None),
		"Shift" => (side(("ShiftLeft", sym::Shift_L), ("ShiftRight", sym::Shift_R)), None),
		"Control" => (side(("ControlLeft", sym::Control_L), ("ControlRight", sym::Control_R)), None),
		"Alt" => (side(("AltLeft", sym::Alt_L), ("AltRight", sym::Alt_R)), None),
		"AltGraph" => (("AltRight", sym::ISO_Level3_Shift), None),
		"Meta" => (side(("MetaLeft", sym::Super_L), ("MetaRight", sym::Super_R)), None),
		function => {
			let n = function.strip_prefix('F')?.parse::<u32>().ok()?;
			if !(1..=35).contains(&n) {
				return None;
			}
			let code = u8::try_from(n)
				.ok()
				.and_then(Code::function_key)
				.and_then(keycodes::to_evdev)
				.unwrap_or(0);
			return Some(Stroke { code, sym: sym::F1 + n - 1, text: None });
		},
	};
	let code = evdev_from_dom(dom).unwrap_or(0);
	Some(Stroke { code, sym: keysym, text: text.map(str::to_owned) })
}

/// The DOM key value of keysym `keysym`, [`stroke`]'s inverse: a named
/// key's name (a keypad key's is what it types), else the character the
/// keysym stands for. `None` for a keysym no key value stands for.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub fn dom_key(keysym: u32) -> Option<String> {
	let named = match keysym {
		sym::Return | sym::KP_Enter => "Enter",
		sym::Tab => "Tab",
		sym::BackSpace => "Backspace",
		sym::Escape => "Escape",
		sym::Delete => "Delete",
		sym::Home => "Home",
		sym::End => "End",
		sym::Prior => "PageUp",
		sym::Next => "PageDown",
		sym::Up => "ArrowUp",
		sym::Down => "ArrowDown",
		sym::Left => "ArrowLeft",
		sym::Right => "ArrowRight",
		sym::Insert => "Insert",
		sym::Help => "Help",
		sym::Menu => "ContextMenu",
		sym::Clear => "Clear",
		sym::Num_Lock => "NumLock",
		sym::Caps_Lock => "CapsLock",
		sym::Shift_L | sym::Shift_R => "Shift",
		sym::Control_L | sym::Control_R => "Control",
		sym::Alt_L | sym::Alt_R => "Alt",
		sym::ISO_Level3_Shift => "AltGraph",
		sym::Super_L | sym::Super_R => "Meta",
		sym::KP_Decimal => ".",
		sym::KP_Add => "+",
		sym::KP_Subtract => "-",
		sym::KP_Multiply => "*",
		sym::KP_Divide => "/",
		sym::KP_Equal => "=",
		_ => "",
	};
	if !named.is_empty() {
		return Some(named.to_owned());
	}
	if (sym::F1..=sym::F35).contains(&keysym) {
		return Some(format!("F{}", keysym - sym::F1 + 1));
	}
	let ch = match keysym {
		0x20..=0x7e | 0xa0..=0xff => char::from_u32(keysym),
		sym::KP_0..=sym::KP_9 => char::from_digit(keysym - sym::KP_0, 10),
		_ if keysym & 0xff00_0000 == 0x0100_0000 => char::from_u32(keysym & 0x00ff_ffff),
		_ => None,
	};
	ch.map(String::from)
}

/// The evdev code of the key DOM `code` names.
fn evdev_from_dom(code: &str) -> Option<u32> {
	keycodes::to_evdev(keycodes::from_dom(code))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn characters_are_their_keysyms_at_their_us_keys() {
		let a = stroke("a", None, None).expect("a");
		assert_eq!((a.code, a.sym, a.text.as_deref()), (30, u32::from('a'), Some("a")));
		let upper = stroke("A", None, None).expect("A");
		assert_eq!((upper.code, upper.sym), (30, u32::from('A')), "the shifted character's key");
		assert_eq!(stroke(" ", None, None).expect("space").code, 57);
		let euro = stroke("€", None, None).expect("€");
		assert_eq!((euro.code, euro.sym), (0, 0x0100_20ac), "a Unicode keysym");
	}

	#[test]
	fn named_keys_and_codes() {
		let enter = stroke("Enter", None, None).expect("Enter");
		assert_eq!((enter.code, enter.sym, enter.text.as_deref()), (28, sym::Return, Some("\r")));
		let shift = stroke("Shift", Some("ShiftRight"), None).expect("Shift");
		assert_eq!((shift.code, shift.sym, shift.text), (54, sym::Shift_R, None));
		assert_eq!(stroke("F5", None, None).expect("F5").sym, sym::F5);
		let one = stroke("1", Some("Numpad1"), None).expect("Numpad1");
		assert_eq!((one.code, one.sym), (79, sym::KP_1));
		let q = stroke("a", Some("KeyQ"), Some("à")).expect("KeyQ");
		assert_eq!((q.code, q.text.as_deref()), (16, Some("à")));
		assert!(stroke("Hyper", None, None).is_err());
		assert!(stroke("a", Some("KeyAB"), None).is_err());
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn key_values_come_back_from_their_keysyms() {
		for key in [
			"Enter",
			"Tab",
			"Backspace",
			"Escape",
			"Delete",
			"Home",
			"End",
			"PageUp",
			"PageDown",
			"ArrowUp",
			"ArrowDown",
			"ArrowLeft",
			"ArrowRight",
			"Insert",
			"Help",
			"ContextMenu",
			"Clear",
			"NumLock",
			"CapsLock",
			"Shift",
			"Control",
			"Alt",
			"AltGraph",
			"Meta",
			"F1",
			"F12",
			"F35",
			"a",
			"A",
			" ",
			"~",
			"é",
			"€",
			"日",
		] {
			let stroke = stroke(key, None, None).expect(key);
			assert_eq!(dom_key(stroke.sym).as_deref(), Some(key));
		}
		let right = stroke("Shift", Some("ShiftRight"), None).expect("right Shift");
		assert_eq!(dom_key(right.sym).as_deref(), Some("Shift"));
		for (key, code) in [("Enter", "NumpadEnter"), ("7", "Numpad7"), ("+", "NumpadAdd")] {
			let stroke = stroke(key, Some(code), None).expect(code);
			assert_eq!(dom_key(stroke.sym).as_deref(), Some(key), "the keypad's {code}");
		}
		assert_eq!(dom_key(0), None);
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn host_keys_are_named_by_position_and_typed_by_character() {
		let enter = host_stroke(Code::NumpadEnter, Some('\r')).expect("keypad Enter");
		assert_eq!((enter.code, enter.sym), (96, sym::KP_Enter), "named, at its own key");
		let right = host_stroke(Code::ShiftRight, None).expect("right Shift");
		assert_eq!((right.code, right.sym), (54, sym::Shift_R), "a modifier's side");
		assert_eq!(host_stroke(Code::F5, None).expect("F5").sym, sym::F5);
		// AZERTY's A is on the Q key: the key pressed, the character typed.
		let a = host_stroke(Code::KeyQ, Some('a')).expect("a on KeyQ");
		assert_eq!((a.code, a.sym, a.text.as_deref()), (16, u32::from('a'), Some("a")));
		let euro = host_stroke(Code::KeyE, Some('€')).expect("€");
		assert_eq!((euro.code, euro.sym), (18, 0x0100_20ac));
		assert_eq!(host_stroke(Code::KeyA, None), None, "a dead key types nothing yet");
	}

	#[test]
	fn the_engines_clipboard_chords() {
		let ctrl = Held { ctrl: true, ..Held::default() };
		let shift = Held { shift: true, ..Held::default() };
		let chord = clipboard_chord;
		assert_eq!(chord(KEY_V, u32::from('v'), ctrl), Some(EditCommand::Paste));
		assert_eq!(chord(KEY_V, u32::from('V'), ctrl), Some(EditCommand::Paste), "Caps Lock");
		assert_eq!(chord(KEY_C, u32::from('c'), ctrl), Some(EditCommand::Copy));
		assert_eq!(chord(KEY_X, u32::from('x'), ctrl), Some(EditCommand::Cut));
		assert_eq!(chord(110, sym::Insert, ctrl), Some(EditCommand::Copy));
		assert_eq!(chord(110, sym::Insert, shift), Some(EditCommand::Paste));
		assert_eq!(chord(111, sym::Delete, shift), Some(EditCommand::Cut));
		// Ctrl+М on a Cyrillic layout is the V key.
		assert_eq!(chord(KEY_V, 0x6cd, ctrl), Some(EditCommand::Paste));
		// Dvorak's V key types K: Ctrl+K is no paste, Ctrl+V on its key is.
		assert_eq!(chord(KEY_V, u32::from('k'), ctrl), None);
		assert_eq!(chord(52, u32::from('v'), ctrl), Some(EditCommand::Paste));
		// WebKitGTK pastes plain text on Ctrl+Shift+V: it goes through the
		// system clipboard too, never GTK's (empty, or a crash on 2.54.0–2.54.1).
		let ctrl_shift = Held { shift: true, ..ctrl };
		assert_eq!(chord(KEY_V, u32::from('V'), ctrl_shift), Some(EditCommand::Paste));
		assert_eq!(chord(KEY_C, u32::from('C'), ctrl_shift), None, "no engine copies on it");
		assert_eq!(chord(KEY_X, u32::from('X'), ctrl_shift), None);
		assert_eq!(chord(KEY_V, u32::from('v'), Held { alt: true, ..ctrl }), None);
		assert_eq!(chord(KEY_V, u32::from('v'), Held::default()), None);
	}
}
