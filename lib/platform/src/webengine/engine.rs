//! The engines behind one interface: WPE WebKit ([`super::wpe`]: the user's
//! ABKit engine, else on Linux the system's when it is installed), else on
//! Linux WebKitGTK 4.1 (`crate::linux::web::gtk`),
//! unless ABKit loaded and failed ([`wpe::Unavailable::Kept`]). Each loads
//! once per process, on the first web view; [`Engine`] creates [`Page`]s,
//! which hand their frames to the presenter ([`Frame`]) and take input in
//! device pixels of their frames ([`Input`]). Navigation and page reports
//! are the shared [`View`](super::webkit::View)'s; page driving
//! (`super::drive`) asks the engine here for what differs between them.
//!
//! On Linux web processes run in WebKit's bubblewrap sandbox where `bwrap`
//! runs, else without it ([`settle_sandbox`]); ABKit tries `bwrap` itself
//! (its builds before the sandbox have none). Trying it waits for a child
//! process, and an engine's libraries are over 100 MB to read: seconds on a
//! busy machine or a cold disk. So a worker does both before the first page
//! loads an engine ([`ready`]).
//!
//! On macOS a page may instead be a block of an `ABHost` process
//! ([`super::agent`], `STENCIL_WEBKIT=agent`): the same [`Page`] to its
//! host, with no view in this process.
//!
//! On Linux `STENCIL_WEBKIT=wpe` or `=gtk` picks one engine (no fallback),
//! for comparing them and for systems where one misbehaves.

#[cfg(target_os = "linux")]
use std::sync::{LazyLock, Once};
use std::{
	ffi::{CStr, c_int, c_void},
	path::PathBuf,
	sync::OnceLock,
};

use stencil_input::Held;
#[cfg(target_os = "linux")]
use stencil_thread::{Qos, blocking};

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
use super::agent;
use super::{
	glib::Glib,
	webkit::{self, Report, View},
	wpe,
};
#[cfg(target_os = "linux")]
use crate::linux::web::gtk;
use crate::{
	ClipboardData, PointerButton, WebInspector, WebNav, WebPatch, WebProxy, WebStore,
	WebViewSnapshot, webdrive::fnv,
};

/// A page's frame, handed to the presenter while the engine's callback
/// runs.
pub enum Frame<'a> {
	/// Pixels in memory (copied before the call returns).
	Shm(Shm<'a>),
	/// Partial dirty-region updates into the current frame (from `ABHost`'s
	/// shared-memory arena, premultiplied RGBA8).
	Patch(WebPatch),
	/// A GPU buffer the presenter shows as is until it calls
	/// [`Page::release`] with its key (Linux only: the engine has none
	/// elsewhere).
	Dmabuf(Dmabuf),
	/// macOS's GPU buffer, shown as is until the presenter calls
	/// [`Page::release`] with its key.
	#[cfg(target_os = "macos")]
	IoSurface(IoSurface),
}

/// A GPU buffer of macOS the page was drawn into (an `IOSurface`): 32-bit
/// premultiplied BGRA, top row first. The engine draws into it again only
/// after its release.
#[cfg(target_os = "macos")]
pub struct IoSurface {
	/// Identifies the buffer while it lives (the engine reuses it).
	pub key:     usize,
	/// Width in device px.
	pub width:   u32,
	/// Height in device px.
	pub height:  u32,
	/// The `IOSurfaceRef` (the engine's; retained by whoever keeps it).
	pub surface: *mut c_void,
}

/// The pixel format of a [`Shm`] frame: 32-bit pixels, premultiplied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
	/// Premultiplied BGRA in memory (`wl_shm`'s and X11 `ZPixmap` ARGB8888).
	Argb8888,
	/// BGRX in memory, the fourth byte unused (opaque).
	Xrgb8888,
	/// Premultiplied RGBA in memory (`stencil-gfx` native order).
	Rgba8888,
}

/// Pixels in memory: rows of premultiplied ARGB or opaque RGB ([`Format`]).
pub struct Shm<'a> {
	/// Width in device px.
	pub width:  u32,
	/// Height in device px.
	pub height: u32,
	/// Bytes per row.
	pub stride: u32,
	/// Their format.
	pub format: Format,
	/// `stride * height` bytes.
	pub data:   &'a [u8],
}

impl Shm<'_> {
	/// The frame as a still: premultiplied RGBA, an opaque frame's unused
	/// byte made full alpha.
	pub fn still(&self) -> WebViewSnapshot {
		let row_bytes = self.width as usize * 4;
		if self.format == Format::Rgba8888 {
			if self.stride as usize == row_bytes && self.data.len() >= row_bytes * self.height as usize
			{
				return WebViewSnapshot {
					width:  self.width,
					height: self.height,
					rgba:   self.data[..row_bytes * self.height as usize].to_vec(),
				};
			}
			let mut rgba = Vec::with_capacity(row_bytes * self.height as usize);
			for row in self
				.data
				.chunks(self.stride as usize)
				.take(self.height as usize)
			{
				rgba.extend_from_slice(&row[..row_bytes]);
			}
			return WebViewSnapshot { width: self.width, height: self.height, rgba };
		}
		let mut rgba = Vec::with_capacity(row_bytes * self.height as usize);
		let opaque = self.format == Format::Xrgb8888;
		for row in self
			.data
			.chunks(self.stride as usize)
			.take(self.height as usize)
		{
			for px in row[..row_bytes].as_chunks::<4>().0 {
				rgba.extend_from_slice(&[px[2], px[1], px[0], if opaque { 255 } else { px[3] }]);
			}
		}
		WebViewSnapshot { width: self.width, height: self.height, rgba }
	}
}

