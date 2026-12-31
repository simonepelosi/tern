//! Win32 → Stencil input translation: physical modifiers, logical keys and
//! their `NSEvent.characters` equivalents, the physical [`Code`](crate::Code)s,
//! the clipboard key equivalents, Alt codes' keypad digits and characters,
//! wheel deltas, and the pen and touch contacts of `WM_POINTER*` messages.
//! Key bindings and the modifier conventions live in
//! [`conventions`](crate::conventions).

use std::{ffi::c_void, mem, sync::LazyLock};

use stencil_input::Held;
use windows_sys::{
	Win32::{
		Foundation::{HWND, POINT},
		Globalization::{CP_ACP, CP_OEMCP, CPINFO, GetCPInfo, MB_USEGLYPHCHARS, MultiByteToWideChar},
		System::{
			LibraryLoader::{GetModuleHandleW, GetProcAddress},
			SystemServices::MK_CONTROL,
		},
		UI::{
			Controls::{
				FEEDBACK_GESTURE_PRESSANDTAP, FEEDBACK_PEN_BARRELVISUALIZATION, FEEDBACK_PEN_DOUBLETAP,
				FEEDBACK_PEN_PRESSANDHOLD, FEEDBACK_PEN_RIGHTTAP, FEEDBACK_PEN_TAP,
				FEEDBACK_TOUCH_CONTACTVISUALIZATION, FEEDBACK_TOUCH_DOUBLETAP,
				FEEDBACK_TOUCH_PRESSANDHOLD, FEEDBACK_TOUCH_RIGHTTAP, FEEDBACK_TOUCH_TAP,
				SetWindowFeedbackSetting,
			},
			Input::{
				GetCurrentInputMessageSource, IMDT_TOUCHPAD, INPUT_MESSAGE_SOURCE,
				KeyboardAndMouse::{
					GetAsyncKeyState, GetKeyState, GetKeyboardLayout, GetKeyboardState,
					MAPVK_VSC_TO_VK_EX, MapVirtualKeyW, ToUnicodeEx, VIRTUAL_KEY, VK_APPS, VK_BACK,
					VK_CAPITAL, VK_CLEAR, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1,
					VK_F20, VK_F24, VK_HELP, VK_HOME, VK_INSERT, VK_LCONTROL, VK_LEFT, VK_LMENU,
					VK_LSHIFT, VK_LWIN, VK_MENU, VK_NEXT, VK_NUMPAD0, VK_NUMPAD9, VK_PRIOR, VK_RCONTROL,
					VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB,
					VK_UP,
				},
				Pointer::{
					GetPointerPenInfo, GetPointerTouchInfo, GetPointerType, POINTER_FLAG_INCONTACT,
					POINTER_FLAG_PRIMARY, POINTER_FLAGS, POINTER_INFO, POINTER_PEN_INFO,
					POINTER_TOUCH_INFO,
				},
			},
			WindowsAndMessaging::{
				PEN_FLAG_ERASER, PEN_FLAG_INVERTED, PEN_MASK_PRESSURE, PEN_MASK_TILT_X,
				PEN_MASK_TILT_Y, PT_PEN, PT_TOUCH, SPI_GETWHEELSCROLLCHARS, SPI_GETWHEELSCROLLLINES,
				SystemParametersInfoW, TOUCH_MASK_PRESSURE,
			},
		},
	},
	core::{BOOL, s, w},
};

use super::alt_code;
use crate::{Code, EditCommand, Key, Pointer, PointerType, Vec2, conventions, keycodes};

/// Chrome's pixels per wheel line on Windows (`kScrollbarPixelsPerLine`).
const PIXELS_PER_LINE: f64 = 100.0 / 3.0;
/// Wheel lines per notch meaning "one page" (`WHEEL_PAGESCROLL`).
const WHEEL_PAGESCROLL: u32 = u32::MAX;
/// `ToUnicodeEx` flag: leave the keyboard's dead-key state untouched
/// (Windows 10 1607 and later), so the real `TranslateMessage` still
/// composes.
const KEEP_KEYBOARD_STATE: u32 = 0x4;

