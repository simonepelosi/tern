//! The app's icon ([`AppIdentity::icon`](crate::AppIdentity::icon)) as
//! `HICON`s: the window class's (at the system DPI, for the tray icon and
//! windows before their own) and each window's title-bar, Alt+Tab and
//! taskbar icons at its DPI (`WM_SETICON`, renewed on DPI changes). Each
//! size comes from the closest encoded image at least that large among the
//! `.ico`'s entries (16, 24, 32, 48, 64 and 256 px, say) and the PNG
//! renders, which `CreateIconFromResourceEx` decodes (PNG or DIB) and
//! scales. Without an app icon the class shows the system's generic
//! application icon.

use std::{cell::Cell, ptr};

use stencil_color::Rgba8;
use windows_sys::Win32::{
	Foundation::HWND,
	Graphics::Gdi::{CreateBitmap, DeleteObject},
	UI::{
		HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
		WindowsAndMessaging::{
			CreateIconFromResourceEx, CreateIconIndirect, DestroyIcon, GetSystemMetrics, HICON,
			ICON_BIG, ICON_SMALL, ICONINFO, IDI_APPLICATION, LR_DEFAULTCOLOR, LoadIconW, SM_CXICON,
			SM_CXSMICON, SYSTEM_METRICS_INDEX, SendMessageW, WM_SETICON,
		},
	},
};

use super::menu::dib;
use crate::{AppIcon, app_identity};

/// The `dwVer` of icon resources `CreateIconFromResourceEx` reads.
const ICON_VERSION: u32 = 0x0003_0000;

/// The window class's large and small icons: the app's at the system DPI
/// (they live as long as the class, which is never unregistered), else the
/// generic application icon and none (the system shrinks the large one).
pub fn class_icons() -> (HICON, HICON) {
	// SAFETY: plain system metric queries.
	let (large, small) = unsafe { (GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CXSMICON)) };
	match (create(large), create(small)) {
		(Some(large), small) => (large, small.unwrap_or(ptr::null_mut())),
		(None, small) => {
			if let Some(small) = small {
				// SAFETY: created above, never handed out.
				unsafe { DestroyIcon(small) };
			}
			// SAFETY: a shared system icon; never destroyed.
			(unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION) }, ptr::null_mut())
		},
	}
}

/// A window's own icons at its DPI (`WM_SETICON`), owned here; without an
/// app icon the window keeps its class icons.
pub struct WindowIcons {
	/// The large icon (Alt+Tab, the taskbar button).
	large:        Cell<HICON>,
	/// The small icon (the title bar).
	small:        Cell<HICON>,
	/// Optional runtime PNG override set via `Host::set_app_icon`.
	override_png: Cell<Option<&'static [u8]>>,
}

impl WindowIcons {
	/// No icons yet.
	pub const fn new() -> Self {
		Self {
			large:        Cell::new(ptr::null_mut()),
			small:        Cell::new(ptr::null_mut()),
			override_png: Cell::new(None),
		}
	}

	/// Gives `hwnd` icons for its current DPI, destroying those they replace.
	pub fn update(&self, hwnd: HWND) {
		let custom = self.override_png.get();
		if custom.is_none() && app_identity().icon.is_none() {
			return;
		}
		// SAFETY: plain query of this window.
		let dpi = unsafe { GetDpiForWindow(hwnd) };
		set(hwnd, ICON_BIG, &self.large, SM_CXICON, dpi, custom);
		set(hwnd, ICON_SMALL, &self.small, SM_CXSMICON, dpi, custom);
	}

	/// Replaces `hwnd`'s window and taskbar icon with `png` (`None` restores
	/// the app identity's bundled icon).
	pub fn set_override(&self, hwnd: HWND, png: Option<&'static [u8]>) {
		self.override_png.set(png.filter(|bytes| !bytes.is_empty()));
		self.update(hwnd);
	}

	/// Returns `hwnd` to its class icons and destroys the window's own (the
	/// window is being destroyed).
	pub fn release(&self, hwnd: HWND) {
		for (kind, slot) in [(ICON_BIG, &self.large), (ICON_SMALL, &self.small)] {
			let icon = slot.replace(ptr::null_mut());
			if !icon.is_null() {
				// SAFETY: clears this window's icon, then destroys the one it
				// no longer shows (created by `create`, owned here).
				unsafe {
					SendMessageW(hwnd, WM_SETICON, kind as usize, 0);
					DestroyIcon(icon);
				}
			}
		}
	}
}

