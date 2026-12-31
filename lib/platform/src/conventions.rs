//! AppKit's input conventions for the hosts that have no AppKit (the web and
//! Windows): which physical modifier is the shortcut key, the Edit-menu key
//! equivalents and text-field key bindings, `NSEvent.characters` of named
//! keys, and multi-click counting. Each host reads its native events into
//! [`Key`] + [`Held`] and resolves them here, so both report what the macOS
//! host reports for the same interaction.

use stencil_input::{Held, Keymap, Modifiers};

#[cfg(not(target_os = "ios"))]
use crate::{DVec2, PointerButton};
use crate::{EditCommand, Key};

/// PC clipboard shortcuts when the host has no native Edit-menu handling.
#[cfg(any(target_os = "linux", target_os = "android", test))]
pub const fn clipboard_command(key: Key, held: Held) -> Option<EditCommand> {
	use crate::Code;
	if held.alt || held.meta {
		return None;
	}
	match (key, held.ctrl, held.shift) {
		(Key::Char('c' | 'C') | Key::Other(Code::Insert), true, false) => Some(EditCommand::Copy),
		(Key::Char('x' | 'X'), true, false) | (Key::Delete, false, true) => Some(EditCommand::Cut),
		(Key::Char('v' | 'V'), true, false) | (Key::Other(Code::Insert), false, true) => {
			Some(EditCommand::Paste)
		},
		_ => None,
	}
}

/// What an unconsumed key-down means beyond [`Event::Key`](crate::Event::Key).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binding {
	/// An Edit-menu key equivalent (⌘A, ⌘Z, ⇧⌘Z; Ctrl+Y redo on PCs); the
	/// host keeps the key when the command is not consumed.
	Menu(EditCommand),
	/// A key the text system consumes while a field is focused, with the
	/// command its key binding resolves to (`None`: swallowed, like AppKit's
	/// unbound selectors).
	Text(Option<EditCommand>),
}

/// Whether a text field has input focus
/// ([`Host::set_text_input`](crate::Host::set_text_input)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextInput {
	/// No field is focused.
	Off,
	/// A field is focused; editing keys go to the text system.
	On,
}

/// The binding of an unconsumed key-down: Edit-menu equivalents always,
/// editing keys only while text input is on (`text_input`). Printable keys
/// return `None` so they are typed, and other shortcuts (⌘R, Ctrl+L, …) fall
/// through to the browser or the system.
pub fn binding(key: Key, held: Held, keymap: Keymap, text_input: TextInput) -> Option<Binding> {
	if held.shortcut(keymap) && !held.alt {
		let letter = match key {
			Key::Char(ch) => Some(ch.to_ascii_lowercase()),
			_ => None,
		};
		let menu = match (letter, keymap) {
			(Some('a'), _) => Some(EditCommand::SelectAll),
			(Some('z'), _) if held.shift => Some(EditCommand::Redo),
			(Some('z'), _) => Some(EditCommand::Undo),
			(Some('y'), Keymap::Pc) => Some(EditCommand::Redo),
			_ => None,
		};
		if let Some(command) = menu {
			return Some(Binding::Menu(command));
		}
	}
	if text_input == TextInput::Off {
		return None;
	}
	match keymap {
		Keymap::Apple => apple_binding(key, held),
		Keymap::Pc => pc_binding(key, held),
	}
}

/// Whether a focused text field on a `keymap` keyboard edits its text or moves
/// its caret on `key` with `mods`, once the app left the key alone
/// ([`binding`]).
pub fn edits_text(key: Key, mods: Modifiers, keymap: Keymap) -> bool {
	binding(key, mods.physical(keymap), keymap, TextInput::On).is_some()
}

