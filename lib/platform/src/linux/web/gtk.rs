//! WebKitGTK 4.1 (GTK 3), for systems without WPE WebKit: each page is a
//! `WebKitWebView` in a `GtkOffscreenWindow`, which GTK paints into a
//! surface instead of a window. The window's `damage-event` says the page
//! drew; the surface's pixels go to the presenter as shared-memory frames,
//! one per acknowledged frame. Input is synthesized as `GdkEvent`s and
//! dispatched through `gtk_main_do_event`, as if GDK had read them.
//!
//! GDK opens its own connection to the host's display server (restricted
//! to its backend: Wayland or X11); its source runs in the default main
//! context the host's loop drives, and the offscreen windows never map a
//! surface on it. On Wayland the offscreen surface is an image surface,
//! read in place; on X11 it is a pixmap on the server (an Xlib surface),
//! painted into an image surface of the page's own (one read of the
//! pixmap per frame).
//! Accelerated compositing is off: an offscreen window has no GL context,
//! and WebKit's DMA-BUF renderer aborts the process when it cannot make one
//! (NVIDIA on Wayland), so pages paint with cairo and WebGL is unavailable.
//! Where WebKitGTK exposes the switches (2.52.6, but not 2.54.6), we
//! also disable view transitions (`ViewTransitions`,
//! `CrossDocumentViewTransitions`): starting one forces WebKit into
//! accelerated compositing despite `ACCELERATION_NEVER`, which asks GDK for a
//! GL context on the offscreen window and aborts the process.
//! For the same reason WebKit is kept off GBM ([`NO_GBM`]): it never hands
//! this host GPU buffers, yet it opens an EGL display on GBM for them and
//! aborts when that fails to initialize.
//!
//! GTK pop-ups cannot show from an offscreen window, so tooltips are
//! suppressed, a `<select>`'s pop-up list is drawn by the page itself
//! ([`on_option_menu`]), and the context menu is the app's to draw
//! ([`View`]'s `context-menu` handler). File choosers open as GTK's own windows
//! on GDK's connection, and so does a page's Web Inspector ([`Page::inspect`]):
//! WebKit would dock it into the inspected view, inside the offscreen
//! window where it gets no input, so a dock is undone into WebKit's own
//! inspector window ([`on_inspector_attach`]). A page's `window.print()`
//! does nothing, as in a `WKWebView` and on WPE WebKit: WebKitGTK's print
//! dialog runs a modal loop (`gtk_dialog_run`) inside the host's dispatch of
//! the main context, which would hold the whole window until the dialog
//! closed.
//!
//! Audio and video never load: WebKitGTK counts a view in an offscreen
//! window as in no window, and WebKit lets a page load media only once its
//! view is in one (its `<video>` waits at `readyState` 0). Only a mapped
//! (shown) `GtkWindow` would do: an unmapped one counts as a window, but
//! the view in it is not visible, so WebKit stops painting it. WPE WebKit
//! plays them; [`Engine::load`] says so in the log, and a page that plays
//! media reports it ([`View::watch_media`]) for the app to tell the user.
//!
//! GDK renders the offscreen window at the first monitor's integer scale
//! (2 on a monitor at 1.5), under WebKit's own zoom: the view is sized and
//! zoomed over that scale ([`Page::resize`]), so pages render at the
//! window's.

use std::{
	cell::{Cell, RefCell},
	collections::HashMap,
	ffi::{CStr, c_char, c_int, c_uint, c_void},
	path::Path,
	rc::Rc,
};

use stencil_input::Held;

use super::{
	engine::{
		Buttons, Display, Format, Frame, Input, Shm, Sink, TouchPhase, WheelStep, sandboxed,
		store_dir, store_dirs,
	},
	glib::{self, AsyncReady, GError, Glib},
	webkit::{self, LINE_STEP, Report, View, line_step},
};
use crate::{
	PointerButton, WebProxy, WebStore, WebViewSnapshot,
	dl::{Library, api},
	linux::now,
	webengine::Routes,
	webview::SCRIPT_WORLD,
};

api! {
	/// WebKitGTK's setter of a store's network proxy (2.32 and later).
	struct GtkProxy {
		fn webkit_website_data_manager_set_network_proxy_settings(*mut c_void, c_uint, *mut c_void);
	}
}

api! {
	/// GTK 3, GDK 3, cairo and the WebKitGTK-only functions (reached
	/// through WebKitGTK, which links them).
	struct Gtk {
		fn gdk_set_allowed_backends(*const c_char);
		fn gtk_disable_setlocale();
		fn gtk_init_check(*mut c_int, *mut *mut *mut c_char) -> c_int;
		fn gtk_offscreen_window_new() -> *mut c_void;
		fn gtk_offscreen_window_get_surface(*mut c_void) -> *mut c_void;
		fn gtk_window_set_mnemonic_modifier(*mut c_void, c_uint);
		fn gtk_container_add(*mut c_void, *mut c_void);
		fn gtk_widget_show(*mut c_void);
		fn gtk_widget_hide(*mut c_void);
		fn gtk_widget_destroy(*mut c_void);
		fn gtk_widget_grab_focus(*mut c_void);
		fn gtk_widget_set_size_request(*mut c_void, c_int, c_int);
		fn gtk_widget_get_window(*mut c_void) -> *mut c_void;
		fn gtk_widget_get_scale_factor(*mut c_void) -> c_int;
		fn gtk_main_do_event(*mut c_void);
		fn gdk_error_trap_push();
		fn gdk_error_trap_pop_ignored();
		fn gtk_settings_get_default() -> *mut c_void;
		fn gdk_event_new(c_int) -> *mut c_void;
		fn gdk_event_free(*mut c_void);
		fn gdk_event_set_device(*mut c_void, *mut c_void);
		fn gdk_display_get_default() -> *mut c_void;
		fn gdk_display_get_default_seat(*mut c_void) -> *mut c_void;
		fn gdk_seat_get_pointer(*mut c_void) -> *mut c_void;
		fn gdk_seat_get_keyboard(*mut c_void) -> *mut c_void;
		fn gdk_device_get_source(*mut c_void) -> c_int;
		fn webkit_get_major_version() -> c_uint;
		fn webkit_get_minor_version() -> c_uint;
		fn cairo_surface_flush(*mut c_void);
		fn cairo_surface_get_type(*mut c_void) -> c_int;
		fn cairo_image_surface_get_format(*mut c_void) -> c_int;
		fn cairo_image_surface_get_data(*mut c_void) -> *mut u8;
		fn cairo_image_surface_get_width(*mut c_void) -> c_int;
		fn cairo_image_surface_get_height(*mut c_void) -> c_int;
		fn cairo_image_surface_get_stride(*mut c_void) -> c_int;
		fn cairo_image_surface_create(c_int, c_int, c_int) -> *mut c_void;
		fn cairo_surface_get_device_scale(*mut c_void, *mut f64, *mut f64);
		fn cairo_surface_set_device_scale(*mut c_void, f64, f64);
		fn cairo_create(*mut c_void) -> *mut c_void;
		fn cairo_destroy(*mut c_void);
		fn cairo_clip_extents(*mut c_void, *mut f64, *mut f64, *mut f64, *mut f64);
		fn cairo_set_source_surface(*mut c_void, *mut c_void, f64, f64);
		fn cairo_set_operator(*mut c_void, c_int);
		fn cairo_paint(*mut c_void);
		fn webkit_website_data_manager_get_type() -> usize;
		fn webkit_web_context_new_with_website_data_manager(*mut c_void) -> *mut c_void;
		fn webkit_web_context_new_ephemeral() -> *mut c_void;
		fn webkit_web_context_get_website_data_manager(*mut c_void) -> *mut c_void;
		fn webkit_web_context_prefetch_dns(*mut c_void, *const c_char);
		fn webkit_web_view_new_with_context(*mut c_void) -> *mut c_void;
		fn webkit_web_view_set_zoom_level(*mut c_void, f64);
		fn webkit_settings_set_hardware_acceleration_policy(*mut c_void, c_uint);
		fn webkit_web_view_get_zoom_level(*mut c_void) -> f64;
		fn webkit_option_menu_close(*mut c_void);
		fn webkit_option_menu_get_n_items(*mut c_void) -> c_uint;
		fn webkit_option_menu_get_item(*mut c_void, c_uint) -> *mut c_void;
		fn webkit_option_menu_activate_item(*mut c_void, c_uint);
		fn webkit_option_menu_item_get_label(*mut c_void) -> *const c_char;
		fn webkit_option_menu_item_get_tooltip(*mut c_void) -> *const c_char;
		fn webkit_option_menu_item_is_group_label(*mut c_void) -> c_int;
		fn webkit_option_menu_item_is_group_child(*mut c_void) -> c_int;
		fn webkit_option_menu_item_is_enabled(*mut c_void) -> c_int;
		fn webkit_option_menu_item_is_selected(*mut c_void) -> c_int;
		fn g_strdup(*const c_char) -> *mut c_char;
		fn webkit_user_content_manager_register_script_message_handler(*mut c_void, *const c_char) -> c_int;
		fn webkit_user_content_manager_register_script_message_handler_in_world(*mut c_void, *const c_char, *const c_char) -> c_int;
		fn webkit_user_content_manager_unregister_script_message_handler(*mut c_void, *const c_char);
		fn webkit_user_content_manager_unregister_script_message_handler_in_world(*mut c_void, *const c_char, *const c_char);
		fn webkit_javascript_result_get_js_value(*mut c_void) -> *mut c_void;
		fn webkit_web_view_get_context(*mut c_void) -> *mut c_void;
		fn webkit_web_context_get_cookie_manager(*mut c_void) -> *mut c_void;
		fn webkit_web_context_set_sandbox_enabled(*mut c_void, c_int);
		fn webkit_web_context_allow_tls_certificate_for_host(*mut c_void, *mut c_void, *const c_char);
		fn webkit_web_view_get_snapshot(*mut c_void, c_uint, c_uint, *mut c_void, AsyncReady, *mut c_void);
		fn webkit_web_view_get_snapshot_finish(*mut c_void, *mut c_void, *mut *mut GError) -> *mut c_void;
		fn cairo_surface_destroy(*mut c_void);
		fn webkit_print_operation_new(*mut c_void) -> *mut c_void;
		fn webkit_print_operation_set_print_settings(*mut c_void, *mut c_void);
		fn webkit_print_operation_print(*mut c_void);
		fn gtk_print_settings_new() -> *mut c_void;
		fn gtk_print_settings_set(*mut c_void, *const c_char, *const c_char);
		fn gtk_clipboard_get(*mut c_void) -> *mut c_void;
		fn gtk_clipboard_set_text(*mut c_void, *const c_char, c_int);
		fn webkit_web_view_get_inspector(*mut c_void) -> *mut c_void;
		fn webkit_web_inspector_show(*mut c_void);
		fn webkit_web_inspector_detach(*mut c_void);
	}
}