/// Sets `hwnd`'s `kind` icon to `custom` (or the app's bundled icon) at
/// `metric` for `dpi`, kept in `slot` (destroying the one it replaces).
fn set(
	hwnd: HWND,
	kind: u32,
	slot: &Cell<HICON>,
	metric: SYSTEM_METRICS_INDEX,
	dpi: u32,
	custom: Option<&'static [u8]>,
) {
	// SAFETY: plain system metric query.
	let side = unsafe { GetSystemMetricsForDpi(metric, dpi) };
	let icon = match custom {
		Some(bytes) => create_from_bytes(bytes, side),
		None => create(side),
	};
	let Some(icon) = icon else {
		return;
	};
	// SAFETY: sets this window's icon; the window doesn't own it.
	unsafe { SendMessageW(hwnd, WM_SETICON, kind as usize, icon as isize) };
	let old = slot.replace(icon);
	if !old.is_null() {
		// SAFETY: created by `create` and owned here; replaced above.
		unsafe { DestroyIcon(old) };
	}
}

/// The app's icon as a `side`-square `HICON` (owned by the caller), if the
/// app has one and it decodes.
fn create(side: i32) -> Option<HICON> {
	let side = side.max(1);
	let image = image_for(app_identity().icon?, side as u32)?;
	create_from_bytes(image, side)
}

/// Decodes a PNG or DIB `image` into a `side`-square `HICON`.
fn create_from_bytes(image: &[u8], side: i32) -> Option<HICON> {
	let side = side.max(1);
	// SAFETY: `image` is a whole PNG or DIB icon image of `len` bytes.
	let icon = unsafe {
		CreateIconFromResourceEx(
			image.as_ptr(),
			image.len() as u32,
			1,
			ICON_VERSION,
			side,
			side,
			LR_DEFAULTCOLOR,
		)
	};
	(!icon.is_null()).then_some(icon)
}

/// The encoded image of `icon` for `px`: the smallest of its `.ico` entries
/// and PNG renders at least `px` wide, else the largest.
fn image_for(icon: &AppIcon, px: u32) -> Option<&'static [u8]> {
	let images = || ico_images(icon.ico).chain(icon.png.iter().copied());
	images()
		.filter(|&(size, _)| size >= px)
		.min_by_key(|&(size, _)| size)
		.or_else(|| images().max_by_key(|&(size, _)| size))
		.map(|(_, image)| image)
}

/// The images of an `.ico` file with their widths (a width byte of 0 is
/// 256); a malformed directory or entry yields nothing for it.
fn ico_images(ico: &'static [u8]) -> impl Iterator<Item = (u32, &'static [u8])> {
	let count = match ico {
		[0, 0, 1, 0, low, high, ..] => usize::from(u16::from_le_bytes([*low, *high])),
		_ => 0,
	};
	(0..count).filter_map(move |index| {
		let entry = ico.get(6 + 16 * index..6 + 16 * (index + 1))?;
		let width = if entry[0] == 0 {
			256
		} else {
			u32::from(entry[0])
		};
		let len = u32::from_le_bytes(entry[8..12].try_into().ok()?) as usize;
		let offset = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
		Some((width, ico.get(offset..offset.checked_add(len)?)?))
	})
}

/// A `side`-square icon of straight-alpha `pixels` (top-down rows): the
/// alpha channel is its mask.
pub fn icon_from_pixels(side: i32, pixels: &[Rgba8]) -> Option<HICON> {
	from_pixels(side, pixels, None)
}

/// A `side`-square cursor (an `HCURSOR`) of straight-alpha `pixels`
/// (top-down rows) with its hotspot `(x, y)` px right of and below the
/// top-left: the alpha channel is its mask.
pub fn cursor_from_pixels(side: i32, pixels: &[Rgba8], hotspot: (u32, u32)) -> Option<HICON> {
	from_pixels(side, pixels, Some(hotspot))
}

/// [`icon_from_pixels`], or with a `hotspot` [`cursor_from_pixels`].
fn from_pixels(side: i32, pixels: &[Rgba8], hotspot: Option<(u32, u32)>) -> Option<HICON> {
	let color = dib(side, side, pixels)?;
	// A monochrome mask of zeros: the color bitmap's alpha decides.
	let stride = (side as usize).div_ceil(16) * 2;
	let zeros = vec![0u8; stride * side as usize];
	// SAFETY: `zeros` holds `side` word-aligned 1-bpp rows.
	let mask = unsafe { CreateBitmap(side, side, 1, 1, zeros.as_ptr().cast()) };
	let info = ICONINFO {
		fIcon:    i32::from(hotspot.is_none()),
		xHotspot: hotspot.map_or(0, |(x, _)| x),
		yHotspot: hotspot.map_or(0, |(_, y)| y),
		hbmMask:  mask,
		hbmColor: color,
	};
	// SAFETY: `info` names live bitmaps, which the icon copies; both are
	// deleted afterwards.
	let icon = unsafe {
		let icon = CreateIconIndirect(&info);
		DeleteObject(color);
		if !mask.is_null() {
			DeleteObject(mask);
		}
		icon
	};
	(!icon.is_null()).then_some(icon)
}