/// A GPU buffer (`linux-dmabuf`): its planes stay valid until released.
pub struct Dmabuf {
	/// Identifies the buffer while it lives (the engine reuses it).
	pub key:    usize,
	/// Width in device px.
	pub width:  u32,
	/// Height in device px.
	pub height: u32,
	/// DRM fourcc.
	pub format: u32,
	/// Its planes.
	pub planes: Vec<Plane>,
}

/// One plane of a [`Dmabuf`].
#[derive(Clone, Copy, Debug)]
pub struct Plane {
	/// Its file descriptor (the engine's; duplicated by whoever keeps it).
	pub fd:       c_int,
	/// Offset in bytes.
	pub offset:   u32,
	/// Bytes per row.
	pub stride:   u32,
	/// DRM format modifier.
	pub modifier: u64,
}

/// Where a page's frames go; also told when a GPU buffer it was showing is
/// gone (by [`Frame::Dmabuf`]'s key).
pub struct Sink {
	/// A frame to show.
	pub frame:  Box<dyn Fn(Frame<'_>)>,
	/// The engine destroyed the GPU buffer with this key.
	pub gone:   Box<dyn Fn(usize)>,
	/// What the presenter shares with an `ABHost`'s frame thread
	/// ([`agent`]): whether frames are read for a still, and the buffers the
	/// host destroyed; the frames that thread receives come through
	/// [`frame`](Self::frame) on the main thread.
	#[cfg(target_os = "macos")]
	pub screen: std::sync::Arc<crate::mac::wpe::Screen>,
}

/// Mouse buttons held, as bits: left 1, right 2, middle 4, back 8, forward
/// 16.
pub type Buttons = u8;

/// The kind of an [`Input::Scroll`] step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelStep {
	/// A precise step of a gesture (fingers on a trackpad, or their momentum).
	Gesture,
	/// The gesture ended (fingers lifted or momentum ran out); no travel.
	/// WPE WebKit gets two, to suppress its own fling ([`second_end`]): only
	/// for a system that sends momentum itself, as macOS does.
	End,
	/// A scroll outside any gesture (a mouse wheel notch).
	Notch,
}

/// The modifiers of the second end a gesture closes with.
///
/// WPE WebKit flings a page on at a gesture's end, on top of the system's
/// momentum. A second end right behind it stops that fling and has no travel
/// left to start one. A modifier apart, the engine does not merge the two.
pub const fn second_end(held: Held) -> Held {
	Held { alt: !held.alt, ..held }
}

/// Input for a page, positions in device px of its frames.
#[derive(Clone, Debug)]
pub enum Input {
	/// The pointer moved (or entered) to `(x, y)`.
	Motion {
		/// Position.
		x:       f64,
		/// Position.
		y:       f64,
		/// Buttons held.
		buttons: Buttons,
		/// Modifiers held.
		held:    Held,
	},
	/// A button went down or up at `(x, y)`.
	Button {
		/// Position.
		x:       f64,
		/// Position.
		y:       f64,
		/// Which.
		button:  PointerButton,
		/// Down (`true`) or up.
		pressed: bool,
		/// Buttons held after this change.
		buttons: Buttons,
		/// Click count of a press (1, 2, 3, …). Zero on capture loss: the
		/// release is off the page, not at the pointer's actual position.
		clicks:  u32,
		/// Modifiers held.
		held:    Held,
	},
	/// The pointer left the page.
	Leave,
	/// Scrolling at `(x, y)` by `(dx, dy)` device px (positive: towards the
	/// bottom right, as the wheel moves the pointer's view down), as one
	/// `step` of a gesture, its end (no travel) or a notch outside any.
	Scroll {
		/// Position.
		x:    f64,
		/// Position.
		y:    f64,
		/// Horizontal travel.
		dx:   f64,
		/// Vertical travel.
		dy:   f64,
		/// Modifiers held.
		held: Held,
		/// What kind of wheel step this is.
		step: WheelStep,
	},
	/// A key went down (`repeat`: auto-repeated) or up.
	Key {
		/// Evdev code.
		code:    u32,
		/// The keysym it produces under the current modifiers and layout.
		sym:     u32,
		/// Down (`true`) or up.
		pressed: bool,
		/// The text it types, if any.
		text:    Option<String>,
		/// Modifiers held.
		held:    Held,
	},
	/// A finger touched down, moved or lifted.
	Touch {
		/// The compositor's id.
		id:    i32,
		/// What happened.
		phase: TouchPhase,
		/// Position.
		x:     f64,
		/// Position.
		y:     f64,
	},
}

/// What a finger did ([`Input::Touch`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
	/// Touched down.
	Down,
	/// Moved.
	Motion,
	/// Lifted (or the compositor canceled it).
	Up,
}

/// The display server the host is a client of: what EGL opens on (for
/// WPE WebKit's GPU buffers and reading them back) and which backend GDK
/// uses (WebKitGTK).
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug)]
pub enum Display {
	/// The connection's `wl_display`.
	Wayland(*mut c_void),
	/// The connection's `xcb_connection_t` and its screen.
	X11 {
		/// The `xcb_connection_t`.
		connection: *mut c_void,
		/// The screen windows open on.
		screen:     i32,
	},
}

/// One refresh of the display, to report to the engine: made by the engine
/// for [`Clock::run`], fired from any thread. The engine in this process
/// hears of it through its sync observer; a host process (macOS) through
/// its presentation channel, which needs no observer.
#[cfg(not(target_os = "linux"))]
#[derive(Clone, Copy, Debug)]
pub struct Tick {
	/// The engine's sync observer, as an address (it lives for the
	/// process); 0 for a host process.
	pub(super) observer: usize,
	/// What tells the engine of a refresh, given the observer.
	pub(super) sync:     unsafe extern "C" fn(*mut c_void),
}

#[cfg(not(target_os = "linux"))]
impl Tick {
	/// The display refreshed: pages waiting for it draw their next frame.
	pub fn fire(self) {
		// SAFETY: the observer lives for the process, and its class's `sync`
		// may be called from any thread; a host process's takes none.
		unsafe { (self.sync)(self.observer as *mut c_void) };
	}
}