/// WebKitGTK's library, as the loader knows it.
const LIBRARY: &CStr = c"libwebkit2gtk-4.1.so.0";

/// Loads WebKitGTK's library and reads it from the disk, on any thread and
/// ahead of [`Engine::load`]; returns whether there is one.
pub fn preload() -> bool {
	Library::preload(LIBRARY)
}

/// `g_object_new`.
type ObjectNew = unsafe extern "C" fn(usize, *const c_char, ...) -> *mut c_void;
/// `g_object_get`.
type ObjectGet = unsafe extern "C" fn(*mut c_void, *const c_char, ...);
/// `g_object_set`.
type ObjectSet = unsafe extern "C" fn(*mut c_void, *const c_char, ...);

/// `WEBKIT_SNAPSHOT_REGION_VISIBLE`.
const REGION_VISIBLE: c_uint = 0;
/// `WEBKIT_SNAPSHOT_REGION_FULL_DOCUMENT`.
const REGION_FULL_DOCUMENT: c_uint = 1;
/// `WEBKIT_HARDWARE_ACCELERATION_POLICY_NEVER`.
const ACCELERATION_NEVER: c_uint = 2;
/// WebKit's switch that keeps its DMA-BUF renderer off GBM. Without it,
/// WebKit opens an EGL display on the render node's GBM device and calls
/// `abort()` when that display does not initialize (two GPUs, or a
/// preloaded library that unloads the GPU vendor's GBM backend, as Citrix
/// App Protection does), taking the app down with it. This host reads every
/// frame from the offscreen window in shared memory, so GBM buys it nothing.
const NO_GBM: &str = "WEBKIT_DMABUF_RENDERER_DISABLE_GBM";
/// `WEBKIT_WEBSITE_DATA_ALL` of WebKitGTK 4.1's API.
const DATA_ALL: c_uint = (1 << 15) - 1;
/// `G_PRIORITY_DEFAULT_IDLE`.
const PRIORITY_DEFAULT_IDLE: c_int = 200;
/// `GDK_SELECTION_CLIPBOARD` (a predefined atom).
const SELECTION_CLIPBOARD: usize = 69;
/// GTK's setting pages follow for `prefers-color-scheme`.
const PREFER_DARK: &CStr = c"gtk-application-prefer-dark-theme";

/// `GdkEventType`s.
mod kind {
	use std::ffi::c_int;

	/// `GDK_MOTION_NOTIFY`.
	pub const MOTION: c_int = 3;
	/// `GDK_BUTTON_PRESS`.
	pub const PRESS: c_int = 4;
	/// `GDK_BUTTON_RELEASE`.
	pub const RELEASE: c_int = 7;
	/// `GDK_KEY_PRESS`.
	pub const KEY_PRESS: c_int = 8;
	/// `GDK_KEY_RELEASE`.
	pub const KEY_RELEASE: c_int = 9;
	/// `GDK_ENTER_NOTIFY`.
	pub const ENTER: c_int = 10;
	/// `GDK_LEAVE_NOTIFY`.
	pub const LEAVE: c_int = 11;
	/// `GDK_FOCUS_CHANGE`.
	pub const FOCUS: c_int = 12;
	/// `GDK_SCROLL`.
	pub const SCROLL: c_int = 31;
}

/// `GdkModifierType` bits.
mod mask {
	use std::ffi::c_uint;

	/// `GDK_SHIFT_MASK`.
	pub const SHIFT: c_uint = 1;
	/// `GDK_CONTROL_MASK`.
	pub const CONTROL: c_uint = 1 << 2;
	/// `GDK_MOD1_MASK` (Alt).
	pub const ALT: c_uint = 1 << 3;
	/// `GDK_MOD4_MASK`, `GDK_SUPER_MASK` (the Super key, as GDK reports it)
	/// and `GDK_META_MASK` (what WebKit reads as `metaKey`).
	pub const META: c_uint = (1 << 6) | (1 << 26) | (1 << 28);
	/// `GDK_BUTTON1_MASK` (left).
	pub const LEFT: c_uint = 1 << 8;
	/// `GDK_BUTTON2_MASK` (middle).
	pub const MIDDLE: c_uint = 1 << 9;
	/// `GDK_BUTTON3_MASK` (right).
	pub const RIGHT: c_uint = 1 << 10;
}

/// `GDK_SCROLL_SMOOTH`.
const SCROLL_SMOOTH: c_int = 4;
/// `GDK_SOURCE_MOUSE`.
const SOURCE_MOUSE: c_int = 0;
/// `GDK_NOTIFY_NONLINEAR`.
const NOTIFY_NONLINEAR: c_int = 3;
/// `CAIRO_SURFACE_TYPE_IMAGE`.
const SURFACE_IMAGE: c_int = 0;
/// `CAIRO_FORMAT_ARGB32`.
const FORMAT_ARGB32: c_int = 0;
/// `CAIRO_FORMAT_RGB24`.
const FORMAT_RGB24: c_int = 1;
/// `CAIRO_OPERATOR_SOURCE`.
const OPERATOR_SOURCE: c_int = 1;

/// `GdkEventMotion` (`gdk_event_new` zeroes what is not set).
#[repr(C)]
struct MotionEvent {
	/// `GdkEventType`.
	kind:       c_int,
	/// The `GdkWindow` (a reference the event owns).
	window:     *mut c_void,
	/// Sent rather than read from the display.
	send_event: i8,
	/// Milliseconds.
	time:       u32,
	/// Position in the window.
	x:          f64,
	/// Position in the window.
	y:          f64,
	/// Device axes.
	axes:       *mut f64,
	/// `GdkModifierType`.
	state:      c_uint,
	/// A hint (not every position).
	is_hint:    i16,
	/// `GdkDevice` (set through `gdk_event_set_device`).
	device:     *mut c_void,
	/// Position on the screen.
	x_root:     f64,
	/// Position on the screen.
	y_root:     f64,
}

/// `GdkEventButton`.
#[repr(C)]
struct ButtonEvent {
	/// `GdkEventType`.
	kind:       c_int,
	/// The `GdkWindow` (a reference the event owns).
	window:     *mut c_void,
	/// Sent rather than read from the display.
	send_event: i8,
	/// Milliseconds.
	time:       u32,
	/// Position in the window.
	x:          f64,
	/// Position in the window.
	y:          f64,
	/// Device axes.
	axes:       *mut f64,
	/// `GdkModifierType` before the event.
	state:      c_uint,
	/// 1 left, 2 middle, 3 right.
	button:     c_uint,
	/// `GdkDevice` (set through `gdk_event_set_device`).
	device:     *mut c_void,
	/// Position on the screen.
	x_root:     f64,
	/// Position on the screen.
	y_root:     f64,
}

/// `GdkEventScroll`'s head.
#[repr(C)]
struct ScrollEvent {
	/// `GdkEventType`.
	kind:       c_int,
	/// The `GdkWindow` (a reference the event owns).
	window:     *mut c_void,
	/// Sent rather than read from the display.
	send_event: i8,
	/// Milliseconds.
	time:       u32,
	/// Position in the window.
	x:          f64,
	/// Position in the window.
	y:          f64,
	/// `GdkModifierType`.
	state:      c_uint,
	/// `GdkScrollDirection`.
	direction:  c_int,
	/// `GdkDevice` (set through `gdk_event_set_device`).
	device:     *mut c_void,
	/// Position on the screen.
	x_root:     f64,
	/// Position on the screen.
	y_root:     f64,
	/// Smooth travel, in scroll units.
	delta_x:    f64,
	/// Smooth travel, in scroll units.
	delta_y:    f64,
}

/// `GdkEventKey`'s head.
#[repr(C)]
struct KeyEvent {
	/// `GdkEventType`.
	kind:             c_int,
	/// The `GdkWindow` (a reference the event owns).
	window:           *mut c_void,
	/// Sent rather than read from the display.
	send_event:       i8,
	/// Milliseconds.
	time:             u32,
	/// `GdkModifierType`.
	state:            c_uint,
	/// The keysym.
	keyval:           c_uint,
	/// `string`'s length in bytes.
	length:           c_int,
	/// The text typed (`g_malloc`ed: the event frees it).
	string:           *mut c_char,
	/// The XKB keycode (evdev + 8).
	hardware_keycode: u16,
}

/// `GdkEventCrossing`'s head.
#[repr(C)]
struct CrossingEvent {
	/// `GdkEventType`.
	kind:       c_int,
	/// The `GdkWindow` (a reference the event owns).
	window:     *mut c_void,
	/// Sent rather than read from the display.
	send_event: i8,
	/// The child window crossed.
	subwindow:  *mut c_void,
	/// Milliseconds.
	time:       u32,
	/// Position in the window.
	x:          f64,
	/// Position in the window.
	y:          f64,
	/// Position on the screen.
	x_root:     f64,
	/// Position on the screen.
	y_root:     f64,
	/// `GdkCrossingMode`.
	mode:       c_int,
	/// `GdkNotifyType`.
	detail:     c_int,
}

/// `GdkEventFocus`.
#[repr(C)]
struct FocusEvent {
	/// `GdkEventType`.
	kind:       c_int,
	/// The `GdkWindow` (a reference the event owns).
	window:     *mut c_void,
	/// Sent rather than read from the display.
	send_event: i8,
	/// Focus came in (1) or went out (0).
	focus_in:   i16,
}

/// WebKitGTK, loaded.
pub struct Engine {
	/// GLib.
	glib:             Glib,
	/// The shared WebKit API.
	webkit:           webkit::Api,
	/// GTK, GDK, cairo and the GTK-only WebKit functions.
	gtk:              Gtk,
	/// `g_object_new`.
	new:              ObjectNew,
	/// `g_object_get`.
	get:              ObjectGet,
	/// `g_object_set`.
	set:              ObjectSet,
	/// Web contexts of the persistent stores, by directory ([`store_dir`];
	/// kept for the process's life).
	contexts:         RefCell<HashMap<String, usize>>,
	/// Web processes run in WebKit's bubblewrap sandbox ([`sandboxed`]),
	/// which WebKitGTK 4.1 leaves to each context to turn on.
	sandbox:          bool,
	/// GTK's dark preference before pages were given an appearance.
	dark:             Cell<Option<c_int>>,
	/// WebKitGTK steps a mouse's wheel tick by the view's size, not
	/// [`LINE_STEP`] (2.42 and later): see [`wheel_ticks`].
	steps:            bool,
	/// The proxies those contexts load through.
	routes:           Routes,
	/// Its network proxy settings, when it has them.
	proxy:            Option<(webkit::ProxyApi, GtkProxy)>,
	/// View-transition features to keep off on every view (`ViewTransitions`,
	/// `CrossDocumentViewTransitions`).
	view_transitions: Option<webkit::FeatureSet>,
}

