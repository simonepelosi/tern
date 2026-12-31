//! Kitty's keyboard handling: the key-event model, the escape sequences keys
//! send (the progressive enhancement protocol and its legacy fallback), the
//! per-screen keyboard flag stack, and paste encoding.
//!
//! A key event carries the *unshifted* key plus, when the embedder knows them,
//! the shifted key and the key at the same position on a US layout: programs
//! match shortcuts against those instead of against the produced text, which
//! is what makes `ctrl+c` work on a Cyrillic layout. Nothing here touches the
//! grid; the embedder feeds events and writes the bytes returned.
//!
//! The wire format is the kitty keyboard protocol; the encoder is written from
//! the protocol's description.

use crate::mods::Mods;

/// What happened to a key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum KeyAction {
	/// The key went down.
	#[default]
	Press,
	/// The key is held down and repeating.
	Repeat,
	/// The key came back up.
	Release,
}

impl KeyAction {
	/// The protocol's event-type number: press 1, repeat 2, release 3.
	const fn number(self) -> u8 {
		match self {
			Self::Press => 1,
			Self::Repeat => 2,
			Self::Release => 3,
		}
	}
}

/// A key on the dedicated keypad.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Keypad {
	/// Keypad `0`.
	Kp0,
	/// Keypad `1`.
	Kp1,
	/// Keypad `2`.
	Kp2,
	/// Keypad `3`.
	Kp3,
	/// Keypad `4`.
	Kp4,
	/// Keypad `5`.
	Kp5,
	/// Keypad `6`.
	Kp6,
	/// Keypad `7`.
	Kp7,
	/// Keypad `8`.
	Kp8,
	/// Keypad `9`.
	Kp9,
	/// Keypad decimal separator.
	Decimal,
	/// Keypad divide.
	Divide,
	/// Keypad multiply.
	Multiply,
	/// Keypad subtract.
	Subtract,
	/// Keypad add.
	Add,
	/// Keypad Enter.
	Enter,
	/// Keypad `=`.
	Equal,
	/// Keypad separator.
	Separator,
	/// Keypad left arrow.
	Left,
	/// Keypad right arrow.
	Right,
	/// Keypad up arrow.
	Up,
	/// Keypad down arrow.
	Down,
	/// Keypad page up.
	PageUp,
	/// Keypad page down.
	PageDown,
	/// Keypad home.
	Home,
	/// Keypad end.
	End,
	/// Keypad insert.
	Insert,
	/// Keypad delete.
	Delete,
	/// Keypad begin (the `5` key with Num Lock off).
	Begin,
}

impl Keypad {
	/// The key's private-use-area code.
	const fn code(self) -> u32 {
		match self {
			Self::Kp0 => 0xe037,
			Self::Kp1 => 0xe038,
			Self::Kp2 => 0xe039,
			Self::Kp3 => 0xe03a,
			Self::Kp4 => 0xe03b,
			Self::Kp5 => 0xe03c,
			Self::Kp6 => 0xe03d,
			Self::Kp7 => 0xe03e,
			Self::Kp8 => 0xe03f,
			Self::Kp9 => 0xe040,
			Self::Decimal => 0xe041,
			Self::Divide => 0xe042,
			Self::Multiply => 0xe043,
			Self::Subtract => 0xe044,
			Self::Add => 0xe045,
			Self::Enter => 0xe046,
			Self::Equal => 0xe047,
			Self::Separator => 0xe048,
			Self::Left => 0xe049,
			Self::Right => 0xe04a,
			Self::Up => 0xe04b,
			Self::Down => 0xe04c,
			Self::PageUp => 0xe04d,
			Self::PageDown => 0xe04e,
			Self::Home => 0xe04f,
			Self::End => 0xe050,
			Self::Insert => 0xe051,
			Self::Delete => 0xe052,
			Self::Begin => 0xe053,
		}
	}
}

/// A media (multimedia) key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Media {
	/// Play.
	Play,
	/// Pause.
	Pause,
	/// Play/pause toggle.
	PlayPause,
	/// Reverse.
	Reverse,
	/// Stop.
	Stop,
	/// Fast forward.
	FastForward,
	/// Rewind.
	Rewind,
	/// Next track.
	TrackNext,
	/// Previous track.
	TrackPrevious,
	/// Record.
	Record,
	/// Volume down.
	LowerVolume,
	/// Volume up.
	RaiseVolume,
	/// Mute.
	MuteVolume,
}

impl Media {
	/// The key's private-use-area code.
	const fn code(self) -> u32 {
		match self {
			Self::Play => 0xe054,
			Self::Pause => 0xe055,
			Self::PlayPause => 0xe056,
			Self::Reverse => 0xe057,
			Self::Stop => 0xe058,
			Self::FastForward => 0xe059,
			Self::Rewind => 0xe05a,
			Self::TrackNext => 0xe05b,
			Self::TrackPrevious => 0xe05c,
			Self::Record => 0xe05d,
			Self::LowerVolume => 0xe05e,
			Self::RaiseVolume => 0xe05f,
			Self::MuteVolume => 0xe060,
		}
	}
}

/// A standalone modifier key, reported only with the *report all keys* flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ModifierKey {
	/// Left shift.
	LeftShift,
	/// Left control.
	LeftCtrl,
	/// Left alt.
	LeftAlt,
	/// Left super (Command / Windows).
	LeftSuper,
	/// Left hyper.
	LeftHyper,
	/// Left meta.
	LeftMeta,
	/// Right shift.
	RightShift,
	/// Right control.
	RightCtrl,
	/// Right alt.
	RightAlt,
	/// Right super.
	RightSuper,
	/// Right hyper.
	RightHyper,
	/// Right meta.
	RightMeta,
	/// ISO level 3 shift (`AltGr`).
	IsoLevel3Shift,
	/// ISO level 5 shift.
	IsoLevel5Shift,
}

impl ModifierKey {
	/// The key's private-use-area code.
	const fn code(self) -> u32 {
		match self {
			Self::LeftShift => 0xe061,
			Self::LeftCtrl => 0xe062,
			Self::LeftAlt => 0xe063,
			Self::LeftSuper => 0xe064,
			Self::LeftHyper => 0xe065,
			Self::LeftMeta => 0xe066,
			Self::RightShift => 0xe067,
			Self::RightCtrl => 0xe068,
			Self::RightAlt => 0xe069,
			Self::RightSuper => 0xe06a,
			Self::RightHyper => 0xe06b,
			Self::RightMeta => 0xe06c,
			Self::IsoLevel3Shift => 0xe06d,
			Self::IsoLevel5Shift => 0xe06e,
		}
	}
}

/// The key an event is about.
///
/// Printable keys are identified by their *unshifted* codepoint (shift is a
/// modifier, not part of the key); every other key by its identity, which the
/// protocol gives a private-use-area code ([`Key::code`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
	/// A key that types a character, by its unshifted codepoint.
	Char(char),
	/// No key is known for the event (pure text input, e.g. from an input
	/// method); the protocol encodes it as key number 0.
	None,
	/// Escape.
	Escape,
	/// Enter (the main block; the keypad has [`Keypad::Enter`]).
	Enter,
	/// Tab.
	Tab,
	/// Backspace.
	Backspace,
	/// Insert.
	Insert,
	/// Delete (forward delete).
	Delete,
	/// Left arrow.
	Left,
	/// Right arrow.
	Right,
	/// Up arrow.
	Up,
	/// Down arrow.
	Down,
	/// Page up.
	PageUp,
	/// Page down.
	PageDown,
	/// Home.
	Home,
	/// End.
	End,
	/// Caps Lock.
	CapsLock,
	/// Scroll Lock.
	ScrollLock,
	/// Num Lock.
	NumLock,
	/// Print Screen.
	PrintScreen,
	/// Pause.
	Pause,
	/// Menu (the application key).
	Menu,
	/// A function key; values outside `1..=35` are clamped into that range.
	F(u8),
	/// A dedicated keypad key.
	Keypad(Keypad),
	/// A media key.
	Media(Media),
	/// A standalone modifier key.
	Modifier(ModifierKey),
}

impl Key {
	/// Whether the key by itself types and moves nothing: a bare modifier, a
	/// lock, Insert or Menu. A program can still hear of it.
	#[must_use]
	pub const fn is_silent(self) -> bool {
		matches!(
			self,
			Self::Modifier(_)
				| Self::CapsLock
				| Self::NumLock
				| Self::ScrollLock
				| Self::Insert
				| Self::Menu
		)
	}

	/// The key's protocol code: the unshifted codepoint for [`Key::Char`],
	/// otherwise the private-use-area code of the functional key table.
	#[must_use]
	pub const fn code(self) -> u32 {
		match self {
			Self::Char(c) => c as u32,
			Self::None => 0,
			Self::Escape => 0xe000,
			Self::Enter => 0xe001,
			Self::Tab => 0xe002,
			Self::Backspace => 0xe003,
			Self::Insert => 0xe004,
			Self::Delete => 0xe005,
			Self::Left => 0xe006,
			Self::Right => 0xe007,
			Self::Up => 0xe008,
			Self::Down => 0xe009,
			Self::PageUp => 0xe00a,
			Self::PageDown => 0xe00b,
			Self::Home => 0xe00c,
			Self::End => 0xe00d,
			Self::CapsLock => 0xe00e,
			Self::ScrollLock => 0xe00f,
			Self::NumLock => 0xe010,
			Self::PrintScreen => 0xe011,
			Self::Pause => 0xe012,
			Self::Menu => 0xe013,
			Self::F(n) => 0xe014 + (clamp_f(n) - 1) as u32,
			Self::Keypad(k) => k.code(),
			Self::Media(k) => k.code(),
			Self::Modifier(k) => k.code(),
		}
	}
}