/// The host's display as pages see it, and its refreshes, which pace their
/// animation frames and compositing (macOS and Windows; a Linux presenter
/// paces pages by its compositor's frame callbacks). Without one the engine
/// runs a 60 Hz timer of its own.
#[cfg(not(target_os = "linux"))]
#[derive(Clone, Copy, Debug)]
pub struct Clock {
	/// The display's size in points.
	pub size:  (i32, i32),
	/// Device pixels per point.
	pub scale: f64,
	/// Refreshes per second.
	pub hz:    f64,
	/// Starts firing the tick once per refresh (`Some`), or stops (`None`);
	/// called from any thread.
	pub run:   fn(Option<Tick>),
}

/// What the host offers the engines: on Linux its display server and
/// whether GPU buffers can show; elsewhere its display's clock.
#[derive(Clone, Copy, Debug)]
pub struct Caps {
	/// The display's refreshes; `None`: the engine's own timer.
	#[cfg(not(target_os = "linux"))]
	pub clock:   Option<Clock>,
	/// The display server's connection.
	#[cfg(target_os = "linux")]
	pub display: Display,
	/// The presenter takes GPU buffers: the compositor imports them
	/// (`zwp_linux_dmabuf_v1`, Wayland), or the presenter reads them back
	/// (X11).
	#[cfg(target_os = "linux")]
	pub dmabuf:  bool,
}

/// The process's web engine.
#[cfg_attr(
	target_os = "linux",
	expect(clippy::large_enum_variant, reason = "one per process, in a static")
)]
pub enum Engine {
	/// WPE WebKit.
	Wpe(wpe::Engine),
	/// WebKitGTK 4.1.
	#[cfg(target_os = "linux")]
	Gtk(gtk::Engine),
}

/// The process's engine, loaded on the first web view, or why none loads.
static ENGINE: OnceLock<Result<Engine, String>> = OnceLock::new();

/// WebKit's switch that launches web processes without its bubblewrap
/// sandbox. WPE WebKit's API always sandboxes them (WebKitGTK 4.1's where
/// asked, [`sandboxed`]), and a `bwrap` that is missing or cannot make its
/// namespaces (user namespaces restricted, a container) makes WebKit abort
/// the app on the first page, so it is set where `bwrap` does not run
/// ([`settle_sandbox`]).
#[cfg(target_os = "linux")]
const NO_SANDBOX: &str = "WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS";

/// Whether WebKit's bubblewrap sandbox runs here ([`sandbox_runs`]), tried
/// once per process.
#[cfg(target_os = "linux")]
static SANDBOX: LazyLock<bool> = LazyLock::new(sandbox_runs);

/// What the first page would otherwise wait for on the main thread
/// ([`prepare`]), done once per process.
#[cfg(target_os = "linux")]
static PREPARED: LazyLock<()> = LazyLock::new(prepare);

/// Whether a page can be made without waiting for bubblewrap's trial run or
/// for the disk the engine is on.
///
/// The first call has a worker see to both ([`prepare`]), which calls `wake`
/// when done.
#[cfg(target_os = "linux")]
pub fn ready(wake: impl FnOnce() + Send + 'static) -> bool {
	static STARTED: Once = Once::new();
	done(&PREPARED, &STARTED, wake)
}

/// Tries bubblewrap ([`sandbox_runs`]) and reads the engine
/// [`Engine::load`] will pick from the disk. [`settle_sandbox`] then has its
/// answer, and ABKit, which makes the same run on the main thread with its
/// first page whatever is known here, finds `bwrap` loaded from disk.
#[cfg(target_os = "linux")]
fn prepare() {
	if sandboxed() {
		LazyLock::force(&SANDBOX);
	}
	let started = std::time::Instant::now();
	let choice = std::env::var("STENCIL_WEBKIT").unwrap_or_default();
	let found = match choice.as_str() {
		// The host process loads the engine, not this one.
		"agent" if wpe::host().is_some() => return,
		"wpe" => wpe::preload(),
		"gtk" => gtk::preload(),
		_ => wpe::preload() || gtk::preload(),
	};
	tracing::debug!(found, elapsed = ?started.elapsed(), "web engine read from disk");
}

/// Whether `work` is done. The first call (`started`) runs it on a thread of
/// its own, which calls `wake` once it is done; only when the OS refuses that
/// thread does the caller wait for it.
#[cfg(target_os = "linux")]
fn done<T: Send + Sync>(
	work: &'static LazyLock<T>,
	started: &Once,
	wake: impl FnOnce() + Send + 'static,
) -> bool {
	started.call_once(|| {
		let run = move || {
			LazyLock::force(work);
			wake();
		};
		if let Err(error) = blocking::run_long("web-engine", Qos::User, run) {
			tracing::warn!(%error, "no thread to prepare the web engine on");
			LazyLock::force(work);
		}
	});
	LazyLock::get(work).is_some()
}

/// Turns WebKit's bubblewrap sandbox off ([`NO_SANDBOX`]) where it cannot
/// run ([`sandbox_runs`]), once, before the system's WPE WebKit or
/// WebKitGTK starts (ABKit decides by its own trial). A value the user set
/// stays.
#[cfg(target_os = "linux")]
pub fn settle_sandbox() {
	static SETTLED: Once = Once::new();
	SETTLED.call_once(|| {
		if std::env::var_os(NO_SANDBOX).is_none() && !*SANDBOX {
			tracing::warn!("bubblewrap cannot run here; web pages run without WebKit's sandbox");
			// SAFETY: once, on the main thread (which loads the engine),
			// before a sandboxing engine starts; the app's threads read the
			// environment through `std::env`, which this write locks out.
			unsafe { std::env::set_var(NO_SANDBOX, "1") };
		}
	});
}