/// macOS standard key bindings (`StandardKeyBinding.dict`) for a key the
/// text system receives; `None` passes it on (typing, browser shortcuts).
const fn apple_binding(key: Key, held: Held) -> Option<Binding> {
	use EditCommand::*;
	let extend = held.shift;
	let command = match key {
		Key::Backspace if held.meta => DeleteToLineStart,
		Key::Backspace if held.alt => DeleteWordBackward,
		Key::Backspace => DeleteBackward,
		// ⌘⌦ is unbound in AppKit (`noop:`); the macOS host deletes to the
		// line's end, as here.
		Key::Delete if held.meta => DeleteToLineEnd,
		Key::Delete if held.alt => DeleteWordForward,
		Key::Delete => DeleteForward,
		Key::Left if held.meta => MoveLineStart { extend },
		Key::Left if held.alt => MoveWordLeft { extend },
		Key::Left => MoveLeft { extend },
		Key::Right if held.meta => MoveLineEnd { extend },
		Key::Right if held.alt => MoveWordRight { extend },
		Key::Right => MoveRight { extend },
		Key::Up if held.meta => MoveDocStart { extend },
		Key::Up if held.alt => MoveParagraphBackward { extend },
		Key::Up => MoveUp { extend },
		Key::Down if held.meta => MoveDocEnd { extend },
		Key::Down if held.alt => MoveParagraphForward { extend },
		Key::Down => MoveDown { extend },
		// Unshifted Home/End scroll (`scrollToBeginningOfDocument:`); ⇧
		// extends to the document's ends.
		Key::Home if extend => MoveDocStart { extend },
		Key::End if extend => MoveDocEnd { extend },
		Key::Home => ScrollToStart,
		Key::End => ScrollToEnd,
		Key::PageUp => PageUp { extend },
		Key::PageDown => PageDown { extend },
		Key::Enter => InsertNewline,
		Key::Tab if extend => return Some(Binding::Text(None)),
		Key::Tab => InsertTab,
		Key::Escape => Cancel,
		_ if held.ctrl && !held.meta => return Some(Binding::Text(emacs_binding(key))),
		_ => return None,
	};
	Some(Binding::Text(Some(command)))
}

/// The Emacs-style ⌃ bindings macOS text fields honor.
const fn emacs_binding(key: Key) -> Option<EditCommand> {
	use EditCommand::*;
	let Key::Char(ch) = key else {
		return None;
	};
	let extend = false;
	Some(match ch.to_ascii_lowercase() {
		'a' => MoveLineStart { extend },
		'e' => MoveLineEnd { extend },
		'b' => MoveLeft { extend },
		'f' => MoveRight { extend },
		'p' => MoveUp { extend },
		'n' => MoveDown { extend },
		'h' => DeleteBackward,
		'd' => DeleteForward,
		'k' => DeleteToLineEnd,
		'y' => Yank,
		_ => return None,
	})
}

/// Windows/Linux text-field bindings for a key the text system receives;
/// `None` passes it on (typing, shortcuts such as Alt+← back).
const fn pc_binding(key: Key, held: Held) -> Option<Binding> {
	use EditCommand::*;
	let extend = held.shift;
	if held.alt || held.meta {
		return None;
	}
	let command = match key {
		Key::Backspace if held.ctrl => DeleteWordBackward,
		Key::Backspace => DeleteBackward,
		Key::Delete if held.ctrl && extend => DeleteToLineEnd,
		Key::Delete if held.ctrl => DeleteWordForward,
		Key::Delete => DeleteForward,
		Key::Left if held.ctrl => MoveWordLeft { extend },
		Key::Left => MoveLeft { extend },
		Key::Right if held.ctrl => MoveWordRight { extend },
		Key::Right => MoveRight { extend },
		Key::Up if held.ctrl => MoveLineStart { extend },
		Key::Up => MoveUp { extend },
		Key::Down if held.ctrl => MoveLineEnd { extend },
		Key::Down => MoveDown { extend },
		Key::Home if held.ctrl => MoveDocStart { extend },
		Key::Home => MoveLineStart { extend },
		Key::End if held.ctrl => MoveDocEnd { extend },
		Key::End => MoveLineEnd { extend },
		Key::PageUp | Key::PageDown if held.ctrl => return Some(Binding::Text(None)),
		Key::PageUp => PageUp { extend },
		Key::PageDown => PageDown { extend },
		Key::Enter => InsertNewline,
		Key::Tab if extend || held.ctrl => return None,
		Key::Tab => InsertTab,
		Key::Escape => Cancel,
		_ => return None,
	};
	Some(Binding::Text(Some(command)))
}

