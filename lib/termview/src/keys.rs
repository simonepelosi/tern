//! What a key press in a focused grid does: encoded for the program, left to
//! the text input (typing, IME, paste), kept by the app (⌘ chords, the
//! Windows/Super key's, unless the program speaks the kitty keyboard
//! protocol), copy, or a page of scrollback. Keys the host binds come
//! before all of this (`TermPolicy::keeps`): Tern's keymap sends macOS
//! line editing (⌘⌫ as `^U`) that way, so it holds under the kitty protocol.
//!
//! Presses are read as the physical keys held ([`Modifiers::physical`] under
//! [`Keyboard::keymap`]). The PC hosts (Windows, Linux) report Ctrl as
//! [`Modifiers::primary`], the platform's shortcut key like ⌘, and the
//! Windows/Super key as `secondary`; a terminal swaps them back, so Ctrl+C
//! sends `^C` and Ctrl+D, Ctrl+W and Ctrl+L reach the program, Ctrl+Shift+C
//! / Ctrl+Shift+V copy and paste, and Super chords stay with the app. On
//! macOS a grid may read keys as on PCs ([`Keyboard::Swapped`]) for a
//! keyboard whose Ctrl and ⌘ the system swaps.
//!
//! On a layout typing another alphabet's letters (Cyrillic, Greek, …) a key
//! also reads as its US key ([`KeyPress::us_char`]): ⌘C and Ctrl+Shift+C
//! copy, and Ctrl+С sends `^C` (the encoder's base layout key).

use stencil_term::{Key as TermKey, KeyAction, KeyEvent, Keypad, ModifierKey, Mods, Terminal};
use stencil_ui::{Code, Held, Key, KeyPress, Keymap, Modifiers};

/// The kitty keyboard flag asking for every key as an escape code, bare
/// modifiers and typed text included.
pub const REPORT_ALL: u8 = 0b1000;

/// The kitty keyboard flag asking for the text a key typed beside it.
pub const REPORT_TEXT: u8 = 0b1_0000;

/// What a key press in a grid does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Press {
	/// Left to the app's shortcuts (⌘ and Windows/Super chords outside the
	/// kitty keyboard protocol, macOS's menu chords, keys the host keeps).
	App,
	/// Left to the platform's text input (typed characters, IME, ⌘V paste,
	/// `AltGr` characters on Windows), which fires `input`.
	Text,
	/// ⌘C (Ctrl+Shift+C on PCs): copy the selection.
	Copy,
	/// Encoded and sent to the program.
	Send(TermKey, Mods),
	/// ⇧`PageUp` / ⇧`PageDown`, and plain where nothing reads them
	/// ([`page_scrollback`]): a page of scrollback (positive: back in history).
	Page(i32),
}

/// Whose keyboard conventions a key event follows: which physical keys its
/// [`Modifiers`] stand for, and how `AltGr` arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keyboard {
	/// macOS and iOS: `primary` is ⌘, `secondary` ⌃; Option types or is Alt
	/// ([`OptionAsAlt`]).
	Apple,
	/// Windows: `primary` is Ctrl, `secondary` the Windows key; `AltGr` arrives
	/// as Ctrl+Alt.
	Windows,
	/// Linux and Android: `primary` is Ctrl, `secondary` the Super (Meta) key;
	/// `AltGr` is a level of its own (no modifier the grid sees).
	Linux,
	/// The web client, whose host picks Apple's or the PC convention per
	/// browser at run time, out of the app's sight: modifiers are taken as
	/// reported (`primary` the shortcut key, as on Apple keyboards), Alt is
	/// always Alt, and Ctrl+Shift+C / V copy and paste.
	Web,
	/// macOS read as on PCs, for Ctrl and ⌘ swapped system-wide (Karabiner,
	/// Modifier Keys): `primary` is the Ctrl key, `secondary` ⌘; Option types or
	/// is Alt as on Apple keyboards ([`OptionAsAlt`]).
	Swapped,
}

impl Default for Keyboard {
	fn default() -> Self {
		Self::HOST
	}
}

impl Keyboard {
	/// This host's.
	pub const HOST: Self = if cfg!(windows) {
		Self::Windows
	} else if cfg!(any(target_os = "linux", target_os = "android")) {
		Self::Linux
	} else if cfg!(wasm) {
		Self::Web
	} else {
		Self::Apple
	};

	/// This one, or [`Keyboard::Swapped`] for Apple's when `swap` asks for
	/// Ctrl and ⌘ swapped back.
	pub const fn swapped(self, swap: bool) -> Self {
		match self {
			Self::Apple if swap => Self::Swapped,
			other => other,
		}
	}

	/// Whether it reports Ctrl as `primary` and the Windows/Super key as
	/// `secondary` (Windows, Linux, [`Keyboard::Swapped`]).
	pub const fn is_pc(self) -> bool {
		matches!(self, Self::Windows | Self::Linux | Self::Swapped)
	}

	/// The conventions its [`Modifiers`] follow: the PC's where it reports
	/// Ctrl as `primary` ([`Keyboard::is_pc`]), else Apple's (the web
	/// client's modifiers are taken as reported). [`Modifiers::physical`]
	/// reads the physical keys by it, [`Held::modifiers`] reports them.
	pub const fn keymap(self) -> Keymap {
		if self.is_pc() {
			Keymap::Pc
		} else {
			Keymap::Apple
		}
	}
}