/// Physical modifier keys held as of the message being processed.
pub fn held() -> Held {
	let down = |key: VIRTUAL_KEY| {
		// SAFETY: plain query of the thread's keyboard state.
		unsafe { GetKeyState(i32::from(key)) < 0 }
	};
	Held {
		shift: down(VK_SHIFT),
		ctrl:  down(VK_CONTROL),
		alt:   down(VK_MENU),
		meta:  down(VK_LWIN) || down(VK_RWIN),
	}
}

/// A key message's virtual key and flags (`wParam`, `lParam`).
#[derive(Clone, Copy, Debug)]
pub struct KeyMessage {
	/// Virtual-key code.
	pub vk:     VIRTUAL_KEY,
	/// Repeat count, scan code and flags.
	pub lparam: isize,
}

impl KeyMessage {
	/// The key of `WM_KEYDOWN`/`WM_KEYUP`/`WM_SYS*` parameters.
	pub const fn new(wparam: usize, lparam: isize) -> Self {
		Self { vk: wparam as VIRTUAL_KEY, lparam }
	}

	/// The key is on the extended block (right Ctrl/Alt, keypad Enter, …).
	const fn extended(self) -> bool {
		self.lparam & (1 << 24) != 0
	}

	/// Auto-repeat: the key was already down.
	pub const fn repeat(self) -> bool {
		self.lparam & (1 << 30) != 0
	}

	/// Hardware scan code, with the `0xE0` prefix of extended keys.
	const fn scan(self) -> u32 {
		let code = ((self.lparam >> 16) & 0xff) as u32;
		if self.extended() { code | 0xe000 } else { code }
	}

	/// The text the key types under keyboard `state` (`None`: dead key or
	/// nothing), without disturbing dead-key composition.
	fn typed(self, state: &[u8; 256]) -> Option<String> {
		let mut buffer = [0u16; 8];
		// SAFETY: `state` has the 256 entries and `buffer` the length passed;
		// layout 0 is the thread's current layout.
		let written = unsafe {
			ToUnicodeEx(
				u32::from(self.vk),
				self.scan(),
				state.as_ptr(),
				buffer.as_mut_ptr(),
				buffer.len() as i32,
				KEEP_KEYBOARD_STATE,
				GetKeyboardLayout(0),
			)
		};
		let written = usize::try_from(written).ok().filter(|&n| n > 0)?;
		Some(String::from_utf16_lossy(&buffer[..written.min(buffer.len())]))
	}

	/// Logical key, like the macOS host's: named keys, then printable keys as
	/// `charactersIgnoringModifiers` reports them (Shift applies, Ctrl, Alt
	/// and dead-key composition do not), then the key of the physical
	/// [`Code`].
	pub fn key(self, held: Held) -> Key {
		match self.vk {
			VK_RETURN => Key::Enter,
			VK_ESCAPE => Key::Escape,
			VK_TAB => Key::Tab,
			VK_BACK => Key::Backspace,
			VK_DELETE => Key::Delete,
			VK_LEFT => Key::Left,
			VK_RIGHT => Key::Right,
			VK_UP => Key::Up,
			VK_DOWN => Key::Down,
			VK_HOME => Key::Home,
			VK_END => Key::End,
			VK_PRIOR => Key::PageUp,
			VK_NEXT => Key::PageDown,
			VK_SPACE => Key::Space,
			_ => {
				let mut state = [0u8; 256];
				if held.shift {
					state[usize::from(VK_SHIFT)] = 0x80;
				}
				self
					.typed(&state)
					.and_then(|text| single_printable(&text))
					.map_or_else(|| Key::from(self.code()), Key::Char)
			},
		}
	}

	/// What the key types in the current layout with no modifier held (and
	/// no lock key on): `ToUnicodeEx` under an empty keyboard state, leaving
	/// dead-key composition alone. `None` for keys typing no character or a
	/// control character, and for dead keys (they type nothing by
	/// themselves).
	pub fn unshifted(self) -> Option<char> {
		self
			.typed(&[0; 256])
			.and_then(|text| single_printable(&text))
	}