/// `NSEvent.characters` of a named key: the control character of
/// Return/Tab/Delete/Escape or the `NSFunctionKey` private-use character of
/// a navigation key. `None` for printable and unnamed keys.
pub const fn named_characters(key: Key) -> Option<char> {
	Some(match key {
		Key::Enter => '\r',
		Key::Tab => '\t',
		Key::Backspace => '\u{7f}',
		Key::Escape => '\u{1b}',
		Key::Up => '\u{f700}',
		Key::Down => '\u{f701}',
		Key::Left => '\u{f702}',
		Key::Right => '\u{f703}',
		Key::Delete => '\u{f728}',
		Key::Home => '\u{f729}',
		Key::End => '\u{f72b}',
		Key::PageUp => '\u{f72c}',
		Key::PageDown => '\u{f72d}',
		Key::Space => ' ',
		Key::Char(_) | Key::F(_) | Key::Other(_) => return None,
	})
}

/// `NSEvent.characters` of function key F`n` (`NSF1FunctionKey` is
/// U+F704), for F1–F35.
pub fn function_key_characters(n: u32) -> Option<char> {
	(1..=35)
		.contains(&n)
		.then(|| char::from_u32(0xf703 + n))
		.flatten()
}

/// [`Event::Magnify`](crate::Event::Magnify) delta of a Ctrl+wheel `dy`
/// (px): the inverse of Chrome's pinch-to-wheel mapping (browsers and
/// Windows precision touchpads report pinches as Ctrl+wheel, which Chrome
/// zooms by `exp(-dy / 100)`). iOS has no wheel pinches.
#[cfg(any(target_os = "linux", wasm, test))]
pub fn wheel_magnification(dy: f64) -> f64 {
	(-dy / 100.0).exp() - 1.0
}

/// Ctrl+wheel `dy` (DOM px: negative zooms in, positive zooms out) of a
/// trackpad pinch [`Event::Magnify`](crate::Event::Magnify) `delta`: the
/// inverse of `wheel_magnification` (`-100 * ln(1 + delta)`), matching
/// Chrome's pinch-to-wheel mapping for web pages. Non-finite inputs return
/// `0.0`, and `1 + delta` is clamped below at `0.01`.
#[cfg(any(target_os = "macos", test))]
pub fn magnification_wheel(delta: f64) -> f64 {
	if !delta.is_finite() || delta == 0.0 {
		return 0.0;
	}
	-100.0 * (1.0 + delta).max(0.01).ln()
}

/// Windows sends Ctrl+wheel in signed notches, including fractions for a
/// precision touchpad. Zoom independently of the user's lines/page per
/// scroll setting. Opposite travel undoes the zoom.
#[cfg(any(windows, test))]
pub fn notch_magnification(notches: f64) -> f64 {
	1.5_f64.powf(notches) - 1.0
}

/// [`Event::Magnify`](crate::Event::Magnify) delta of a touchpad pinch's
/// `notches` on Windows. Every step of a pinch is a whole notch there, some
/// ten of them a pinch, so [`notch_magnification`] would run through all text
/// sizes at once. Opposite travel undoes the zoom.
#[cfg(any(windows, test))]
pub fn pinch_magnification(notches: f64) -> f64 {
	1.1_f64.powf(notches) - 1.0
}

/// How close in time and space the presses of one multi-click must be (iOS
/// counts taps itself: `UITouch.tapCount`).
#[cfg(not(target_os = "ios"))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MultiClick {
	/// Longest gap between presses, in seconds.
	pub interval: f64,
	/// Farthest a press may be from the previous one, in points.
	pub slop:     f64,
}