/// Which Option keys act as Alt on macOS.
///
/// An Option acting as Alt sends the key ESC-prefixed (Meta); the other
/// types the layout's characters (`@`, `∫`, dead keys). Off Apple keyboards,
/// Alt is always Alt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionAsAlt {
	/// Both Option keys type characters.
	Off,
	/// Both Option keys are Alt.
	Both,
	/// Only the left Option key is Alt.
	Left,
	/// Only the right Option key is Alt.
	Right,
}

impl OptionAsAlt {
	/// The choice when unset, by keyboard layout id: Alt on the U.S.
	/// layouts, where Option only reaches rarely typed symbols and dead keys
	/// (⌥N is the tilde's); typing on every other layout (and an unknown
	/// one), where it reaches `@`, `[`, `|`. ABC is the U.S. layout as macOS
	/// names it outside the U.S., and U.S. International – PC has the same
	/// Option keys (`USInternational` is its older id).
	pub fn for_layout(id: Option<&str>) -> Self {
		match id {
			Some(
				"com.apple.keylayout.US"
				| "com.apple.keylayout.ABC"
				| "com.apple.keylayout.USInternational"
				| "com.apple.keylayout.USInternational-PC",
			) => Self::Both,
			_ => Self::Off,
		}
	}

	/// Whether the Option key held in `mods` acts as Alt on `keyboard`; when
	/// both are held the right one decides.
	pub const fn is_alt(self, keyboard: Keyboard, mods: Modifiers) -> bool {
		if !matches!(keyboard, Keyboard::Apple | Keyboard::Swapped) {
			return mods.alt;
		}
		mods.alt
			&& match self {
				Self::Off => false,
				Self::Both => true,
				Self::Left => !mods.alt_right,
				Self::Right => mods.alt_right,
			}
	}
}

/// Maps a key press, its modifiers as `keyboard` reports them, to what the
/// grid does with it (after the app took the chords it binds): the copy,
/// paste and menu chords by its US key on non-Latin layouts
/// ([`KeyPress::latin_key`]), what it sends by the key itself. `composing`:
/// an IME composition is in progress (its keys belong to the input method).
/// `option` picks which Option key sends Alt+character instead of typing;
/// Option still modifies control chords and editing keys either way.
/// `flags`: the kitty keyboard protocol's, as the program set them. With any,
/// ⌘ and Windows/Super chords reach it with Super, as in kitty; with
/// [`REPORT_ALL`] the keys that stand for others (⌥← for `ESC b`) stay
/// themselves.
pub fn press(
	keyboard: Keyboard,
	pressed: &KeyPress,
	composing: bool,
	option: OptionAsAlt,
	flags: u8,
) -> Press {
	let key = &pressed.key;
	let latin = pressed.latin_key();
	let alt = option.is_alt(keyboard, pressed.mods);
	let mods = pressed.mods.physical(keyboard.keymap());
	let m = encoded(mods);
	if mods.meta {
		let plain = !mods.ctrl && !mods.alt && !mods.shift;
		if !keyboard.is_pc() {
			match latin {
				Key::Char('c') if plain => return Press::Copy,
				_ if is_system_chord(latin, mods) => return Press::App,
				_ => {},
			}
		}
		if flags != 0
			&& let Some(code) = term_key(*key, mods.shift)
		{
			return Press::Send(code, m | Mods::SUPER);
		}
		// Without the protocol ⌘ and Windows/Super chords are the app's.
		return Press::App;
	}
	if composing {
		return Press::Text;
	}
	let send = |code| Press::Send(code, m);
	// Windows reports AltGr as Ctrl+Alt with the key's own character (`q`
	// for German AltGr+Q, which types `@`): its characters come as text.
	let altgr = matches!(keyboard, Keyboard::Windows) && mods.ctrl && mods.alt;
	// Off Apple keyboards Ctrl+C reaches the program unless the host
	// took it for a selection. Ctrl+Shift+C / V always copy and paste.
	let shifted_clipboard = !matches!(keyboard, Keyboard::Apple) && mods.ctrl && mods.shift;
	match key {
		Key::Char(_) if altgr => Press::Text,
		Key::Char(_) if shifted_clipboard && matches!(latin, Key::Char('c' | 'C')) => Press::Copy,
		Key::Char(_) if shifted_clipboard && matches!(latin, Key::Char('v' | 'V')) => Press::App,
		Key::Char(c) if mods.ctrl => send(TermKey::Char(*c)),
		// Alt+character is the character typed without Option, ESC-prefixed:
		// a letter keeps Shift for the encoder (`ESC B`), a symbol already
		// carries it (⌥⇧2 is `ESC @`).
		Key::Char(c) if alt => {
			let shift = if mods.shift && c.is_ascii_alphabetic() {
				Mods::SHIFT
			} else {
				Mods::EMPTY
			};
			Press::Send(TermKey::Char(c.to_ascii_lowercase()), Mods::ALT | shift)
		},
		Key::Char(_) => Press::Text,
		Key::Space if mods.ctrl || alt => send(TermKey::Char(' ')),
		Key::Space => Press::Text,
		Key::Enter => send(TermKey::Enter),
		Key::Escape => send(TermKey::Escape),
		Key::Tab => send(TermKey::Tab),
		Key::Backspace => send(TermKey::Backspace),
		Key::Delete => send(TermKey::Delete),
		// Option+←/→ move by word, like Terminal.app.
		Key::Left if mods.alt && !mods.ctrl && !mods.shift && flags & REPORT_ALL == 0 => {
			Press::Send(TermKey::Char('b'), Mods::ALT)
		},
		Key::Right if mods.alt && !mods.ctrl && !mods.shift && flags & REPORT_ALL == 0 => {
			Press::Send(TermKey::Char('f'), Mods::ALT)
		},
		Key::Left => send(TermKey::Left),
		Key::Right => send(TermKey::Right),
		Key::Up => send(TermKey::Up),
		Key::Down => send(TermKey::Down),
		Key::Home => send(TermKey::Home),
		Key::End => send(TermKey::End),
		Key::PageUp if mods.shift && !mods.ctrl && !mods.alt => Press::Page(1),
		Key::PageDown if mods.shift && !mods.ctrl && !mods.alt => Press::Page(-1),
		Key::PageUp => send(TermKey::PageUp),
		Key::PageDown => send(TermKey::PageDown),
		Key::F(n) if stencil_ui::Code::function_key(*n).is_some() => send(TermKey::F(*n)),
		Key::F(_) | Key::Other(_) => Press::App,
	}
}

