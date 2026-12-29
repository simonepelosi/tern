//! The platform-independent rules of the Windows host's desktop-accessory
//! windows, tested everywhere: the window styles a [`WindowOptions`] asks
//! for, click-through as an extended-style toggle, screen points to
//! virtual-screen pixels, the low-level hook messages the global input
//! monitor reports.
//!
//! The Win32 values are spelled out so this compiles off Windows; on
//! Windows they are checked against `windows-sys` at compile time.

#[cfg(feature = "global-input")]
use crate::GlobalInput;
use crate::{Chrome, DRect, DSize, DVec2, Display, Level, WindowAnchor, WindowOptions};

/// `WS_POPUP`: no caption or border.
pub const WS_POPUP: u32 = 0x8000_0000;
/// `WS_OVERLAPPEDWINDOW`: caption, system menu, sizing border and the
/// minimize and maximize boxes.
pub const WS_OVERLAPPEDWINDOW: u32 = 0x00cf_0000;
/// `WS_EX_TOPMOST`: above every non-topmost window.
pub const WS_EX_TOPMOST: u32 = 0x0000_0008;
/// `WS_EX_TRANSPARENT`: with [`WS_EX_LAYERED`], hit testing passes the
/// window by.
pub const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
/// `WS_EX_TOOLWINDOW`: no taskbar button, no Alt+Tab entry, and outside
/// the virtual desktops (it shows on all of them).
pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
/// `WS_EX_LAYERED`: a layered window.
pub const WS_EX_LAYERED: u32 = 0x0008_0000;
/// `WS_EX_NOREDIRECTIONBITMAP`: no redirection surface; what shows is the
/// window's `DirectComposition` content.
pub const WS_EX_NOREDIRECTIONBITMAP: u32 = 0x0020_0000;
/// `WS_EX_NOACTIVATE`: clicking the window does not activate it.
pub const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
/// `WM_KEYDOWN`.
#[cfg(feature = "global-input")]
const WM_KEYDOWN: u32 = 0x0100;
/// `WM_SYSKEYDOWN` (a key down with Alt held, or F10).
#[cfg(feature = "global-input")]
const WM_SYSKEYDOWN: u32 = 0x0104;
/// `WM_MOUSEWHEEL`.
#[cfg(feature = "global-input")]
const WM_MOUSEWHEEL: u32 = 0x020a;
/// `WM_MOUSEHWHEEL`.
#[cfg(feature = "global-input")]
const WM_MOUSEHWHEEL: u32 = 0x020e;

#[cfg(windows)]
const _: () = {
	use windows_sys::Win32::UI::WindowsAndMessaging as w;
	assert!(WS_POPUP == w::WS_POPUP);
	assert!(WS_OVERLAPPEDWINDOW == w::WS_OVERLAPPEDWINDOW);
	assert!(WS_EX_TOPMOST == w::WS_EX_TOPMOST);
	assert!(WS_EX_TRANSPARENT == w::WS_EX_TRANSPARENT);
	assert!(WS_EX_TOOLWINDOW == w::WS_EX_TOOLWINDOW);
	assert!(WS_EX_LAYERED == w::WS_EX_LAYERED);
	assert!(WS_EX_NOREDIRECTIONBITMAP == w::WS_EX_NOREDIRECTIONBITMAP);
	assert!(WS_EX_NOACTIVATE == w::WS_EX_NOACTIVATE);
};

#[cfg(all(windows, feature = "global-input"))]
const _: () = {
	use windows_sys::Win32::UI::WindowsAndMessaging as w;
	assert!(WM_KEYDOWN == w::WM_KEYDOWN);
	assert!(WM_SYSKEYDOWN == w::WM_SYSKEYDOWN);
	assert!(WM_MOUSEWHEEL == w::WM_MOUSEWHEEL);
	assert!(WM_MOUSEHWHEEL == w::WM_MOUSEHWHEEL);
};

/// The styles a window is created with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Styles {
	/// `dwStyle`.
	pub style:    u32,
	/// `dwExStyle`.
	pub ex_style: u32,
}