impl Engine {
	/// Loads WebKitGTK 4.1 and starts GTK on GDK's own connection to
	/// `display`'s server; fails when the library is missing or the display
	/// does not open.
	pub fn load(display: Display) -> Result<Self, String> {
		let lib = Library::open(&[LIBRARY])
			.ok_or_else(|| format!("{} not found", LIBRARY.to_string_lossy()))?;
		let gtk = Gtk::load(lib)?;
		let webkit = webkit::Api::load(lib)?;
		let new = lib.symbol(c"g_object_new").ok_or("missing g_object_new")?;
		let get = lib.symbol(c"g_object_get").ok_or("missing g_object_get")?;
		let set = lib.symbol(c"g_object_set").ok_or("missing g_object_set")?;
		// SAFETY: the addresses of `g_object_new`, `g_object_get` and
		// `g_object_set`, whose variadic signatures the types declare.
		let (new, get, set) = unsafe {
			(
				std::mem::transmute::<*mut c_void, ObjectNew>(new),
				std::mem::transmute::<*mut c_void, ObjectGet>(get),
				std::mem::transmute::<*mut c_void, ObjectSet>(set),
			)
		};
		let glib = Glib::load(lib)?;
		let (backend, server) = match display {
			Display::Wayland(_) => (c"wayland", "Wayland"),
			Display::X11 { .. } => (c"x11", "X"),
		};
		// WebKit reads it as it starts its web processes, which inherit it;
		// a value the user set stays.
		if std::env::var_os(NO_GBM).is_none() {
			// SAFETY: once, on the main thread, before GTK and WebKit start;
			// the app's threads read the environment through `std::env`,
			// which this write locks out.
			unsafe { std::env::set_var(NO_GBM, "1") };
		}
		// SAFETY: once per process on the main thread, before anything else
		// of GTK; the host's C locale stays as it is; null arguments are
		// allowed.
		let started = unsafe {
			(gtk.gdk_set_allowed_backends)(backend.as_ptr());
			(gtk.gtk_disable_setlocale)();
			(gtk.gtk_init_check)(std::ptr::null_mut(), std::ptr::null_mut()) != 0
		};
		if !started {
			return Err(format!("GTK cannot open the {server} display"));
		}
		// SAFETY: plain reads of the library's version.
		let version = unsafe { ((gtk.webkit_get_major_version)(), (gtk.webkit_get_minor_version)()) };
		tracing::debug!(major = version.0, minor = version.1, "WebKitGTK loaded");
		tracing::info!(
			"pages on WebKitGTK play no audio or video (WebKit loads media only in a shown window); \
			 WPE WebKit plays them"
		);
		Ok(Self {
			glib,
			webkit,
			gtk,
			new,
			get,
			set,
			contexts: RefCell::default(),
			routes: Routes::default(),
			sandbox: sandboxed(),
			dark: Cell::new(None),
			steps: version >= (2, 42),
			proxy: webkit::ProxyApi::load(lib)
				.and_then(|settings| Ok((settings, GtkProxy::load(lib)?)))
				.inspect_err(|why| tracing::debug!(error = %why, "WebKitGTK proxies no page"))
				.ok(),
			view_transitions: webkit::FeatureSet::load(lib, &[
				c"ViewTransitions",
				c"CrossDocumentViewTransitions",
			]),
		})
	}