/// Makes WebKit's GStreamer player skip its GL video sink, whose frames show
/// solid green on NVIDIA's driver (tern-sdk#242); the plain sink plays
/// them right.
#[cfg(target_os = "linux")]
const NO_GL_SINK: &str = "WEBKIT_GST_DISABLE_GL_SINK";

/// Sets [`NO_GL_SINK`] under NVIDIA's proprietary driver, once, before an
/// engine starts its web processes (they inherit it). A value the user set
/// stays.
#[cfg(target_os = "linux")]
fn settle_video_sink() {
	static SETTLED: Once = Once::new();
	SETTLED.call_once(|| {
		if std::env::var_os(NO_GL_SINK).is_none()
			&& std::path::Path::new("/proc/driver/nvidia/version").exists()
		{
			// SAFETY: once, on the main thread (which loads the engine),
			// before any engine starts; the app's threads read the
			// environment through `std::env`, which this write locks out.
			unsafe { std::env::set_var(NO_GL_SINK, "1") };
		}
	});
}

/// Whether web processes run in WebKit's bubblewrap sandbox: [`NO_SANDBOX`]
/// is unset (or `0`), as [`settle_sandbox`] leaves it where `bwrap` runs.
#[cfg(target_os = "linux")]
pub fn sandboxed() -> bool {
	std::env::var_os(NO_SANDBOX).is_none_or(|value| value == "0")
}

/// Whether WebKit's bubblewrap sandbox can start web processes here:
/// `bwrap` makes its namespaces (tried as WebKit tries it in a container)
/// and, with a session bus, `xdg-dbus-proxy` is there to filter it, else
/// WebKit aborts the app on the first page. Under Flatpak, Snap or a
/// Podman container WebKit decides by itself.
#[cfg(target_os = "linux")]
fn sandbox_runs() -> bool {
	use std::{
		path::Path,
		process::{Command, Stdio},
	};

	let set = |name: &str| std::env::var_os(name);
	let snap = ["SNAP", "SNAP_NAME", "SNAP_REVISION"]
		.into_iter()
		.all(|name| set(name).is_some());
	if snap || Path::new("/.flatpak-info").exists() || Path::new("/run/.containerenv").exists() {
		return true;
	}
	let _span = tracing::debug_span!("web_sandbox_probe").entered();
	let started = std::time::Instant::now();
	let ran = Command::new("bwrap")
		.args(["--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev", "--unshare-all", "true"])
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.status();
	let proxy = set("DBUS_SESSION_BUS_ADDRESS").is_none()
		|| set("PATH").is_some_and(|path| {
			std::env::split_paths(&path).any(|dir| dir.join("xdg-dbus-proxy").is_file())
		});
	tracing::debug!(status = ?ran, proxy, elapsed = ?started.elapsed(), "sandbox probe finished");
	ran.is_ok_and(|status| status.success()) && proxy
}

// SAFETY: the engines (their function tables, GLib's acquired context) are
// only ever used on the main thread, which runs the host; the `static` only
// gives them the process's lifetime, as the libraries have.
#[expect(clippy::non_send_fields_in_send_ty, reason = "used on the main thread only, as above")]
unsafe impl Send for Engine {}
// SAFETY: as above.
unsafe impl Sync for Engine {}