/// Least distance, in points, a tap may land from the previous one and
/// still continue its multi-tap: a fingertip or pen lands less precisely
/// than a mouse clicks, and system double-click rectangles are a few pixels.
#[cfg(not(target_os = "ios"))]
pub const TAP_SLOP: f64 = 16.0;

#[cfg(not(target_os = "ios"))]
impl MultiClick {
	/// These limits for pen and touch taps: the slop widened to at least
	/// [`TAP_SLOP`].
	pub const fn for_taps(self) -> Self {
		Self { slop: self.slop.max(TAP_SLOP), ..self }
	}
}

/// A pointer press, remembered to count multi-clicks like AppKit.
#[cfg(not(target_os = "ios"))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Press {
	/// Host clock time of the press, in seconds.
	pub time:   f64,
	/// Where it happened.
	pub pos:    DVec2,
	/// Button pressed.
	pub button: PointerButton,
	/// Click count it was reported with.
	pub clicks: u32,
}

#[cfg(not(target_os = "ios"))]
impl Press {
	/// The press of `button` at `time` and `pos`: it continues `last`'s
	/// multi-click (one more click) when it is the same button within
	/// `limits`, else it starts a new one.
	pub fn next(
		last: Option<Self>,
		time: f64,
		pos: DVec2,
		button: PointerButton,
		limits: MultiClick,
	) -> Self {
		let clicks = last
			.filter(|last| {
				last.button == button
					&& time - last.time <= limits.interval
					&& (pos - last.pos).length() <= limits.slop
			})
			.map_or(1, |last| last.clicks + 1);
		Self { time, pos, button, clicks }
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::Modifiers;

	const PLAIN: Held = Held { shift: false, ctrl: false, alt: false, meta: false };
	const CTRL: Held = Held { ctrl: true, ..PLAIN };

	#[test]
	fn ctrl_wheel_zooms_one_step_per_windows_notch() {
		let scale = |delta: f64| 1.0 + notch_magnification(delta / 120.0);
		assert_eq!((8.0 * scale(120.0)).round(), 12.0);
		assert_eq!((12.0 * scale(-120.0)).round(), 8.0);
		assert!((scale(30.0).powi(4) - scale(120.0)).abs() < 1e-12);
	}

	#[test]
	fn magnification_wheel_inverts_wheel_magnification_and_guards_extremes() {
		for delta in [-0.5, -0.1, -0.01, 0.0, 0.01, 0.1, 0.5, 1.0] {
			let dy = magnification_wheel(delta);
			let roundtrip = wheel_magnification(dy);
			assert!(
				(roundtrip - delta).abs() < 1e-12,
				"delta={delta}: dy={dy} roundtripped to {roundtrip}"
			);
		}
		assert!(magnification_wheel(0.1) < 0.0, "pinch out zooms in (negative DOM deltaY)");
		assert!(magnification_wheel(-0.1) > 0.0, "pinch in zooms out (positive DOM deltaY)");
		assert_eq!(magnification_wheel(0.0), 0.0);
		assert!(magnification_wheel(0.0).is_sign_positive());
		let clamped = -100.0 * 0.01_f64.ln();
		assert_eq!(magnification_wheel(-1.0), clamped);
		assert_eq!(magnification_wheel(-5.0), clamped);
		assert_eq!(magnification_wheel(f64::NAN), 0.0);
		assert_eq!(magnification_wheel(f64::INFINITY), 0.0);
		assert_eq!(magnification_wheel(f64::NEG_INFINITY), 0.0);
	}

	#[test]
	fn pc_clipboard_shortcuts_and_alternatives() {
		use crate::Code;
		let shift = Held { shift: true, ..PLAIN };
		assert_eq!(clipboard_command(Key::Char('c'), CTRL), Some(EditCommand::Copy));
		assert_eq!(clipboard_command(Key::Char('x'), CTRL), Some(EditCommand::Cut));
		assert_eq!(clipboard_command(Key::Char('v'), CTRL), Some(EditCommand::Paste));
		assert_eq!(clipboard_command(Key::Other(Code::Insert), CTRL), Some(EditCommand::Copy));
		assert_eq!(clipboard_command(Key::Other(Code::Insert), shift), Some(EditCommand::Paste));
		assert_eq!(clipboard_command(Key::Delete, shift), Some(EditCommand::Cut));
		assert_eq!(clipboard_command(Key::Char('c'), shift), None, "Shift+C types a C");
		assert_eq!(clipboard_command(Key::Char('v'), Held { alt: true, ..CTRL }), None);
	}
	#[test]
	fn pc_shortcut_key_is_ctrl_and_super_is_ctrl_modifier() {
		let held = Held { ctrl: true, meta: true, ..PLAIN };
		assert_eq!(held.modifiers(Keymap::Pc), Modifiers {
			secondary: true,
			primary: true,
			..Modifiers::default()
		});
		let super_only = Held { meta: true, ..PLAIN }.modifiers(Keymap::Pc);
		assert!(super_only.secondary && !super_only.primary);
	}

	#[test]
	fn menu_equivalents_apply_without_text_input_but_not_with_alt() {
		let redo = binding(Key::Char('Y'), CTRL, Keymap::Pc, TextInput::Off);
		assert_eq!(redo, Some(Binding::Menu(EditCommand::Redo)));
		let shifted =
			binding(Key::Char('Z'), Held { shift: true, ..CTRL }, Keymap::Pc, TextInput::Off);
		assert_eq!(shifted, Some(Binding::Menu(EditCommand::Redo)));
		// Ctrl+Alt is AltGr on Windows: typing, not a shortcut.
		let altgr = binding(Key::Char('z'), Held { alt: true, ..CTRL }, Keymap::Pc, TextInput::On);
		assert_eq!(altgr, None);
		// ⌘Y is not redo on a Mac.
		let apple = Held { meta: true, ..PLAIN };
		assert_eq!(binding(Key::Char('y'), apple, Keymap::Apple, TextInput::Off), None);
	}

	#[test]
	fn editing_keys_bind_only_while_text_input_is_on() {
		assert_eq!(binding(Key::Left, CTRL, Keymap::Pc, TextInput::Off), None);
		assert_eq!(
			binding(Key::Left, Held { shift: true, ..CTRL }, Keymap::Pc, TextInput::On),
			Some(Binding::Text(Some(EditCommand::MoveWordLeft { extend: true })))
		);
		assert_eq!(
			binding(Key::Home, CTRL, Keymap::Pc, TextInput::On),
			Some(Binding::Text(Some(EditCommand::MoveDocStart { extend: false })))
		);
		assert_eq!(
			binding(Key::PageDown, Held { shift: true, ..PLAIN }, Keymap::Pc, TextInput::On),
			Some(Binding::Text(Some(EditCommand::PageDown { extend: true })))
		);
		// Ctrl+Tab and Shift+Tab leave the field to the host.
		assert_eq!(binding(Key::Tab, CTRL, Keymap::Pc, TextInput::On), None);
		// Typing passes through.
		assert_eq!(binding(Key::Char('q'), PLAIN, Keymap::Pc, TextInput::On), None);
	}

	#[test]
	fn apple_control_letters_follow_emacs_bindings_and_swallow_the_rest() {
		assert_eq!(
			binding(Key::Char('e'), CTRL, Keymap::Apple, TextInput::On),
			Some(Binding::Text(Some(EditCommand::MoveLineEnd { extend: false })))
		);
		assert_eq!(
			binding(Key::Char('q'), CTRL, Keymap::Apple, TextInput::On),
			Some(Binding::Text(None))
		);
		let text = |key| binding(key, CTRL, Keymap::Apple, TextInput::On);
		assert_eq!(text(Key::Char('k')), Some(Binding::Text(Some(EditCommand::DeleteToLineEnd))));
		assert_eq!(text(Key::Char('y')), Some(Binding::Text(Some(EditCommand::Yank))));
	}

	#[test]
	fn delete_to_the_line_end_is_command_forward_delete_or_ctrl_shift_delete() {
		let apple = Held { meta: true, ..PLAIN };
		assert_eq!(
			binding(Key::Delete, apple, Keymap::Apple, TextInput::On),
			Some(Binding::Text(Some(EditCommand::DeleteToLineEnd)))
		);
		let pc = |held| binding(Key::Delete, held, Keymap::Pc, TextInput::On);
		assert_eq!(
			pc(Held { shift: true, ..CTRL }),
			Some(Binding::Text(Some(EditCommand::DeleteToLineEnd)))
		);
		assert_eq!(pc(CTRL), Some(Binding::Text(Some(EditCommand::DeleteWordForward))));
	}

	#[test]
	fn apple_home_and_end_scroll_unless_shifted_and_page_keys_page() {
		let shift = Held { shift: true, ..PLAIN };
		let apple = |key, held| binding(key, held, Keymap::Apple, TextInput::On);
		assert_eq!(apple(Key::Home, PLAIN), Some(Binding::Text(Some(EditCommand::ScrollToStart))));
		assert_eq!(apple(Key::End, PLAIN), Some(Binding::Text(Some(EditCommand::ScrollToEnd))));
		assert_eq!(
			apple(Key::End, shift),
			Some(Binding::Text(Some(EditCommand::MoveDocEnd { extend: true })))
		);
		assert_eq!(
			apple(Key::PageUp, PLAIN),
			Some(Binding::Text(Some(EditCommand::PageUp { extend: false })))
		);
		assert_eq!(
			apple(Key::PageDown, shift),
			Some(Binding::Text(Some(EditCommand::PageDown { extend: true })))
		);
	}

	#[test]
	fn function_key_characters_cover_f1_to_f35() {
		assert_eq!(function_key_characters(1), Some('\u{f704}'));
		assert_eq!(function_key_characters(35), Some('\u{f726}'));
		assert_eq!(function_key_characters(0), None);
		assert_eq!(function_key_characters(36), None);
	}

	#[test]
	fn multi_clicks_need_same_button_close_in_time_and_space() {
		let limits = MultiClick { interval: 0.5, slop: 4.0 };
		let at = |x| DVec2 { x, y: 0.0 };
		let first = Press::next(None, 0.0, at(0.0), PointerButton::Primary, limits);
		let second = Press::next(Some(first), 0.4, at(3.0), PointerButton::Primary, limits);
		let third = Press::next(Some(second), 0.8, at(3.0), PointerButton::Primary, limits);
		assert_eq!((first.clicks, second.clicks, third.clicks), (1, 2, 3));
		assert_eq!(Press::next(Some(third), 1.4, at(3.0), PointerButton::Primary, limits).clicks, 1);
		assert_eq!(Press::next(Some(third), 0.9, at(8.0), PointerButton::Primary, limits).clicks, 1);
		assert_eq!(
			Press::next(Some(third), 0.9, at(3.0), PointerButton::Secondary, limits).clicks,
			1
		);
	}

	#[test]
	fn taps_tolerate_a_fingertip_but_keep_the_interval_and_wider_slops() {
		let clicks = MultiClick { interval: 0.5, slop: 2.0 };
		let taps = clicks.for_taps();
		let at = |x| DVec2 { x, y: 0.0 };
		let primary = PointerButton::Primary;
		let first = Press::next(None, 0.0, at(0.0), primary, taps);
		assert_eq!(Press::next(Some(first), 0.3, at(TAP_SLOP), primary, taps).clicks, 2);
		assert_eq!(Press::next(Some(first), 0.3, at(TAP_SLOP), primary, clicks).clicks, 1);
		assert_eq!(Press::next(Some(first), 0.6, at(1.0), primary, taps).clicks, 1);
		assert_eq!(MultiClick { slop: 40.0, ..clicks }.for_taps().slop, 40.0);
	}
}