/// The styles of a window opened with `options`:
/// - [`Chrome::Bare`] is a popup (no caption, border or DWM frame); other
///   chromes have the overlapped window's frame.
/// - A translucent window (a material, or bare chrome, and not
///   [`opaque`](WindowOptions::opaque)) has no redirection surface: its
///   composition swapchain's transparent pixels show what is behind it. An
///   opaque one keeps it, for a swapchain that presents through it.
/// - A bare or click-through window is layered from the start, so turning
///   click-through on and off only flips [`WS_EX_TRANSPARENT`].
/// - A non-activating window does not activate when clicked; it is a tool
///   window, without a taskbar button, when it is also bare (a desktop
///   accessory).
/// - A window on all spaces is a tool window, which the virtual desktops leave
///   alone (it shows on every desktop), and has no taskbar button.
/// - An accessory app's window is a tool window too: the app shows in the
///   notification area, not the taskbar.
/// - A floating or status window is topmost (Windows has one band above normal
///   windows).
pub fn styles(options: &WindowOptions) -> Styles {
	let bare = options.chrome == Chrome::Bare;
	let style = if bare { WS_POPUP } else { WS_OVERLAPPEDWINDOW };
	let mut ex_style = 0;
	if options.translucent() {
		ex_style |= WS_EX_NOREDIRECTIONBITMAP;
	}
	if bare || options.click_through {
		ex_style |= WS_EX_LAYERED;
	}
	if options.click_through {
		ex_style |= WS_EX_TRANSPARENT;
	}
	if options.non_activating {
		ex_style |= WS_EX_NOACTIVATE;
	}
	if options.all_spaces || options.accessory || (bare && options.non_activating) {
		ex_style |= WS_EX_TOOLWINDOW;
	}
	if topmost(options.level) {
		ex_style |= WS_EX_TOPMOST;
	}
	Styles { style, ex_style }
}

/// Whether windows of `level` are topmost.
pub const fn topmost(level: Level) -> bool {
	!matches!(level, Level::Normal)
}

/// Whether a window with `ex_style` lets the mouse through (layered and
/// transparent).
pub const fn is_click_through(ex_style: u32) -> bool {
	ex_style & (WS_EX_LAYERED | WS_EX_TRANSPARENT) == WS_EX_LAYERED | WS_EX_TRANSPARENT
}

/// `ex_style` with click-through `on`, or `None` when it already is so.
/// Turning it on makes the window layered as well (it stays layered
/// when turned off).
pub const fn click_through(ex_style: u32, on: bool) -> Option<u32> {
	if is_click_through(ex_style) == on {
		None
	} else if on {
		Some(ex_style | WS_EX_LAYERED | WS_EX_TRANSPARENT)
	} else {
		Some(ex_style & !WS_EX_TRANSPARENT)
	}
}

/// A screen-point rect in virtual-screen pixels (`[left, top, width,
/// height]`), at the scale of the display holding its center (else the
/// nearest display; scale 1 without displays): the inverse of how
/// [`Display`] frames and the cursor position turn pixels into points.
pub fn to_pixels(frame: DRect, displays: &[Display]) -> [i32; 4] {
	let center = frame.center();
	let distance = |rect: &DRect| {
		(rect.origin() - center)
			.max(center - rect.max())
			.max(DVec2::ZERO)
			.length()
	};
	let scale = displays
		.iter()
		.min_by(|a, b| distance(&a.frame.as_drect()).total_cmp(&distance(&b.frame.as_drect())))
		.map_or(1.0, |display| display.scale);
	[frame.x, frame.y, frame.w, frame.h].map(|value| (value * scale).round() as i32)
}