/// What `press` does where nothing reads page keys, at a shell prompt (main
/// screen, no command running) or where the host says
/// ([`crate::TermPolicy::pages`]): plain `PageUp` and `PageDown` page the
/// scrollback, as in Terminal.app; a running program (a pager, fzf, a REPL)
/// still gets them elsewhere.
pub fn page_scrollback(press: Press) -> Press {
	match press {
		Press::Send(TermKey::PageUp, mods) if mods == Mods::EMPTY => Press::Page(1),
		Press::Send(TermKey::PageDown, mods) if mods == Mods::EMPTY => Press::Page(-1),
		press => press,
	}
}

/// Whether ⌘ chord `key` with physical keys `held` belongs to macOS's menus
/// whatever the app binds: paste (⌘V), hide (⌘H, ⌥⌘H), minimize (⌘M),
/// quit (⌘Q), close window (⌘W), cycle windows (⌘\`), full screen (⌃⌘F).
const fn is_system_chord(key: Key, held: Held) -> bool {
	match key {
		Key::Char(c) => match c.to_ascii_lowercase() {
			'v' | 'h' | 'm' | 'q' | 'w' | '`' => true,
			'f' => held.ctrl,
			_ => false,
		},
		_ => false,
	}
}

/// The character `key` types by itself, a letter in capitals under `shift`;
/// `None` for a key that types none.
pub fn typed_char(key: Key, shift: bool) -> Option<char> {
	match key {
		Key::Char(c) if shift => Some(c.to_uppercase().next().unwrap_or(c)),
		Key::Char(c) => Some(c),
		Key::Space => Some(' '),
		_ => None,
	}
}

/// The terminal key a ⌘ or Windows/Super chord on `key` sends: a letter
/// unshifted (the encoder adds `shift` back), `None` for keys without one.
const fn term_key(key: Key, shift: bool) -> Option<TermKey> {
	Some(match key {
		Key::Char(c) if shift => TermKey::Char(c.to_ascii_lowercase()),
		Key::Char(c) => TermKey::Char(c),
		Key::Space => TermKey::Char(' '),
		Key::Enter => TermKey::Enter,
		Key::Escape => TermKey::Escape,
		Key::Tab => TermKey::Tab,
		Key::Backspace => TermKey::Backspace,
		Key::Delete => TermKey::Delete,
		Key::Left => TermKey::Left,
		Key::Right => TermKey::Right,
		Key::Up => TermKey::Up,
		Key::Down => TermKey::Down,
		Key::Home => TermKey::Home,
		Key::End => TermKey::End,
		Key::PageUp => TermKey::PageUp,
		Key::PageDown => TermKey::PageDown,
		Key::F(n) if stencil_ui::Code::function_key(n).is_some() => TermKey::F(n),
		Key::F(_) | Key::Other(_) => return None,
	})
}

/// Presses and encodes `key` with `mods` (the shifted character of a letter
/// included, so legacy encoding sends `ESC B` for ⌥⇧B). `base` is the US
/// key at its position where the layout types a non-Latin letter
/// ([`KeyPress::us_char`]), so Ctrl+С sends `^C` and the kitty keyboard
/// protocol reports the base layout key.
pub fn send_key(term: &mut Terminal, key: TermKey, mods: Mods, base: Option<char>) {
	let _ = term.key(&key_event(key, mods, base));
}

/// The key a program that hears every key as an escape code
/// ([`REPORT_ALL`]) is told `pressed` is, where that differs from what the
/// key does: the keypad's own keys, whatever Num Lock makes of them.
pub const fn keypad_key(pressed: &KeyPress) -> Option<TermKey> {
	let typed = matches!(pressed.key, Key::Char(_));
	Some(TermKey::Keypad(match (pressed.physical.code, pressed.key) {
		(Code::NumpadEnter, _) => Keypad::Enter,
		(Code::NumpadDivide, _) => Keypad::Divide,
		(Code::NumpadMultiply, _) => Keypad::Multiply,
		(Code::NumpadSubtract, _) => Keypad::Subtract,
		(Code::NumpadAdd, _) => Keypad::Add,
		(Code::NumpadEqual, _) => Keypad::Equal,
		(Code::NumpadComma, _) => Keypad::Separator,
		(Code::NumpadDecimal, _) if typed => Keypad::Decimal,
		(Code::NumpadDecimal, _) => Keypad::Delete,
		(Code::Numpad0, _) if typed => Keypad::Kp0,
		(Code::Numpad0, _) => Keypad::Insert,
		(Code::Numpad1, _) if typed => Keypad::Kp1,
		(Code::Numpad1, _) => Keypad::End,
		(Code::Numpad2, _) if typed => Keypad::Kp2,
		(Code::Numpad2, _) => Keypad::Down,
		(Code::Numpad3, _) if typed => Keypad::Kp3,
		(Code::Numpad3, _) => Keypad::PageDown,
		(Code::Numpad4, _) if typed => Keypad::Kp4,
		(Code::Numpad4, _) => Keypad::Left,
		(Code::Numpad5, _) if typed => Keypad::Kp5,
		(Code::Numpad5, _) => Keypad::Begin,
		(Code::Numpad6, _) if typed => Keypad::Kp6,
		(Code::Numpad6, _) => Keypad::Right,
		(Code::Numpad7, _) if typed => Keypad::Kp7,
		(Code::Numpad7, _) => Keypad::Home,
		(Code::Numpad8, _) if typed => Keypad::Kp8,
		(Code::Numpad8, _) => Keypad::Up,
		(Code::Numpad9, _) if typed => Keypad::Kp9,
		(Code::Numpad9, _) => Keypad::PageUp,
		_ => return None,
	}))
}