	/// `NSEvent.characters`: the typed text (Ctrl alone does not turn
	/// letters into control characters, `AltGr` applies), the control character
	/// of Return/Tab/Delete/Escape, or the `NSFunctionKey` character of
	/// navigation and function keys; empty for modifiers and dead keys.
	pub fn characters(self, key: Key, held: Held) -> String {
		let mut state = [0u8; 256];
		// SAFETY: `state` has the 256 entries the call fills.
		unsafe { GetKeyboardState(state.as_mut_ptr()) };
		if held.ctrl && !held.alt {
			for key in [VK_CONTROL, VK_LCONTROL, VK_RCONTROL] {
				state[usize::from(key)] = 0;
			}
		}
		if let Some(text) = self
			.typed(&state)
			.filter(|text| !text.chars().any(char::is_control))
		{
			return text;
		}
		conventions::named_characters(key)
			.or_else(|| {
				(VK_F1..=VK_F24)
					.contains(&self.vk)
					.then(|| conventions::function_key_characters(u32::from(self.vk - VK_F1) + 1))
					.flatten()
			})
			.map_or_default(String::from)
	}

	/// The physical key, whatever the layout: by scan
	/// code, else (synthesized input without one) by virtual key for
	/// modifiers and function keys. Ctrl and the Windows key swap roles
	/// like the modifiers do.
	pub fn code(self) -> Code {
		match keycodes::from_scan(self.scan()) {
			Code::Unidentified => self.virtual_key(),
			code => keycodes::pc_roles(code),
		}
	}

	/// The physical modifier or function key of the virtual key, Ctrl and
	/// the Windows key in their PC roles.
	fn virtual_key(self) -> Code {
		let right = self.extended();
		match self.vk {
			VK_SHIFT => {
				// SAFETY: plain scan-code translation.
				let side = unsafe { MapVirtualKeyW(self.scan() & 0xff, MAPVK_VSC_TO_VK_EX) };
				if side == u32::from(VK_RSHIFT) {
					Code::ShiftRight
				} else {
					Code::ShiftLeft
				}
			},
			VK_LSHIFT => Code::ShiftLeft,
			VK_RSHIFT => Code::ShiftRight,
			VK_CONTROL if right => Code::MetaRight,
			VK_CONTROL | VK_LCONTROL => Code::MetaLeft,
			VK_RCONTROL => Code::MetaRight,
			VK_MENU if right => Code::AltRight,
			VK_MENU | VK_LMENU => Code::AltLeft,
			VK_RMENU => Code::AltRight,
			VK_LWIN => Code::ControlLeft,
			VK_RWIN => Code::ControlRight,
			VK_CAPITAL => Code::CapsLock,
			VK_APPS => Code::ContextMenu,
			VK_INSERT | VK_HELP => Code::Insert,
			VK_F1..=VK_F20 => {
				Code::function_key((self.vk - VK_F1) as u8 + 1).unwrap_or(Code::Unidentified)
			},
			_ => Code::Unidentified,
		}
	}

	/// The digit of a numeric-keypad key, Num Lock on (`VK_NUMPAD0`…) or off
	/// (the keypad's Insert, End, Down, … are not extended, unlike the
	/// dedicated navigation keys).
	pub fn numpad_digit(self) -> Option<u8> {
		if (VK_NUMPAD0..=VK_NUMPAD9).contains(&self.vk) {
			return Some((self.vk - VK_NUMPAD0) as u8);
		}
		if self.extended() {
			return None;
		}
		Some(match self.vk {
			VK_INSERT => 0,
			VK_END => 1,
			VK_DOWN => 2,
			VK_NEXT => 3,
			VK_LEFT => 4,
			VK_CLEAR => 5,
			VK_RIGHT => 6,
			VK_HOME => 7,
			VK_UP => 8,
			VK_PRIOR => 9,
			_ => return None,
		})
	}
}