/// A key event, in the terms the keyboard protocol needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent<'a> {
	/// The key, by its unshifted identity.
	pub key:             Key,
	/// The modifiers held when the event happened.
	pub mods:            Mods,
	/// What happened to the key.
	pub action:          KeyAction,
	/// The key at the same position with shift held (`a` → `A`, `1` → `!`) in
	/// the active layout; reported only while shift is held, and only when the
	/// program asked for alternate keys.
	pub shifted_key:     Option<char>,
	/// The key at the same *physical* position on a US layout (so a Cyrillic
	/// `с` reports `c`), for matching shortcuts across layouts.
	pub base_layout_key: Option<char>,
	/// The text the key produced, if any. Empty otherwise; report-all-keys
	/// mode sends it as the escape code's text field, other modes send it
	/// directly.
	pub text:            &'a str,
}

/// The first private-use-area code of the functional key table.
const FIRST_FUNCTIONAL: u32 = 0xe000;
/// The last private-use-area code of the functional key table.
const LAST_FUNCTIONAL: u32 = 0xe06e;
/// The first keypad code, [`Keypad::Kp0`].
const FIRST_KEYPAD: u32 = 0xe037;
/// The last keypad code, [`Keypad::Begin`].
const LAST_KEYPAD: u32 = 0xe053;
/// Lock modifiers, which legacy mode cannot report.
const LOCKS: Mods = Mods::from_bits(Mods::CAPS_LOCK.bits() | Mods::NUM_LOCK.bits());
/// The longest escape the encoder emits before the final byte; kitty stops
/// extending a `CSI` escape here, to bound pathological associated text.
const MAX_ESCAPE_LEN: usize = 126;

/// Whether `code` names a functional key (rather than a character).
const fn is_functional(code: u32) -> bool {
	code >= FIRST_FUNCTIONAL && code <= LAST_FUNCTIONAL
}

/// Whether `code` names a key that only modifiers can use, and that is
/// therefore dropped unless the program asked for all keys.
const fn is_modifier(code: u32) -> bool {
	matches!(code, 0xe061..=0xe06e | 0xe00e..=0xe010)
}

/// Whether `code` is a key the legacy encoding handles as ASCII text.
const fn is_legacy_ascii(code: u32) -> bool {
	matches!(
		code,
		0x61..=0x7a // a-z
		| 0x30..=0x39 // 0-9
		| 0x21..=0x2f // ! " # $ % & ' ( ) * + , - . /
		| 0x3a..=0x40 // : ; < = > ? @
		| 0x5b..=0x60 // [ \ ] ^ _ `
		| 0x7b..=0x7e // { | } ~
		| 0x20 // space
	)
}

/// [`is_legacy_ascii`] for a reported alternate key.
const fn is_legacy_ascii_char(c: char) -> bool {
	is_legacy_ascii(c as u32)
}

/// Whether `text` is text a key produced: at least its first codepoint is
/// above the control codes. An empty `text` carries nothing.
fn is_usable_text(text: &str) -> bool {
	text
		.chars()
		.next()
		.is_some_and(|c| c as u32 >= 0x20 && c as u32 != 0x7f)
}

/// Whether `mods` is exactly the combination a legacy base-layout key can be
/// sent with: ctrl, alt, or both.
fn is_ctrl_or_alt(mods: Mods) -> bool {
	mods == Mods::CTRL || mods == Mods::ALT || mods == (Mods::CTRL | Mods::ALT)
}

/// Clamps a function-key number into the table's `1..=35`.
const fn clamp_f(n: u8) -> u8 {
	if n < 1 {
		1
	} else if n > 35 {
		35
	} else {
		n
	}
}

/// Folds a keypad key onto the main-block key the legacy encoding reports it
/// as; keypad keys the legacy encoding cannot distinguish stay as they are.
const fn un_keypad(code: u32) -> u32 {
	match code {
		0xe046 => 0xe001,                          // KP_ENTER → ENTER
		0xe04f => 0xe00c,                          // KP_HOME → HOME
		0xe050 => 0xe00d,                          // KP_END → END
		0xe051 => 0xe004,                          // KP_INSERT → INSERT
		0xe052 => 0xe005,                          // KP_DELETE → DELETE
		0xe04d => 0xe00a,                          // KP_PAGE_UP → PAGE_UP
		0xe04e => 0xe00b,                          // KP_PAGE_DOWN → PAGE_DOWN
		0xe04b => 0xe008,                          // KP_UP → UP
		0xe04c => 0xe009,                          // KP_DOWN → DOWN
		0xe049 => 0xe006,                          // KP_LEFT → LEFT
		0xe04a => 0xe007,                          // KP_RIGHT → RIGHT
		0xe037..=0xe040 => 0x30 + (code - 0xe037), // KP_0..KP_9 → 0..9
		0xe041 => 0x2e,                            // KP_DECIMAL → .
		0xe042 => 0x2f,                            // KP_DIVIDE → /
		0xe043 => 0x2a,                            // KP_MULTIPLY → *
		0xe044 => 0x2d,                            // KP_SUBTRACT → -
		0xe045 => 0x2b,                            // KP_ADD → +
		0xe047 => 0x3d,                            // KP_EQUAL → =
		other => other,
	}
}

/// The byte ctrl+`key` sends, or `key` unchanged when ctrl does not map it.
const fn ctrled(key: u8) -> u8 {
	match key {
		b' ' | b'2' | b'@' => 0,
		b'3' | b'[' => 0x1b,
		b'4' | b'\\' => 0x1c,
		b'5' | b']' => 0x1d,
		b'6' | b'^' | b'~' => 0x1e,
		b'7' | b'_' | b'/' => 0x1f,
		b'8' | b'?' => 0x7f,
		b'0' => 48,
		b'1' => 49,
		b'9' => 57,
		b'a'..=b'z' => key - b'a' + 1,
		other => other,
	}
}

/// Appends the decimal digits of `value` to `out`.
fn push_decimal(out: &mut Vec<u8>, value: u32) {
	let mut buf = std::fmt::NumBuffer::new();
	out.extend_from_slice(value.format_into(&mut buf).as_bytes());
}

/// The UTF-8 bytes of a key number that can be one (a plain character).
fn utf8(code: u32) -> Vec<u8> {
	char::from_u32(code).map_or_default(|c| c.to_string().into_bytes())
}

/// An event the encoder works from: the keypad already folded, the lock bits
/// already dropped in legacy mode, the flags already split.
#[derive(Clone, Copy)]
struct Ev<'a> {
	/// The key code (`Key::code`, possibly folded).
	code:              u32,
	/// The shifted key, when the embedder reported one.
	shifted:           Option<char>,
	/// The key at the same physical position on a US layout.
	base:              Option<char>,
	/// The held modifiers.
	mods:              Mods,
	/// What the key did.
	action:            KeyAction,
	/// The text the key produced.
	text:              &'a str,
	/// Flag 1: report ambiguous keys as `CSI u` escapes.
	disambiguate:      bool,
	/// Flag 2: report press/repeat/release.
	report_events:     bool,
	/// Flag 4: report shifted and base-layout keys.
	report_alternates: bool,
	/// Flag 8: report text-producing keys as escape codes too.
	report_all:        bool,
	/// Flag 16: put the produced text in the escape code.
	embed_text:        bool,
	/// DECCKM: unmodified arrows, Home, End and keypad Begin send SS3.
	app_cursor:        bool,
}