	/// GLib.
	pub const fn glib(&'static self) -> &'static Glib {
		&self.glib
	}

	/// The shared WebKit API.
	pub const fn webkit(&'static self) -> &'static webkit::Api {
		&self.webkit
	}

	/// Registers script message handler `name` in `world` (`None`: the
	/// page's).
	pub fn register_handler(&self, manager: *mut c_void, name: &CStr, world: Option<&CStr>) {
		let gtk = &self.gtk;
		// SAFETY: a live manager and NUL-terminated names.
		unsafe {
			match world {
				None => {
					(gtk.webkit_user_content_manager_register_script_message_handler)(
						manager,
						name.as_ptr(),
					);
				},
				Some(world) => {
					(gtk.webkit_user_content_manager_register_script_message_handler_in_world)(
						manager,
						name.as_ptr(),
						world.as_ptr(),
					);
				},
			}
		}
	}

	/// Removes handler `name` of `world`.
	pub fn unregister_handler(&self, manager: *mut c_void, name: &CStr, world: Option<&CStr>) {
		let gtk = &self.gtk;
		// SAFETY: as above.
		unsafe {
			match world {
				None => {
					(gtk.webkit_user_content_manager_unregister_script_message_handler)(
						manager,
						name.as_ptr(),
					);
				},
				Some(world) => {
					(gtk.webkit_user_content_manager_unregister_script_message_handler_in_world)(
						manager,
						name.as_ptr(),
						world.as_ptr(),
					);
				},
			}
		}
	}

	/// The `JSCValue` of a `WebKitJavascriptResult`.
	pub fn message_value(&self, result: *mut c_void) -> *mut c_void {
		// SAFETY: the live result the signal passes.
		unsafe { (self.gtk.webkit_javascript_result_get_js_value)(result) }
	}

	/// Web view `view`'s web context.
	pub fn web_context(&self, view: *mut c_void) -> *mut c_void {
		// SAFETY: a live view.
		unsafe { (self.gtk.webkit_web_view_get_context)(view) }
	}

	/// The cookie manager of `view`'s web context.
	pub fn cookie_manager(&self, view: *mut c_void) -> *mut c_void {
		// SAFETY: a live view's context.
		unsafe { (self.gtk.webkit_web_context_get_cookie_manager)(self.web_context(view)) }
	}

	/// Accepts `certificate` for `host` in `view`'s web context.
	pub fn allow_certificate(&self, view: *mut c_void, certificate: *mut c_void, host: &CStr) {
		// SAFETY: a live context, a `GTlsCertificate` and a host name.
		unsafe {
			(self.gtk.webkit_web_context_allow_tls_certificate_for_host)(
				self.web_context(view),
				certificate,
				host.as_ptr(),
			);
		}
	}

	/// Makes every page of the process see a dark or light appearance
	/// (GTK's dark preference, which WebKitGTK follows), or the preference
	/// GTK had (`None`).
	pub fn set_dark(&self, dark: Option<bool>) {
		// SAFETY: GTK's settings object and a boolean property, the lists
		// NUL-terminated.
		unsafe {
			let settings = (self.gtk.gtk_settings_get_default)();
			if settings.is_null() {
				return;
			}
			let before = self.dark.get().unwrap_or_else(|| {
				let mut before: c_int = 0;
				(self.get)(settings, PREFER_DARK.as_ptr(), &raw mut before, std::ptr::null::<c_char>());
				self.dark.set(Some(before));
				before
			});
			let value = dark.map_or(before, c_int::from);
			(self.set)(settings, PREFER_DARK.as_ptr(), value, std::ptr::null::<c_char>());
			tracing::debug!(?dark, "web appearance set");
		}
	}

	/// Puts `text` on GTK's clipboard (owned by this process), which
	/// WebKitGTK's `Paste` reads.
	pub fn stage_paste(&self, text: &str) {
		let text = glib::c_string(text);
		// SAFETY: the predefined clipboard atom; GTK copies the text.
		unsafe {
			let clipboard = (self.gtk.gtk_clipboard_get)(SELECTION_CLIPBOARD as *mut c_void);
			if clipboard.is_null() {
				tracing::warn!("GTK has no clipboard to stage a paste on");
			} else {
				(self.gtk.gtk_clipboard_set_text)(clipboard, text.as_ptr(), -1);
				tracing::debug!(bytes = text.as_bytes().len(), "web paste staged");
			}
		}
	}

	/// The web context of the persistent store kept in `dir` ([`store_dir`];
	/// made once), with its own website data manager keeping data, cookies
	/// ([`webkit::keep_cookies`]) and cache under [`store_dirs`].
	fn context(&self, dir: &str) -> Result<*mut c_void, String> {
		if let Some(&context) = self.contexts.borrow().get(dir) {
			return Ok(context as *mut c_void);
		}
		let (data_dir, cache) = store_dirs(dir);
		let path = |dir: Option<&std::path::Path>| dir.map(|d| glib::c_string(&d.to_string_lossy()));
		let (data, cache) = (path(data_dir.as_deref()), path(cache.as_deref()));
		let ptr = |s: &Option<std::ffi::CString>| s.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
		// SAFETY: the data manager type with its construct properties
		// (NUL-terminated directories, or null: WebKit's defaults), the list
		// NUL-terminated.
		let manager = unsafe {
			(self.new)(
				(self.gtk.webkit_website_data_manager_get_type)(),
				c"base-data-directory".as_ptr(),
				ptr(&data),
				c"base-cache-directory".as_ptr(),
				ptr(&cache),
				std::ptr::null::<c_char>(),
			)
		};
		if manager.is_null() {
			return Err(stencil_i18n::tr!("web_error.gtk_data_manager").into_owned());
		}
		// SAFETY: a live manager, which the context keeps a reference to;
		// ours is released.
		let context = unsafe {
			let context = (self.gtk.webkit_web_context_new_with_website_data_manager)(manager);
			self.glib.unref(manager);
			context
		};
		if context.is_null() {
			return Err(stencil_i18n::tr!("web_error.gtk_context").into_owned());
		}
		self.ready(context);
		if let Some(data) = &data_dir {
			// SAFETY: a live context, which owns its cookie manager.
			let cookies = unsafe { (self.gtk.webkit_web_context_get_cookie_manager)(context) };
			webkit::keep_cookies(&self.webkit, cookies, data);
		}
		self
			.contexts
			.borrow_mut()
			.insert(dir.to_owned(), context as usize);
		Ok(context)
	}

	/// Readies new web `context` before it starts a web process: sandboxed
	/// where the sandbox runs ([`sandboxed`]), saving its downloads
	/// ([`webkit::save_downloads`]).
	fn ready(&self, context: *mut c_void) {
		if self.sandbox {
			// SAFETY: a live context that has started no web process yet.
			unsafe { (self.gtk.webkit_web_context_set_sandbox_enabled)(context, 1) };
		}
		webkit::save_downloads(&self.glib, context);
	}

	/// Sends the connections of web `context`'s store through `proxy`, or
	/// the system's way without one.
	fn route(&self, context: *mut c_void, proxy: Option<WebProxy<'_>>) {
		let Some((settings, set)) = &self.proxy else {
			tracing::warn!("this WebKitGTK cannot proxy a page; it loads directly");
			return;
		};
		// SAFETY: a live context, which owns its manager.
		let manager = unsafe { (self.gtk.webkit_web_context_get_website_data_manager)(context) };
		webkit::with_proxy(settings, proxy, |mode, raw| {
			// SAFETY: a live manager and settings (null for the system's way),
			// which it copies.
			unsafe {
				(set.webkit_website_data_manager_set_network_proxy_settings)(manager, mode, raw);
			}
		});
	}

	/// Erases every cookie, storage and cache entry of the persistent store
	/// kept in `dir` ([`store_dir`]), then runs `then`.
	pub fn clear(&'static self, dir: &str, then: impl FnOnce() + 'static) {
		let context = match self.context(dir) {
			Ok(context) => context,
			Err(why) => {
				tracing::warn!(error = %why, "cannot erase website data");
				then();
				return;
			},
		};
		// SAFETY: a live context, which owns its manager.
		let manager = unsafe { (self.gtk.webkit_web_context_get_website_data_manager)(context) };
		webkit::clear_data(&self.webkit, &self.glib, manager, DATA_ALL, then);
	}

	/// Readies the persistent store kept in `dir` ([`store_dir`]) for a page
	/// about to load `url`: its context looks the host name up (WebKitGTK
	/// connects to no server ahead of a page). Addresses that are not `http`
	/// or `https`, and IP addresses, are ignored.
	pub fn warm(&'static self, dir: &str, url: &str) {
		let Some(origin) = crate::webengine::origin(url) else {
			return;
		};
		let Some(host) = crate::webengine::origin_host(&origin) else {
			return;
		};
		if !crate::webengine::warm_due(dir, &origin) {
			return;
		}
		let context = match self.context(dir) {
			Ok(context) => context,
			Err(why) => {
				tracing::debug!(error = %why, "cannot look a host up");
				return;
			},
		};
		let host = glib::c_string(&host);
		tracing::debug!("web engine looking a host up");
		// SAFETY: a live context and a NUL-terminated host name.
		unsafe { (self.gtk.webkit_web_context_prefetch_dns)(context, host.as_ptr()) };
	}

	/// A page keeping its data in `store` (its persistent context, or an
	/// ephemeral one of its own), loading through `proxy` when given (set
	/// on that store), in its own offscreen window, shown (at 1 × 1 px
	/// until resized).
	pub fn page(
		&'static self,
		store: WebStore<'_>,
		proxy: Option<WebProxy<'_>>,
		report: Report,
		sink: Sink,
	) -> Result<Page, String> {
		let dir = store_dir(store);
		let ephemeral = dir.is_none();
		let context = match &dir {
			Some(dir) => self.context(dir)?,
			None => {
				// SAFETY: a plain constructor; the reference is ours.
				let context = unsafe { (self.gtk.webkit_web_context_new_ephemeral)() };
				self.ready(context);
				context
			},
		};
		let rerouted = match &dir {
			Some(dir) => self.routes.change(dir, proxy),
			None => proxy.is_some(),
		};
		if rerouted {
			self.route(context, proxy);
		}
		let gtk = &self.gtk;
		// SAFETY: a live context (an ephemeral one's reference handed to the
		// view, which keeps its own); the new view's floating reference is
		// sunk into one this function owns; its settings object lives with
		// it.
		let raw = unsafe {
			let raw = (gtk.webkit_web_view_new_with_context)(context);
			if ephemeral {
				self.glib.unref(context);
			}
			if raw.is_null() {
				return Err(stencil_i18n::tr!("web_error.gtk_view").into_owned());
			}
			let raw = (self.glib.api.g_object_ref_sink)(raw);
			let settings = (self.webkit.webkit_web_view_get_settings)(raw);
			(gtk.webkit_settings_set_hardware_acceleration_policy)(settings, ACCELERATION_NEVER);
			if let Some(features) = &self.view_transitions {
				features.set_enabled(settings, false);
			}
			let extras = i32::from(crate::webview_policy().inspectable);
			(self.webkit.webkit_settings_set_enable_developer_extras)(settings, extras);
			raw
		};
		// SAFETY: a new view of this engine, whose reference is handed over.
		let view = unsafe { View::new(&self.webkit, &self.glib, raw, report, true, None) };
		let world = glib::c_string(SCRIPT_WORLD);
		let manager = view.content_manager();
		self.register_handler(manager, webkit::MEDIA_HANDLER, Some(world.as_c_str()));
		view.watch_media();
		// SAFETY: plain GTK calls on a new toplevel and the live view; the
		// window keeps a reference to the view, the view one to its
		// inspector; the handlers match their signals and use no data but
		// the engine and its table, which live for the process.
		let window = unsafe {
			let window = (gtk.gtk_offscreen_window_new)();
			if window.is_null() {
				return Err(stencil_i18n::tr!("web_error.gtk_window").into_owned());
			}
			// No mnemonic modifier: a focus-in event would otherwise ask
			// GDK's X11 input backend for the pointer state over this
			// window, whose XID field holds a cairo surface for offscreen
			// windows, and the X error (BadWindow) ends the process.
			(gtk.gtk_window_set_mnemonic_modifier)(window, 0);
			(gtk.gtk_container_add)(window, raw);
			(gtk.gtk_widget_set_size_request)(raw, 1, 1);
			let engine = (&raw const *self).cast_mut().cast();
			let option_menu: glib::Callback =
				std::mem::transmute(on_option_menu as unsafe extern "C" fn(_, _, _, _, _) -> _);
			self
				.glib
				.connect(raw, c"show-option-menu", option_menu, engine, None);
			let tooltip: glib::Callback =
				std::mem::transmute(on_query_tooltip as unsafe extern "C" fn(_, _, _, _, _, _) -> _);
			self
				.glib
				.connect(raw, c"query-tooltip", tooltip, std::ptr::null_mut(), None);
			let print: glib::Callback =
				std::mem::transmute(on_print as unsafe extern "C" fn(_, _, _) -> _);
			self
				.glib
				.connect(raw, c"print", print, std::ptr::null_mut(), None);
			let attach: glib::Callback =
				std::mem::transmute(on_inspector_attach as unsafe extern "C" fn(_, _) -> _);
			let inspector = (gtk.webkit_web_view_get_inspector)(raw);
			self
				.glib
				.connect(inspector, c"attach", attach, engine, None);
			window
		};
		let state = Box::new(State {
			gtk,
			window,
			sink,
			visible: Cell::new(true),
			dirty: Cell::new(false),
			ready: Cell::new(true),
			image: Cell::new(std::ptr::null_mut()),
		});
		let window = Window { engine: self, raw: window, state: (&raw const *state).cast_mut() };
		// SAFETY: a live window; the handler matches `damage-event` and
		// `state` lives until `Window`'s drop disconnects it.
		unsafe {
			let damage: glib::Callback =
				std::mem::transmute(on_damage as unsafe extern "C" fn(_, _, _) -> _);
			self
				.glib
				.connect(window.raw, c"damage-event", damage, window.state.cast(), None);
			(gtk.gtk_widget_show)(raw);
			(gtk.gtk_widget_show)(window.raw);
			(gtk.gtk_widget_grab_focus)(raw);
		}
		Ok(Page {
			engine: self,
			view,
			window,
			state,
			size: Cell::new(crate::DSize::splat(1.0)),
			factor: Cell::new(1.0),
			inside: Cell::new(false),
			touch: Cell::new(None),
			skew: Cell::new(0),
			press: Cell::new(0),
		})
	}
}

/// What the window's `damage-event` handler reaches.
struct State {
	/// GTK.
	gtk:     &'static Gtk,
	/// The offscreen window.
	window:  *mut c_void,
	/// Where frames go.
	sink:    Sink,
	/// The window is shown (hidden, its surface is cleared: no frames).
	visible: Cell<bool>,
	/// The page drew since the last frame delivered.
	dirty:   Cell<bool>,
	/// The presenter showed the last frame delivered (or none was).
	ready:   Cell<bool>,
	/// The image surface a surface that is no image is painted into (X11),
	/// once there was one.
	image:   Cell<*mut c_void>,
}

impl Drop for State {
	fn drop(&mut self) {
		let image = self.image.replace(std::ptr::null_mut());
		if !image.is_null() {
			// SAFETY: the image surface `readable` made, destroyed once.
			unsafe { (self.gtk.cairo_surface_destroy)(image) };
		}
	}
}

impl State {
	/// `surface` itself when it is an image surface (Wayland), else (an
	/// Xlib pixmap, X11) the page's image surface with its pixels painted
	/// in, made or remade at its size; `None` when it has none.
	///
	/// # Safety
	/// `surface` is a live cairo surface.
	unsafe fn readable(&self, surface: *mut c_void) -> Option<*mut c_void> {
		let gtk = self.gtk;
		// SAFETY: per the caller; the contexts made here are destroyed here,
		// the image surface is the state's own.
		unsafe {
			if (gtk.cairo_surface_get_type)(surface) == SURFACE_IMAGE {
				return Some(surface);
			}
			let (mut sx, mut sy) = (1.0, 1.0);
			(gtk.cairo_surface_get_device_scale)(surface, &raw mut sx, &raw mut sy);
			let (mut x0, mut y0, mut x1, mut y1) = (0.0, 0.0, 0.0, 0.0);
			let cr = (gtk.cairo_create)(surface);
			(gtk.cairo_clip_extents)(cr, &raw mut x0, &raw mut y0, &raw mut x1, &raw mut y1);
			(gtk.cairo_destroy)(cr);
			#[allow(clippy::cast_possible_truncation, reason = "whole device px of a surface")]
			let (width, height) =
				(((x1 - x0) * sx).round() as c_int, ((y1 - y0) * sy).round() as c_int);
			if width <= 0 || height <= 0 {
				return None;
			}
			let mut image = self.image.get();
			if !image.is_null()
				&& ((gtk.cairo_image_surface_get_width)(image) != width
					|| (gtk.cairo_image_surface_get_height)(image) != height)
			{
				(gtk.cairo_surface_destroy)(image);
				image = std::ptr::null_mut();
				self.image.set(image);
			}
			if image.is_null() {
				image = (gtk.cairo_image_surface_create)(FORMAT_ARGB32, width, height);
				self.image.set(image);
			}
			(gtk.cairo_surface_set_device_scale)(image, sx, sy);
			let cr = (gtk.cairo_create)(image);
			(gtk.cairo_set_source_surface)(cr, surface, -x0, -y0);
			(gtk.cairo_set_operator)(cr, OPERATOR_SOURCE);
			(gtk.cairo_paint)(cr);
			(gtk.cairo_destroy)(cr);
			Some(image)
		}
	}

	/// The page drew: delivers it now if the presenter is ready.
	fn damaged(&self) {
		self.dirty.set(true);
		if self.ready.get() {
			self.deliver();
		}
	}

	/// Hands the window's surface to the presenter (copied during the
	/// call), unless there is none yet or the window is hidden.
	fn deliver(&self) {
		if !self.visible.get() {
			return;
		}
		let gtk = self.gtk;
		// SAFETY: a live offscreen window; its surface (owned by the window)
		// is flushed before its pixels are read, all on this thread.
		unsafe {
			let surface = (gtk.gtk_offscreen_window_get_surface)(self.window);
			if surface.is_null() {
				return;
			}
			let Some(surface) = self.readable(surface) else {
				return;
			};
			let format = match (gtk.cairo_image_surface_get_format)(surface) {
				FORMAT_ARGB32 => Format::Argb8888,
				FORMAT_RGB24 => Format::Xrgb8888,
				_ => return,
			};
			(gtk.cairo_surface_flush)(surface);
			let data = (gtk.cairo_image_surface_get_data)(surface);
			let width = (gtk.cairo_image_surface_get_width)(surface);
			let height = (gtk.cairo_image_surface_get_height)(surface);
			let stride = (gtk.cairo_image_surface_get_stride)(surface);
			let (Ok(width), Ok(height), Ok(stride)) =
				(u32::try_from(width), u32::try_from(height), u32::try_from(stride))
			else {
				return;
			};
			if data.is_null() || width == 0 || height == 0 {
				return;
			}
			self.dirty.set(false);
			self.ready.set(false);
			let data = std::slice::from_raw_parts(data, stride as usize * height as usize);
			(self.sink.frame)(Frame::Shm(Shm { width, height, stride, format, data }));
		}
	}
}

/// The offscreen window, destroyed (with the view in it) on drop.
struct Window {
	/// The engine.
	engine: &'static Engine,
	/// The `GtkOffscreenWindow`.
	raw:    *mut c_void,
	/// Its `damage-event` handler's data.
	state:  *mut State,
}

impl Drop for Window {
	fn drop(&mut self) {
		// SAFETY: the toplevel GTK owns, alive until destroyed here; with the
		// handler gone nothing reads `state`.
		unsafe {
			self
				.engine
				.glib
				.disconnect_data(self.raw, self.state.cast());
			(self.engine.gtk.gtk_widget_destroy)(self.raw);
		}
	}
}

/// One WebKitGTK page.
pub struct Page {
	/// The engine.
	engine: &'static Engine,
	/// The view (dropped first, releasing its reference).
	view:   View,
	/// Its window (destroyed next, which destroys the view).
	window: Window,
	/// The damage handler's state (freed last).
	state:  Box<State>,
	/// The view's size in GTK's px ([`Self::factor`] device px each).
	size:   Cell<crate::DSize>,
	/// Device px per GTK px of the offscreen window: GDK's scale of the
	/// first monitor (2 on a monitor scaled 1.5 or 2), which WebKit renders
	/// at on top of the view's zoom.
	factor: Cell<f64>,
	/// The pointer is over the page (it was told so).
	inside: Cell<bool>,
	/// The touch driving the pointer.
	touch:  Cell<Option<i32>>,
	/// Milliseconds the events' clock runs ahead of `CLOCK_MONOTONIC`.
	skew:   Cell<u32>,
	/// The last button press's time.
	press:  Cell<u32>,
}

impl Page {
	/// The shared view.
	pub const fn view(&self) -> &View {
		&self.view
	}

	/// WebKit's snapshot of the viewport, or of the whole document (`full`),
	/// in device px (the view is device px, zoomed by the scale).
	pub fn snapshot(
		&self,
		full: bool,
		then: impl FnOnce(Result<WebViewSnapshot, String>) + 'static,
	) {
		let engine = self.engine;
		let region = if full {
			REGION_FULL_DOCUMENT
		} else {
			REGION_VISIBLE
		};
		let (callback, data) = glib::ready(move |view, result| {
			let mut error: *mut GError = std::ptr::null_mut();
			// SAFETY: the snapshot's view and result; the surface is ours
			// to destroy, the error ours to free.
			let still = unsafe {
				let surface =
					(engine.gtk.webkit_web_view_get_snapshot_finish)(view, result, &raw mut error);
				if surface.is_null() {
					Err(format!(
						"capture: {}",
						glib::take_error(&engine.glib, error, "WebKitGTK made no snapshot")
					))
				} else {
					let still = engine.still(surface);
					(engine.gtk.cairo_surface_destroy)(surface);
					still.ok_or_else(|| String::from("capture: the snapshot is no image"))
				}
			};
			then(still);
		});
		// SAFETY: a live view; WebKit calls `callback` once on this thread.
		unsafe {
			(self.engine.gtk.webkit_web_view_get_snapshot)(
				self.view.raw(),
				region,
				0,
				std::ptr::null_mut(),
				callback,
				data,
			);
		}
	}

	/// Prints the document to a PDF at `path` (GTK's print-to-file backend,
	/// paginated by the default page setup), then calls `then`.
	pub fn print_pdf(&self, path: &Path, then: impl FnOnce(Result<(), String>) + 'static) {
		/// What runs once the PDF is written (or not).
		type Printed = Box<dyn FnOnce(Result<(), String>)>;
		/// What the operation's signals reach.
		struct Printing {
			/// GLib.
			glib:   &'static Glib,
			/// Why it failed, once it did.
			failed: Option<String>,
			/// Called once it finished.
			then:   Option<Printed>,
		}
		/// `failed`: remembers why.
		unsafe extern "C" fn failed(_op: *mut c_void, error: *mut GError, data: *mut c_void) {
			// SAFETY: the operation's data and its (borrowed) error.
			unsafe {
				let printing = &mut *data.cast::<Printing>();
				let message = if error.is_null() {
					None
				} else {
					glib::text((*error).message)
				};
				printing.failed = Some(message.unwrap_or_else(|| String::from("printing failed")));
			}
		}
		/// `finished`: answers, then drops the operation.
		unsafe extern "C" fn finished(op: *mut c_void, data: *mut c_void) {
			// SAFETY: the data `print_pdf` made, freed here once: the
			// operation is done and disconnected first.
			unsafe {
				let printing = &mut *data.cast::<Printing>();
				let glib = printing.glib;
				glib.disconnect_data(op, data);
				let result = printing
					.failed
					.take()
					.map_or(Ok(()), |why| Err(format!("pdf: {why}")));
				if let Some(then) = printing.then.take() {
					then(result);
				}
				drop(Box::from_raw(data.cast::<Printing>()));
				glib.unref(op);
			}
		}
		let gtk = &self.engine.gtk;
		let uri = glib::c_string(&format!("file://{}", path.display()));
		let printing = Box::into_raw(Box::new(Printing {
			glib:   &self.engine.glib,
			failed: None,
			then:   Some(Box::new(then)),
		}));
		// SAFETY: fresh settings and operation on the live view; the
		// handlers match their signals and `printing` lives until
		// `finished`; the operation's reference is released there.
		unsafe {
			let settings = (gtk.gtk_print_settings_new)();
			(gtk.gtk_print_settings_set)(settings, c"printer".as_ptr(), c"Print to File".as_ptr());
			(gtk.gtk_print_settings_set)(settings, c"output-file-format".as_ptr(), c"pdf".as_ptr());
			(gtk.gtk_print_settings_set)(settings, c"output-uri".as_ptr(), uri.as_ptr());
			let op = (gtk.webkit_print_operation_new)(self.view.raw());
			(gtk.webkit_print_operation_set_print_settings)(op, settings);
			self.engine.glib.unref(settings);
			let on_failed: glib::Callback =
				std::mem::transmute(failed as unsafe extern "C" fn(_, _, _));
			self
				.engine
				.glib
				.connect(op, c"failed", on_failed, printing.cast(), None);
			let on_finished: glib::Callback =
				std::mem::transmute(finished as unsafe extern "C" fn(_, _));
			self
				.engine
				.glib
				.connect(op, c"finished", on_finished, printing.cast(), None);
			(gtk.webkit_print_operation_print)(op);
		}
	}

	/// Shows the page's Web Inspector, in WebKit's own inspector window
	/// ([`on_inspector_attach`] keeps it out of the offscreen one).
	pub fn inspect(&self) {
		let gtk = &self.engine.gtk;
		// SAFETY: a live view, which owns its inspector.
		unsafe {
			let inspector = (gtk.webkit_web_view_get_inspector)(self.view.raw());
			(gtk.webkit_web_inspector_show)(inspector);
		}
	}

	/// Lays out at `width` × `height` CSS px at `scale` device px per CSS
	/// px: frames are device px and the page's viewport (and
	/// `devicePixelRatio`) follow. GDK already renders the offscreen window
	/// at its own scale ([`Self::factor`]), so the view is the device-px
	/// size over it and zoomed by `scale` over it ([`view_layout`]).
	pub fn resize(&self, width: u32, height: u32, scale: f64) {
		let gtk = &self.engine.gtk;
		// SAFETY: the live window (realized when shown, as made).
		let factor = unsafe { (gtk.gtk_widget_get_scale_factor)(self.window.raw) };
		let factor = f64::from(factor.max(1));
		self.factor.set(factor);
		let (w, h, zoom) = view_layout(width, height, scale, factor);
		self.size.set(crate::DSize::new(w, h));
		// SAFETY: the live view; the offscreen window takes its size.
		#[allow(clippy::cast_possible_truncation, reason = "whole GTK px of a view")]
		unsafe {
			(gtk.gtk_widget_set_size_request)(self.view.raw(), w as c_int, h as c_int);
			(gtk.webkit_web_view_set_zoom_level)(self.view.raw(), zoom);
		}
	}

	/// Shows or hides the window: hidden, the view is unmapped, so WebKit
	/// stops drawing (and throttles the page) until shown again.
	pub fn set_visible(&self, visible: bool) {
		let gtk = &self.engine.gtk;
		let call = if visible {
			gtk.gtk_widget_show
		} else {
			gtk.gtk_widget_hide
		};
		self.state.visible.set(visible);
		// SAFETY: the live window.
		unsafe { call(self.window.raw) };
	}

	/// The offscreen view's size in GDK coordinates, as its IME sees it.
	pub fn input_size(&self) -> crate::DSize {
		self.size.get()
	}

	/// Gives the view keyboard focus and its window the focus a focused
	/// toplevel has (`true`), or takes the window's away.
	pub fn set_focused(&self, focused: bool) {
		let gtk = &self.engine.gtk;
		if focused {
			// SAFETY: the live view.
			unsafe { (gtk.gtk_widget_grab_focus)(self.view.raw()) };
		}
		let Some(event) = self.event(kind::FOCUS, self.window.raw, false) else {
			return;
		};
		// SAFETY: a focus-change event.
		unsafe { (*event.cast::<FocusEvent>()).focus_in = i16::from(focused) };
		self.send(event);
	}

	/// Feeds `input` to the page as GDK events. Touches drive the pointer
	/// (the first finger down presses the left button), as GDK does for
	/// widgets without touch support: WebKitGTK only takes touch events
	/// from a seat with a touchscreen, which GDK's connection may not have.
	pub fn input(&self, input: &Input) {
		// Positions and travel come in device px; GDK's are its own px.
		let factor = self.factor.get();
		match *input {
			Input::Motion { x, y, buttons, held } => {
				let (x, y) = (x / factor, y / factor);
				if !self.inside.replace(true) {
					self.crossing(kind::ENTER, x, y);
				}
				let Some(event) = self.event(kind::MOTION, self.view.raw(), true) else {
					return;
				};
				// SAFETY: a motion event.
				unsafe {
					let motion = &mut *event.cast::<MotionEvent>();
					motion.time = self.clock();
					(motion.x, motion.y) = (x, y);
					motion.state = state(held, buttons);
					(motion.x_root, motion.y_root) = (x, y);
				}
				self.send(event);
			},
			Input::Button { x, y, button, pressed, buttons, clicks, held } => {
				let (number, bit) = match button {
					PointerButton::Primary => (1, 1),
					PointerButton::Secondary => (3, 2),
					PointerButton::Auxiliary => (2, 4),
					PointerButton::Back => (8, 8),
					PointerButton::Forward => (9, 16),
				};
				let kind = if pressed { kind::PRESS } else { kind::RELEASE };
				let time = if pressed {
					self.press_time(clicks)
				} else {
					self.clock()
				};
				let before = if pressed {
					buttons & !bit
				} else {
					buttons | bit
				};
				let (x, y) = (x / factor, y / factor);
				let Some(event) = self.event(kind, self.view.raw(), true) else {
					return;
				};
				// SAFETY: a button event.
				unsafe {
					let press = &mut *event.cast::<ButtonEvent>();
					press.time = time;
					(press.x, press.y) = (x, y);
					press.state = state(held, before);
					press.button = number;
					(press.x_root, press.y_root) = (x, y);
				}
				self.send(event);
			},
			Input::Leave => {
				if self.inside.replace(false) {
					self.crossing(kind::LEAVE, -1.0, -1.0);
				}
			},
			Input::Scroll { step: WheelStep::End, .. } => {},
			Input::Scroll { x, y, dx, dy, held, .. } => {
				// WebKitGTK takes a smooth scroll's deltas as wheel ticks,
				// not the view px `dx` and `dy` are (WPE WebKit's unit).
				let Some(event) = self.event(kind::SCROLL, self.view.raw(), true) else {
					return;
				};
				let size = self.size.get();
				let (width, height) = (size.w, size.h);
				let (x, y, dx, dy) = (x / factor, y / factor, dx / factor, dy / factor);
				// SAFETY: a scroll event; its device, when set, is the
				// seat's live pointer.
				unsafe {
					let scroll = &mut *event.cast::<ScrollEvent>();
					scroll.time = self.clock();
					(scroll.x, scroll.y) = (x, y);
					(scroll.x_root, scroll.y_root) = (x, y);
					scroll.state = state(held, 0);
					scroll.direction = SCROLL_SMOOTH;
					// What WebKitGTK reads as `hasPreciseScrollingDeltas`.
					let mouse = scroll.device.is_null()
						|| (self.engine.gtk.gdk_device_get_source)(scroll.device) == SOURCE_MOUSE;
					let view_steps = self.engine.steps && mouse;
					scroll.delta_x = wheel_ticks(dx, width, view_steps);
					scroll.delta_y = wheel_ticks(dy, height, view_steps);
				}
				self.send(event);
			},
			Input::Key { code, sym, pressed, ref text, held } => {
				let kind = if pressed {
					kind::KEY_PRESS
				} else {
					kind::KEY_RELEASE
				};
				let Some(event) = self.event(kind, self.window.raw, false) else {
					return;
				};
				let text = glib::c_string(text.as_deref().unwrap_or_default());
				// SAFETY: a key event, which frees the copied text.
				unsafe {
					let key = &mut *event.cast::<KeyEvent>();
					key.time = self.clock();
					key.state = state(held, 0);
					key.keyval = sym;
					key.string = (self.engine.gtk.g_strdup)(text.as_ptr());
					key.length = c_int::try_from(text.as_bytes().len()).unwrap_or(0);
					key.hardware_keycode = u16::try_from(code + 8).unwrap_or(0);
				}
				self.send(event);
			},
			Input::Touch { id, phase, x, y } => {
				let held = Held::default();
				let button = |pressed: bool| Input::Button {
					x,
					y,
					button: PointerButton::Primary,
					pressed,
					buttons: u8::from(pressed),
					clicks: 1,
					held,
				};
				match phase {
					TouchPhase::Down if self.touch.get().is_none() => {
						self.touch.set(Some(id));
						self.input(&Input::Motion { x, y, buttons: 0, held });
						self.input(&button(true));
					},
					TouchPhase::Motion if self.touch.get() == Some(id) => {
						self.input(&Input::Motion { x, y, buttons: 1, held });
					},
					TouchPhase::Up if self.touch.get() == Some(id) => {
						self.touch.set(None);
						self.input(&button(false));
					},
					_ => {},
				}
			},
		}
	}

	/// The presenter showed the last frame: the next goes out now if the
	/// page drew meanwhile.
	pub fn frame_done(&self) {
		self.state.ready.set(true);
		if self.state.dirty.get() {
			self.state.deliver();
		}
	}

	/// Nothing to release: frames are copied while delivered.
	#[allow(clippy::unused_self, reason = "both engines' pages take it")]
	pub const fn release(&self, _key: usize) {}

	/// A new event of `kind` on `window`'s `GdkWindow`, with the seat's
	/// pointer (`pointer`) or keyboard as its device, if there is a seat;
	/// `None` while the window is unrealized.
	fn event(&self, kind: c_int, widget: *mut c_void, pointer: bool) -> Option<*mut c_void> {
		let gtk = &self.engine.gtk;
		// SAFETY: a live widget; the event takes a reference to the window
		// (`gdk_event_free` releases it); the device is the default
		// display's (a seat-less display gives none).
		unsafe {
			let window = (gtk.gtk_widget_get_window)(widget);
			if window.is_null() {
				return None;
			}
			let event = (gtk.gdk_event_new)(kind);
			let any = &mut *event.cast::<FocusEvent>();
			any.window = (self.engine.glib.api.g_object_ref)(window);
			any.send_event = 1;
			let display = (gtk.gdk_display_get_default)();
			let seat = if display.is_null() {
				std::ptr::null_mut()
			} else {
				(gtk.gdk_display_get_default_seat)(display)
			};
			if !seat.is_null() {
				let device = if pointer {
					(gtk.gdk_seat_get_pointer)(seat)
				} else {
					(gtk.gdk_seat_get_keyboard)(seat)
				};
				if !device.is_null() {
					(gtk.gdk_event_set_device)(event, device);
				}
			}
			Some(event)
		}
	}

	/// Sends an enter or leave event at `(x, y)`.
	fn crossing(&self, kind: c_int, x: f64, y: f64) {
		let Some(event) = self.event(kind, self.view.raw(), true) else {
			return;
		};
		// SAFETY: a crossing event.
		unsafe {
			let crossing = &mut *event.cast::<CrossingEvent>();
			crossing.time = self.clock();
			(crossing.x, crossing.y) = (x, y);
			(crossing.x_root, crossing.y_root) = (x, y);
			crossing.detail = NOTIFY_NONLINEAR;
		}
		self.send(event);
	}

	/// Dispatches `event` as if GDK had read it, then frees it. On X11 the
	/// handlers may query the seat's pointer against a window the server has
	/// already destroyed (a page moved or recreated while a driver played
	/// input): that `BadWindow` is ignored instead of GDK's default handler
	/// ending the app (tern-sdk#275). Elsewhere the trap does nothing.
	fn send(&self, event: *mut c_void) {
		let gtk = &self.engine.gtk;
		// SAFETY: a complete event this page made and owns; the trap is
		// pushed and popped around it on the main thread.
		unsafe {
			(gtk.gdk_error_trap_push)();
			(gtk.gtk_main_do_event)(event);
			(gtk.gdk_error_trap_pop_ignored)();
			(gtk.gdk_event_free)(event);
		}
	}

	/// The events' clock: `CLOCK_MONOTONIC` in milliseconds (GDK's 32 bits,
	/// wrapping), plus the skew presses added.
	fn clock(&self) -> u32 {
		#[allow(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "GDK's wrapping milliseconds"
		)]
		let ms = (now() * 1000.0) as u64 as u32;
		ms.wrapping_add(self.skew.get())
	}