impl Engine {
	/// The process's engine, loaded on first use (main thread), or why none
	/// loads.
	pub fn get(caps: Caps) -> Result<&'static Self, String> {
		ENGINE
			.get_or_init(|| {
				let loaded = Self::load(caps);
				match &loaded {
					Ok(engine) => tracing::debug!(engine = engine.name(), "web engine loaded"),
					Err(e) => tracing::error!(error = %e, "no web engine is available"),
				}
				loaded
			})
			.as_ref()
			.map_err(Clone::clone)
	}

	/// The engine's short name, for logs.
	const fn name(&self) -> &'static str {
		match self {
			Self::Wpe(_) => "wpe",
			#[cfg(target_os = "linux")]
			Self::Gtk(_) => "gtk",
		}
	}

	/// Loads WPE WebKit: the build shipped with the app.
	#[cfg(not(target_os = "linux"))]
	fn load(caps: Caps) -> Result<Self, String> {
		wpe::Engine::load(caps)
			.map(Self::Wpe)
			.map_err(|e| e.to_string())
	}

	/// Loads the engine `STENCIL_WEBKIT` names, else WPE WebKit, else
	/// WebKitGTK when no ABKit engine stayed loaded.
	#[cfg(target_os = "linux")]
	fn load(caps: Caps) -> Result<Self, String> {
		settle_video_sink();
		let choice = std::env::var("STENCIL_WEBKIT").unwrap_or_default();
		let wpe = || wpe::Engine::load(caps).map(Self::Wpe);
		let gtk = || {
			settle_sandbox();
			gtk::Engine::load(caps.display).map(Self::Gtk)
		};
		let engine = match choice.as_str() {
			"wpe" => wpe().map_err(|e| format!("WPE WebKit is unavailable ({e})")),
			"gtk" => gtk().map_err(|e| format!("WebKitGTK is unavailable ({e})")),
			_ => wpe().or_else(|unavailable| match unavailable {
				wpe::Unavailable::Kept(why) => Err(format!(
					"The installed ABKit engine cannot show web pages ({why}); STENCIL_WEBKIT=gtk uses \
					 WebKitGTK 4.1 instead"
				)),
				wpe::Unavailable::Missing(wpe) => {
					tracing::warn!(error = %wpe, "WPE WebKit is unavailable, trying WebKitGTK");
					gtk().map_err(|gtk| {
						format!(
							"Web pages need WPE WebKit or WebKitGTK 4.1: install wpewebkit 2.54 or \
							 later, or an older wpewebkit with wpebackend-fdo (Debian, Ubuntu: \
							 libwpewebkit-2.0-1 libwpebackend-fdo-1.0-1), or webkit2gtk-4.1 (Debian, \
							 Ubuntu: libwebkit2gtk-4.1-0; Nix: webkitgtk_4_1) [WPE: {wpe}; GTK: {gtk}]"
						)
					})
				},
			}),
		}?;
		Ok(engine)
	}

	/// The engine loaded by an earlier [`get`](Self::get), if any.
	pub fn loaded() -> Option<&'static Self> {
		ENGINE.get().and_then(|engine| engine.as_ref().ok())
	}

	/// GLib, which the host's loop drives.
	pub const fn glib(&'static self) -> &'static Glib {
		match self {
			Self::Wpe(engine) => engine.glib(),
			#[cfg(target_os = "linux")]
			Self::Gtk(engine) => engine.glib(),
		}
	}

	/// The `WebKitWebView` functions both engines export.
	pub const fn webkit(&'static self) -> &'static webkit::Api {
		match self {
			Self::Wpe(engine) => engine.webkit(),
			#[cfg(target_os = "linux")]
			Self::Gtk(engine) => engine.webkit(),
		}
	}

	/// Registers script message handler `name` on user content `manager`,
	/// in the page's world (`None`) or the named one.
	pub fn register_handler(&self, manager: *mut c_void, name: &CStr, world: Option<&CStr>) {
		match self {
			Self::Wpe(engine) => engine.register_handler(manager, name, world),
			#[cfg(target_os = "linux")]
			Self::Gtk(engine) => engine.register_handler(manager, name, world),
		}
	}

	/// Removes what [`register_handler`](Self::register_handler) added.
	pub fn unregister_handler(&self, manager: *mut c_void, name: &CStr, world: Option<&CStr>) {
		match self {
			Self::Wpe(engine) => engine.unregister_handler(manager, name, world),
			#[cfg(target_os = "linux")]
			Self::Gtk(engine) => engine.unregister_handler(manager, name, world),
		}
	}

	/// The `JSCValue` of a `script-message-received` argument.
	#[cfg_attr(
		not(target_os = "linux"),
		expect(clippy::missing_const_for_fn, reason = "WebKitGTK's unwraps it at run time")
	)]
	pub fn message_value(&self, argument: *mut c_void) -> *mut c_void {
		match self {
			Self::Wpe(_) => argument,
			#[cfg(target_os = "linux")]
			Self::Gtk(engine) => engine.message_value(argument),
		}
	}

	/// The cookie manager of web view `view`'s website data.
	pub fn cookie_manager(&self, view: *mut c_void) -> *mut c_void {
		match self {
			Self::Wpe(engine) => engine.cookie_manager(view),
			#[cfg(target_os = "linux")]
			Self::Gtk(engine) => engine.cookie_manager(view),
		}
	}

	/// What emits `download-started` for web view `view` (its network
	/// session or web context, shared by the views of its store; a private
	/// page's is its own).
	pub fn downloads_source(&self, view: *mut c_void) -> *mut c_void {
		match self {
			Self::Wpe(engine) => engine.network_session(view),
			#[cfg(target_os = "linux")]
			Self::Gtk(engine) => engine.web_context(view),
		}
	}

	/// Accepts TLS `certificate` for `host` in web view `view`'s session.
	pub fn allow_certificate(&self, view: *mut c_void, certificate: *mut c_void, host: &CStr) {
		match self {
			Self::Wpe(engine) => engine.allow_certificate(view, certificate, host),
			#[cfg(target_os = "linux")]
			Self::Gtk(engine) => engine.allow_certificate(view, certificate, host),
		}
	}

	/// Makes pages see a dark (`Some(true)`) or light appearance, or the
	/// system's (`None`).
	///
	/// # Errors
	/// WPE WebKit has no appearance to set.
	#[cfg_attr(
		not(target_os = "linux"),
		expect(unused_variables, reason = "only WebKitGTK has an appearance to set")
	)]
	pub fn set_dark(&self, dark: Option<bool>) -> Result<(), String> {
		match self {
			Self::Wpe(_) => Err(String::from(
				"appearance: WPE WebKit has no appearance setting (WebKitGTK has: STENCIL_WEBKIT=gtk)",
			)),
			#[cfg(target_os = "linux")]
			Self::Gtk(engine) => {
				engine.set_dark(dark);
				Ok(())
			},
		}
	}

	/// Puts `text` (and `html`) on the engine's own clipboard, which its
	/// `Paste` command reads.
	pub fn stage_paste(&self, text: &str, html: Option<&str>) {
		match self {
			Self::Wpe(engine) => engine.stage_paste(text, html),
			#[cfg(target_os = "linux")]
			Self::Gtk(engine) => engine.stage_paste(text),
		}
	}

	/// Installs the host callback receiving local WPE Platform clipboard writes
	/// (no-op on backends that do not bridge writes directly).
	pub fn set_clipboard_write(&self, write: impl Fn(&ClipboardData) + 'static) {
		match self {
			Self::Wpe(engine) => engine.set_clipboard_write(write),
			#[cfg(target_os = "linux")]
			Self::Gtk(_) => {
				let _ = write;
			},
		}
	}

	/// Whether local clipboard writes are bridged directly to the host
	/// clipboard.
	pub fn bridges_clipboard_writes(&self) -> bool {
		match self {
			Self::Wpe(engine) => engine.bridges_clipboard_writes(),
			#[cfg(target_os = "linux")]
			Self::Gtk(_) => false,
		}
	}

	/// A page keeping its data in `store` and loading through `proxy` when
	/// given, reporting through `report` and handing frames to `sink`.
	pub fn page(
		&'static self,
		store: WebStore<'_>,
		proxy: Option<WebProxy<'_>>,
		report: Report,
		sink: Sink,
	) -> Result<Page, String> {
		match self {
			Self::Wpe(engine) => engine.page(store, proxy, report, sink).map(Page::Wpe),
			#[cfg(target_os = "linux")]
			Self::Gtk(engine) => engine.page(store, proxy, report, sink).map(Page::Gtk),
		}
	}

	/// Readies the persistent store kept in `dir` ([`store_dir`]) for a page
	/// about to load `url`: WPE WebKit connects to its server where it can,
	/// else looks its host up; WebKitGTK looks its host up.
	pub fn warm(&'static self, dir: &str, url: &str) {
		match self {
			Self::Wpe(engine) => engine.warm(dir, url),
			#[cfg(target_os = "linux")]
			Self::Gtk(engine) => engine.warm(dir, url),
		}
	}

	/// Erases every cookie, storage and cache entry of the persistent store
	/// kept in `dir` ([`store_dir`]), then runs `then`.
	pub fn clear(&'static self, dir: &str, then: impl FnOnce() + 'static) {
		match self {
			Self::Wpe(engine) => engine.clear(dir, then),
			#[cfg(target_os = "linux")]
			Self::Gtk(engine) => engine.clear(dir, then),
		}
	}
}