impl Ev<'_> {
	/// The protocol's modifier parameter, `1 + bits`.
	fn mods_param(&self) -> u32 {
		u32::from(self.mods.bits()) + 1
	}

	/// Whether any modifier is held.
	const fn has_mods(&self) -> bool {
		!self.mods.is_empty()
	}

	/// Whether the event type must be spelled out.
	fn add_actions(&self) -> bool {
		self.report_events && self.action != KeyAction::Press
	}

	/// Whether the alternate keys must be spelled out.
	const fn add_alternates(&self) -> bool {
		self.report_alternates
			&& ((self.shifted.is_some() && self.mods.contains(Mods::SHIFT)) || self.base.is_some())
	}

	/// Whether the produced text must go into the escape code.
	const fn add_text(&self) -> bool {
		self.embed_text && !self.text.is_empty()
	}

	/// The shifted key to report: only while shift is held.
	const fn reported_shifted(&self) -> Option<char> {
		if self.mods.contains(Mods::SHIFT) {
			self.shifted
		} else {
			None
		}
	}

	/// The bytes this event sends, empty when it sends nothing.
	fn encode(&self) -> Vec<u8> {
		if !self.report_events && self.action == KeyAction::Release {
			return Vec::new();
		}
		if is_functional(self.code) {
			return self.encode_functional();
		}
		let add_actions = self.add_actions();
		let add_alternates = self.add_alternates();
		if !add_actions && !add_alternates && !self.add_text() {
			if !self.has_mods() {
				if self.report_all {
					return self.serialize(self.code, b'u', false);
				}
				return utf8(self.code);
			}
			if !self.disambiguate && !self.report_all {
				if (is_legacy_ascii(self.code) || self.shifted.is_some_and(is_legacy_ascii_char))
					&& let Some(bytes) = self.legacy_ascii(self.code, self.shifted)
				{
					return bytes;
				}
				if let Some(base) = self.base
					&& !is_legacy_ascii(self.code)
					&& is_legacy_ascii_char(base)
					&& is_ctrl_or_alt(self.mods)
					&& let Some(bytes) = self.legacy_ascii(base as u32, None)
				{
					return bytes;
				}
			}
		}
		self.serialize(self.code, b'u', add_alternates)
	}

	/// The legacy encoding of an ASCII key with modifiers, or `None` when the
	/// legacy encoding has nothing for the combination (the caller then sends
	/// a `CSI u` escape).
	fn legacy_ascii(&self, code: u32, shifted: Option<char>) -> Option<Vec<u8>> {
		let mut mods = self.mods;
		if mods.is_empty() {
			return Some(vec![code as u8]);
		}
		let mut code = code;
		if mods.contains(Mods::SHIFT)
			&& let Some(shifted) = shifted
			&& shifted as u32 != code
			&& !(mods.contains(Mods::CTRL) && matches!(code, 0x61..=0x7a))
		{
			code = shifted as u32;
			mods.remove(Mods::SHIFT);
		}
		if self.mods == Mods::SHIFT {
			return Some(vec![code as u8]);
		}
		if mods == Mods::ALT {
			return Some(vec![0x1b, code as u8]);
		}
		if mods == Mods::CTRL {
			return Some(vec![ctrled(code as u8)]);
		}
		if mods == Mods::CTRL | Mods::ALT {
			return Some(vec![0x1b, ctrled(code as u8)]);
		}
		if code == u32::from(b' ') {
			if mods == Mods::CTRL | Mods::SHIFT {
				return Some(vec![ctrled(b' ')]);
			}
			if mods == Mods::ALT | Mods::SHIFT {
				return Some(vec![0x1b, code as u8]);
			}
		}
		None
	}

	/// The legacy bytes of Enter, Escape, Backspace and Tab with modifiers,
	/// special-cased so ctrl and alt combinations keep working in programs
	/// that predate the protocol; `None` for every other key.
	fn legacy_control(&self) -> Option<Vec<u8>> {
		let mut prefix: &[u8] = if self.mods.contains(Mods::ALT) {
			b"\x1b"
		} else {
			b""
		};
		let main: &[u8] = match self.code {
			0xe001 => b"\r",
			0xe000 => b"\x1b",
			0xe003 if self.mods.contains(Mods::CTRL) => b"\x08",
			0xe003 => b"\x7f",
			0xe002 if self.mods.contains(Mods::SHIFT) => {
				prefix = if self.mods.contains(Mods::ALT) {
					b"\x1b\x1b"
				} else {
					b"\x1b"
				};
				b"[Z"
			},
			0xe002 => b"\t",
			_ => return None,
		};
		let mut out = Vec::with_capacity(prefix.len() + main.len());
		out.extend_from_slice(prefix);
		out.extend_from_slice(main);
		Some(out)
	}

	/// Enter, Backspace and Tab keep their legacy bytes whenever no modifier
	/// outside the locks is held, so that a shell stays usable after a program
	/// enabled the protocol and crashed; `None` for every other key, and an
	/// empty result for a release, which is not reported either (unless *all*
	/// keys are reported, which bypasses this).
	fn bare_control_key(&self) -> Option<Vec<u8>> {
		match self.code {
			0xe001..=0xe003 if self.action == KeyAction::Release => Some(Vec::new()),
			0xe001 => Some(vec![b'\r']),
			0xe003 => Some(vec![0x7f]),
			0xe002 => Some(vec![b'\t']),
			_ => None,
		}
	}

	/// The encoding of a functional key: kitty's terminfo-compatible legacy
	/// escapes without enhancements, `CSI u` (or `CSI 1;<mods> <trailer>`)
	/// with them.
	fn encode_functional(&self) -> Vec<u8> {
		let legacy = !self.report_events && !self.disambiguate && !self.report_all;
		if self.app_cursor && legacy && !self.has_mods() {
			match self.code {
				0xe008 => return b"\x1bOA".to_vec(),
				0xe009 => return b"\x1bOB".to_vec(),
				0xe007 => return b"\x1bOC".to_vec(),
				0xe006 => return b"\x1bOD".to_vec(),
				0xe053 => return b"\x1bOE".to_vec(),
				0xe00d => return b"\x1bOF".to_vec(),
				0xe00c => return b"\x1bOH".to_vec(),
				_ => {},
			}
		}
		if !self.has_mods() {
			if !self.disambiguate && !self.report_all && self.code == 0xe000 {
				return b"\x1b".to_vec();
			}
			if legacy {
				match self.code {
					0xe014 => return b"\x1bOP".to_vec(),
					0xe015 => return b"\x1bOQ".to_vec(),
					0xe016 => return b"\x1bOR".to_vec(),
					0xe017 => return b"\x1bOS".to_vec(),
					_ => {},
				}
			}
			if !self.report_all
				&& let Some(bytes) = self.bare_control_key()
			{
				return bytes;
			}
		} else if legacy && let Some(bytes) = self.legacy_control() {
			return bytes;
		}
		if self.mods.without(LOCKS).is_empty()
			&& !self.report_all
			&& let Some(bytes) = self.bare_control_key()
		{
			return bytes;
		}
		let (number, trailer) = match self.code {
			0xe000 => (27, b'u'),
			0xe001 => (13, b'u'),
			0xe002 => (9, b'u'),
			0xe003 => (127, b'u'),
			0xe004 => (2, b'~'),
			0xe005 => (3, b'~'),
			0xe006 => (1, b'D'),
			0xe007 => (1, b'C'),
			0xe008 => (1, b'A'),
			0xe009 => (1, b'B'),
			0xe00a => (5, b'~'),
			0xe00b => (6, b'~'),
			0xe00c => (1, b'H'),
			0xe00d => (1, b'F'),
			0xe014 => (1, b'P'),
			0xe015 => (1, b'Q'),
			0xe016 => (13, b'~'),
			0xe017 => (1, b'S'),
			0xe018 => (15, b'~'),
			0xe019 => (17, b'~'),
			0xe01a => (18, b'~'),
			0xe01b => (19, b'~'),
			0xe01c => (20, b'~'),
			0xe01d => (21, b'~'),
			0xe01e => (23, b'~'),
			0xe01f => (24, b'~'),
			0xe053 => (1, b'E'),
			// The menu key is xterm's F16 without enhancements.
			0xe013 if legacy => (29, b'~'),
			other => (other, b'u'),
		};
		self.serialize(number, trailer, false)
	}

	/// The `CSI … <trailer>` escape for `number`, with the alternate keys,
	/// modifiers, event type and text the flags ask for and the key has.
	///
	/// The `1` of `CSI 1 ; 5 A` is left out when nothing else follows it, and
	/// the text field leaves the modifier field empty (`CSI 97 ; ; 97 u`).
	fn serialize(&self, number: u32, trailer: u8, with_alternates: bool) -> Vec<u8> {
		let add_actions = self.add_actions();
		let second = self.has_mods() || add_actions;
		let third = self.add_text();
		let mut out = Vec::with_capacity(16);
		out.extend_from_slice(b"\x1b[");
		if number != 1 || with_alternates || second || third {
			push_decimal(&mut out, number);
		}
		if with_alternates {
			out.push(b':');
			if let Some(c) = self.reported_shifted() {
				push_decimal(&mut out, c as u32);
			}
			if let Some(c) = self.base {
				out.push(b':');
				push_decimal(&mut out, c as u32);
			}
		}
		if second || third {
			out.push(b';');
			if second {
				push_decimal(&mut out, self.mods_param());
			}
			if add_actions {
				out.push(b':');
				push_decimal(&mut out, u32::from(self.action.number()));
			}
		}
		if third {
			let mut first = true;
			for c in self.text.chars() {
				out.push(if first { b';' } else { b':' });
				first = false;
				push_decimal(&mut out, c as u32);
			}
		}
		if out.len() > MAX_ESCAPE_LEN {
			out.truncate(MAX_ESCAPE_LEN);
		}
		out.push(trailer);
		out
	}
}

/// Encodes `event` into the bytes the program receives, empty when the event
/// sends nothing.
///
/// `flags` is the program's requested progressive enhancement, as pushed,
/// set or queried through [`KeyFlagStack`]: 1 disambiguate escape codes,
/// 2 report event types, 4 report alternate keys, 8 report all keys as escape
/// codes, 16 report associated text. With no flags the legacy encoding is
/// used, which still differs from plain xterm in places (ctrl+shift
/// combinations, Backspace, keypad keys, and keys with no legacy form at
/// all). `app_cursor` is DECCKM, which changes only the legacy encoding of
/// unmodified arrows, Home, End and keypad Begin.
#[must_use]
pub fn encode_key(event: &KeyEvent<'_>, flags: u8, app_cursor: bool) -> Vec<u8> {
	let report_all = flags & 0b1000 != 0;
	let disambiguate = flags & 0b1 != 0;
	let mut code = event.key.code();
	if !report_all && is_modifier(code) {
		return Vec::new();
	}
	let usable_text = is_usable_text(event.text);
	if code == 0 && !usable_text {
		return Vec::new();
	}
	if !disambiguate && !report_all && (FIRST_KEYPAD..=LAST_KEYPAD).contains(&code) {
		code = un_keypad(code);
	}
	let mut mods = event.mods;
	if flags == 0 {
		mods.remove(LOCKS);
	}
	if !report_all && usable_text && event.action != KeyAction::Release {
		return event.text.as_bytes().to_vec();
	}
	Ev {
		code,
		shifted: event.shifted_key,
		base: event.base_layout_key,
		mods,
		action: event.action,
		text: event.text,
		disambiguate,
		report_events: flags & 0b10 != 0,
		report_alternates: flags & 0b100 != 0,
		report_all,
		embed_text: flags & 0b10000 != 0,
		app_cursor,
	}
	.encode()
}