/// Resolves a saved window to its physical origin and destination scale, only
/// if enough of its title bar is still reachable.
pub fn restore_target(
	anchor: WindowAnchor,
	size: DSize,
	displays: &[Display],
) -> Option<([i32; 2], f64)> {
	let intersection = |a: DRect, b: DRect| {
		let size = (a.max().min(b.max()) - a.origin().max(b.origin())).max(DVec2::ZERO);
		size.x * size.y
	};
	match anchor {
		WindowAnchor::WindowsPixels([x, y, w, h]) => {
			let origin = DVec2::new(f64::from(x), f64::from(y));
			let saved = DRect::from_origin_size(origin, DSize::new(f64::from(w), f64::from(h)));
			// Win32 assigns a spanning window to the monitor showing most of it.
			let candidates = displays.iter().map(|display| {
				let frame = display.frame.as_drect();
				let scale = display.scale;
				let pixels = DRect::from_origin_size(frame.origin() * scale, frame.size() * scale);
				(display, intersection(pixels, saved))
			});
			let (display, area) = candidates.min_by(|a, b| b.1.total_cmp(&a.1))?;
			let size_px = size * display.scale;
			(area > 0.0
				&& displays.iter().any(|d| {
					d.shows_window_grip(
						DRect::from_origin_size(origin / d.scale, size_px / d.scale),
						display.scale / d.scale,
					)
				}))
			.then_some(([x, y], display.scale))
		},
		WindowAnchor::ScreenPoints((x, y)) => {
			let frame = DRect::from_origin_size(DVec2::new(f64::from(x), f64::from(y)), size);
			// Older saves lack the monitor's scale. Prefer the interpretation
			// that keeps the most of the window on its candidate display.
			let display = displays
				.iter()
				.filter(|d| d.shows_window_grip(frame, 1.0))
				.min_by(|a, b| {
					intersection(b.frame.as_drect(), frame)
						.total_cmp(&intersection(a.frame.as_drect(), frame))
				})?;
			let scale = display.scale;
			Some(([frame.x, frame.y].map(|v| (v * scale).round() as i32), scale))
		},
	}
}

/// A virtual-screen pixel rect (`left, top, right, bottom`) in screen
/// points at `scale`.
pub fn to_points(left: i32, top: i32, right: i32, bottom: i32, scale: f64) -> DRect {
	DRect {
		x: f64::from(left) / scale,
		y: f64::from(top) / scale,
		w: f64::from(right - left) / scale,
		h: f64::from(bottom - top) / scale,
	}
}

/// What a low-level hook saw that the global input monitor reports; the
/// key's identity stays in the hook.
#[cfg(feature = "global-input")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hooked {
	/// A key went down (auto-repeats included).
	KeyDown,
	/// The wheel turned by `delta` (multiples of 120 a notch; positive away
	/// from the user, or to the right when `horizontal`).
	Wheel {
		/// A horizontal wheel (or tilt).
		horizontal: bool,
		/// Signed wheel delta.
		delta:      i16,
	},
}

#[cfg(feature = "global-input")]
impl Hooked {
	/// The keyboard hook's message `msg`: key downs only.
	pub const fn key(msg: u32) -> Option<Self> {
		match msg {
			WM_KEYDOWN | WM_SYSKEYDOWN => Some(Self::KeyDown),
			_ => None,
		}
	}

	/// The mouse hook's message `msg` with its `mouseData` (the wheel delta
	/// in the high word): wheels only.
	pub const fn mouse(msg: u32, mouse_data: u32) -> Option<Self> {
		let delta = (mouse_data >> 16) as u16 as i16;
		match msg {
			WM_MOUSEWHEEL => Some(Self::Wheel { horizontal: false, delta }),
			WM_MOUSEHWHEEL => Some(Self::Wheel { horizontal: true, delta }),
			_ => None,
		}
	}

	/// Packed as a posted message's `wParam` and `lParam`.
	pub const fn pack(self) -> (usize, isize) {
		match self {
			Self::KeyDown => (0, 0),
			Self::Wheel { horizontal: false, delta } => (1, delta as isize),
			Self::Wheel { horizontal: true, delta } => (2, delta as isize),
		}
	}

	/// The inverse of [`pack`](Self::pack).
	pub const fn unpack(wparam: usize, lparam: isize) -> Option<Self> {
		let delta = lparam as i16;
		match wparam {
			0 => Some(Self::KeyDown),
			1 => Some(Self::Wheel { horizontal: false, delta }),
			2 => Some(Self::Wheel { horizontal: true, delta }),
			_ => None,
		}
	}