/// The directory (under `WebKit` in the app's state and cache directories)
/// `store` keeps its data in; `None` for a private store, kept in memory.
/// The default store's is `default`; a named store's is its name when that
/// has only letters, digits, `-` and `_` (and is not `default`), else the
/// name with every other character as `_`, a `.` and a hash of the name, so
/// distinct stores never share one.
pub fn store_dir(store: WebStore<'_>) -> Option<String> {
	let name = match store {
		WebStore::Default => return Some(String::from("default")),
		WebStore::Named(name) => name,
		WebStore::Private => return None,
	};
	let plain = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
	if !name.is_empty() && name != "default" && name.chars().all(plain) {
		return Some(name.to_owned());
	}
	let kept: String = name
		.chars()
		.map(|c| if plain(c) { c } else { '_' })
		.collect();
	Some(format!("{kept}.{:016x}", fnv(name)))
}

/// What separates a proxied store's name from its proxy's realm.
const REALM: char = '\u{1f}';

/// The name of the store pages of `store` loading through `proxy` keep
/// their data in, beside `store`'s own (an engine sets a proxy on a whole
/// store); `None` where that is `store` itself: a proxy of no realm, and a
/// private store, which is its page's own anyway.
pub fn proxied_name(store: WebStore<'_>, proxy: WebProxy<'_>) -> Option<String> {
	let realm = proxy.realm?;
	match store {
		WebStore::Default => Some(format!("{REALM}{realm}")),
		WebStore::Named(name) => Some(format!("{name}{REALM}{realm}")),
		WebStore::Private => None,
	}
}

/// The data and cache directories of the store kept in `dir`
/// ([`store_dir`]): `WebKit/<dir>` under the app's state and cache
/// directories.
pub fn store_dirs(dir: &str) -> (Option<PathBuf>, Option<PathBuf>) {
	let env = stencil_os::user::Env::current();
	let app = &crate::app_identity().id;
	let at = |base: Option<PathBuf>| base.map(|base| base.join("WebKit").join(dir));
	(at(env.state_dir(app)), at(env.cache_dir(app)))
}

/// Removes the data and cache directories of the store kept in `dir`
/// ([`store_dirs`]) on a background thread: how a store is erased while no
/// engine is loaded to hold it.
pub fn remove_store(dir: &str) {
	let (data, cache) = store_dirs(dir);
	tracing::debug!("removing an unused web store's directories");
	stencil_thread::pool(stencil_thread::Qos::Background).spawn(move || {
		for dir in [data, cache].into_iter().flatten() {
			if let Err(e) = std::fs::remove_dir_all(&dir)
				&& e.kind() != std::io::ErrorKind::NotFound
			{
				tracing::warn!(error = %e, "cannot remove website data");
			}
		}
	});
}

/// Where a page edits ([`Page::caret`]): the top left of its caret and the
/// height of its line, in CSS px of the page's viewport.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Caret {
	/// Left edge.
	pub x:      f64,
	/// Top edge.
	pub y:      f64,
	/// Height of the line.
	pub height: f64,
}

#[cfg(target_os = "macos")]
impl Caret {
	/// The caret [`CARET`] answered (`{"x","y","height"}`).
	fn parse(text: &str) -> Option<Self> {
		let value: serde_json::Value = serde_json::from_str(text).ok()?;
		let number = |key: &str| value.get(key)?.as_f64().filter(|n| n.is_finite());
		Some(Self { x: number("x")?, y: number("y")?, height: number("height")?.max(0.0) })
	}
}