/// Encodes `event` as xterm does under modifyOtherKeys `level` with
/// `formatOtherKeys: 0` (`CSI 27 ; mods ; code ~`), or `None` where the level
/// keeps the [`encode_key`] encoding.
///
/// Only Escape, Enter, Tab, Backspace and character keys are "other keys";
/// cursor, editing, function and keypad keys keep their modified CSI forms.
/// Level 1 changes only chords the legacy encoding loses or confuses: Shift or
/// Ctrl with Enter, Tab, Backspace or Escape, Ctrl with a character that has
/// no control code (digits, most punctuation) or with Shift, and any Super,
/// Hyper or Meta chord. Level 2 changes every modified key except Shift alone
/// on a character (its shifted text) and Shift+Tab (`CSI Z`).
#[must_use]
pub fn encode_other_key(event: &KeyEvent<'_>, level: u8) -> Option<Vec<u8>> {
	if level == 0 || event.action == KeyAction::Release {
		return None;
	}
	let mods = event.mods.without(LOCKS);
	if mods.is_empty() {
		return None;
	}
	let (code, character) = match event.key.code() {
		0xe000 => (27, false),
		0xe001 => (13, false),
		0xe002 => (9, false),
		0xe003 => (127, false),
		code if code < 0x20 || code == 0x7f || is_functional(code) => return None,
		code => (code, true),
	};
	let legacy = Mods::SHIFT | Mods::ALT | Mods::CTRL;
	let ctrl = mods.contains(Mods::CTRL);
	let shift = mods.contains(Mods::SHIFT);
	let send = if mods == Mods::SHIFT && (character || code == 9) {
		false
	} else if level >= 2 || mods.without(legacy) != Mods::EMPTY {
		true
	} else if character {
		ctrl && (shift || !has_control_code(code))
	} else {
		mods != Mods::ALT
	};
	if !send {
		return None;
	}
	let code = match event.shifted_key {
		Some(c) if character && shift => c as u32,
		_ => code,
	};
	let mut out = Vec::from(*b"\x1b[27;");
	push_decimal(&mut out, u32::from(mods.bits()) + 1);
	out.push(b';');
	push_decimal(&mut out, code);
	out.push(b'~');
	Some(out)
}

/// Whether Ctrl with the character `code` has a C0 control code of its own
/// (`^A`…`^Z`, `^@`, `^[`, `^\`, `^]`, `^^`, `^_`, `^?`, Ctrl+Space as NUL).
const fn has_control_code(code: u32) -> bool {
	matches!(code, 0x61..=0x7a | 0x40 | 0x5b..=0x5f | 0x3f | 0x20)
}

/// The keyboard flags of one screen: kitty's stack of progressive
/// enhancement flag sets, one per screen so an editor on the alternate screen
/// cannot disturb the shell on the main one.
///
/// The parser feeds it the parameters of `CSI = flags ; mode u` (via
/// [`KeyFlagStack::set`]), `CSI > flags u` ([`KeyFlagStack::push`]) and
/// `CSI < count u` ([`KeyFlagStack::pop`]); [`KeyFlagStack::current`] is what
/// [`encode_key`] needs, and [`KeyFlagStack::report`] answers `CSI ? u`.
pub(crate) struct KeyFlagStack {
	/// The pushed flag sets, oldest first; the high bit marks an occupied
	/// entry, so an unused stack is all zeroes.
	entries: [u8; Self::DEPTH],
}

impl KeyFlagStack {
	/// How many flag sets fit on the stack; a further push evicts the oldest.
	pub(crate) const DEPTH: usize = 8;
	/// The high bit marking an occupied entry.
	const LIVE: u8 = 0x80;

	/// A stack in the reset state: no flags, nothing pushed.
	#[must_use]
	pub(crate) const fn new() -> Self {
		Self { entries: [0; Self::DEPTH] }
	}

	/// The raw stack (snapshots).
	pub(crate) const fn entries(&self) -> [u8; Self::DEPTH] {
		self.entries
	}

	/// A stack from [`KeyFlagStack::entries`].
	pub(crate) const fn from_entries(entries: [u8; Self::DEPTH]) -> Self {
		Self { entries }
	}

	/// The flags in force: the topmost entry, or 0 when the stack is empty.
	#[must_use]
	pub(crate) fn current(&self) -> u8 {
		self
			.top()
			.map_or_default(|top| self.entries[top] & !Self::LIVE)
	}

	/// `CSI = flags ; mode u`: mode 1 replaces the current flags, 2 sets the
	/// given bits, 3 clears them; any other mode leaves them alone. Either
	/// way the entry becomes the current one.
	pub(crate) fn set(&mut self, flags: u8, mode: u8) {
		let top = self.top().unwrap_or(0);
		let flags = flags & !Self::LIVE;
		match mode {
			1 => self.entries[top] = flags,
			2 => self.entries[top] |= flags,
			3 => self.entries[top] &= !flags,
			_ => {},
		}
		self.entries[top] |= Self::LIVE;
	}

	/// `CSI > flags u`: pushes a new current flag set, evicting the oldest
	/// when the stack is full.
	pub(crate) fn push(&mut self, flags: u8) {
		let top = self.top().unwrap_or(0);
		let next = if top == Self::DEPTH - 1 {
			self.entries.copy_within(1..Self::DEPTH, 0);
			top
		} else {
			self.entries[top] |= Self::LIVE;
			top + 1
		};
		self.entries[next] = Self::LIVE | (flags & !Self::LIVE);
	}

	/// `CSI < count u`: pops up to `count` flag sets; an emptied stack has no
	/// flags in force again.
	pub(crate) fn pop(&mut self, count: u32) {
		let mut left = count;
		for i in (0..Self::DEPTH).rev() {
			if left == 0 {
				break;
			}
			if self.entries[i] & Self::LIVE != 0 {
				left -= 1;
				self.entries[i] = 0;
			}
		}
	}

	/// How many flag sets are on the stack.
	#[must_use]
	pub(crate) fn depth(&self) -> usize {
		self
			.entries
			.iter()
			.filter(|entry| *entry & Self::LIVE != 0)
			.count()
	}

	/// Pops flag sets until at most `depth` are left; never pushes.
	pub(crate) fn truncate(&mut self, depth: usize) {
		let extra = self.depth().saturating_sub(depth);
		self.pop(u32::try_from(extra).unwrap_or(u32::MAX));
	}

	/// The reply to `CSI ? u`: `CSI ? flags u` with the flags in force.
	#[must_use]
	pub(crate) fn report(&self) -> Vec<u8> {
		let mut out = Vec::from(*b"\x1b[?");
		push_decimal(&mut out, u32::from(self.current()));
		out.push(b'u');
		out
	}

	/// The index of the topmost occupied entry.
	fn top(&self) -> Option<usize> {
		self
			.entries
			.iter()
			.rposition(|entry| entry & Self::LIVE != 0)
	}
}

/// Encodes a paste of `text` into the bytes the program receives.
///
/// With `bracketed` (mode 2004) the text is wrapped in `ESC [200~` and
/// `ESC [201~`; every `ESC [ 2 0 1 ~` inside it is removed, repeatedly, since
/// the text must not be able to end the paste early. The bare 8-bit CSI form
/// (`0x9b 201~`) is matched too, as kitty does; a text can spell that byte as
/// the tail of a UTF-8-encoded U+009B. Otherwise newlines become carriage
/// returns, as typed Enter does, while carriage returns are left alone.
#[must_use]
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
	if bracketed {
		let mut out = Vec::with_capacity(text.len() + 12);
		out.extend_from_slice(b"\x1b[200~");
		strip_paste_end(&mut out, text.as_bytes());
		out.extend_from_slice(b"\x1b[201~");
		out
	} else {
		let mut out = Vec::with_capacity(text.len());
		let mut rest = text;
		while let Some(at) = rest.find('\n') {
			out.extend_from_slice(rest[..at].trim_end_matches('\r').as_bytes());
			out.push(b'\r');
			rest = &rest[at + 1..];
		}
		out.extend_from_slice(rest.as_bytes());
		out
	}
}