	/// As [`GlobalInput`], a wheel notch scrolling `step(horizontal)`
	/// points in the DOM's sign (as the window's own wheel events do).
	pub fn input(self, step: impl FnOnce(bool) -> f64) -> GlobalInput {
		match self {
			Self::KeyDown => GlobalInput::KeyDown,
			Self::Wheel { horizontal, delta } => {
				let points = f64::from(delta) / 120.0 * step(horizontal);
				if horizontal {
					GlobalInput::Scroll { dx: points, dy: 0.0 }
				} else {
					GlobalInput::Scroll { dx: 0.0, dy: -points }
				}
			},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{Material, Rect};

	#[test]
	fn a_pet_is_a_bare_topmost_click_through_tool_window() {
		let pet = WindowOptions {
			chrome: Chrome::Bare,
			level: Level::Status,
			non_activating: true,
			all_spaces: true,
			click_through: true,
			..WindowOptions::default()
		};
		assert_eq!(styles(&pet), Styles {
			style:    WS_POPUP,
			ex_style: WS_EX_NOREDIRECTIONBITMAP
				| WS_EX_LAYERED
				| WS_EX_TRANSPARENT
				| WS_EX_NOACTIVATE
				| WS_EX_TOOLWINDOW
				| WS_EX_TOPMOST,
		});
	}

	#[test]
	fn other_windows_keep_their_frame_and_taskbar_button() {
		assert_eq!(styles(&WindowOptions::default()), Styles {
			style:    WS_OVERLAPPEDWINDOW,
			ex_style: 0,
		});
		let material = WindowOptions { material: Some(Material::Hud), ..WindowOptions::default() };
		assert_eq!(styles(&material).ex_style, WS_EX_NOREDIRECTIONBITMAP);
		let floating =
			WindowOptions { level: Level::Floating, non_activating: true, ..WindowOptions::default() };
		assert_eq!(styles(&floating).ex_style, WS_EX_NOACTIVATE | WS_EX_TOPMOST);
		let bare = WindowOptions { chrome: Chrome::Bare, ..WindowOptions::default() };
		assert_eq!(styles(&bare), Styles {
			style:    WS_POPUP,
			ex_style: WS_EX_NOREDIRECTIONBITMAP | WS_EX_LAYERED,
		});
		let everywhere = WindowOptions { all_spaces: true, ..WindowOptions::default() };
		assert_eq!(styles(&everywhere).ex_style, WS_EX_TOOLWINDOW);
	}

	#[test]
	fn opaque_windows_keep_their_redirection_surface() {
		let material =
			WindowOptions { material: Some(Material::Hud), opaque: true, ..WindowOptions::default() };
		assert_eq!(styles(&material).ex_style, 0);
		let bare = WindowOptions { chrome: Chrome::Bare, opaque: true, ..WindowOptions::default() };
		assert_eq!(styles(&bare), Styles { style: WS_POPUP, ex_style: WS_EX_LAYERED });
	}

	#[test]
	fn an_accessory_app_window_has_no_taskbar_button() {
		let accessory = WindowOptions { accessory: true, ..WindowOptions::default() };
		assert_eq!(styles(&accessory), Styles {
			style:    WS_OVERLAPPEDWINDOW,
			ex_style: WS_EX_TOOLWINDOW,
		});
	}

	#[test]
	fn click_through_flips_only_when_it_changes() {
		let layered = WS_EX_NOREDIRECTIONBITMAP | WS_EX_LAYERED;
		assert_eq!(click_through(layered, false), None);
		assert_eq!(click_through(layered, true), Some(layered | WS_EX_TRANSPARENT));
		assert_eq!(click_through(layered | WS_EX_TRANSPARENT, true), None);
		assert_eq!(click_through(layered | WS_EX_TRANSPARENT, false), Some(layered));
		// Transparent without layered does not pass hit testing by.
		assert_eq!(click_through(WS_EX_TRANSPARENT, true), Some(WS_EX_TRANSPARENT | WS_EX_LAYERED));
		assert_eq!(click_through(WS_EX_TRANSPARENT, false), None);
	}

	#[test]
	fn points_take_the_scale_of_the_display_under_the_frame() {
		let display = |x, width, scale, primary| Display {
			frame: Rect::new(x, 0.0, width, 720.0),
			work_area: Rect::new(x, 0.0, width, 680.0),
			scale,
			primary,
		};
		// 1920 px at 1.5 on the left, 1920 px at 1 to its right.
		let displays = [display(0.0, 1280.0, 1.5, true), display(1920.0, 1920.0, 1.0, false)];
		let pet = DRect { x: 100.0, y: 50.0, w: 200.0, h: 100.0 };
		assert_eq!(to_pixels(pet, &displays), [150, 75, 300, 150]);
		let right = DRect { x: 2000.0, ..pet };
		assert_eq!(to_pixels(right, &displays), [2000, 50, 200, 100]);
		// In the gap point space leaves between them: the nearest.
		let gap = DRect { x: 1300.0, ..pet };
		assert_eq!(to_pixels(gap, &displays), [1950, 75, 300, 150]);
		assert_eq!(to_pixels(pet, &[]), [100, 50, 200, 100]);
		let back = to_points(150, 75, 450, 225, 1.5);
		assert_eq!(back, pet);
	}

	#[test]
	fn a_saved_mixed_dpi_window_reopens_on_the_150_percent_display() {
		let primary = Rect::new(0.0, 0.0, 1920.0, 1080.0);
		let secondary = Rect::new(1280.0, -182.0 / 1.5, 2560.0 / 1.5, 960.0);
		let displays =
			[Display { frame: primary, work_area: primary, scale: 1.0, primary: true }, Display {
				frame:     secondary,
				work_area: secondary,
				scale:     1.5,
				primary:   false,
			}];
		let size = DSize::new(1189.0, 760.0);
		let at = WindowAnchor::WindowsPixels([1952, 18, 1808, 1152]);
		assert_eq!(restore_target(at, size, &displays), Some(([1952, 18], 1.5)));
		assert_eq!(
			restore_target(WindowAnchor::ScreenPoints((1301, 12)), size, &displays),
			Some(([1952, 18], 1.5)),
		);
		assert_eq!(restore_target(at, size, &displays[..1]), None);
		// The same physical corner remains valid if that display's DPI changes.
		let unscaled = Rect::new(1920.0, -182.0, 2560.0, 1440.0);
		let rescaled =
			Display { frame: unscaled, work_area: unscaled, scale: 1.0, primary: false };
		assert_eq!(restore_target(at, size, &[displays[0], rescaled]), Some(([1952, 18], 1.0)));
		// Explicit pixels also keep a window whose top-left is on the primary
		// display, but whose larger share is on the secondary.
		let spanning = WindowAnchor::WindowsPixels([1700, 18, 1808, 1152]);
		assert_eq!(restore_target(spanning, size, &displays), Some(([1700, 18], 1.5)));
	}

	#[cfg(feature = "global-input")]
	#[test]
	fn hooks_report_key_downs_and_wheels_in_dom_sign() {
		assert_eq!(Hooked::key(WM_KEYDOWN), Some(Hooked::KeyDown));
		assert_eq!(Hooked::key(WM_SYSKEYDOWN), Some(Hooked::KeyDown));
		assert_eq!(Hooked::key(0x0101), None, "key ups are not reported");
		assert_eq!(Hooked::mouse(0x0200, 0), None, "moves are not reported");
		let away = Hooked::mouse(WM_MOUSEWHEEL, 120 << 16).unwrap();
		assert_eq!(away, Hooked::Wheel { horizontal: false, delta: 120 });
		let toward = Hooked::mouse(WM_MOUSEWHEEL, (-240_i16 as u16 as u32) << 16).unwrap();
		assert_eq!(toward, Hooked::Wheel { horizontal: false, delta: -240 });
		let right = Hooked::mouse(WM_MOUSEHWHEEL, 60 << 16).unwrap();
		for hooked in [Hooked::KeyDown, away, toward, right] {
			let (wparam, lparam) = hooked.pack();
			assert_eq!(Hooked::unpack(wparam, lparam), Some(hooked));
		}
		assert_eq!(Hooked::unpack(7, 0), None);
		let step = |horizontal| if horizontal { 10.0 } else { 100.0 };
		// Turning the wheel away scrolls toward the start: negative `dy`.
		assert_eq!(away.input(step), GlobalInput::Scroll { dx: 0.0, dy: -100.0 });
		assert_eq!(toward.input(step), GlobalInput::Scroll { dx: 0.0, dy: 200.0 });
		assert_eq!(right.input(step), GlobalInput::Scroll { dx: 5.0, dy: 0.0 });
		assert_eq!(Hooked::KeyDown.input(step), GlobalInput::KeyDown);
	}
}