/// A function body answering where the focused element of the page (in
/// same-origin frames and shadow roots too) edits, as JSON
/// `{"x","y","height"}` in CSS px of the top viewport; `null` where nothing
/// edits or a frame of another origin has the focus. A text field's caret
/// is measured from its value on a detached canvas (a textarea's lines by
/// its line breaks alone), so the page's DOM is never touched.
#[cfg(target_os = "macos")]
const CARET: &str = r"
const at = (x, y, height) => JSON.stringify({ x, y, height });
let doc = document, dx = 0, dy = 0, el = doc.activeElement;
for (;;) {
	while (el && el.shadowRoot && el.shadowRoot.activeElement) el = el.shadowRoot.activeElement;
	if (!el || (el.localName !== 'iframe' && el.localName !== 'frame')) break;
	let inner = null;
	try { inner = el.contentDocument; } catch (e) {}
	if (!inner) return null;
	const frame = el.getBoundingClientRect();
	dx += frame.left + el.clientLeft;
	dy += frame.top + el.clientTop;
	doc = inner;
	el = inner.activeElement;
}
if (!el) return null;
const style = doc.defaultView.getComputedStyle(el);
const size = parseFloat(style.fontSize) || 16;
const line = style.lineHeight.endsWith('px') ? parseFloat(style.lineHeight) : size * 1.2;
const box = el.getBoundingClientRect();
if (el.localName === 'input' || el.localName === 'textarea') {
	const value = String(el.value ?? '');
	let end = value.length;
	try { end = el.selectionEnd ?? end; } catch (e) {}
	const lines = value.slice(0, end).split('\n');
	const context = doc.createElement('canvas').getContext('2d');
	context.font = style.font || `${style.fontWeight} ${size}px ${style.fontFamily}`;
	const width = context.measureText(lines[lines.length - 1]).width;
	const left = parseFloat(style.borderLeftWidth) + parseFloat(style.paddingLeft);
	const top = parseFloat(style.borderTopWidth) + parseFloat(style.paddingTop);
	const x = Math.min(Math.max(left + width - el.scrollLeft, 0), box.width);
	const y = el.localName === 'textarea'
		? Math.min(Math.max(top + (lines.length - 1) * line - el.scrollTop, 0), Math.max(box.height - line, 0))
		: Math.max((box.height - line) / 2, 0);
	return at(dx + box.left + x, dy + box.top + y, line);
}
const selection = doc.getSelection();
if (!selection || !selection.rangeCount || !(el.isContentEditable || doc.designMode === 'on')) return null;
const range = selection.getRangeAt(0).cloneRange();
range.collapse(false);
const rect = range.getClientRects()[0];
if (rect && (rect.width || rect.height)) return at(dx + rect.left, dy + rect.top, rect.height || line);
const node = range.endContainer;
const holder = node.nodeType === 1 ? node : node.parentElement;
if (!holder) return null;
const held = holder.getBoundingClientRect();
const padding = doc.defaultView.getComputedStyle(holder);
return at(dx + held.left + parseFloat(padding.paddingLeft), dy + held.top + parseFloat(padding.paddingTop), line);
";

/// One page of either engine, or of a host process.
pub enum Page {
	/// WPE WebKit's.
	Wpe(wpe::Page),
	/// WebKitGTK's.
	#[cfg(target_os = "linux")]
	Gtk(gtk::Page),
	/// A block of the app's `ABHost` process.
	#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
	Agent(agent::Page),
}

/// Forwards a call to the engine's page.
macro_rules! each {
	($self:ident, $page:ident => $call:expr) => {
		match $self {
			Self::Wpe($page) => $call,
			#[cfg(target_os = "linux")]
			Self::Gtk($page) => $call,
			#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
			Self::Agent($page) => $call,
		}
	};
}

impl Page {
	/// The shared view; `None` for a page of a host process, which has
	/// none in this one.
	pub const fn view(&self) -> Option<&View> {
		match self {
			Self::Wpe(page) => Some(page.view()),
			#[cfg(target_os = "linux")]
			Self::Gtk(page) => Some(page.view()),
			#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
			Self::Agent(_) => None,
		}
	}

	/// Whether it is WPE WebKit's (which renders only what it shows).
	pub const fn is_wpe(&self) -> bool {
		matches!(self, Self::Wpe(_))
	}