	/// A press's time, such that WebKitGTK (which counts clicks itself, by
	/// GTK's double-click time) counts what the host did: a first click
	/// within the double-click time of the last press moves the clock past
	/// it.
	fn press_time(&self, clicks: u32) -> u32 {
		let mut time = self.clock();
		let since = time.wrapping_sub(self.press.get());
		if clicks <= 1 {
			let double = self.double_click_time();
			if since < double {
				self
					.skew
					.update(|skew| skew.wrapping_add(double - since + 1));
				time = self.clock();
			}
		}
		self.press.set(time);
		time
	}

	/// GTK's double-click time in milliseconds.
	fn double_click_time(&self) -> u32 {
		let mut time: c_int = 400;
		// SAFETY: GTK's settings object and an `int` property, the list
		// NUL-terminated.
		unsafe {
			let settings = (self.engine.gtk.gtk_settings_get_default)();
			if !settings.is_null() {
				(self.engine.get)(
					settings,
					c"gtk-double-click-time".as_ptr(),
					&raw mut time,
					std::ptr::null::<c_char>(),
				);
			}
		}
		u32::try_from(time).unwrap_or(0)
	}
}

impl Engine {
	/// The pixels of cairo image `surface` as premultiplied RGBA.
	///
	/// # Safety
	/// `surface` is a live cairo surface.
	unsafe fn still(&self, surface: *mut c_void) -> Option<WebViewSnapshot> {
		let gtk = &self.gtk;
		// SAFETY: per the caller; the pixels are read after a flush.
		unsafe {
			if (gtk.cairo_surface_get_type)(surface) != SURFACE_IMAGE {
				return None;
			}
			let format = (gtk.cairo_image_surface_get_format)(surface);
			if format != FORMAT_ARGB32 && format != FORMAT_RGB24 {
				return None;
			}
			(gtk.cairo_surface_flush)(surface);
			let width = u32::try_from((gtk.cairo_image_surface_get_width)(surface)).ok()?;
			let height = u32::try_from((gtk.cairo_image_surface_get_height)(surface)).ok()?;
			let stride = usize::try_from((gtk.cairo_image_surface_get_stride)(surface)).ok()?;
			let data = (gtk.cairo_image_surface_get_data)(surface);
			if data.is_null() || width == 0 || height == 0 {
				return None;
			}
			let bytes = std::slice::from_raw_parts(data, stride * height as usize);
			let opaque = format == FORMAT_RGB24;
			let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
			for row in bytes.chunks_exact(stride) {
				for px in row[..width as usize * 4].as_chunks::<4>().0 {
					let alpha = if opaque { 255 } else { px[3] };
					rgba.extend_from_slice(&[px[2], px[1], px[0], alpha]);
				}
			}
			Some(WebViewSnapshot { width, height, rgba })
		}
	}
}