/// The character an Alt code types: its byte in the system's OEM code page
/// (control codes as their glyphs, CP437's ☺…▼ and ⌂) or ANSI code page.
/// Like Windows, a multibyte system code page (DBCS, UTF-8) falls back to
/// CP437 or Windows-1252, which encode every byte alone.
pub fn alt_code_char(code: alt_code::Code) -> Option<char> {
	let (page, fallback, flags) = match code.page {
		alt_code::CodePage::Oem => (CP_OEMCP, 437, MB_USEGLYPHCHARS),
		alt_code::CodePage::Ansi => (CP_ACP, 1252, 0),
	};
	// SAFETY: `CPINFO` is plain data; all-zero is valid.
	let mut info: CPINFO = unsafe { mem::zeroed() };
	// SAFETY: `info` is writable.
	let single_byte = unsafe { GetCPInfo(page, &mut info) } != 0 && info.MaxCharSize == 1;
	let page = if single_byte { page } else { fallback };
	let mut wide = [0u16; 2];
	// SAFETY: one input byte; `wide` has the length passed.
	let written = unsafe {
		MultiByteToWideChar(page, flags, &code.byte, 1, wide.as_mut_ptr(), wide.len() as i32)
	};
	let written = usize::try_from(written).ok()?;
	char::decode_utf16(wide[..written.min(wide.len())].iter().copied())
		.next()?
		.ok()
}

/// The single printable character of `text`.
fn single_printable(text: &str) -> Option<char> {
	let mut chars = text.chars();
	let ch = chars.next()?;
	(chars.next().is_none() && !ch.is_control()).then_some(ch)
}

/// The clipboard key equivalents of Windows' edit controls: Ctrl+C/X/V,
/// Ctrl+Insert (copy), Shift+Insert (paste) and Shift+Delete (cut); on the
/// Mac they come from the Edit menu, on the web from clipboard events.
pub const fn clipboard_command(key: Key, held: Held) -> Option<EditCommand> {
	if held.alt || held.meta {
		return None;
	}
	match (key, held.ctrl, held.shift) {
		(Key::Char(ch), true, false) => match ch.to_ascii_lowercase() {
			'c' => Some(EditCommand::Copy),
			'x' => Some(EditCommand::Cut),
			'v' => Some(EditCommand::Paste),
			_ => None,
		},
		(Key::Other(Code::Insert), true, false) => Some(EditCommand::Copy),
		(Key::Other(Code::Insert), false, true) => Some(EditCommand::Paste),
		(Key::Delete, false, true) => Some(EditCommand::Cut),
		_ => None,
	}
}

/// Points one wheel notch scrolls: the system's lines (or characters, for
/// horizontal wheels) per notch at Chrome's pixels per line, or a whole
/// `page` when the system scrolls by pages.
pub fn wheel_step(horizontal: bool, page: f64) -> f64 {
	let (action, fallback) = if horizontal {
		(SPI_GETWHEELSCROLLCHARS, 3)
	} else {
		(SPI_GETWHEELSCROLLLINES, 3)
	};
	let mut lines: u32 = fallback;
	// SAFETY: both actions write one `u32` to the pointer.
	let read =
		unsafe { SystemParametersInfoW(action, 0, (&raw mut lines).cast::<c_void>(), 0) } != 0;
	match (read, lines) {
		(false, _) => f64::from(fallback) * PIXELS_PER_LINE,
		(true, WHEEL_PAGESCROLL) => page,
		(true, lines) => f64::from(lines) * PIXELS_PER_LINE,
	}
}

/// Signed wheel notches of a `WM_MOUSEWHEEL`/`WM_MOUSEHWHEEL` `wParam`.
pub fn wheel_notches(wparam: usize) -> f64 {
	f64::from((wparam >> 16) as u16 as i16) / 120.0
}

/// Whether the `WM_MOUSEWHEEL` being handled is a step of a touchpad pinch,
/// the one `under_way` or a new one.
pub fn is_pinch_step(wparam: usize, under_way: bool) -> bool {
	is_pinch_notch(wparam, under_way) && from_touchpad()
}

