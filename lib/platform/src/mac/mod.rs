//! AppKit host: windows (native traffic lights integrated into the app's
//! topbar or hidden for the app's own, or frameless, optionally
//! vibrancy-backed and floating), each with a `CAMetalLayer`-backed view, a
//! display-link frame clock and its own app,
//! native menus (per-window menu bar, context menus, Dock menu, status
//! items), an AccessKit adapter per window exposing the app's
//! accessibility tree to `VoiceOver` and other `NSAccessibility` clients,
//! and system drag and drop: each view is an `NSDraggingDestination` for
//! file URLs, URLs and plain text, and the `NSDraggingSource` of the app's
//! own drags out. Dialogs are sheets on the window (`NSOpenPanel`,
//! `NSSavePanel`, `NSAlert`); `NSWorkspace` opens files and URLs and `open -R`
//! reveals files in Finder; bundled apps post `UNUserNotificationCenter`
//! notifications; the clipboard is the general `NSPasteboard` (text, HTML,
//! image, file URLs). The Dock tile carries a badge, attention bounces and a
//! progress bar; global shortcuts are Carbon hot keys; power, lock,
//! accent-color and display changes come from `NSWorkspace` and distributed
//! notifications, and `IOKit` power assertions keep the system awake. Secure
//! Keyboard Entry (Carbon `EnableSecureEventInput`) hides keystrokes from
//! other processes while the app is active and a window asks. Sharing goes
//! through `NSSharingServicePicker` (popover and standard Share menu row); URL
//! schemes and file types register with Launch Services, through a
//! generated launcher bundle for unbundled binaries. A listen-only
//! `CGEventTap` reports key downs and scrolls anywhere (the global input
//! monitor); privacy permissions are read and asked for through
//! `AXIsProcessTrusted` and Quartz's access checks; the main app's login
//! item is `SMAppService.mainApp`.
//!
//! Input: the mouse and trackpad are [`Pointer::MOUSE`](crate::Pointer::MOUSE)
//! (trackpad clicks and two-finger scrolls, with finger and momentum
//! phases, are mouse events); tablet pens report
//! [`PointerType::Pen`](crate::PointerType::Pen) with their pressure, tilt
//! and device id (mouse events carrying tablet points, `tabletPoint:`), and
//! a pen leaving proximity is a `PointerLeave`. Trackpad gestures arrive
//! as AppKit recognizes them: pinch (`Magnify`) and rotation (`Rotate`)
//! with their phases, two-finger double tap (`SmartMagnify`), discrete
//! swipes (`Swipe`, when "swipe between pages" uses three fingers; the
//! two-finger kind is a phased horizontal `Scroll`) and Force Touch
//! pressure stages (`Pressure`, during a press). Macs have no touch
//! screens: `PointerType::Touch` and `PointerCancel` never arrive.

mod a11y;
pub mod agent;
mod app_events;
pub mod associations;
mod clipboard;
mod cursor;
mod dialog;
mod dock;
mod drag;
#[cfg(feature = "global-input")]
mod global_input;
mod host;
mod input;
mod keyboard;
#[cfg(feature = "webview-drive")]
mod keys;
mod menu;
#[cfg(feature = "notifications")]
mod notify;
pub mod permission;
#[cfg(feature = "secrets")]
pub mod secrets;
mod secure_input;
#[cfg(feature = "share")]
mod share;
mod shell;
mod shortcuts;
#[cfg(feature = "spelling")]
pub mod spelling;
mod system;
mod view;
#[cfg(feature = "webview-drive")]
mod webcall;
#[cfg(feature = "webview-drive")]
mod webcapture;
#[cfg(feature = "webview")]
pub mod webext;
#[cfg(feature = "webview-drive")]
mod webinput;
/// Without the page driver no played key event ever comes back to the app.
#[cfg(not(feature = "webview-drive"))]
mod webinput {
	use objc2_app_kit::NSEvent;

	/// Whether `event` is a key event a driver played that came back to the
	/// app: never, without the driver.
	#[inline]
	pub const fn stray(_event: &NSEvent) -> bool {
		false
	}

	/// Whether a played key event is being handed to its page right now:
	/// never, without the driver.
	#[cfg(feature = "webview")]
	#[inline]
	pub const fn playing() -> bool {
		false
	}
}
#[cfg(feature = "webview")]
mod webstore;
#[cfg(feature = "webview")]
mod webview;
mod window;
#[cfg(feature = "webview")]
pub mod wpe;

pub(crate) use host::QueuedCommand;
pub use host::{Host, Proxy, Window};
pub use keyboard::keyboard_layout;
use objc2::{ClassType as _, msg_send, rc::Retained};
use objc2_foundation::NSBundle;
pub use system::{double_click_time, hid_idle};
#[cfg(feature = "webview")]
pub use webstore::proxies as web_proxies;
pub use window::run;

use crate::dispatch::{Post, contain};

/// The process's main bundle; `None` when macOS cannot locate the
/// executable the process runs, where `NSBundle::mainBundle` panics (a
/// `tern remote` host's process hit that).
fn main_bundle() -> Option<Retained<NSBundle>> {
	// SAFETY: `+[NSBundle mainBundle]` takes no arguments and returns the
	// bundle or nil.
	unsafe { msg_send![NSBundle::class(), mainBundle] }
}

/// Resolves the main bundle while the app is where the process started.
/// macOS resolves it on first use and keeps it, and finds none once the
/// app was moved or deleted under the running process: `SecPolicyCreateSSL`
/// then returns NULL (a long-running session daemon's HTTPS fetches
/// panicked in `SecPolicy::create_ssl`) and the agents are unavailable.
pub fn pin_main_bundle() {
	if main_bundle().is_none() {
		tracing::warn!("macOS finds no main bundle for this process");
	}
}