/// GDK's modifier state for `held` and the `buttons` down.
fn state(held: Held, buttons: Buttons) -> c_uint {
	let bits = [
		(held.shift, mask::SHIFT),
		(held.ctrl, mask::CONTROL),
		(held.alt, mask::ALT),
		(held.meta, mask::META),
		(buttons & 1 != 0, mask::LEFT),
		(buttons & 2 != 0, mask::RIGHT),
		(buttons & 4 != 0, mask::MIDDLE),
	];
	bits
		.iter()
		.filter(|(on, _)| *on)
		.fold(0, |state, (_, bit)| state | bit)
}

/// The view's size in GTK px and its zoom for a page laid out at `width` ×
/// `height` CSS px at `scale` device px per CSS px in an offscreen window
/// GDK renders at `factor` device px per GTK px: the device-px size over
/// `factor` (whole px, at least 1), zoomed by `scale` over `factor`, so
/// WebKit's own scale times the zoom is `scale` again and nothing renders
/// at more px than the frames show.
fn view_layout(width: u32, height: u32, scale: f64, factor: f64) -> (f64, f64, f64) {
	let view = |css: u32| (f64::from(css) * scale / factor).round().max(1.0);
	(view(width), view(height), scale / factor)
}

/// The smooth-scroll delta (wheel ticks) that WebKitGTK turns into `px`
/// view px of travel along an axis `view` px long: it scales each tick by
/// a line step, [`LINE_STEP`] before 2.42 and for precise devices, since
/// then a mouse's [`line_step`] (`view_steps`).
fn wheel_ticks(px: f64, view: f64, view_steps: bool) -> f64 {
	px / if view_steps {
		line_step(view)
	} else {
		LINE_STEP
	}
}