/// Whether a `WM_MOUSEWHEEL` `wParam` is what Windows makes of a pinch step:
/// exactly one notch, with Ctrl down. Two fingers scrolling while the user
/// holds Ctrl turn the wheel by other amounts. Over a window without the
/// keyboard the key can be up again by the last step: [`held`] misses it then,
/// at times the message too, so a pinch `under_way` needs none.
const fn is_pinch_notch(wparam: usize, under_way: bool) -> bool {
	(under_way || wparam as u32 & MK_CONTROL != 0)
		&& matches!((wparam >> 16) as u16 as i16, -120 | 120)
}

/// `user32!RegisterTouchpadCapableThread`, missing from `windows-sys`.
type RegisterTouchpadCapableThread = unsafe extern "system" fn(BOOL) -> BOOL;

/// `user32!RegisterTouchpadCapableThread`, where the system has it (Windows 11
/// 24H2 and later).
static REGISTER_TOUCHPAD_CAPABLE_THREAD: LazyLock<Option<RegisterTouchpadCapableThread>> =
	LazyLock::new(|| {
		// SAFETY: user32 is loaded in every windowed process; a plain export
		// lookup.
		let found = unsafe {
			let module = GetModuleHandleW(w!("user32.dll"));
			if module.is_null() {
				None
			} else {
				GetProcAddress(module, s!("RegisterTouchpadCapableThread"))
			}
		}?;
		// SAFETY: the export has `RegisterTouchpadCapableThread`'s documented
		// signature; user32 stays loaded.
		Some(unsafe {
			mem::transmute::<unsafe extern "system" fn() -> isize, RegisterTouchpadCapableThread>(
				found,
			)
		})
	});

/// Whether the mouse message being handled comes from a touchpad, which Windows
/// calls a mouse unless the thread is registered as touchpad-capable. The
/// thread is so only while this asks: otherwise all its windows, system dialogs
/// included, would get touchpad gestures as `WM_POINTER*` messages.
fn from_touchpad() -> bool {
	let mut source = INPUT_MESSAGE_SOURCE::default();
	// SAFETY: `source` is writable; registrations of this thread are counted,
	// and this one is taken back.
	unsafe {
		let registered = REGISTER_TOUCHPAD_CAPABLE_THREAD.filter(|register| register(1) != 0);
		GetCurrentInputMessageSource(&mut source);
		if let Some(register) = registered {
			register(0);
		}
	}
	source.deviceType == IMDT_TOUCHPAD
}

/// Whether a Ctrl key is down now, wherever the keyboard's messages go; `false`
/// while an elevated window has them.
pub fn ctrl_down() -> bool {
	// SAFETY: plain query of the keyboard's state.
	unsafe { GetAsyncKeyState(i32::from(VK_CONTROL)) < 0 }
}

/// Client (or screen, for wheel messages) coordinates packed in `lParam`.
pub const fn lparam_point(lparam: isize) -> (i32, i32) {
	((lparam & 0xffff) as u16 as i16 as i32, ((lparam >> 16) & 0xffff) as u16 as i16 as i32)
}

/// Largest raw pressure of a pen or touch contact (`POINTER_PEN_INFO` and
/// `POINTER_TOUCH_INFO` report `0..=1024`).
const MAX_PRESSURE: f32 = 1024.0;

/// A pen or touch pointer as a `WM_POINTER*` message reports it.
pub struct Contact {
	/// The pointer with its pressure and tilt.
	pub pointer: Pointer,
	/// `POINTER_FLAG_*` state (in range, in contact, canceled, …).
	pub flags:   POINTER_FLAGS,
	/// Position in screen px.
	pub screen:  POINT,
}

impl Contact {
	/// The pointer touches the surface (a pen in range but lifted hovers).
	pub const fn in_contact(&self) -> bool {
		self.flags & POINTER_FLAG_INCONTACT != 0
	}
}

/// Pointer id of a `WM_POINTER*` `wParam` (`GET_POINTERID_WPARAM`).
pub const fn pointer_id(wparam: usize) -> u32 {
	(wparam & 0xffff) as u32
}

