//! The Linux host: top-level windows on a Wayland compositor ([`wayland`])
//! or an X server ([`x11`]), driven from one event loop on the main thread.
//! The server is picked once per process ([`gpu_display`] and [`run`] agree
//! on it): `STENCIL_DISPLAY_SERVER=wayland` or `=x11` forces one; otherwise
//! Wayland when `$WAYLAND_DISPLAY` (or `$WAYLAND_SOCKET`) names a reachable
//! compositor, else X11 when `$DISPLAY` names a reachable server (with
//! libxcb installed), else the default Wayland socket. When both are offered,
//! [`select_display`] can give X11 priority after repeated Wayland failures.
//!
//! Both servers' connections go through their system libraries (libwayland,
//! libxcb), loaded at run time, so the GPU presents to them directly:
//! [`gpu_display`] hands the connection to the renderer, and each window's
//! `wl_surface` or X window backs a Vulkan or EGL swapchain. What is the
//! same on both (the app's callbacks, input translation, menus' accelerators,
//! frame scheduling) is the window core's ([`window`]); what a server does
//! for a window (configures, scales, frame pacing, decorations, moves,
//! cursors, text input, the clipboard, drag and drop) is its module's. Keys
//! go through xkbcommon on both (keymap, compose sequences), else a fallback
//! layout that keeps keys typing (see `keyboard`); web views (see
//! `web`) are pages of WPE WebKit, else WebKitGTK 4.1, loaded at run time
//! when installed, whose GLib main context runs inside the loop.
//!
//! Host services beyond the display server go through the desktop's command
//! line tools: `xdg-open`, `gio trash`, `zenity` or `kdialog` (file dialogs
//! try the portal's file chooser over the session bus first), `xdg-mime`.
//! Notifications go to the notification server, revealed files to the file
//! manager (`org.freedesktop.FileManager1`, else `xdg-open` of their
//! folder), and the appearance, reduced motion, the accent color and
//! whether a middle click pastes come from the settings portal, all over
//! one session bus connection (`desktop`). Secrets are the Secret
//! Service's, spoken to over the D-Bus session bus directly (`secrets`),
//! and so is the tray icon, a status
//! notifier item with its menu that KDE Plasma's system tray (or another
//! status notifier host) shows (`tray`).
//! What neither server nor the desktop has
//! an equivalent for (the Dock menu, badges, progress, global
//! shortcuts, sharing, accessibility through AT-SPI) is a documented no-op
//! or [`HostError::Unsupported`].

pub mod agent;
pub mod associations;
mod desktop;
mod dialog;
mod file_chooser;
mod host;
mod keyboard;
mod payload;
#[cfg(feature = "secrets")]
pub mod secrets;
mod shared;
#[cfg(feature = "spelling")]
pub mod spelling;
mod theme_cursors;
#[cfg(feature = "tray")]
mod tray;
mod wayland;
#[cfg(feature = "webview")]
pub mod web;
// Without web views: a stand-in that has none.
#[cfg(not(feature = "webview"))]
#[path = "web/off.rs"]
mod web;
mod window;
mod x11;

use std::{ffi::c_void, num::NonZeroU32, ptr::NonNull, sync::OnceLock};

pub(crate) use host::QueuedCommand;
pub use host::{Host, Proxy, Window};
pub use wayland::on_presentation_error;
pub(crate) use window::MULTI_CLICK;

use crate::{App, HostError, WindowOptions};

/// The display server the process's windows are on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
	/// A Wayland compositor.
	Wayland,
	/// An X server.
	X11,
}

/// The server picked for the process, or why none is reachable.
static KIND: OnceLock<Result<Kind, String>> = OnceLock::new();

/// Picks the process's display before the window and its GPU attach.
///
/// Consults `prefer_x11` only when both servers are offered and neither
/// forced. An unreachable preferred server still gives way to the other.
pub fn select_display(prefer_x11: impl FnOnce() -> bool) {
	KIND.get_or_init(|| pick(prefer_x11));
}