/// The window's `damage-event`: the page drew into the offscreen surface.
unsafe extern "C" fn on_damage(
	_window: *mut c_void,
	_event: *mut c_void,
	data: *mut c_void,
) -> c_int {
	// SAFETY: the data connected with the handler, alive while connected.
	unsafe { (*data.cast::<State>()).damaged() };
	0
}

/// `show-option-menu`: a `<select>`'s pop-up. GTK's cannot show from an
/// offscreen window, so the page draws the list over itself
/// ([`OPTION_MENU`]) and the item picked there is activated
/// ([`OptionMenu`]).
unsafe extern "C" fn on_option_menu(
	view: *mut c_void,
	menu: *mut c_void,
	_event: *mut c_void,
	rect: *const Rectangle,
	data: *mut c_void,
) -> c_int {
	use std::fmt::Write as _;

	use super::webkit::json_string;

	// SAFETY: the engine connected with the handler (it lives for the
	// process), the live view and menu WebKit passes, its items (owned by
	// the menu) and the select's rectangle, alive for the emission.
	unsafe {
		let engine = &*data.cast::<Engine>();
		let gtk = &engine.gtk;
		let count = (gtk.webkit_option_menu_get_n_items)(menu);
		if count == 0 || rect.is_null() {
			(gtk.webkit_option_menu_close)(menu);
			return 1;
		}
		let mut items = String::from("[");
		for index in 0..count {
			let item = (gtk.webkit_option_menu_get_item)(menu, index);
			if index > 0 {
				items.push(',');
			}
			let label = glib::text((gtk.webkit_option_menu_item_get_label)(item)).unwrap_or_default();
			let tip = glib::text((gtk.webkit_option_menu_item_get_tooltip)(item)).unwrap_or_default();
			let _ = write!(
				items,
				r#"{{"l":{},"t":{},"g":{},"c":{},"e":{},"s":{}}}"#,
				json_string(&label),
				json_string(&tip),
				(gtk.webkit_option_menu_item_is_group_label)(item) != 0,
				(gtk.webkit_option_menu_item_is_group_child)(item) != 0,
				(gtk.webkit_option_menu_item_is_enabled)(item) != 0,
				(gtk.webkit_option_menu_item_is_selected)(item) != 0,
			);
		}
		items.push(']');
		// The rectangle is in the view's units, the page's CSS pixels zoomed.
		let zoom = (gtk.webkit_web_view_get_zoom_level)(view);
		let zoom = if zoom > 0.0 { zoom } else { 1.0 };
		let rect = &*rect;
		let css = |units: c_int| (f64::from(units) / zoom).to_string();
		let (x, y, width, height) = (css(rect.x), css(rect.y), css(rect.width), css(rect.height));
		let open = Rc::new(OptionMenu {
			engine,
			menu: (engine.glib.api.g_object_ref)(menu),
			done: Cell::new(false),
		});
		let closed: glib::Callback =
			std::mem::transmute(on_option_menu_closed as unsafe extern "C" fn(_, _));
		engine.glib.connect(
			menu,
			c"close",
			closed,
			Rc::into_raw(Rc::clone(&open)).cast_mut().cast(),
			Some(drop_option_menu),
		);
		let arguments = [
			(c"items", items.as_str()),
			(c"x", x.as_str()),
			(c"y", y.as_str()),
			(c"w", width.as_str()),
			(c"h", height.as_str()),
		];
		run_isolated(engine, view, OPTION_MENU, &arguments, move |answer| {
			let item = match answer {
				Ok(answer) => answer.and_then(|index| index.parse::<c_uint>().ok()),
				Err(why) => {
					tracing::debug!(error = %why, "a select's pop-up failed to show");
					None
				},
			};
			open.end(item.filter(|&item| item < count));
		});
	}
	1
}

/// The body showing a `<select>`'s pop-up in the page ([`on_option_menu`]):
/// its `items` (JSON: label, tooltip, group label, in a group, enabled,
/// selected) in a list under (or above) the select's box `x`, `y`, `w`,
/// `h` (CSS pixels in the viewport), in the top layer, in a closed shadow
/// root. A click, Enter or Space picks an item, the arrows, Home, End,
/// Page Up, Page Down and typing its first letters move to one; Esc, Tab, a
/// press elsewhere, scrolling, resizing, the page losing focus or the
/// select losing it close the list. Answers the index picked, or `""`.
const OPTION_MENU: &str = r"
const list = JSON.parse(items);
const at = { x: Number(x), y: Number(y), w: Number(w), h: Number(h) };
if (typeof globalThis.__stencilOptionMenu === 'function') globalThis.__stencilOptionMenu(null);
const doc = document;
const parent = doc.documentElement;
if (!parent) return '';
return await new Promise((resolve) => {
	const host = doc.createElement('div');
	const root = host.attachShadow({ mode: 'closed' });
	const menu = doc.createElement('div');
	const css = (element, properties) => {
		for (const [name, value] of Object.entries(properties)) element.style.setProperty(name, value, 'important');
	};
	const pickable = (index) => !!list[index] && list[index].e && !list[index].g;
	const step = (from, delta) => {
		for (let index = from + delta; index >= 0 && index < list.length; index += delta) {
			if (pickable(index)) return index;
		}
		return from;
	};
	const anchor = doc.activeElement;
	let open = true;
	let frame = 0;
	let current = -1;
	let typed = '';
	let typedAt = 0;
	const finish = (index) => {
		if (!open) return;
		open = false;
		cancelAnimationFrame(frame);
		removeEventListener('keydown', onKey, true);
		removeEventListener('pointerdown', onOutside, true);
		removeEventListener('scroll', onClose, true);
		removeEventListener('resize', onClose);
		removeEventListener('blur', onClose);
		if (globalThis.__stencilOptionMenu === finish) globalThis.__stencilOptionMenu = undefined;
		host.remove();
		resolve(index === null || !pickable(index) ? '' : String(index));
	};
	const onClose = () => finish(null);
	const onOutside = (event) => {
		if (!event.composedPath().includes(host)) finish(null);
	};
	const mark = (index, reveal) => {
		if (index === current) return;
		if (current >= 0) css(rows[current], { background: 'transparent' });
		current = index;
		if (current < 0) return;
		css(rows[current], { background: 'light-dark(#dce6f7, #3b4d6b)' });
		if (reveal) rows[current].scrollIntoView({ block: 'nearest' });
	};
	const onKey = (event) => {
		if (event.isComposing) return;
		const key = event.key;
		if (key === 'Tab') return finish(null);
		if (event.ctrlKey || event.metaKey) return;
		event.preventDefault();
		event.stopImmediatePropagation();
		const recent = performance.now() - typedAt < 1000;
		switch (key) {
			case 'Escape':
				return finish(null);
			case 'Enter':
				return finish(current);
			case ' ':
				if (typed && recent) break;
				return finish(current);
			case 'ArrowDown':
			case 'ArrowUp':
				if (event.altKey) return finish(current);
				return mark(step(current, key === 'ArrowDown' ? 1 : -1), true);
			case 'Home':
				return mark(step(-1, 1), true);
			case 'End':
				return mark(step(list.length, -1), true);
			case 'PageDown':
			case 'PageUp': {
				let to = current;
				for (let n = 0; n < 10; n++) to = step(to, key === 'PageDown' ? 1 : -1);
				return mark(to, true);
			}
		}
		if (key.length !== 1 || event.altKey) return;
		typed = recent ? typed + key.toLowerCase() : key.toLowerCase();
		typedAt = performance.now();
		const start = Math.max(typed.length > 1 ? current : current + 1, 0);
		for (let n = 0; n < list.length; n++) {
			const index = (start + n) % list.length;
			if (pickable(index) && list[index].l.trim().toLowerCase().startsWith(typed)) return mark(index, true);
		}
	};
	css(host, {
		all: 'initial',
		display: 'block',
		position: 'fixed',
		left: '0',
		top: '0',
		right: 'auto',
		bottom: 'auto',
		width: '0',
		height: '0',
		margin: '0',
		padding: '0',
		border: '0',
		overflow: 'visible',
		background: 'transparent',
		'z-index': '2147483647',
		'color-scheme': 'light dark',
	});
	menu.setAttribute('role', 'listbox');
	css(menu, {
		position: 'fixed',
		'box-sizing': 'border-box',
		'min-width': at.w + 'px',
		'max-width': Math.max(at.w, innerWidth - 8) + 'px',
		'overflow-x': 'hidden',
		'overflow-y': 'auto',
		margin: '0',
		padding: '4px 0',
		background: 'light-dark(#ffffff, #2d2d2d)',
		color: 'light-dark(#1f1f1f, #ececec)',
		border: '1px solid light-dark(rgb(0 0 0 / 0.18), rgb(255 255 255 / 0.14))',
		'border-radius': '6px',
		'box-shadow': '0 4px 16px rgb(0 0 0 / 0.25)',
		font: '13px/1.4 system-ui, sans-serif',
		'white-space': 'nowrap',
		'user-select': 'none',
		cursor: 'default',
	});
	const rows = list.map((item, index) => {
		const row = doc.createElement('div');
		if (!item.g && !item.e && !item.l.trim()) {
			css(row, { height: '1px', margin: '4px 0', background: 'light-dark(rgb(0 0 0 / 0.12), rgb(255 255 255 / 0.12))' });
			return row;
		}
		row.textContent = item.l || '\u00a0';
		if (item.t) row.title = item.t;
		row.setAttribute('role', item.g ? 'presentation' : 'option');
		row.setAttribute('aria-selected', String(!!item.s));
		if (!item.g && !item.e) row.setAttribute('aria-disabled', 'true');
		css(row, {
			padding: '3px 12px 3px ' + (item.c ? 24 : 12) + 'px',
			'font-weight': item.g ? '600' : 'normal',
			opacity: item.e || item.g ? '1' : '0.45',
			overflow: 'hidden',
			'text-overflow': 'ellipsis',
		});
		if (pickable(index)) {
			row.addEventListener('pointermove', () => mark(index, false));
			row.addEventListener('click', () => finish(index));
		}
		return row;
	});
	menu.append(...rows);
	// Presses in the list keep the focus on the select.
	menu.addEventListener('pointerdown', (event) => event.preventDefault());
	menu.addEventListener('mousedown', (event) => event.preventDefault());
	root.append(menu);
	parent.append(host);
	if (typeof host.showPopover === 'function') {
		host.popover = 'manual';
		try {
			host.showPopover();
		} catch {}
	}
	const below = innerHeight - (at.y + at.h) - 4;
	const above = at.y - 4;
	const natural = menu.scrollHeight + 2;
	const down = natural <= below || below >= above;
	const room = Math.max(32, down ? below : above);
	css(menu, {
		'max-height': room + 'px',
		top: (down ? at.y + at.h : Math.max(4, at.y - Math.min(natural, room))) + 'px',
		left: Math.max(4, Math.min(at.x, innerWidth - menu.offsetWidth - 4)) + 'px',
	});
	const chosen = list.findIndex((item, index) => item.s && pickable(index));
	mark(chosen >= 0 ? chosen : step(-1, 1), true);
	globalThis.__stencilOptionMenu = finish;
	addEventListener('keydown', onKey, true);
	addEventListener('pointerdown', onOutside, true);
	addEventListener('scroll', onClose, true);
	addEventListener('resize', onClose);
	addEventListener('blur', onClose);
	const watch = () => {
		if (anchor && (!anchor.isConnected || doc.activeElement !== anchor)) return finish(null);
		frame = requestAnimationFrame(watch);
	};
	frame = requestAnimationFrame(watch);
});
";