/// The key a program that hears every key ([`REPORT_ALL`]) is told the one
/// at `code` is, for a key that does nothing by itself in a grid
/// ([`Press::App`]): the bare modifiers, the locks, Insert and Menu.
/// Hosts report Ctrl and the Windows/Super key by their roles, which a PC
/// `keyboard` swaps back.
pub const fn silent_key(keyboard: Keyboard, code: Code) -> Option<TermKey> {
	use ModifierKey as M;
	let pc = keyboard.is_pc();
	Some(TermKey::Modifier(match code {
		Code::ShiftLeft => M::LeftShift,
		Code::ShiftRight => M::RightShift,
		Code::AltLeft => M::LeftAlt,
		Code::AltRight => M::RightAlt,
		Code::ControlLeft if pc => M::LeftSuper,
		Code::ControlLeft => M::LeftCtrl,
		Code::ControlRight if pc => M::RightSuper,
		Code::ControlRight => M::RightCtrl,
		Code::MetaLeft if pc => M::LeftCtrl,
		Code::MetaLeft => M::LeftSuper,
		Code::MetaRight if pc => M::RightCtrl,
		Code::MetaRight => M::RightSuper,
		Code::CapsLock => return Some(TermKey::CapsLock),
		Code::NumLock => return Some(TermKey::NumLock),
		Code::Insert => return Some(TermKey::Insert),
		Code::ContextMenu => return Some(TermKey::Menu),
		_ => return None,
	}))
}

/// The modifier `key` sets while it is down.
pub const fn own_mod(key: TermKey) -> Mods {
	use ModifierKey as M;
	match key {
		TermKey::Modifier(M::LeftShift | M::RightShift) => Mods::SHIFT,
		TermKey::Modifier(M::LeftCtrl | M::RightCtrl) => Mods::CTRL,
		TermKey::Modifier(M::LeftAlt | M::RightAlt) => Mods::ALT,
		TermKey::Modifier(M::LeftSuper | M::RightSuper) => Mods::SUPER,
		_ => Mods::EMPTY,
	}
}

/// A click moves across the command in one write rather than one PTY
/// round trip per character. Only plain shell prompts use this path.
pub(super) fn move_input(term: &mut Terminal, delta: i32) {
	let key = if delta < 0 {
		TermKey::Left
	} else {
		TermKey::Right
	};
	let event = key_event(key, Mods::EMPTY, None);
	let mut bytes = stencil_term::encode_key(&event, 0, term.screen().app_cursor());
	let len = bytes.len();
	let count = delta.unsigned_abs() as usize;
	bytes.reserve(len * (count - 1));
	for _ in 1..count {
		bytes.extend_from_within(..len);
	}
	term.write(&bytes);
}

pub const fn key_event(key: TermKey, mods: Mods, base: Option<char>) -> KeyEvent<'static> {
	let shifted_key = match key {
		TermKey::Char(c) if mods.contains(Mods::SHIFT) && c.is_ascii_lowercase() => {
			Some(c.to_ascii_uppercase())
		},
		_ => None,
	};
	KeyEvent { key, mods, action: KeyAction::Press, shifted_key, base_layout_key: base, text: "" }
}

/// The terminal modifiers of a UI event, its `mods` as `keyboard` reports
/// them: the Shift, Control and Alt keys held (⌘ and the Windows/Super key
/// are never encoded).
pub const fn term_mods(keyboard: Keyboard, mods: Modifiers) -> Mods {
	encoded(mods.physical(keyboard.keymap()))
}

/// [`term_mods`] with the ⌘ or Windows/Super key as Super, for a program
/// that hears the keys themselves.
pub const fn all_mods(keyboard: Keyboard, mods: Modifiers) -> Mods {
	let held = mods.physical(keyboard.keymap());
	let mut out = encoded(held);
	if held.meta {
		out.insert(Mods::SUPER);
	}
	out
}