fn pick(prefer_x11: impl FnOnce() -> bool) -> Result<Kind, String> {
	let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
	let forced = std::env::var("STENCIL_DISPLAY_SERVER").ok();
	let order: &[Kind] = match forced.as_deref() {
		Some("wayland") => &[Kind::Wayland],
		Some("x11") => &[Kind::X11],
		Some(other) => {
			return Err(format!("STENCIL_DISPLAY_SERVER={other} is neither `wayland` nor `x11`"));
		},
		None if set("WAYLAND_DISPLAY") || set("WAYLAND_SOCKET") => {
			if set("DISPLAY") && prefer_x11() {
				tracing::warn!("trying X11 after Vulkan and OpenGL failed on Wayland");
				&[Kind::X11, Kind::Wayland]
			} else {
				&[Kind::Wayland, Kind::X11]
			}
		},
		None if set("DISPLAY") => &[Kind::X11, Kind::Wayland],
		None => &[Kind::Wayland],
	};
	let mut errors = Vec::new();
	for &kind in order {
		let reached = match kind {
			Kind::Wayland => wayland::connection().map(drop),
			Kind::X11 => x11::connection().map(drop),
		};
		match reached {
			Ok(()) => {
				tracing::info!(server = ?kind, "display server picked");
				return Ok(kind);
			},
			Err(err) => errors.push(err.to_string()),
		}
	}
	Err(errors.join("; "))
}

/// The display server picked for the process.
fn kind() -> Result<Kind, HostError> {
	KIND
		.get_or_init(|| pick(|| false))
		.clone()
		.map_err(HostError::Failed)
}

/// The display connection windows present through, for opening the GPU on
/// it ([`gpu_display`]).
#[derive(Clone, Copy, Debug)]
pub enum GpuDisplay {
	/// A Wayland compositor's `wl_display`.
	Wayland(NonNull<c_void>),
	/// An X server's `xcb_connection_t` and its default screen.
	Xcb {
		/// The connection.
		connection: NonNull<c_void>,
		/// The screen windows open on.
		screen:     i32,
	},
}

/// What the GPU presents a window's frames to
/// ([`Host::gpu_surface`](crate::Host::gpu_surface)).
#[derive(Clone, Debug)]
pub enum GpuSurface {
	/// A Wayland surface.
	Wayland {
		/// The connection's `wl_display`.
		display: NonNull<c_void>,
		/// The window's `wl_surface`.
		surface: NonNull<c_void>,
		/// Pins the proxy and serializes the driver's commits with the host's.
		commits: std::sync::Arc<stencil_thread::CommitGate>,
	},
	/// An X window.
	Xcb {
		/// The connection's `xcb_connection_t`.
		connection: NonNull<c_void>,
		/// The screen the window is on.
		screen:     i32,
		/// The window.
		window:     NonZeroU32,
	},
}

/// The display connection of the server [`run`] will open windows on,
/// connecting on first use from any thread (the GPU asks while the host
/// boots); it stays valid for the rest of the process.
///
/// # Errors
/// No display server is reachable (no compositor at `$WAYLAND_DISPLAY`, no
/// X server at `$DISPLAY`, libwayland-client or libxcb missing), or
/// `STENCIL_DISPLAY_SERVER` names neither.
pub fn gpu_display() -> Result<GpuDisplay, HostError> {
	match kind()? {
		Kind::Wayland => wayland::gpu_display(),
		Kind::X11 => x11::gpu_display(),
	}
}

/// See [`crate::run`].
pub fn run(options: &WindowOptions, app: Box<dyn App>) -> ! {
	tracing::info!("app launched");
	match kind() {
		Ok(Kind::Wayland) => wayland::run(options, app),
		Ok(Kind::X11) => x11::run(options, app),
		Err(err) => fail(&err.to_string()),
	}
}

/// Reports a fatal host error and exits.
fn fail(message: &str) -> ! {
	tracing::error!("{message}");
	std::process::exit(1)
}

/// Seconds on `CLOCK_MONOTONIC`, the clock of both servers' timestamps.
pub fn now() -> f64 {
	let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
	// SAFETY: `time` is writable; `CLOCK_MONOTONIC` always exists.
	unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
	time.tv_sec as f64 + time.tv_nsec as f64 / 1e9
}

/// The host time ([`now`]) of a server timestamp `ms` (`CLOCK_MONOTONIC`
/// in wrapping 32-bit milliseconds), or `None` when it is not within 10 s
/// of now (a server on another clock).
pub fn event_time(ms: u32) -> Option<f64> {
	let now = now();
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "the server's wrapping milliseconds"
	)]
	let low = (now * 1000.0) as u64 as u32;
	#[expect(clippy::cast_possible_wrap, reason = "signed distance on the wrapping clock")]
	let behind = low.wrapping_sub(ms) as i32;
	(behind.abs() <= 10_000).then(|| now - f64::from(behind) / 1000.0)
}