	/// A snapshot of the viewport, or of the whole document (`full`), in
	/// device px, handed to `then` (WebKitGTK only: WPE pages are captured
	/// from their frames).
	#[cfg_attr(
		not(target_os = "linux"),
		expect(unused_variables, reason = "only WebKitGTK snapshots")
	)]
	pub fn snapshot(
		&self,
		full: bool,
		then: impl FnOnce(Result<WebViewSnapshot, String>) + 'static,
	) {
		match self {
			Self::Wpe(_) => {
				then(Err(String::from("capture: WPE pages snapshot through their frames")));
			},
			#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
			Self::Agent(_) => {
				then(Err(String::from("capture: a host process captures its own pages")));
			},
			#[cfg(target_os = "linux")]
			Self::Gtk(page) => page.snapshot(full, then),
		}
	}

	/// Prints the document to a PDF file at `path`, then calls `then`
	/// (WebKitGTK only: WPE WebKit cannot print).
	#[cfg_attr(not(target_os = "linux"), expect(unused_variables, reason = "only WebKitGTK prints"))]
	pub fn print_pdf(
		&self,
		path: &std::path::Path,
		then: impl FnOnce(Result<(), String>) + 'static,
	) {
		match self {
			Self::Wpe(_) => then(Err(String::from("pdf: WPE WebKit cannot print"))),
			#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
			Self::Agent(_) => then(Err(String::from("pdf: ABHost cannot print"))),
			#[cfg(target_os = "linux")]
			Self::Gtk(page) => page.print_pdf(path, then),
		}
	}

	/// Opens the page's Web Inspector in WebKitGTK's own window (`None`), or
	/// says where WPE WebKit's is ([`wpe::inspector`]).
	#[cfg_attr(
		not(target_os = "linux"),
		expect(clippy::unnecessary_wraps, reason = "WebKitGTK opens its own and answers nothing")
	)]
	pub fn inspect(&self) -> Option<WebInspector> {
		match self {
			Self::Wpe(_) => Some(wpe::inspector()),
			#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
			Self::Agent(_) => Some(agent::inspector()),
			#[cfg(target_os = "linux")]
			Self::Gtk(page) => {
				page.inspect();
				None
			},
		}
	}

	/// Loads `url`.
	pub fn load(&self, url: &str) {
		#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
		if let Self::Agent(page) = self {
			page.load(url);
			return;
		}
		if let Some(view) = self.view() {
			view.load(url);
		}
	}

	/// Moves through history, reloads or stops.
	pub fn go(&self, nav: WebNav) {
		#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
		if let Self::Agent(page) = self {
			page.go(nav);
			return;
		}
		if let Some(view) = self.view() {
			view.go(nav);
		}
	}

	/// Lays the page out at `width` × `height` CSS px, drawn at `scale`
	/// device px per CSS px.
	pub fn resize(&self, width: u32, height: u32, scale: f64) {
		each!(self, page => page.resize(width, height, scale));
	}

	/// Shows (`true`: it renders) or hides the page.
	pub fn set_visible(&self, visible: bool) {
		each!(self, page => page.set_visible(visible));
	}

	/// Offstage automation keeps rendering without playing sound.
	#[cfg(not(windows))]
	pub fn set_muted(&self, muted: bool) {
		match self {
			Self::Wpe(page) => page.view().set_muted(muted),
			#[cfg(any(target_os = "macos", target_os = "linux"))]
			Self::Agent(page) => page.set_muted(muted),
			#[cfg(target_os = "linux")]
			Self::Gtk(page) => page.view().set_muted(muted),
		}
	}

	/// Gives the page keyboard focus (`true`) or takes it away.
	pub fn set_focused(&self, focused: bool) {
		each!(self, page => page.set_focused(focused));
	}

	/// Feeds `input` to the page.
	pub fn input(&self, input: &Input) {
		each!(self, page => page.input(input));
	}

	/// Types `text` where the page edits, as an input method commits it:
	/// no key events.
	#[cfg(target_os = "macos")]
	pub fn commit(&self, text: &str) {
		match self {
			Self::Wpe(page) => page.view().insert_text(text),
			Self::Agent(page) => page.commit(text),
		}
	}

	/// Asks the page where it edits ([`CARET`]) and calls `then` with the
	/// caret; `None` when nothing in it edits, or it cannot say.
	#[cfg(target_os = "macos")]
	pub fn caret(&self, then: impl FnOnce(Option<Caret>) + 'static) {
		let then = move |text: Option<String>| then(text.as_deref().and_then(Caret::parse));
		match self {
			Self::Wpe(page) => page.view().eval_text(CARET, then),
			Self::Agent(page) => page.eval_text(CARET, then),
		}
	}

	/// The last frame is on screen: the page may draw the next.
	pub fn frame_done(&self) {
		match self {
			Self::Wpe(page) => page.frame_done(),
			#[cfg(target_os = "linux")]
			Self::Gtk(page) => page.frame_done(),
			// A host process paces its pages by the display's refreshes.
			#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
			Self::Agent(_) => {},
		}
	}

	/// The presenter is done with GPU buffer `key`.
	pub fn release(&self, key: usize) {
		match self {
			Self::Wpe(page) => page.release(key),
			#[cfg(target_os = "linux")]
			Self::Gtk(page) => page.release(key),
			#[cfg(target_os = "macos")]
			Self::Agent(page) => page.release(key),
			// Windows draws into its window; Linux shm copies dirty regions out.
			#[cfg(any(windows, target_os = "linux"))]
			Self::Agent(_) => {},
		}
	}

	/// Has the engine's web process present the page's frames straight into
	/// `window` (an `HWND`, as an address), or (`None`) hand them to the
	/// presenter again, the window keeping the last frame presented.
	/// Whether the engine can; one that cannot goes on handing frames over.
	#[cfg(windows)]
	pub fn present_into(&self, window: Option<usize>) -> bool {
		each!(self, page => page.present_into(window))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Preparing that takes long (a cold disk, a busy machine) never holds up
	/// the thread asking, and wakes it when it ends.
	#[cfg(target_os = "linux")]
	#[test]
	fn slow_preparing_never_blocks_its_caller() {
		type Gate = (flume::Sender<()>, flume::Receiver<()>);
		static GATE: LazyLock<Gate> = LazyLock::new(|| flume::bounded(1));
		static WORK: LazyLock<()> = LazyLock::new(|| {
			let ended = GATE.1.recv_timeout(std::time::Duration::from_secs(10));
			ended.expect("the thread asking waits for the work");
		});
		let started = Once::new();
		let (woke, woken) = flume::bounded(1);
		assert!(!done(&WORK, &started, move || woke.send(()).unwrap()));
		assert!(!done(&WORK, &started, || panic!("a second run")), "still under way");
		GATE.0.send(()).unwrap();
		woken.recv().unwrap();
		assert!(done(&WORK, &started, || panic!("a second run")));
	}

	#[test]
	fn only_a_proxy_into_another_network_moves_a_page_s_data() {
		let out = WebProxy {
			realm:    None,
			protocol: crate::WebProxyProtocol::Http,
			host:     "127.0.0.1",
			port:     7890,
			user:     "",
			password: "",
		};
		let into = WebProxy { realm: Some("me@devbox"), ..out };
		let work = WebStore::Named("work");
		assert_eq!(proxied_name(WebStore::Default, out), None, "the store keeps its cookies");
		assert_eq!(proxied_name(work, out), None);
		let [shared, named] = [WebStore::Default, work].map(|store| proxied_name(store, into));
		assert!(shared.is_some() && named.is_some() && shared != named);
	}

	#[test]
	fn distinct_store_names_never_share_a_directory_and_plain_ones_keep_theirs() {
		let dir = |name| store_dir(WebStore::Named(name)).unwrap();
		assert_eq!(store_dir(WebStore::Default).as_deref(), Some("default"));
		assert_eq!(dir("agent"), "agent", "plain names keep the directory they had");
		assert_eq!(dir("a_b"), "a_b");
		assert_eq!(store_dir(WebStore::Private), None, "private stores stay off disk");
		let names =
			["folder:/a/b", "folder:/a_b", "folder_/a/b", "a:b", "a_b", "", "work", "default"];
		let dirs = names.map(dir);
		assert!(!dirs.contains(&String::from("default")), "a profile named default is its own");
		for (at, one) in dirs.iter().enumerate() {
			assert!(!one.is_empty() && !one.contains('/'), "{one:?} is no single directory");
			assert!(!dirs[at + 1..].contains(one), "{:?} shares {one:?}", names[at]);
		}
		assert_eq!(dir("folder:/a/b"), dir("folder:/a/b"), "the same name finds the same data");
	}
}