/// GDK's `GdkRectangle`.
#[repr(C)]
struct Rectangle {
	/// Left edge.
	x:      c_int,
	/// Top edge.
	y:      c_int,
	/// Width.
	width:  c_int,
	/// Height.
	height: c_int,
}

/// A `<select>`'s pop-up the page shows ([`on_option_menu`]), until it is
/// answered or WebKit closes it first (the select lost focus or went away).
struct OptionMenu {
	/// The engine.
	engine: &'static Engine,
	/// The `WebKitOptionMenu` (a reference of ours).
	menu:   *mut c_void,
	/// Answered or closed: WebKit hears no more of it.
	done:   Cell<bool>,
}

impl OptionMenu {
	/// Handler data identifying this pop-up's `close` handler.
	const fn data(&self) -> *mut c_void {
		std::ptr::from_ref(self).cast_mut().cast()
	}

	/// Activates `item`, or closes the menu without a choice, unless it
	/// ended already.
	fn end(&self, item: Option<c_uint>) {
		if self.done.replace(true) {
			return;
		}
		let (gtk, glib) = (&self.engine.gtk, &self.engine.glib);
		// SAFETY: our reference keeps the menu alive; with this handler
		// gone first, the close below reaches only WebKit's.
		unsafe {
			glib.disconnect_data(self.menu, self.data());
			match item {
				Some(item) => (gtk.webkit_option_menu_activate_item)(self.menu, item),
				None => (gtk.webkit_option_menu_close)(self.menu),
			}
		}
	}
}

impl Drop for OptionMenu {
	fn drop(&mut self) {
		// SAFETY: the reference taken in `on_option_menu`, released once.
		unsafe { self.engine.glib.unref(self.menu) };
	}
}

/// The menu's `close`: WebKit closed the pop-up itself; the page's list
/// goes on its own ([`OPTION_MENU`]), and an answer it gives is dropped.
unsafe extern "C" fn on_option_menu_closed(_menu: *mut c_void, data: *mut c_void) {
	// SAFETY: `data` is the `Rc` handed to the handler, alive while it is
	// connected; a strong count of this call's own keeps it alive past the
	// disconnect, which drops the handler's.
	unsafe {
		Rc::increment_strong_count(data.cast::<OptionMenu>());
		let open = Rc::from_raw(data.cast::<OptionMenu>());
		if !open.done.replace(true) {
			open.engine.glib.disconnect_data(open.menu, open.data());
		}
	}
}

/// Drops the `close` handler's `Rc` ([`on_option_menu`]).
unsafe extern "C" fn drop_option_menu(data: *mut c_void) {
	// SAFETY: the `Rc` handed to the handler, dropped once by GLib.
	drop(unsafe { Rc::from_raw(data.cast::<OptionMenu>()) });
}

/// Runs async function `body` in the main frame of `view` in the app's
/// script world ([`SCRIPT_WORLD`]), out of the page's scripts' reach, with
/// string `arguments` (its variables), then `then` with the string it
/// answers (`None` for another value), or why it failed.
fn run_isolated(
	engine: &'static Engine,
	view: *mut c_void,
	body: &str,
	arguments: &[(&CStr, &str)],
	then: impl FnOnce(Result<Option<String>, String>) + 'static,
) {
	let (api, glib) = (&engine.webkit, &engine.glib);
	let (callback, data) = glib::ready(move |view, result| {
		let mut error: *mut GError = std::ptr::null_mut();
		// SAFETY: the call's view and result; the value and error are ours
		// to release.
		let answer = unsafe {
			let value = (api.webkit_web_view_call_async_javascript_function_finish)(
				view,
				result,
				&raw mut error,
			);
			if value.is_null() {
				Err(glib::take_error(glib, error, "the script failed"))
			} else {
				let text = if (api.jsc_value_is_string)(value) != 0 {
					glib::take_text(glib, (api.jsc_value_to_string)(value))
				} else {
					None
				};
				glib.unref(value);
				Ok(text)
			}
		};
		then(answer);
	});
	let body = glib::c_string(body);
	let world = glib::c_string(SCRIPT_WORLD);
	let g = &glib.api;
	// SAFETY: a live view; the arguments dictionary is built (WebKit copies
	// the keys; each value is floating, taken by the dictionary), sunk, read
	// during the call and released; WebKit calls `callback` once.
	unsafe {
		let dict = (g.g_variant_dict_new)(std::ptr::null_mut());
		for (key, value) in arguments {
			let value = glib::c_string(value);
			(g.g_variant_dict_insert_value)(
				dict,
				key.as_ptr(),
				(g.g_variant_new_string)(value.as_ptr()),
			);
		}
		let arguments = (g.g_variant_ref_sink)((g.g_variant_dict_end)(dict));
		(g.g_variant_dict_unref)(dict);
		(api.webkit_web_view_call_async_javascript_function)(
			view,
			body.as_ptr(),
			-1,
			arguments,
			world.as_ptr(),
			std::ptr::null(),
			std::ptr::null_mut(),
			callback,
			data,
		);
		(g.g_variant_unref)(arguments);
	}
}

/// `print` (a page's `window.print()`): handled by doing nothing, so
/// WebKitGTK's default handler never runs its modal print dialog, whose
/// nested main loop would stall the host's loop (programmatic prints, such
/// as [`Page::print_pdf`]'s, do not emit it).
const unsafe extern "C" fn on_print(
	_view: *mut c_void,
	_operation: *mut c_void,
	_data: *mut c_void,
) -> c_int {
	1
}

/// The inspector's `attach`: WebKit docks the inspector into a view large
/// enough (by default, and from the inspector's dock button), which here
/// is inside the offscreen window, where it would get no input. Handled,
/// so WebKit docks nothing, and undone on the next idle
/// ([`detach_inspector`]): detaching a shown inspector opens it in WebKit's
/// own window, and makes later opens start there.
unsafe extern "C" fn on_inspector_attach(inspector: *mut c_void, data: *mut c_void) -> c_int {
	// SAFETY: `data` is the engine, which lives for the process; the source
	// owns a reference to the live inspector, released when it goes, so a
	// page closed meanwhile leaves it valid.
	unsafe {
		let api = &(*data.cast::<Engine>()).glib.api;
		(api.g_idle_add_full)(
			PRIORITY_DEFAULT_IDLE,
			detach_inspector,
			(api.g_object_ref)(inspector),
			Some(api.g_object_unref),
		);
	}
	1
}

/// Detaches inspector `data` ([`on_inspector_attach`]), once.
unsafe extern "C" fn detach_inspector(data: *mut c_void) -> c_int {
	if let Some(super::engine::Engine::Gtk(engine)) = super::engine::Engine::loaded() {
		// SAFETY: the inspector the source holds a reference to.
		unsafe { (engine.gtk.webkit_web_inspector_detach)(data) };
	}
	0
}

/// `query-tooltip`: no tooltip (it cannot show from an offscreen window).
const unsafe extern "C" fn on_query_tooltip(
	_widget: *mut c_void,
	_x: c_int,
	_y: c_int,
	_keyboard: c_int,
	_tooltip: *mut c_void,
	_data: *mut c_void,
) -> c_int {
	0
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_wheel_notch_scrolls_a_page_by_its_own_travel() {
		// One 53 px notch over an 800 px tall page, which WebKitGTK steps
		// by 86 px a tick (800^(2/3) = 86.2), and by 40 px before 2.42.
		assert!((wheel_ticks(53.0, 800.0, true) * 86.0 - 53.0).abs() < 1e-9);
		assert!((wheel_ticks(53.0, 800.0, false) * LINE_STEP - 53.0).abs() < 1e-9);
		assert!((wheel_ticks(-15.0, 1080.0, true) * 105.0 + 15.0).abs() < 1e-9);
		// A view not laid out yet has no size to step by.
		assert!((wheel_ticks(53.0, 0.0, true) * LINE_STEP - 53.0).abs() < 1e-9);
	}

	#[test]
	fn a_page_renders_at_its_scale_whatever_gdk_scales_the_window_by() {
		// A monitor at 1.5 that GDK scales by 2: 800 × 600 CSS px are
		// 1200 × 900 device px, a 600 × 450 view zoomed by 0.75.
		assert_eq!(view_layout(800, 600, 1.5, 2.0), (600.0, 450.0, 0.75));
		let (w, _, zoom) = view_layout(800, 600, 1.5, 2.0);
		assert_eq!((w * 2.0, 2.0 * zoom), (1200.0, 1.5), "1200 px frames, devicePixelRatio 1.5");
		// GDK at 1: the view is the device px, zoomed by the scale.
		assert_eq!(view_layout(800, 600, 1.5, 1.0), (1200.0, 900.0, 1.5));
		// Never under one px.
		assert_eq!(view_layout(0, 1, 0.25, 2.0).0, 1.0);
	}
}
