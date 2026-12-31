//! UIKit host: one window (on the app's scene) whose root view controller
//! lays the app's `CAMetalLayer`-backed view out inside the safe area and
//! above the software keyboard, a display-link frame clock, and the app's
//! services through UIKit: the general pasteboard, action-sheet context
//! menus, alerts and document pickers, the share sheet and images shared to
//! the app through its share extension (`inbox`), notifications
//! (`UNUserNotificationCenter`) and remote ones through APNs (`push`), Live
//! Activities through the app's Swift bridge (`live`), a background task as
//! the app leaves the screen or a Live Activity's button is answered
//! (`grace`), the Keychain,
//! `UITextChecker` and `WKWebView`s over the view, and haptics through
//! UIKit's feedback
//! generators (`haptics`). There is no accessibility adapter, Dock,
//! tray, global shortcut, cursor or drag and drop out of the view. The back
//! camera streams through AVFoundation ([`crate::camera`]).
//!
//! Input: fingers and Apple Pencil are touch and pen pointers, a move per
//! coalesced touch at its own time, with Apple Pencil's predicted touches
//! ([`Host::predicted`](crate::Host::predicted)); Apple Pencil hovering
//! over the view (iPadOS 16.1+, `UIHoverGestureRecognizer`) moves its pen
//! pointer unpressed, at pressure 0 with its tilt (iPadOS 16.4+), as the
//! pointer its next contact lands as, and leaves
//! ([`Event::PointerLeave`](crate::Event::PointerLeave)) when the hover ends
//! (after the lift if it ended while touching). Apple Pencil stays a
//! pointer whatever the fingers do; a second finger turns the touch into a
//! pinch ([`Event::Magnify`](crate::Event::Magnify)) or a two-finger swipe
//! ([`Event::FingerSwipe`](crate::Event::FingerSwipe)) unless the document
//! asked for raw touches
//! ([`Host::set_raw_touches`](crate::Host::set_raw_touches)) (see
//! `gesture`). Apple Pencil double taps and squeezes arrive as
//! [`Event::Pencil`](crate::Event::Pencil) (`UIPencilInteraction`).
//! Hardware keyboards arrive as keys with their physical codes like the macOS
//! host's (see `keys`), the software keyboard and IMEs through `UITextInput`,
//! and the app can put a row of keys above the software keyboard
//! ([`Host::set_key_row`](crate::Host::set_key_row)).

mod app;
#[cfg(feature = "associations")]
pub mod associations;
#[cfg(feature = "notifications")]
mod bridge;
#[cfg(feature = "camera")]
pub(crate) mod camera;
mod capture;
#[cfg(feature = "notifications")]
mod clear;
mod clipboard;
mod dialog;
mod document;
mod gesture;
mod grace;
mod haptics;
mod host;
mod inbox;
mod keyrow;
mod keys;
#[cfg(feature = "notifications")]
mod live;
mod menu;
#[cfg(feature = "notifications")]
#[path = "../mac/notify.rs"]
mod notify;
mod photos;
#[cfg(feature = "notifications")]
mod push;
mod reasons;
#[cfg(feature = "secrets")]
#[path = "../mac/secrets.rs"]
pub mod secrets;
#[cfg(feature = "share")]
mod share;
#[cfg(feature = "share")]
mod share_end;
mod shell;
#[cfg(feature = "spelling")]
pub mod spelling;
mod system;
mod text;
mod uikit;
mod view;
#[cfg(feature = "webview")]
mod webview;

pub use app::run;
pub use host::{Host, Proxy};
pub use keyrow::RowKey;
#[cfg(feature = "notifications")]
use objc2::{ClassType as _, msg_send, rc::Retained};
#[cfg(feature = "notifications")]
use objc2_foundation::NSBundle;

#[cfg(feature = "notifications")]
fn main_bundle() -> Option<Retained<NSBundle>> {
	// SAFETY: `+[NSBundle mainBundle]` takes no arguments and returns the bundle
	// or nil.
	unsafe { msg_send![NSBundle::class(), mainBundle] }
}