/// The pen or touch contact `id` of the message being processed; `None` for
/// other pointer types (the mouse and touchpad, which keep their `WM_MOUSE*`
/// messages) or when the pointer is gone.
pub fn contact(id: u32) -> Option<Contact> {
	let mut kind = 0;
	// SAFETY: plain query of a pointer of the current message.
	if unsafe { GetPointerType(id, &mut kind) } == 0 {
		return None;
	}
	let (info, kind, pressure, tilt, eraser) = match kind {
		PT_TOUCH => {
			let mut touch = POINTER_TOUCH_INFO::default();
			// SAFETY: `touch` is a writable `POINTER_TOUCH_INFO`.
			if unsafe { GetPointerTouchInfo(id, &mut touch) } == 0 {
				return None;
			}
			let raw = (touch.touchMask & TOUCH_MASK_PRESSURE != 0).then_some(touch.pressure);
			(touch.pointerInfo, PointerType::Touch, raw, Vec2::ZERO, false)
		},
		PT_PEN => {
			let mut pen = POINTER_PEN_INFO::default();
			// SAFETY: `pen` is a writable `POINTER_PEN_INFO`.
			if unsafe { GetPointerPenInfo(id, &mut pen) } == 0 {
				return None;
			}
			let raw = (pen.penMask & PEN_MASK_PRESSURE != 0).then_some(pen.pressure);
			let tilt = pen_tilt(pen.penMask, pen.tiltX, pen.tiltY);
			(pen.pointerInfo, PointerType::Pen, raw, tilt, is_eraser(pen.penFlags))
		},
		_ => return None,
	};
	let POINTER_INFO { pointerFlags: flags, ptPixelLocation: screen, .. } = info;
	let pointer = Pointer {
		kind,
		id,
		pressure: pressure_of(pressure, flags & POINTER_FLAG_INCONTACT != 0),
		tilt,
		primary: flags & POINTER_FLAG_PRIMARY != 0,
		eraser,
		activating: false,
	};
	Some(Contact { pointer, flags, screen })
}

/// Whether a pen's `penFlags` say its eraser end is in use: pressed to the
/// screen (`PEN_FLAG_ERASER`) or hovering upside down (`PEN_FLAG_INVERTED`).
pub const fn is_eraser(flags: u32) -> bool {
	flags & (PEN_FLAG_ERASER | PEN_FLAG_INVERTED) != 0
}

/// Normalized pressure of a raw `0..=1024` reading; without one, DOM's
/// defaults: 0.5 in contact, 0 hovering.
pub fn pressure_of(raw: Option<u32>, in_contact: bool) -> f32 {
	match raw {
		Some(raw) => (raw as f32 / MAX_PRESSURE).min(1.0),
		None if in_contact => 0.5,
		None => 0.0,
	}
}

/// Pen tilt `[x, y]` in degrees from the masked `tiltX`/`tiltY` (already
/// `-90..=90`); an axis the pen doesn't report is 0.
pub fn pen_tilt(mask: u32, x: i32, y: i32) -> Vec2 {
	let axis = |bit: u32, value: i32| {
		if mask & bit == 0 {
			0.0
		} else {
			value.clamp(-90, 90) as f32
		}
	};
	Vec2::new(axis(PEN_MASK_TILT_X, x), axis(PEN_MASK_TILT_Y, y))
}