/// The terminal modifiers of physical keys `held`.
const fn encoded(held: Held) -> Mods {
	let mut out = Mods::EMPTY;
	if held.shift {
		out.insert(Mods::SHIFT);
	}
	if held.ctrl {
		out.insert(Mods::CTRL);
	}
	if held.alt {
		out.insert(Mods::ALT);
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Modifiers from flags.
	#[expect(clippy::fn_params_excessive_bools, reason = "one flag per modifier key")]
	const fn mods(shift: bool, ctrl: bool, alt: bool, meta: bool) -> Modifiers {
		Modifiers { shift, secondary: ctrl, alt, primary: meta, alt_right: false }
	}

	/// [`super::press`] of `key` with `mods`, its physical key unknown.
	fn press(
		keyboard: Keyboard,
		key: Key,
		mods: Modifiers,
		composing: bool,
		option: OptionAsAlt,
		kitty: bool,
	) -> Press {
		super::press(keyboard, &KeyPress::new(key, mods), composing, option, u8::from(kitty))
	}

	/// A press of the key at US `code` typing `c` alone on a Russian layout
	/// (`с` on US C), with `shift` typing `c` upper case.
	fn russian(c: char, code: stencil_ui::Code, mods: Modifiers) -> KeyPress {
		let key = if mods.shift {
			c.to_uppercase().next().unwrap_or(c)
		} else {
			c
		};
		KeyPress {
			key: Key::Char(key),
			mods,
			physical: stencil_ui::Physical { code, unshifted: Some(c) },
		}
	}

	/// The US C key.
	const KEY_C: stencil_ui::Code = stencil_ui::Code::KeyC;
	/// The US V key.
	const KEY_V: stencil_ui::Code = stencil_ui::Code::KeyV;
	/// The US D key.
	const KEY_D: stencil_ui::Code = stencil_ui::Code::KeyD;

	/// [`press`] on an Apple keyboard with both Option keys typing
	/// characters.
	fn typing(key: Key, mods: Modifiers, composing: bool) -> Press {
		press(Keyboard::Apple, key, mods, composing, OptionAsAlt::Off, false)
	}

	/// [`press`] on an Apple keyboard.
	fn apple(key: Key, mods: Modifiers, composing: bool, option: OptionAsAlt) -> Press {
		press(Keyboard::Apple, key, mods, composing, option, false)
	}

	const NONE: Modifiers = mods(false, false, false, false);
	const CTRL: Modifiers = mods(false, true, false, false);
	const ALT: Modifiers = mods(false, false, true, false);
	const RIGHT_ALT: Modifiers = Modifiers { alt_right: true, ..ALT };
	const META: Modifiers = mods(false, false, false, true);
	const SHIFT: Modifiers = mods(true, false, false, false);

	#[test]
	fn control_and_alt_chords_go_to_the_program() {
		let ctrl = Mods::CTRL;
		let alt = Mods::ALT;
		assert_eq!(typing(Key::Char('c'), CTRL, false), Press::Send(TermKey::Char('c'), ctrl));
		assert_eq!(typing(Key::Char('`'), CTRL, false), Press::Send(TermKey::Char('`'), ctrl));
		assert_eq!(typing(Key::Space, CTRL, false), Press::Send(TermKey::Char(' '), ctrl));
		// Option adds Alt to control chords and word motion whatever it types.
		let ctrl_alt = mods(false, true, true, false);
		assert_eq!(
			typing(Key::Char('a'), ctrl_alt, false),
			Press::Send(TermKey::Char('a'), ctrl | alt)
		);
		assert_eq!(typing(Key::Left, ALT, false), Press::Send(TermKey::Char('b'), alt));
		assert_eq!(typing(Key::Right, ALT, false), Press::Send(TermKey::Char('f'), alt));
	}

	#[test]
	fn option_as_alt_sends_characters_escape_prefixed() {
		let both = |key: char, mods| apple(Key::Char(key), mods, false, OptionAsAlt::Both);
		assert_eq!(both('b', ALT), Press::Send(TermKey::Char('b'), Mods::ALT));
		assert_eq!(both('2', ALT), Press::Send(TermKey::Char('2'), Mods::ALT));
		// Shift stays for letters (`ESC B`); a symbol already carries it.
		let shift_alt = mods(true, false, true, false);
		assert_eq!(both('b', shift_alt), Press::Send(TermKey::Char('b'), Mods::ALT | Mods::SHIFT));
		assert_eq!(both('@', shift_alt), Press::Send(TermKey::Char('@'), Mods::ALT));
		assert_eq!(
			apple(Key::Space, ALT, false, OptionAsAlt::Both),
			Press::Send(TermKey::Char(' '), Mods::ALT)
		);
		// Composition and ⌘ chords are unaffected.
		assert_eq!(apple(Key::Char('e'), ALT, true, OptionAsAlt::Both), Press::Text);
		assert_eq!(
			apple(Key::Char('k'), mods(false, false, true, true), false, OptionAsAlt::Both),
			Press::App
		);
	}

	#[test]
	fn only_the_chosen_option_key_is_alt() {
		let q = |mods, option| apple(Key::Char('q'), mods, false, option);
		let meta = Press::Send(TermKey::Char('q'), Mods::ALT);
		assert_eq!(q(ALT, OptionAsAlt::Left), meta);
		assert_eq!(q(RIGHT_ALT, OptionAsAlt::Left), Press::Text);
		assert_eq!(q(ALT, OptionAsAlt::Right), Press::Text);
		assert_eq!(q(RIGHT_ALT, OptionAsAlt::Right), meta);
		assert_eq!(q(RIGHT_ALT, OptionAsAlt::Both), meta);
		assert_eq!(q(ALT, OptionAsAlt::Off), Press::Text);
		assert_eq!(q(RIGHT_ALT, OptionAsAlt::Off), Press::Text);
		// A typing Option leaves Space to the text input too (⌥Space).
		assert_eq!(apple(Key::Space, RIGHT_ALT, false, OptionAsAlt::Left), Press::Text);
	}

	#[test]
	fn us_layouts_default_to_alt() {
		assert_eq!(OptionAsAlt::for_layout(Some("com.apple.keylayout.US")), OptionAsAlt::Both);
		// ABC (the U.S. layout outside the U.S.) and U.S. International – PC
		// have the U.S. Option keys.
		for id in ["ABC", "USInternational", "USInternational-PC"] {
			let id = format!("com.apple.keylayout.{id}");
			assert_eq!(OptionAsAlt::for_layout(Some(&id)), OptionAsAlt::Both, "{id}");
		}
		// ABC – Extended types its accents with Option.
		for id in ["German", "USExtended", "UnicodeHexInput"] {
			let id = format!("com.apple.keylayout.{id}");
			assert_eq!(OptionAsAlt::for_layout(Some(&id)), OptionAsAlt::Off, "{id}");
		}
		assert_eq!(OptionAsAlt::for_layout(None), OptionAsAlt::Off);
	}

	/// ⌥N, the U.S. layout's dead tilde (macOS reports the key's own `n`,
	/// its typed characters empty): with Option as Alt it is `ESC n` and no
	/// tilde, so nothing reaches the input method to start one; typing, it
	/// is the input method's.
	#[test]
	fn option_n_is_alt_n_not_a_dead_tilde() {
		let n = |mods, option| apple(Key::Char('n'), mods, false, option);
		let alt_n = Press::Send(TermKey::Char('n'), Mods::ALT);
		let auto = |layout| OptionAsAlt::for_layout(Some(layout));
		for option in [OptionAsAlt::Both, OptionAsAlt::Left, auto("com.apple.keylayout.ABC")] {
			assert_eq!(n(ALT, option), alt_n, "{option:?}");
		}
		assert_eq!(n(RIGHT_ALT, OptionAsAlt::Right), alt_n);
		assert_eq!(n(ALT, OptionAsAlt::Off), Press::Text);
		assert_eq!(n(RIGHT_ALT, OptionAsAlt::Left), Press::Text);
		// ⇧⌥N is `ESC N`.
		let shift_alt = mods(true, false, true, false);
		assert_eq!(
			apple(Key::Char('N'), shift_alt, false, OptionAsAlt::Both),
			Press::Send(TermKey::Char('n'), Mods::ALT | Mods::SHIFT)
		);
	}

	#[test]
	fn typing_is_left_to_the_text_input() {
		assert_eq!(typing(Key::Char('a'), NONE, false), Press::Text);
		assert_eq!(typing(Key::Char('a'), SHIFT, false), Press::Text);
		assert_eq!(typing(Key::Space, NONE, false), Press::Text);
		// While composing, even Enter and arrows belong to the IME.
		assert_eq!(typing(Key::Enter, NONE, true), Press::Text);
		assert_eq!(typing(Key::Left, NONE, true), Press::Text);
	}

	#[test]
	fn editing_and_navigation_keys_are_encoded() {
		let shift = Mods::SHIFT;
		assert_eq!(typing(Key::Enter, NONE, false), Press::Send(TermKey::Enter, Mods::EMPTY));
		assert_eq!(typing(Key::Escape, NONE, false), Press::Send(TermKey::Escape, Mods::EMPTY));
		assert_eq!(typing(Key::Tab, SHIFT, false), Press::Send(TermKey::Tab, shift));
		assert_eq!(typing(Key::Backspace, NONE, false), Press::Send(TermKey::Backspace, Mods::EMPTY));
		assert_eq!(typing(Key::Backspace, ALT, false), Press::Send(TermKey::Backspace, Mods::ALT));
		assert_eq!(typing(Key::Up, SHIFT, false), Press::Send(TermKey::Up, shift));
		assert_eq!(typing(Key::PageUp, NONE, false), Press::Send(TermKey::PageUp, Mods::EMPTY));
		assert_eq!(typing(Key::PageUp, SHIFT, false), Press::Page(1));
		assert_eq!(typing(Key::PageDown, SHIFT, false), Press::Page(-1));
	}

	#[test]
	fn page_keys_page_the_scrollback_at_a_prompt_and_reach_programs_otherwise() {
		let prompt = |key: Key, mods| page_scrollback(typing(key, mods, false));
		assert_eq!(prompt(Key::PageUp, NONE), Press::Page(1));
		assert_eq!(prompt(Key::PageDown, NONE), Press::Page(-1));
		assert_eq!(prompt(Key::PageUp, SHIFT), Press::Page(1));
		assert_eq!(prompt(Key::PageUp, CTRL), Press::Send(TermKey::PageUp, Mods::CTRL));
		assert_eq!(prompt(Key::Up, NONE), Press::Send(TermKey::Up, Mods::EMPTY));
	}

	#[test]
	fn legacy_command_chords_stay_with_the_app_except_copy() {
		assert_eq!(typing(Key::Char('c'), META, false), Press::Copy);
		assert_eq!(typing(Key::Char('c'), mods(true, false, false, true), false), Press::App);
		assert_eq!(typing(Key::Char('k'), META, false), Press::App);
		assert_eq!(typing(Key::Char('v'), META, false), Press::App);
		assert_eq!(typing(Key::Char('t'), META, true), Press::App);
		// The host's keymap sends ⌘← ⌘→ ⌘⌫ as line editing.
		assert_eq!(typing(Key::Left, META, false), Press::App);
		assert_eq!(typing(Key::Backspace, META, false), Press::App);
		assert_eq!(typing(Key::Left, mods(false, false, true, true), false), Press::App);
		assert_eq!(typing(Key::Right, mods(false, true, false, true), false), Press::App);
		assert_eq!(typing(Key::Up, META, false), Press::App);
	}

	#[test]
	fn kitty_programs_get_command_chords_with_super() {
		let kitty = |key: Key, mods| press(Keyboard::Apple, key, mods, false, OptionAsAlt::Off, true);
		let sup = Mods::SUPER;
		assert_eq!(kitty(Key::Char('a'), META), Press::Send(TermKey::Char('a'), sup));
		assert_eq!(kitty(Key::Left, META), Press::Send(TermKey::Left, sup));
		assert_eq!(
			kitty(Key::Backspace, mods(false, false, true, true)),
			Press::Send(TermKey::Backspace, sup | Mods::ALT)
		);
		// ⇧⌘A arrives as `A`: unshifted, the encoder reports Shift.
		assert_eq!(
			kitty(Key::Char('A'), mods(true, false, false, true)),
			Press::Send(TermKey::Char('a'), sup | Mods::SHIFT)
		);
		// Copy and macOS's menu chords stay the app's.
		assert_eq!(kitty(Key::Char('c'), META), Press::Copy);
		for c in ['v', 'h', 'm', 'q', 'w', '`'] {
			assert_eq!(kitty(Key::Char(c), META), Press::App, "{c}");
		}
		assert_eq!(kitty(Key::Char('h'), mods(false, false, true, true)), Press::App);
		assert_eq!(kitty(Key::Char('f'), mods(false, true, false, true)), Press::App);
		assert_eq!(kitty(Key::Char('f'), META), Press::Send(TermKey::Char('f'), sup));
		// Windows/Super chords too.
		let win = press(Keyboard::Linux, Key::Char('a'), CTRL, false, OptionAsAlt::Off, true);
		assert_eq!(win, Press::Send(TermKey::Char('a'), sup));
	}

	#[test]
	fn super_chords_encode_as_kitty_csi_u() {
		let encode = |key, mods| {
			let event = KeyEvent {
				key,
				mods,
				action: KeyAction::Press,
				shifted_key: None,
				base_layout_key: None,
				text: "",
			};
			String::from_utf8(stencil_term::encode_key(&event, 0b1, false)).expect("utf8")
		};
		assert_eq!(encode(TermKey::Char('a'), Mods::SUPER), "\x1b[97;9u");
		assert_eq!(encode(TermKey::Backspace, Mods::SUPER | Mods::ALT), "\x1b[127;11u");
		assert_eq!(encode(TermKey::Left, Mods::SUPER), "\x1b[1;9D");
	}

	#[test]
	fn pc_ctrl_chords_go_to_the_program_and_ctrl_shift_copies() {
		// PC hosts report Ctrl as `meta` and the Windows/Super key as `ctrl`,
		// as macOS does with the two swapped.
		let ctrl = META;
		let ctrl_shift = mods(true, false, false, true);
		let win = CTRL;
		for keyboard in [Keyboard::Windows, Keyboard::Linux, Keyboard::Swapped] {
			let on = |key: Key, mods| press(keyboard, key, mods, false, OptionAsAlt::Off, false);
			let control = |c| Press::Send(TermKey::Char(c), Mods::CTRL);
			assert_eq!(on(Key::Char('c'), ctrl), control('c'), "{keyboard:?}");
			assert_eq!(on(Key::Char('d'), ctrl), control('d'));
			assert_eq!(on(Key::Char('w'), ctrl), control('w'));
			assert_eq!(on(Key::Space, ctrl), control(' '));
			assert_eq!(on(Key::Left, ctrl), Press::Send(TermKey::Left, Mods::CTRL));
			assert_eq!(on(Key::Char('C'), ctrl_shift), Press::Copy);
			assert_eq!(on(Key::Char('V'), ctrl_shift), Press::App);
			// Win/Super chords are the app's; ⌘'s copy and line editing are
			// Apple's.
			assert_eq!(on(Key::Char('c'), win), Press::App);
			assert_eq!(on(Key::Left, win), Press::App);
			assert_eq!(on(Key::Backspace, win), Press::App);
			// Mouse reports carry Ctrl, never the Windows/Super key.
			assert_eq!(encoded(ctrl_shift.physical(keyboard.keymap())), Mods::CTRL | Mods::SHIFT);
			assert_eq!(encoded(win.physical(keyboard.keymap())), Mods::EMPTY);
		}
	}

	#[test]
	fn word_deletes_reach_the_program_as_xterm_sends_them() {
		let bytes = |press: Press| {
			let Press::Send(key, mods) = press else {
				panic!("{press:?} is not sent");
			};
			let event = KeyEvent {
				key,
				mods,
				action: KeyAction::Press,
				shifted_key: None,
				base_layout_key: None,
				text: "",
			};
			stencil_term::encode_key(&event, 0, false)
		};
		// Ctrl+Delete and Ctrl+Backspace on PCs (Ctrl reported as `meta`).
		for keyboard in [Keyboard::Windows, Keyboard::Linux] {
			let on = |key: Key| press(keyboard, key, META, false, OptionAsAlt::Off, false);
			assert_eq!(bytes(on(Key::Delete)), b"\x1b[3;5~", "{keyboard:?}");
			assert_eq!(bytes(on(Key::Backspace)), b"\x08", "{keyboard:?}");
		}
		// ⌃⌦ and ⌥⌦/⌥⌫ on a Mac, Option typing or not.
		for option in [OptionAsAlt::Off, OptionAsAlt::Both] {
			assert_eq!(bytes(apple(Key::Delete, CTRL, false, option)), b"\x1b[3;5~");
			assert_eq!(bytes(apple(Key::Delete, ALT, false, option)), b"\x1b[3;3~");
			assert_eq!(bytes(apple(Key::Backspace, ALT, false, option)), b"\x1b\x7f");
		}
	}

	#[test]
	fn swapped_macs_keep_the_option_keys_typing() {
		let left_alt = mods(false, false, true, false);
		let right_alt = Modifiers { alt_right: true, ..left_alt };
		let on = |m| press(Keyboard::Swapped, Key::Char('a'), m, false, OptionAsAlt::Left, false);
		assert_eq!(on(left_alt), Press::Send(TermKey::Char('a'), Mods::ALT));
		assert_eq!(on(right_alt), Press::Text);
	}

	#[test]
	fn windows_altgr_types_while_linux_ctrl_alt_is_encoded() {
		let ctrl_alt = mods(false, false, true, true);
		let on = |keyboard, key: Key| press(keyboard, key, ctrl_alt, false, OptionAsAlt::Off, false);
		// German AltGr+Q types `@`; the key reads as its own `q`.
		assert_eq!(on(Keyboard::Windows, Key::Char('q')), Press::Text);
		assert_eq!(on(Keyboard::Windows, Key::Char('@')), Press::Text);
		assert_eq!(
			on(Keyboard::Windows, Key::Left),
			Press::Send(TermKey::Left, Mods::CTRL | Mods::ALT)
		);
		assert_eq!(
			on(Keyboard::Linux, Key::Char('q')),
			Press::Send(TermKey::Char('q'), Mods::CTRL | Mods::ALT)
		);
	}

	#[test]
	fn russian_layouts_copy_and_send_control_codes_by_the_us_key() {
		let on =
			|keyboard, press: &KeyPress| super::press(keyboard, press, false, OptionAsAlt::Off, 0);
		// ⌘С copies, ⌘М stays macOS's paste.
		assert_eq!(on(Keyboard::Apple, &russian('с', KEY_C, META)), Press::Copy);
		assert_eq!(on(Keyboard::Apple, &russian('м', KEY_V, META)), Press::App);
		// Ctrl+С sends the key itself; the encoder reads its US key.
		assert_eq!(
			on(Keyboard::Apple, &russian('с', KEY_C, CTRL)),
			Press::Send(TermKey::Char('с'), Mods::CTRL)
		);
		// PCs: Ctrl (reported as `meta`) + Shift + С / М copy and paste.
		let ctrl_shift = mods(true, false, false, true);
		for keyboard in [Keyboard::Windows, Keyboard::Linux] {
			assert_eq!(on(keyboard, &russian('с', KEY_C, ctrl_shift)), Press::Copy);
			assert_eq!(on(keyboard, &russian('м', KEY_V, ctrl_shift)), Press::App);
			assert_eq!(
				on(keyboard, &russian('в', KEY_D, META)),
				Press::Send(TermKey::Char('в'), Mods::CTRL)
			);
		}
	}

	#[test]
	fn control_chords_on_non_latin_layouts_send_the_us_keys_control_code() {
		/// The far end of a terminal, keeping what the program is sent.
		struct Sink(std::sync::Arc<std::sync::RwLock<Vec<u8>>>);
		impl stencil_term::Link for Sink {
			fn write(&mut self, bytes: &[u8]) {
				self.0.write().expect("sink").extend_from_slice(bytes);
			}

			fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

			fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

			fn exit_status(&mut self) -> Option<i32> {
				None
			}

			fn clear(&mut self) {}
		}
		let sent = |press: &KeyPress| {
			let bytes = std::sync::Arc::default();
			let link = Sink(std::sync::Arc::clone(&bytes));
			let screen = stencil_term::Screen::new(80, 24);
			let mut term = Terminal::remote(screen, link, &stencil_term::Inbox::new());
			let Press::Send(key, mods) =
				super::press(Keyboard::Apple, press, false, OptionAsAlt::Off, 0)
			else {
				panic!("{press:?} sends nothing");
			};
			send_key(&mut term, key, mods, press.us_char());
			bytes.read().expect("sink").clone()
		};
		assert_eq!(sent(&russian('с', KEY_C, CTRL)), b"\x03");
		assert_eq!(sent(&russian('в', KEY_D, CTRL)), b"\x04");
		// A Latin layout's own letters are unchanged.
		let azerty_q = KeyPress {
			key:      Key::Char('q'),
			mods:     CTRL,
			physical: stencil_ui::Physical { code: stencil_ui::Code::KeyA, unshifted: Some('q') },
		};
		assert_eq!(sent(&azerty_q), b"\x11");
	}

	#[test]
	fn unknown_platform_keys_are_not_consumed() {
		// Modifier-only presses arrive as `Other` key codes.
		assert_eq!(typing(Key::Other(stencil_ui::Code::ShiftLeft), SHIFT, false), Press::App);
	}

	#[test]
	fn function_keys_are_encoded() {
		assert_eq!(typing(Key::F(1), NONE, false), Press::Send(TermKey::F(1), Mods::EMPTY));
		assert_eq!(typing(Key::F(5), NONE, false), Press::Send(TermKey::F(5), Mods::EMPTY));
		assert_eq!(typing(Key::F(12), NONE, false), Press::Send(TermKey::F(12), Mods::EMPTY));
	}
}