/// Appends `text` to `out` with every paste-terminating sequence removed.
///
/// Removal can join the bytes on either side into another sequence, so
/// scanning resumes up to a sequence's length before the removal.
fn strip_paste_end(out: &mut Vec<u8>, text: &[u8]) {
	/// `ESC [ 2 0 1 ~`, the sequence that ends a bracketed paste.
	const END: &[u8] = b"\x1b[201~";
	/// The same sequence in its 8-bit CSI form.
	const END_8BIT: &[u8] = b"\x9b201~";
	let from = out.len();
	out.extend_from_slice(text);
	let mut read = from;
	while read < out.len() {
		let skipped = if out[read..].starts_with(END) {
			END.len()
		} else if out[read..].starts_with(END_8BIT) {
			END_8BIT.len()
		} else {
			read += 1;
			continue;
		};
		drop(out.drain(read..read + skipped));
		read = read.saturating_sub(skipped - 1).max(from);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Rebuilds the escape expected for a key: the `CSI` form with
	/// `number`, `mods`, event type `action` (1, 2 or 3), alternate keys and
	/// text, written from the protocol's description rather than by calling
	/// the encoder.
	fn csi(
		number: u32,
		mods: Mods,
		action: u8,
		shifted: Option<char>,
		base: Option<char>,
		text: &str,
		trailer: char,
	) -> Vec<u8> {
		use std::fmt::Write as _;
		let mut out = String::from("\x1b[");
		if number != 1 || !mods.is_empty() || shifted.is_some() || base.is_some() || !text.is_empty()
		{
			let _ = write!(out, "{number}");
		}
		if shifted.is_some() || base.is_some() {
			out.push(':');
			if let Some(c) = shifted {
				let _ = write!(out, "{}", c as u32);
			}
			if let Some(c) = base {
				let _ = write!(out, ":{}", c as u32);
			}
		}
		if !mods.is_empty() || action > 1 || !text.is_empty() {
			if action > 1 || !mods.is_empty() {
				let _ = write!(out, ";{}", u32::from(mods.bits()) + 1);
				if action > 1 {
					let _ = write!(out, ":{action}");
				}
			} else {
				out.push(';');
			}
		}
		if !text.is_empty() {
			out.push(';');
			for (i, c) in text.chars().enumerate() {
				if i > 0 {
					out.push(':');
				}
				let _ = write!(out, "{}", c as u32);
			}
		}
		out.push(trailer);
		out.into_bytes()
	}

	/// An unmodified press of `key`, from which the other cases are built.
	fn ev(key: Key) -> KeyEvent<'static> {
		KeyEvent {
			key,
			mods: Mods::EMPTY,
			action: KeyAction::Press,
			shifted_key: None,
			base_layout_key: None,
			text: "",
		}
	}

	/// [`encode_key`] with no progressive enhancement: the legacy encoding.
	fn enc(event: &KeyEvent<'_>) -> Vec<u8> {
		encode_key(event, 0, false)
	}

	/// Shift, ctrl and alt, and their combinations.
	const SHIFT: Mods = Mods::SHIFT;
	const CTRL: Mods = Mods::CTRL;
	const ALT: Mods = Mods::ALT;
	const SHIFT_CTRL: Mods = Mods::from_bits(Mods::SHIFT.bits() | Mods::CTRL.bits());
	const SHIFT_ALT: Mods = Mods::from_bits(Mods::SHIFT.bits() | Mods::ALT.bits());
	const CTRL_ALT: Mods = Mods::from_bits(Mods::CTRL.bits() | Mods::ALT.bits());

	/// The modifier combinations of the ASCII expectations, in their
	/// order: plain, shift, alt, ctrl, shift+alt, ctrl+alt.
	const ASCII_COMBOS: [Mods; 6] = [Mods::EMPTY, SHIFT, ALT, CTRL, SHIFT_ALT, CTRL_ALT];
	/// The combinations of the functional-key tests, in their order.
	const MODS_COMBOS: [Mods; 6] = [SHIFT, CTRL, ALT, CTRL_ALT, SHIFT_CTRL, SHIFT_ALT];
	/// The combinations of the control-key tests, in their order.
	const CONTROL_COMBOS: [Mods; 7] =
		[Mods::EMPTY, SHIFT, CTRL, ALT, SHIFT_CTRL, SHIFT_ALT, CTRL_ALT];

	/// `(key, shifted key, [plain, shift, alt, ctrl, shift+alt, ctrl+alt])`
	/// legacy encodings.
	const LEGACY_ASCII: &[(u8, u8, [&[u8]; 6])] = &[
		(b'`', b'~', [b"`", b"~", b"\x1b`", b"`", b"\x1b~", b"\x1b`"]),
		(b'1', b'!', [b"1", b"!", b"\x1b1", b"1", b"\x1b!", b"\x1b1"]),
		(b'2', b'@', [b"2", b"@", b"\x1b2", b"\x00", b"\x1b@", b"\x1b\x00"]),
		(b'3', b'#', [b"3", b"#", b"\x1b3", b"\x1b", b"\x1b#", b"\x1b\x1b"]),
		(b'4', b'$', [b"4", b"$", b"\x1b4", b"\x1c", b"\x1b$", b"\x1b\x1c"]),
		(b'5', b'%', [b"5", b"%", b"\x1b5", b"\x1d", b"\x1b%", b"\x1b\x1d"]),
		(b'6', b'^', [b"6", b"^", b"\x1b6", b"\x1e", b"\x1b^", b"\x1b\x1e"]),
		(b'7', b'&', [b"7", b"&", b"\x1b7", b"\x1f", b"\x1b&", b"\x1b\x1f"]),
		(b'8', b'*', [b"8", b"*", b"\x1b8", b"\x7f", b"\x1b*", b"\x1b\x7f"]),
		(b'9', b'(', [b"9", b"(", b"\x1b9", b"9", b"\x1b(", b"\x1b9"]),
		(b'0', b')', [b"0", b")", b"\x1b0", b"0", b"\x1b)", b"\x1b0"]),
		(b'-', b'_', [b"-", b"_", b"\x1b-", b"-", b"\x1b_", b"\x1b-"]),
		(b'=', b'+', [b"=", b"+", b"\x1b=", b"=", b"\x1b+", b"\x1b="]),
		(b'[', b'{', [b"[", b"{", b"\x1b[", b"\x1b", b"\x1b{", b"\x1b\x1b"]),
		(b']', b'}', [b"]", b"}", b"\x1b]", b"\x1d", b"\x1b}", b"\x1b\x1d"]),
		(b'\\', b'|', [b"\\", b"|", b"\x1b\\", b"\x1c", b"\x1b|", b"\x1b\x1c"]),
		(b';', b':', [b";", b":", b"\x1b;", b";", b"\x1b:", b"\x1b;"]),
		(b'\'', b'"', [b"'", b"\"", b"\x1b'", b"'", b"\x1b\"", b"\x1b'"]),
		(b',', b'<', [b",", b"<", b"\x1b,", b",", b"\x1b<", b"\x1b,"]),
		(b'.', b'>', [b".", b">", b"\x1b.", b".", b"\x1b>", b"\x1b."]),
		(b'/', b'?', [b"/", b"?", b"\x1b/", b"\x1f", b"\x1b?", b"\x1b\x1f"]),
		(b'a', b'A', [b"a", b"A", b"\x1ba", b"\x01", b"\x1bA", b"\x1b\x01"]),
		(b'b', b'B', [b"b", b"B", b"\x1bb", b"\x02", b"\x1bB", b"\x1b\x02"]),
		(b'c', b'C', [b"c", b"C", b"\x1bc", b"\x03", b"\x1bC", b"\x1b\x03"]),
		(b'd', b'D', [b"d", b"D", b"\x1bd", b"\x04", b"\x1bD", b"\x1b\x04"]),
		(b'e', b'E', [b"e", b"E", b"\x1be", b"\x05", b"\x1bE", b"\x1b\x05"]),
		(b'f', b'F', [b"f", b"F", b"\x1bf", b"\x06", b"\x1bF", b"\x1b\x06"]),
		(b'g', b'G', [b"g", b"G", b"\x1bg", b"\x07", b"\x1bG", b"\x1b\x07"]),
		(b'h', b'H', [b"h", b"H", b"\x1bh", b"\x08", b"\x1bH", b"\x1b\x08"]),
		(b'i', b'I', [b"i", b"I", b"\x1bi", b"\x09", b"\x1bI", b"\x1b\x09"]),
		(b'j', b'J', [b"j", b"J", b"\x1bj", b"\x0a", b"\x1bJ", b"\x1b\x0a"]),
		(b'k', b'K', [b"k", b"K", b"\x1bk", b"\x0b", b"\x1bK", b"\x1b\x0b"]),
		(b'l', b'L', [b"l", b"L", b"\x1bl", b"\x0c", b"\x1bL", b"\x1b\x0c"]),
		(b'm', b'M', [b"m", b"M", b"\x1bm", b"\x0d", b"\x1bM", b"\x1b\x0d"]),
		(b'n', b'N', [b"n", b"N", b"\x1bn", b"\x0e", b"\x1bN", b"\x1b\x0e"]),
		(b'o', b'O', [b"o", b"O", b"\x1bo", b"\x0f", b"\x1bO", b"\x1b\x0f"]),
		(b'p', b'P', [b"p", b"P", b"\x1bp", b"\x10", b"\x1bP", b"\x1b\x10"]),
		(b'q', b'Q', [b"q", b"Q", b"\x1bq", b"\x11", b"\x1bQ", b"\x1b\x11"]),
		(b'r', b'R', [b"r", b"R", b"\x1br", b"\x12", b"\x1bR", b"\x1b\x12"]),
		(b's', b'S', [b"s", b"S", b"\x1bs", b"\x13", b"\x1bS", b"\x1b\x13"]),
		(b't', b'T', [b"t", b"T", b"\x1bt", b"\x14", b"\x1bT", b"\x1b\x14"]),
		(b'u', b'U', [b"u", b"U", b"\x1bu", b"\x15", b"\x1bU", b"\x1b\x15"]),
		(b'v', b'V', [b"v", b"V", b"\x1bv", b"\x16", b"\x1bV", b"\x1b\x16"]),
		(b'w', b'W', [b"w", b"W", b"\x1bw", b"\x17", b"\x1bW", b"\x1b\x17"]),
		(b'x', b'X', [b"x", b"X", b"\x1bx", b"\x18", b"\x1bX", b"\x1b\x18"]),
		(b'y', b'Y', [b"y", b"Y", b"\x1by", b"\x19", b"\x1bY", b"\x1b\x19"]),
		(b'z', b'Z', [b"z", b"Z", b"\x1bz", b"\x1a", b"\x1bZ", b"\x1b\x1a"]),
	];

	#[test]
	fn legacy_ascii_keys() {
		for (key, shifted, expect) in LEGACY_ASCII {
			let shifted =
				KeyEvent { shifted_key: Some(*shifted as char), ..ev(Key::Char(*key as char)) };
			for (mods, want) in ASCII_COMBOS.iter().zip(expect) {
				assert_eq!(
					enc(&KeyEvent { mods: *mods, ..shifted }),
					*want,
					"{} with modifiers {mods:?}",
					*key as char
				);
			}
		}
	}

	/// `(key, number, trailer)`: function keys whose legacy form is
	/// `CSI number ; mods trailer`, with `1` and the modifier field omitted
	/// when unmodified. The keypad variant is reported identically.
	const LEGACY_CSI_KEYS: &[(Key, u32, char)] = &[
		(Key::Insert, 2, '~'),
		(Key::Delete, 3, '~'),
		(Key::PageUp, 5, '~'),
		(Key::PageDown, 6, '~'),
		(Key::Home, 1, 'H'),
		(Key::End, 1, 'F'),
		(Key::Up, 1, 'A'),
		(Key::Down, 1, 'B'),
		(Key::Right, 1, 'C'),
		(Key::Left, 1, 'D'),
		(Key::F(5), 15, '~'),
		(Key::F(6), 17, '~'),
		(Key::F(7), 18, '~'),
		(Key::F(8), 19, '~'),
		(Key::F(9), 20, '~'),
		(Key::F(10), 21, '~'),
		(Key::F(11), 23, '~'),
		(Key::F(12), 24, '~'),
		(Key::Keypad(Keypad::Insert), 2, '~'),
		(Key::Keypad(Keypad::Delete), 3, '~'),
		(Key::Keypad(Keypad::PageUp), 5, '~'),
		(Key::Keypad(Keypad::PageDown), 6, '~'),
		(Key::Keypad(Keypad::Home), 1, 'H'),
		(Key::Keypad(Keypad::End), 1, 'F'),
		(Key::Keypad(Keypad::Up), 1, 'A'),
		(Key::Keypad(Keypad::Down), 1, 'B'),
		(Key::Keypad(Keypad::Right), 1, 'C'),
		(Key::Keypad(Keypad::Left), 1, 'D'),
	];

	#[test]
	fn legacy_function_keys() {
		for (key, number, trailer) in LEGACY_CSI_KEYS {
			let base = ev(*key);
			assert_eq!(
				enc(&base),
				csi(*number, Mods::EMPTY, 1, None, None, "", *trailer),
				"plain {key:?}"
			);
			for mods in MODS_COMBOS {
				assert_eq!(
					enc(&KeyEvent { mods, ..base }),
					csi(*number, mods, 1, None, None, "", *trailer),
					"{key:?} with modifiers {mods:?}"
				);
			}
		}
	}

	/// `(key, [plain, shift, ctrl, alt, shift+ctrl, shift+alt, ctrl+alt])` of
	/// the keys whose legacy encoding is not a plain `CSI` escape.
	const LEGACY_CONTROL_KEYS: &[(Key, [&[u8]; 7])] = &[
		(Key::Enter, [b"\r", b"\r", b"\r", b"\x1b\r", b"\r", b"\x1b\r", b"\x1b\r"]),
		(Key::Keypad(Keypad::Enter), [b"\r", b"\r", b"\r", b"\x1b\r", b"\r", b"\x1b\r", b"\x1b\r"]),
		(Key::Escape, [b"\x1b", b"\x1b", b"\x1b", b"\x1b\x1b", b"\x1b", b"\x1b\x1b", b"\x1b\x1b"]),
		(Key::Backspace, [b"\x7f", b"\x7f", b"\x08", b"\x1b\x7f", b"\x08", b"\x1b\x7f", b"\x1b\x08"]),
		(Key::Tab, [b"\t", b"\x1b[Z", b"\t", b"\x1b\t", b"\x1b[Z", b"\x1b\x1b[Z", b"\x1b\t"]),
	];

	#[test]
	fn modify_other_keys_encodings() {
		let with = |key, mods| KeyEvent { mods, ..ev(key) };
		let other = |event: &KeyEvent<'_>, level| encode_other_key(event, level);
		let (shift, ctrl, alt) = (Mods::SHIFT, Mods::CTRL, Mods::ALT);
		// Level 1: chords the legacy encoding loses.
		for level in [1, 2] {
			let enter = |mods| other(&with(Key::Enter, mods), level);
			assert_eq!(enter(shift).as_deref(), Some(&b"\x1b[27;2;13~"[..]));
			assert_eq!(enter(ctrl).as_deref(), Some(&b"\x1b[27;5;13~"[..]));
			assert_eq!(other(&with(Key::Tab, ctrl), level).as_deref(), Some(&b"\x1b[27;5;9~"[..]));
			assert_eq!(
				other(&with(Key::Backspace, ctrl), level).as_deref(),
				Some(&b"\x1b[27;5;127~"[..])
			);
			assert_eq!(
				other(&with(Key::Char('1'), ctrl), level).as_deref(),
				Some(&b"\x1b[27;5;49~"[..])
			);
			let ctrl_shift_a =
				KeyEvent { shifted_key: Some('A'), ..with(Key::Char('a'), ctrl | shift) };
			assert_eq!(other(&ctrl_shift_a, level).as_deref(), Some(&b"\x1b[27;6;65~"[..]));
			// Standard encodings every level keeps.
			assert_eq!(other(&ev(Key::Enter), level), None);
			assert_eq!(other(&with(Key::Tab, shift), level), None);
			assert_eq!(other(&with(Key::Char('a'), shift), level), None);
			assert_eq!(other(&with(Key::Up, ctrl), level), None);
			assert_eq!(other(&with(Key::F(1), shift), level), None);
			let release = KeyEvent { action: KeyAction::Release, ..with(Key::Enter, shift) };
			assert_eq!(other(&release, level), None);
		}
		// Level 1 leaves the chords legacy already tells apart to it.
		assert_eq!(other(&with(Key::Char('a'), ctrl), 1), None);
		assert_eq!(other(&with(Key::Char('a'), alt), 1), None);
		assert_eq!(other(&with(Key::Enter, alt), 1), None);
		// Level 2 reports them too.
		assert_eq!(other(&with(Key::Char('a'), ctrl), 2).as_deref(), Some(&b"\x1b[27;5;97~"[..]));
		assert_eq!(other(&with(Key::Char('a'), alt), 2).as_deref(), Some(&b"\x1b[27;3;97~"[..]));
		assert_eq!(other(&with(Key::Enter, alt), 2).as_deref(), Some(&b"\x1b[27;3;13~"[..]));
		// Off, nothing changes.
		assert_eq!(other(&with(Key::Enter, shift), 0), None);
	}

	#[test]
	fn legacy_control_keys() {
		for (key, expect) in LEGACY_CONTROL_KEYS {
			let base = ev(*key);
			for (mods, want) in CONTROL_COMBOS.iter().zip(expect) {
				assert_eq!(enc(&KeyEvent { mods: *mods, ..base }), *want, "{key:?} with {mods:?}");
			}
		}
	}

	/// F1–F4 send SS3 unmodified but a `CSI` escape with any modifier; F3's
	/// code is 13 with the `~` trailer.
	const LEGACY_F_KEYS: &[(Key, &[u8], u32, char)] = &[
		(Key::F(1), b"\x1bOP", 1, 'P'),
		(Key::F(2), b"\x1bOQ", 1, 'Q'),
		(Key::F(3), b"\x1bOR", 13, '~'),
		(Key::F(4), b"\x1bOS", 1, 'S'),
	];

	#[test]
	fn legacy_f1_to_f4() {
		for (key, plain, number, trailer) in LEGACY_F_KEYS {
			let base = ev(*key);
			assert_eq!(enc(&base), *plain, "{key:?}");
			for mods in MODS_COMBOS {
				assert_eq!(
					enc(&KeyEvent { mods, ..base }),
					csi(*number, mods, 1, None, None, "", *trailer),
					"{key:?} with {mods:?}"
				);
			}
		}
	}

	#[test]
	fn legacy_character_special_cases() {
		// A shifted key whose unshifted form is not a legacy ASCII key still
		// falls back to the legacy path: `:` is `/` with shift+alt.
		assert_eq!(
			enc(&KeyEvent { shifted_key: Some('/'), mods: SHIFT_ALT, ..ev(Key::Char(':')) }),
			b"\x1b/"
		);
		// ctrl+shift on a letter has no legacy encoding.
		assert_eq!(
			enc(&KeyEvent { mods: SHIFT_CTRL | ALT, ..ev(Key::Char('i')) }),
			csi(105, SHIFT_CTRL | ALT, 1, None, None, "", 'u')
		);
		for key in "~!@#$%^&*()_+{}|:\"<>?".chars() {
			assert_eq!(
				enc(&KeyEvent { mods: Mods::ALT, ..ev(Key::Char(key)) }),
				[0x1b, key as u8],
				"alt+{key}"
			);
		}
		let space = ev(Key::Char(' '));
		assert_eq!(enc(&space), b" ");
		assert_eq!(enc(&KeyEvent { mods: CTRL, ..space }), b"\x00");
		assert_eq!(enc(&KeyEvent { mods: ALT, ..space }), b"\x1b ");
		assert_eq!(enc(&KeyEvent { mods: SHIFT, ..space }), b" ");
		assert_eq!(enc(&KeyEvent { mods: CTRL_ALT, ..space }), b"\x1b\x00");
		assert_eq!(enc(&KeyEvent { mods: SHIFT_CTRL, ..space }), b"\x00");
		assert_eq!(enc(&KeyEvent { mods: SHIFT_ALT, ..space }), b"\x1b ");
		// The lock bits cost nothing in legacy mode, where they cannot be
		// reported at all.
		assert_eq!(enc(&KeyEvent { mods: CTRL | LOCKS, ..space }), b"\x00");
		// A key with no legacy mapping at all is sent as a `CSI u` escape,
		// text or not.
		assert_eq!(enc(&KeyEvent { mods: CTRL, ..ev(Key::Char('é')) }), b"\x1b[233;5u");
		assert_eq!(enc(&ev(Key::Char('é'))), "é".as_bytes());
		assert_eq!(enc(&KeyEvent { mods: ALT, ..ev(Key::Char('é')) }), b"\x1b[233;3u");
	}

	#[test]
	fn modifier_and_lock_keys_need_all_keys() {
		let keys = [
			Key::Modifier(ModifierKey::LeftShift),
			Key::Modifier(ModifierKey::RightMeta),
			Key::Modifier(ModifierKey::IsoLevel5Shift),
			Key::CapsLock,
			Key::ScrollLock,
			Key::NumLock,
		];
		for key in keys {
			assert_eq!(enc(&ev(key)), Vec::<u8>::new(), "{key:?} with no flags");
			assert_eq!(
				encode_key(&ev(key), 0b1000, false),
				csi(key.code(), Mods::EMPTY, 1, None, None, "", 'u'),
				"{key:?} reporting all keys"
			);
		}
	}

	#[test]
	fn keys_without_a_legacy_form_use_csi_u() {
		assert_eq!(enc(&ev(Key::F(13))), b"\x1b[57376u");
		assert_eq!(enc(&ev(Key::Media(Media::Play))), b"\x1b[57428u");
		assert_eq!(enc(&ev(Key::PrintScreen)), b"\x1b[57361u");
		assert_eq!(enc(&ev(Key::Pause)), b"\x1b[57362u");
		assert_eq!(enc(&ev(Key::Menu)), b"\x1b[29~");
		assert_eq!(encode_key(&ev(Key::Menu), 0b1, false), b"\x1b[57363u");
		assert_eq!(
			encode_key(&ev(Key::Modifier(ModifierKey::LeftShift)), 0b10, false),
			Vec::<u8>::new()
		);
		assert_eq!(enc(&ev(Key::Keypad(Keypad::Begin))), b"\x1b[E");
		assert_eq!(enc(&ev(Key::Keypad(Keypad::Separator))), b"\x1b[57416u");
	}

	#[test]
	fn legacy_keypad_keys_fold_to_main_block() {
		for (key, want) in [
			(Keypad::Kp0, b"0".as_slice()),
			(Keypad::Kp7, b"7"),
			(Keypad::Decimal, b"."),
			(Keypad::Divide, b"/"),
			(Keypad::Multiply, b"*"),
			(Keypad::Subtract, b"-"),
			(Keypad::Add, b"+"),
			(Keypad::Equal, b"="),
		] {
			assert_eq!(enc(&ev(Key::Keypad(key))), want, "{key:?}");
		}
		// With ctrl the folded key goes through the ctrl mapping table: `0`
		// and `9` are unchanged there, `7` becomes 0x1f.
		assert_eq!(enc(&KeyEvent { mods: CTRL, ..ev(Key::Keypad(Keypad::Kp0)) }), b"0");
		assert_eq!(enc(&KeyEvent { mods: CTRL, ..ev(Key::Keypad(Keypad::Kp9)) }), b"9");
		assert_eq!(enc(&KeyEvent { mods: CTRL, ..ev(Key::Keypad(Keypad::Kp7)) }), b"\x1f");
		// A key the legacy encoding cannot distinguish stays as `CSI u`.
		assert_eq!(enc(&ev(Key::Keypad(Keypad::Separator))), b"\x1b[57416u");
		// Disambiguating turns the folding off.
		assert_eq!(
			encode_key(&ev(Key::Keypad(Keypad::Kp0)), 0b1, false),
			csi(57399, Mods::EMPTY, 1, None, None, "", 'u')
		);
	}

	#[test]
	fn function_key_numbers_are_clamped() {
		assert_eq!(Key::F(0).code(), Key::F(1).code());
		assert_eq!(Key::F(35).code(), 0xe036);
		assert_eq!(Key::F(99).code(), Key::F(35).code());
		assert_eq!(enc(&ev(Key::F(35))), b"\x1b[57398u");
	}

	#[test]
	fn application_cursor_mode() {
		let up = ev(Key::Up);
		assert_eq!(encode_key(&up, 0, false), b"\x1b[A");
		assert_eq!(encode_key(&up, 0, true), b"\x1bOA");
		assert_eq!(encode_key(&ev(Key::Down), 0, true), b"\x1bOB");
		assert_eq!(encode_key(&ev(Key::End), 0, true), b"\x1bOF");
		assert_eq!(encode_key(&ev(Key::Home), 0, true), b"\x1bOH");
		assert_eq!(encode_key(&ev(Key::Keypad(Keypad::Begin)), 0, true), b"\x1bOE");
		assert_eq!(encode_key(&ev(Key::Insert), 0, true), b"\x1b[2~");
		// Modifiers (and every enhancement) turn SS3 back into CSI.
		assert_eq!(encode_key(&KeyEvent { mods: Mods::CTRL, ..up }, 0, true), b"\x1b[1;5A");
		assert_eq!(encode_key(&up, 0b1, true), b"\x1b[A");
	}

	#[test]
	fn control_characters_are_not_text() {
		let a = ev(Key::Char('a'));
		// Text whose first codepoint is a control code is not sent as text.
		assert_eq!(enc(&KeyEvent { text: "\x1b", ..a }), b"a");
		assert_eq!(enc(&KeyEvent { text: "\x7f", ..a }), b"a");
		// Embedded text is a different question: it is the raw text.
		assert_eq!(encode_key(&KeyEvent { text: "\r", ..a }, 0b10000, false), b"\x1b[97;;13u");
	}

	#[test]
	fn text_only_events() {
		let none = ev(Key::None);
		assert_eq!(enc(&none), Vec::<u8>::new());
		assert_eq!(enc(&KeyEvent { text: "å", ..none }), "å".as_bytes());
		assert_eq!(enc(&KeyEvent { text: "\x1b", ..none }), Vec::<u8>::new());
		assert_eq!(enc(&KeyEvent { text: "å", action: KeyAction::Repeat, ..none }), "å".as_bytes());
		assert_eq!(
			enc(&KeyEvent { text: "å", action: KeyAction::Release, ..none }),
			Vec::<u8>::new()
		);
		assert_eq!(encode_key(&KeyEvent { text: "å", ..none }, 0b1000, false), b"\x1b[0u");
	}

	#[test]
	fn text_replaces_the_key_in_legacy_mode() {
		let a = ev(Key::Char('a'));
		assert_eq!(enc(&a), b"a");
		assert_eq!(enc(&KeyEvent { text: "a", ..a }), b"a");
		assert_eq!(enc(&KeyEvent { action: KeyAction::Repeat, ..a }), b"a");
		assert_eq!(enc(&KeyEvent { action: KeyAction::Release, ..a }), Vec::<u8>::new());
	}

	#[test]
	fn disambiguate_flag() {
		let dq = |event: &KeyEvent<'_>| encode_key(event, 0b1, false);
		assert_eq!(dq(&ev(Key::Char('a'))), b"a");
		assert_eq!(dq(&ev(Key::Escape)), csi(27, Mods::EMPTY, 1, None, None, "", 'u'));
		assert_eq!(dq(&ev(Key::Enter)), b"\r");
		assert_eq!(
			dq(&KeyEvent { mods: Mods::SHIFT, ..ev(Key::Enter) }),
			csi(13, Mods::SHIFT, 1, None, None, "", 'u')
		);
		assert_eq!(dq(&ev(Key::Tab)), b"\t");
		assert_eq!(dq(&ev(Key::Backspace)), b"\x7f");
		assert_eq!(
			dq(&KeyEvent { mods: Mods::SHIFT, ..ev(Key::Tab) }),
			csi(9, Mods::SHIFT, 1, None, None, "", 'u')
		);
		for mods in [CTRL, ALT, SHIFT_CTRL, SHIFT_ALT] {
			assert_eq!(
				dq(&KeyEvent { mods, ..ev(Key::Char('a')) }),
				csi(97, mods, 1, None, None, "", 'u'),
				"{mods:?}"
			);
		}
		assert_eq!(
			dq(&KeyEvent { mods: Mods::CTRL, ..ev(Key::Char(' ')) }),
			csi(32, Mods::CTRL, 1, None, None, "", 'u')
		);
		for (key, code) in [(Key::Keypad(Keypad::PageUp), 57421), (Key::Keypad(Keypad::Kp0), 57399)] {
			assert_eq!(dq(&ev(key)), csi(code, Mods::EMPTY, 1, None, None, "", 'u'));
			assert_eq!(
				dq(&KeyEvent { mods: Mods::CTRL, ..ev(key) }),
				csi(code, Mods::CTRL, 1, None, None, "", 'u')
			);
		}
		assert_eq!(dq(&ev(Key::Up)), b"\x1b[A");
		assert_eq!(
			dq(&KeyEvent { mods: Mods::CTRL, ..ev(Key::Up) }),
			csi(1, Mods::CTRL, 1, None, None, "", 'A')
		);
	}

	#[test]
	fn event_type_reporting() {
		let tq = |event: &KeyEvent<'_>| encode_key(event, 0b10, false);
		let a = ev(Key::Char('a'));
		assert_eq!(tq(&a), b"a");
		assert_eq!(
			tq(&KeyEvent { action: KeyAction::Repeat, ..a }),
			csi(97, Mods::EMPTY, 2, None, None, "", 'u')
		);
		assert_eq!(
			tq(&KeyEvent { action: KeyAction::Release, ..a }),
			csi(97, Mods::EMPTY, 3, None, None, "", 'u')
		);
		assert_eq!(
			tq(&KeyEvent { action: KeyAction::Release, mods: Mods::SHIFT, ..a }),
			csi(97, Mods::SHIFT, 3, None, None, "", 'u')
		);
		// Enter, Backspace and Tab stay typeable: no release event, and no
		// modifiers beyond the locks change their bytes.
		let tq_all = |event: &KeyEvent<'_>| encode_key(event, 0b11, false);
		assert_eq!(tq_all(&ev(Key::Backspace)), b"\x7f");
		assert_eq!(
			tq_all(&KeyEvent { action: KeyAction::Release, ..ev(Key::Backspace) }),
			Vec::<u8>::new()
		);
		let locks = LOCKS;
		assert_eq!(tq_all(&KeyEvent { mods: locks, ..ev(Key::Enter) }), b"\r");
		assert_eq!(
			tq_all(&KeyEvent { mods: locks, action: KeyAction::Release, ..ev(Key::Enter) }),
			Vec::<u8>::new()
		);
		// A lock held with a text key is reported; nothing else changes.
		assert_eq!(
			tq(&KeyEvent { mods: Mods::CAPS_LOCK, ..ev(Key::Char('a')) }),
			csi(97, Mods::CAPS_LOCK, 1, None, None, "", 'u')
		);
	}

	#[test]
	fn alternate_key_reporting() {
		let aq = |event: &KeyEvent<'_>| encode_key(event, 0b100, false);
		let a = ev(Key::Char('a'));
		assert_eq!(aq(&a), b"a");
		assert_eq!(aq(&KeyEvent { shifted_key: Some('A'), ..a }), b"a");
		assert_eq!(
			aq(&KeyEvent { mods: Mods::SHIFT, shifted_key: Some('A'), ..a }),
			csi(97, Mods::SHIFT, 1, Some('A'), None, "", 'u')
		);
		assert_eq!(
			aq(&KeyEvent { base_layout_key: Some('A'), ..a }),
			csi(97, Mods::EMPTY, 1, None, Some('A'), "", 'u')
		);
		assert_eq!(
			aq(&KeyEvent {
				mods: Mods::SHIFT,
				shifted_key: Some('A'),
				base_layout_key: Some('b'),
				..a
			}),
			csi(97, Mods::SHIFT, 1, Some('A'), Some('b'), "", 'u')
		);
	}

	#[test]
	fn report_all_keys() {
		let kq = |event: &KeyEvent<'_>| encode_key(event, 0b1000, false);
		let a = ev(Key::Char('a'));
		assert_eq!(kq(&a), csi(97, Mods::EMPTY, 1, None, None, "", 'u'));
		assert_eq!(
			kq(&KeyEvent { action: KeyAction::Repeat, ..a }),
			csi(97, Mods::EMPTY, 1, None, None, "", 'u')
		);
		assert_eq!(
			kq(&KeyEvent { mods: Mods::CTRL, ..a }),
			csi(97, Mods::CTRL, 1, None, None, "", 'u')
		);
		assert_eq!(kq(&ev(Key::Up)), b"\x1b[A");
		assert_eq!(kq(&ev(Key::Modifier(ModifierKey::LeftShift))), b"\x1b[57441u");
		assert_eq!(kq(&ev(Key::Enter)), b"\x1b[13u");
		assert_eq!(kq(&KeyEvent { mods: Mods::CTRL, ..ev(Key::Enter) }), b"\x1b[13;5u");
		assert_eq!(kq(&ev(Key::Tab)), b"\x1b[9u");
		assert_eq!(kq(&ev(Key::Backspace)), b"\x1b[127u");
		// Text keys no longer send their text, and releases only come through
		// with the event-type flag as well.
		assert_eq!(kq(&KeyEvent { text: "a", action: KeyAction::Release, ..a }), Vec::<u8>::new());
		assert_eq!(
			encode_key(&KeyEvent { text: "a", action: KeyAction::Release, ..a }, 0b1010, false),
			csi(97, Mods::EMPTY, 3, None, None, "", 'u')
		);
	}

	#[test]
	fn associated_text() {
		let eq = |event: &KeyEvent<'_>| encode_key(event, 0b11000, false);
		let a = ev(Key::Char('a'));
		assert_eq!(eq(&KeyEvent { text: "a", ..a }), csi(97, Mods::EMPTY, 1, None, None, "a", 'u'));
		assert_eq!(
			eq(&KeyEvent { mods: Mods::SHIFT, text: "A", ..a }),
			csi(97, Mods::SHIFT, 1, None, None, "A", 'u')
		);
		assert_eq!(
			eq(&KeyEvent { mods: Mods::SHIFT, text: "AB", ..a }),
			csi(97, Mods::SHIFT, 1, None, None, "AB", 'u')
		);
		assert_eq!(eq(&a), b"\x1b[97u");
		// A multi-byte codepoint is reported as one number, not as bytes.
		assert_eq!(eq(&KeyEvent { text: "é", ..a }), csi(97, Mods::EMPTY, 1, None, None, "é", 'u'));
	}

	#[test]
	fn oversized_associated_text_is_truncated() {
		let text = "a".repeat(200);
		let bytes = encode_key(&KeyEvent { text: &text, ..ev(Key::Char('a')) }, 0b11000, false);
		assert_eq!(bytes.len(), MAX_ESCAPE_LEN + 1);
		assert_eq!(bytes[MAX_ESCAPE_LEN], b'u');
		assert!(bytes.ends_with(b"u"));
	}

	#[test]
	fn flag_stack_set_modes() {
		let mut stack = KeyFlagStack::new();
		assert_eq!(stack.current(), 0);
		stack.set(0b1001, 1);
		assert_eq!(stack.current(), 0b1001);
		stack.set(0b0011, 2);
		assert_eq!(stack.current(), 0b1011);
		stack.set(0b0110, 3);
		assert_eq!(stack.current(), 0b1001);
		// An unknown mode leaves the flags alone.
		stack.set(0, 0);
		assert_eq!(stack.current(), 0b1001);
		// Only seven bits are kept.
		stack.set(0xff, 1);
		assert_eq!(stack.current(), 0x7f);
	}

	#[test]
	fn flag_stack_push_and_pop_restore() {
		let mut stack = KeyFlagStack::new();
		stack.push(0b0011);
		assert_eq!(stack.current(), 0b0011);
		stack.set(0b1111, 1);
		assert_eq!(stack.current(), 0b1111);
		stack.push(0b10);
		assert_eq!(stack.current(), 0b10);
		stack.pop(1);
		assert_eq!(stack.current(), 0b1111);
		for _ in 0..10 {
			stack.pop(1);
		}
		assert_eq!(stack.current(), 0);
		// Popping more than was pushed is harmless.
		stack.pop(4);
		assert_eq!(stack.current(), 0);
	}

	#[test]
	fn flag_stack_is_bounded() {
		let mut stack = KeyFlagStack::new();
		for flags in 1..=15 {
			stack.push(flags);
		}
		assert_eq!(stack.current(), 15);
		stack.pop(1);
		assert_eq!(stack.current(), 14);
		stack.pop(1);
		assert_eq!(stack.current(), 13);
		stack.pop(100);
		assert_eq!(stack.current(), 0);
	}

	#[test]
	fn flag_stack_report() {
		let mut stack = KeyFlagStack::new();
		assert_eq!(stack.report(), b"\x1b[?0u".to_vec());
		stack.set(27, 1);
		assert_eq!(stack.report(), b"\x1b[?27u".to_vec());
		stack.push(1);
		assert_eq!(stack.report(), b"\x1b[?1u".to_vec());
	}

	#[test]
	fn paste_bracketed() {
		assert_eq!(encode_paste("hi", true), b"\x1b[200~hi\x1b[201~");
		assert_eq!(encode_paste("", true), b"\x1b[200~\x1b[201~");
		// The end sequence cannot survive inside the paste, in either form.
		assert_eq!(encode_paste("a\x1b[201~b", true), b"\x1b[200~ab\x1b[201~");
		// Removing one can join the halves of another, so it repeats.
		assert_eq!(encode_paste("\x1b[\x1b[201~201~", true), b"\x1b[200~\x1b[201~");
		// Anything else is left alone, including the start sequence.
		assert_eq!(encode_paste("a\x1b[200~b", true), b"\x1b[200~a\x1b[200~b\x1b[201~");
		assert_eq!(encode_paste("a\x1bb", true), b"\x1b[200~a\x1bb\x1b[201~");
		// U+009B encodes to `0xc2 0x9b`, and that trailing byte is the bare
		// 8-bit CSI kitty also strips, leaving a lone `0xc2`.
		assert_eq!(encode_paste("a\u{9b}201~b", true), b"\x1b[200~a\xc2b\x1b[201~");
	}

	#[test]
	fn paste_strips_the_eight_bit_end_sequence() {
		let mut out = Vec::new();
		strip_paste_end(&mut out, b"a\x9b201~b");
		assert_eq!(out, b"ab");
	}

	#[test]
	fn paste_without_brackets() {
		assert_eq!(encode_paste("a\r\nb\nc", false), b"a\rb\rc");
		assert_eq!(encode_paste("a\rb", false), b"a\rb");
		assert_eq!(encode_paste("\n", false), b"\r");
		assert_eq!(encode_paste("", false), b"");
	}
}