/// Turns off the system's pen and touch feedback for `hwnd`: contact
/// visualization, tap and press-and-hold indicators and the press-and-hold
/// right-click emulation, which the document's own long press replaces.
pub fn disable_touch_feedback(hwnd: HWND) {
	let off: i32 = 0;
	for feedback in [
		FEEDBACK_TOUCH_CONTACTVISUALIZATION,
		FEEDBACK_PEN_BARRELVISUALIZATION,
		FEEDBACK_PEN_TAP,
		FEEDBACK_PEN_DOUBLETAP,
		FEEDBACK_PEN_PRESSANDHOLD,
		FEEDBACK_PEN_RIGHTTAP,
		FEEDBACK_TOUCH_TAP,
		FEEDBACK_TOUCH_DOUBLETAP,
		FEEDBACK_TOUCH_PRESSANDHOLD,
		FEEDBACK_TOUCH_RIGHTTAP,
		FEEDBACK_GESTURE_PRESSANDTAP,
	] {
		// SAFETY: sets one `BOOL` feedback setting of this thread's window.
		unsafe {
			SetWindowFeedbackSetting(
				hwnd,
				feedback,
				0,
				size_of::<i32>() as u32,
				(&raw const off).cast::<c_void>(),
			);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn lparam_points_are_signed_16_bit_pairs() {
		let packed = (0xfffe_isize << 16) | 0x0010;
		assert_eq!(lparam_point(packed), (16, -2));
	}

	#[test]
	fn wheel_notches_are_signed_multiples_of_120() {
		assert_eq!(wheel_notches(120 << 16), 1.0);
		assert_eq!(wheel_notches((0xff88_usize) << 16), -1.0);
		assert_eq!(wheel_notches(60 << 16), 0.5);
	}

	#[test]
	fn a_pinch_step_is_one_notch_with_ctrl_unlike_a_scroll_under_ctrl() {
		let wheel = |delta: i16, keys: u32| (usize::from(delta as u16) << 16) | keys as usize;
		assert!(is_pinch_notch(wheel(120, MK_CONTROL), false));
		assert!(is_pinch_notch(wheel(-120, MK_CONTROL), false));
		assert!(!is_pinch_notch(wheel(120, 0), false), "a plain notch scrolls");
		assert!(is_pinch_notch(wheel(120, 0), true), "a last step whose Ctrl is up");
		for scrolled in [-692, -22, 9, 132] {
			assert!(!is_pinch_notch(wheel(scrolled, MK_CONTROL), true), "{scrolled}");
		}
	}

	#[test]
	fn pressure_normalizes_1024_steps_and_defaults_like_the_dom() {
		assert_eq!(pressure_of(Some(512), true), 0.5);
		assert_eq!(pressure_of(Some(4096), true), 1.0);
		assert_eq!(pressure_of(None, true), 0.5);
		assert_eq!(pressure_of(None, false), 0.0);
	}

	#[test]
	fn pen_tilt_reads_only_masked_axes() {
		assert_eq!(pen_tilt(PEN_MASK_TILT_X | PEN_MASK_TILT_Y, -30, 45), Vec2::new(-30.0, 45.0));
		assert_eq!(pen_tilt(PEN_MASK_TILT_Y, -30, 45), Vec2::new(0.0, 45.0));
		assert_eq!(pen_tilt(0, -30, 45), Vec2::ZERO);
	}

	#[test]
	fn either_eraser_flag_flips_the_pen() {
		const BARREL: u32 = 1;
		assert!(!is_eraser(0));
		assert!(!is_eraser(BARREL));
		assert!(is_eraser(PEN_FLAG_INVERTED));
		assert!(is_eraser(PEN_FLAG_ERASER | BARREL));
	}

	#[test]
	fn clipboard_equivalents_need_ctrl_alone() {
		let ctrl = Held { ctrl: true, ..Held::default() };
		assert_eq!(clipboard_command(Key::Char('V'), ctrl), Some(EditCommand::Paste));
		assert_eq!(clipboard_command(Key::Char('c'), Held { alt: true, ..ctrl }), None);
		assert_eq!(clipboard_command(Key::Char('x'), Held::default()), None);
		let shift = Held { shift: true, ..Held::default() };
		assert_eq!(clipboard_command(Key::Char('V'), Held { shift: true, ..ctrl }), None);
		assert_eq!(clipboard_command(Key::Other(Code::Insert), ctrl), Some(EditCommand::Copy));
		assert_eq!(clipboard_command(Key::Other(Code::Insert), shift), Some(EditCommand::Paste));
		assert_eq!(clipboard_command(Key::Delete, shift), Some(EditCommand::Cut));
		assert_eq!(clipboard_command(Key::Char('c'), shift), None, "Shift+C types a C");
	}
}
