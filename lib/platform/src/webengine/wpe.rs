//! WPE WebKit through libwpe and WPEBackend-fdo's exportable view backend
//! where both are installed (WPE WebKit's legacy API), else through WPE
//! Platform (2.54 and later, [`super::wpe_platform`]): the web process
//! draws into buffers the backend's nested compositor hands over (GPU
//! buffers when EGL on the host's display server imports `linux-dmabuf` and
//! the presenter takes them — the compositor's `zwp_linux_dmabuf_v1` on
//! Wayland, reading them back on X11 — else shared memory, which the web
//! process then fills with software rendering); input goes in through
//! libwpe's events (WPE Platform's). Each persistent store is a
//! `WebKitNetworkSession` with its data and cache under the app's
//! directories ([`store_dir`]); a private page has an ephemeral session of
//! its own.
//!
//! WPE WebKit always composites and reads none of WebKitGTK's switches, so
//! `WEBKIT_DISABLE_COMPOSITING_MODE` and `WEBKIT_DISABLE_DMABUF_RENDERER`
//! (set to anything but `0`) are honored here: they keep the web process
//! off GPU buffers, as they keep WebKitGTK's pages off the GPU.
//!
//! ABKit's Linux build brings the libraries it links (GLib, HarfBuzz,
//! libsoup, ICU, …) in its `lib/`. Once it is loaded, every library loaded
//! after it that links one of them by soname gets ABKit's copy, so another
//! engine loaded after it would run on ABKit's libraries: an ABKit that
//! loads but serves no pages leaves the process without an engine
//! ([`Unavailable::Kept`]).
//!
//! WPE WebKit has no Web Inspector in a window, only its inspector server,
//! which it starts when `WEBKIT_INSPECTOR_HTTP_SERVER` (`ADDRESS:PORT`) is
//! set; the host never sets it (any local process could drive pages through
//! the server), and inspecting a page points at the server when the app was
//! started with it ([`inspector`]).

use std::{
	cell::{Cell, RefCell},
	collections::HashMap,
	ffi::{CStr, c_char, c_int, c_uint, c_void},
	path::PathBuf,
	rc::Rc,
};

#[cfg(target_os = "linux")]
use stencil_input::Held;

use super::{
	Routes,
	engine::{Caps, Input, Sink, store_dir, store_dirs},
	glib::{self, Glib},
	webkit::{self, Report, View},
	wpe_platform::{self, Platform},
};
#[cfg(target_os = "linux")]
use super::{
	engine::{Buttons, Dmabuf, Format, Frame, Plane, Shm, TouchPhase, WheelStep},
	glib::Destroy,
	now,
};
use crate::{
	ClipboardData, WebInspector, WebProxy, WebStore,
	dl::{Library, api},
};
#[cfg(target_os = "linux")]
use crate::{PointerButton, linux::web::egl};

#[cfg(target_os = "linux")]
api! {
	/// libwpe (reached through WebKit, which links it).
	struct Wpe {
		fn wpe_loader_init(*const c_char) -> bool;
		fn wpe_view_backend_dispatch_set_size(*mut c_void, u32, u32);
		fn wpe_view_backend_dispatch_set_device_scale_factor(*mut c_void, f32);
		fn wpe_view_backend_add_activity_state(*mut c_void, u32);
		fn wpe_view_backend_remove_activity_state(*mut c_void, u32);
		fn wpe_view_backend_dispatch_keyboard_event(*mut c_void, *mut KeyboardEvent);
		fn wpe_view_backend_dispatch_pointer_event(*mut c_void, *mut PointerEvent);
		fn wpe_view_backend_dispatch_axis_event(*mut c_void, *mut AxisEvent);
		fn wpe_view_backend_dispatch_touch_event(*mut c_void, *mut TouchEvent);
		fn wpe_pasteboard_get_singleton() -> *mut c_void;
		fn wpe_pasteboard_write(*mut c_void, *mut PasteboardMap);
	}
}

/// `wpe_pasteboard_string`.
#[repr(C)]
#[cfg(target_os = "linux")]
struct PasteboardString {
	/// The bytes (not NUL-terminated).
	data:   *const c_char,
	/// How many.
	length: u64,
}

/// `wpe_pasteboard_string_pair`.
#[repr(C)]
#[cfg(target_os = "linux")]
struct PasteboardPair {
	/// The MIME type.
	kind:  PasteboardString,
	/// The data.
	value: PasteboardString,
}

/// `wpe_pasteboard_string_map`.
#[repr(C)]
#[cfg(target_os = "linux")]
struct PasteboardMap {
	/// The pairs.
	pairs:  *const PasteboardPair,
	/// How many.
	length: u64,
}

#[cfg(target_os = "linux")]
api! {
	/// WPEBackend-fdo and the libwayland-server it links.
	struct Fdo {
		fn wpe_fdo_initialize_shm() -> bool;
		fn wpe_fdo_initialize_for_egl_display(*mut c_void) -> bool;
		fn wpe_view_backend_exportable_fdo_create(*const Client, *mut c_void, u32, u32) -> *mut c_void;
		fn wpe_view_backend_exportable_fdo_destroy(*mut c_void);
		fn wpe_view_backend_exportable_fdo_get_view_backend(*mut c_void) -> *mut c_void;
		fn wpe_view_backend_exportable_fdo_dispatch_frame_complete(*mut c_void);
		fn wpe_view_backend_exportable_fdo_dispatch_release_buffer(*mut c_void, *mut c_void);
		fn wpe_view_backend_exportable_fdo_dispatch_release_shm_exported_buffer(*mut c_void, *mut c_void);
		fn wpe_fdo_shm_exported_buffer_get_shm_buffer(*mut c_void) -> *mut c_void;
		fn wl_shm_buffer_begin_access(*mut c_void);
		fn wl_shm_buffer_end_access(*mut c_void);
		fn wl_shm_buffer_get_data(*mut c_void) -> *mut c_void;
		fn wl_shm_buffer_get_stride(*mut c_void) -> i32;
		fn wl_shm_buffer_get_format(*mut c_void) -> u32;
		fn wl_shm_buffer_get_width(*mut c_void) -> i32;
		fn wl_shm_buffer_get_height(*mut c_void) -> i32;
		fn wl_resource_add_destroy_listener(*mut c_void, *mut Listener);
		fn wl_list_remove(*mut WlList);
	}
}

#[cfg(target_os = "linux")]
api! {
	/// The legacy API's view backend (WPE WebKit built with libwpe).
	struct Legacy {
		fn webkit_web_view_backend_new(*mut c_void, Option<Destroy>, *mut c_void) -> *mut c_void;
	}
}

api! {
	/// WPE WebKit's setter of a network session's proxy.
	struct WpeProxy {
		fn webkit_network_session_set_proxy_settings(*mut c_void, c_uint, *mut c_void);
	}
}

api! {
	/// The WPE-only WebKit functions.
	struct WebKitWpe {
		fn webkit_web_view_get_type() -> usize;
		fn webkit_network_session_new(*const c_char, *const c_char) -> *mut c_void;
		fn webkit_network_session_new_ephemeral() -> *mut c_void;
		fn webkit_network_session_get_website_data_manager(*mut c_void) -> *mut c_void;
		fn webkit_user_content_manager_register_script_message_handler(*mut c_void, *const c_char, *const c_char) -> c_int;
		fn webkit_user_content_manager_unregister_script_message_handler(*mut c_void, *const c_char, *const c_char);
		fn webkit_web_view_get_network_session(*mut c_void) -> *mut c_void;
		fn webkit_network_session_get_cookie_manager(*mut c_void) -> *mut c_void;
		fn webkit_network_session_allow_tls_certificate_for_host(*mut c_void, *mut c_void, *const c_char);
		fn webkit_network_session_prefetch_dns(*mut c_void, *const c_char);
	}
}

api! {
	/// ABKit's connecting to a server ahead of a page (WPE WebKit builds of
	/// its own; others have [`WebKitWpe::webkit_network_session_prefetch_dns`]
	/// only).
	struct WpePreconnect {
		fn webkit_network_session_preconnect(*mut c_void, *const c_char);
	}
}

/// `g_object_new`.
pub type ObjectNew = unsafe extern "C" fn(usize, *const c_char, ...) -> *mut c_void;

/// `WEBKIT_WEBSITE_DATA_ALL` of WPE WebKit 2.0's API.
const DATA_ALL: std::ffi::c_uint = (1 << 13) - 1;

/// `wpe_view_backend_exportable_fdo_client`.
#[repr(C)]
#[cfg(target_os = "linux")]
struct Client {
	/// A buffer that is neither shared memory nor `linux-dmabuf` (`wl_drm`).
	export_buffer_resource: unsafe extern "C" fn(*mut c_void, *mut c_void),
	/// A `linux-dmabuf` buffer.
	export_dmabuf_resource: unsafe extern "C" fn(*mut c_void, *const DmabufResource),
	/// A shared-memory buffer.
	export_shm_buffer:      unsafe extern "C" fn(*mut c_void, *mut c_void),
	/// Reserved.
	reserved:               [Option<unsafe extern "C" fn()>; 2],
}

/// `wpe_view_backend_exportable_fdo_dmabuf_resource`.
#[repr(C)]
#[cfg(target_os = "linux")]
struct DmabufResource {
	/// The nested compositor's `wl_buffer` resource.
	buffer_resource: *mut c_void,
	/// Width in px.
	width:           u32,
	/// Height in px.
	height:          u32,
	/// DRM fourcc.
	format:          u32,
	/// Planes used.
	n_planes:        u8,
	/// Their descriptors.
	fds:             [c_int; 4],
	/// Their strides.
	strides:         [u32; 4],
	/// Their offsets.
	offsets:         [u32; 4],
	/// Their modifiers.
	modifiers:       [u64; 4],
}

/// `struct wl_list`.
#[repr(C)]
#[cfg(target_os = "linux")]
struct WlList {
	/// Previous.
	prev: *mut Self,
	/// Next.
	next: *mut Self,
}

/// `struct wl_listener` with what its notification needs after it.
#[repr(C)]
#[cfg(target_os = "linux")]
struct Listener {
	/// Its link in the resource's destroy signal.
	link:   WlList,
	/// `wl_notify_func_t`.
	notify: unsafe extern "C" fn(*mut Self, *mut c_void),
	/// The page.
	page:   *const State,
	/// The buffer's key.
	key:    usize,
}

/// `wpe_input_keyboard_event`.
#[repr(C)]
#[cfg(target_os = "linux")]
struct KeyboardEvent {
	/// Milliseconds.
	time:              u32,
	/// The keysym.
	key_code:          u32,
	/// The XKB keycode.
	hardware_key_code: u32,
	/// Pressed.
	pressed:           bool,
	/// `wpe_input_modifier` bits.
	modifiers:         u32,
}

/// `wpe_input_pointer_event`.
#[repr(C)]
#[cfg(target_os = "linux")]
struct PointerEvent {
	/// Motion 1, button 2.
	kind:      c_int,
	/// Milliseconds.
	time:      u32,
	/// Device px.
	x:         c_int,
	/// Device px.
	y:         c_int,
	/// 1 left, 2 right, 3 middle.
	button:    u32,
	/// Pressed 1.
	state:     u32,
	/// `wpe_input_modifier` bits.
	modifiers: u32,
}

/// `wpe_input_axis_2d_event`.
#[repr(C)]
#[cfg(target_os = "linux")]
struct AxisEvent {
	/// Smooth motion with the 2D mask.
	kind:      c_int,
	/// Milliseconds.
	time:      u32,
	/// Device px.
	x:         c_int,
	/// Device px.
	y:         c_int,
	/// Unused for 2D events.
	axis:      u32,
	/// Unused for 2D events.
	value:     i32,
	/// `wpe_input_modifier` bits.
	modifiers: u32,
	/// Horizontal delta.
	x_axis:    f64,
	/// Vertical delta.
	y_axis:    f64,
}

/// `wpe_input_touch_event_raw`.
#[repr(C)]
#[derive(Clone, Copy)]
#[cfg(target_os = "linux")]
struct TouchPoint {
	/// Down 1, motion 2, up 3.
	kind: c_int,
	/// Milliseconds.
	time: u32,
	/// Its id.
	id:   c_int,
	/// Device px.
	x:    i32,
	/// Device px.
	y:    i32,
}

/// `wpe_input_touch_event`.
#[repr(C)]
#[cfg(target_os = "linux")]
struct TouchEvent {
	/// Every point down.
	points:    *const TouchPoint,
	/// How many.
	count:     u64,
	/// What the point that changed did.
	kind:      c_int,
	/// The point that changed.
	id:        i32,
	/// Milliseconds.
	time:      u32,
	/// `wpe_input_modifier` bits.
	modifiers: u32,
}

/// `wpe_view_activity_state` bits.
#[cfg(target_os = "linux")]
const VISIBLE: u32 = 1;
/// Focused.
#[cfg(target_os = "linux")]
const FOCUSED: u32 = 2;
/// In a window.
#[cfg(target_os = "linux")]
const IN_WINDOW: u32 = 4;
/// `wpe_input_pointer_event_type_motion`.
#[cfg(target_os = "linux")]
const POINTER_MOTION: c_int = 1;
/// `wpe_input_pointer_event_type_button`.
#[cfg(target_os = "linux")]
const POINTER_BUTTON: c_int = 2;
/// `wpe_input_axis_event_type_motion_smooth |
/// wpe_input_axis_event_type_mask_2d`.
#[cfg(target_os = "linux")]
const AXIS_SMOOTH_2D: c_int = 2 | (1 << 16);
/// `WL_SHM_FORMAT_XRGB8888`.
#[cfg(target_os = "linux")]
const SHM_XRGB: u32 = 1;

/// The fdo client's callbacks.
#[cfg(target_os = "linux")]
static CLIENT: Client = Client {
	export_buffer_resource,
	export_dmabuf_resource,
	export_shm_buffer,
	reserved: [None, None],
};

/// WPE WebKit, loaded.
pub struct Engine {
	/// GLib.
	glib:       Glib,
	/// The shared WebKit API.
	webkit:     webkit::Api,
	/// The WPE-only WebKit functions.
	wpe_kit:    WebKitWpe,
	/// `g_object_new`.
	new:        ObjectNew,
	/// What pages draw into and take input through.
	backend:    Backend,
	/// Network sessions of the persistent stores, by directory
	/// ([`store_dir`]; kept for the process's life).
	sessions:   RefCell<HashMap<String, usize>>,
	/// The proxies those sessions load through.
	routes:     Routes,
	/// Its network proxy settings, when it has them.
	proxy:      Option<(webkit::ProxyApi, WpeProxy)>,
	/// Its connecting ahead of a page, when it has it ([`Self::warm`]).
	preconnect: Option<WpePreconnect>,
	#[cfg(not(windows))]
	audio:      Option<webkit::FeatureSet>,
}

/// WPE WebKit's library, as the loader knows it.
#[cfg(target_os = "linux")]
const LIBRARY: &str = "libWPEWebKit-2.0.so.1";
/// WPE WebKit's library, as the loader knows it.
#[cfg(target_os = "macos")]
const LIBRARY: &str = "libWPEWebKit-2.0.1.dylib";
/// WPE WebKit's library, as the loader knows it.
#[cfg(windows)]
const LIBRARY: &str = "WPEWebKit-2.0.dll";

/// The ABKit engine installed for this user: `~/.o2/lib/abkit`, where omp
/// runs it from too.
fn installed_dir() -> Option<PathBuf> {
	Some(
		stencil_os::user::home()?
			.join(".o2")
			.join("lib")
			.join("abkit"),
	)
}

/// The directory of the user's ABKit engine (its library with its helper
/// processes, injected bundle and host beside it, where the library looks
/// for them): the one `STENCIL_WEBKIT_DIR` names (a build's), else the
/// installed one ([`installed_dir`]), resolved to its real path once, as it
/// is loaded or launched. The engine finds its helpers beside the path it
/// was loaded from, so a link a manager swaps later (Tern's, to a newer
/// version) never mixes two versions in one running engine. `None` when
/// there is none: the directory must hold `file`.
fn installed(file: &str) -> Option<PathBuf> {
	let dir = match std::env::var_os("STENCIL_WEBKIT_DIR") {
		Some(dir) => PathBuf::from(dir),
		None => installed_dir()?,
	};
	let dir = dunce::canonicalize(dir).ok()?;
	dir.join(file).is_file().then_some(dir)
}

/// The engine's host process's executable: `ABHost` (`ABHost.exe`) in the
/// user's engine directory ([`installed`]). `None` when there is none: an
/// app that was not told which engine to use then keeps the system's.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub fn host() -> Option<PathBuf> {
	const HOST: &str = if cfg!(windows) {
		"ABHost.exe"
	} else {
		"ABHost"
	};
	installed(HOST).map(|dir| dir.join(HOST))
}

/// Whether the user has WPE WebKit ([`installed`]): what makes it the
/// engine of an app that was not told which to use.
#[cfg(windows)]
pub fn is_installed() -> bool {
	installed(LIBRARY).is_some()
}

/// The file of a Windows engine's directory that lists, one a line, the
/// features its build has that earlier ones lack.
#[cfg(windows)]
const FEATURES: &str = "FEATURES";

/// Whether the user's engine ([`installed`]) plays video and audio: its
/// [`FEATURES`] list `media` (Windows builds before Media Foundation's player
/// have no list).
#[cfg(windows)]
pub fn plays_media() -> bool {
	installed(FEATURES)
		.and_then(|dir| std::fs::read_to_string(dir.join(FEATURES)).ok())
		.is_some_and(|features| features.lines().any(|feature| feature.trim() == "media"))
}

/// Why WPE WebKit serves no pages ([`Engine::load`]).
pub enum Unavailable {
	/// None loaded, or the system's (Linux): another engine may load.
	Missing(String),
	/// The user's ABKit engine ([`installed`]) loaded but serves no pages.
	/// It stays in the process, and on Linux any engine loaded after it
	/// would run on its bundled libraries: none may.
	Kept(String),
}

impl std::fmt::Display for Unavailable {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let (Self::Missing(why) | Self::Kept(why)) = self;
		f.write_str(why)
	}
}

/// WPE WebKit's library as [`open`] loaded it.
struct Opened {
	/// The library.
	lib:       Library,
	/// Whether it is the user's ABKit engine ([`installed`]), not the
	/// system's.
	installed: bool,
}

/// Opens WPE WebKit: the user's own ([`installed`]), else on Linux the
/// system's, which sandboxes its web processes where bubblewrap runs
/// (`super::engine::settle_sandbox`).
fn open() -> Result<Opened, String> {
	if let Some(dir) = installed(LIBRARY) {
		let path = glib::c_string(&dir.join(LIBRARY).to_string_lossy());
		if let Some(lib) = Library::open(&[&path]) {
			tracing::debug!("the installed WPE WebKit loaded");
			return Ok(Opened { lib, installed: true });
		}
		tracing::warn!("the installed WPE WebKit does not load");
	}
	#[cfg(target_os = "linux")]
	{
		let name = glib::c_string(LIBRARY);
		super::engine::settle_sandbox();
		let lib = Library::open(&[&name]).ok_or_else(|| format!("{LIBRARY} not found"))?;
		Ok(Opened { lib, installed: false })
	}
	#[cfg(not(target_os = "linux"))]
	Err(String::from(
		"no ABKit engine is installed (~/.o2/lib/abkit; STENCIL_WEBKIT_DIR names the directory of a \
		 build)",
	))
}

/// Loads the library [`open`] would and reads it from the disk, on any
/// thread and ahead of [`Engine::load`]; returns whether there is one.
#[cfg(target_os = "linux")]
pub fn preload() -> bool {
	let own = installed(LIBRARY).map(|dir| dir.join(LIBRARY).to_string_lossy().into_owned());
	own.as_deref()
		.into_iter()
		.chain([LIBRARY])
		.any(|name| Library::preload(&glib::c_string(name)))
}

/// What WPE WebKit's pages draw into and take input through.
#[cfg_attr(target_os = "linux", expect(clippy::large_enum_variant, reason = "one per process"))]
enum Backend {
	/// libwpe and WPEBackend-fdo's exportable view backend (the legacy API
	/// of the system's WPE WebKit before 2.54).
	#[cfg(target_os = "linux")]
	Fdo {
		/// libwpe.
		wpe:    Wpe,
		/// WPEBackend-fdo.
		fdo:    Fdo,
		/// The legacy API's view backend.
		legacy: Legacy,
	},
	/// WPE Platform (2.54 and later).
	Platform(Platform),
}

impl Engine {
	/// Loads WPE WebKit 2.0 ([`open`]: the installed one, else on Linux
	/// the system's), drawing through WPE Platform
	/// (2.54 and later), either set up for GPU buffers (`caps` and
	/// [`gpu_disabled`] permitting) or shared memory. On Linux a system
	/// build with libwpe and WPEBackend-fdo installed draws through those
	/// instead (`load_fdo`).
	///
	/// # Errors
	///
	/// [`Unavailable::Kept`] when the installed engine loaded but cannot
	/// serve pages, else [`Unavailable::Missing`].
	pub fn load(caps: Caps) -> Result<Self, Unavailable> {
		let opened = open().map_err(Unavailable::Missing)?;
		Self::start(opened.lib, caps).map_err(if opened.installed {
			Unavailable::Kept
		} else {
			Unavailable::Missing
		})
	}

	/// Sets up the engine in `lib` ([`Self::load`]).
	fn start(lib: Library, caps: Caps) -> Result<Self, String> {
		let webkit = webkit::Api::load(lib)?;
		let wpe_kit = WebKitWpe::load(lib)?;
		let new = lib.symbol(c"g_object_new").ok_or("missing g_object_new")?;
		// SAFETY: `g_object_new`'s address.
		let new: ObjectNew = unsafe { std::mem::transmute(new) };
		let glib = Glib::load(lib)?;
		#[cfg(not(target_os = "linux"))]
		let backend = Backend::Platform(Platform::load(lib, caps, new, &glib)?);
		// The system's WPEBackend-fdo loads only for a build with the legacy
		// API: on ABKit's, it would bind to the libraries ABKit bundles.
		#[cfg(target_os = "linux")]
		let legacy = lib.symbol(c"webkit_web_view_backend_new").is_some();
		#[cfg(target_os = "linux")]
		let backend = if legacy && let Some(fdo_lib) = Library::open(&[c"libWPEBackend-fdo-1.0.so.1"])
		{
			load_fdo(lib, fdo_lib, caps)?
		} else {
			tracing::debug!(
				legacy,
				"WPE WebKit's legacy API or WPEBackend-fdo is missing, using WPE Platform"
			);
			Backend::Platform(Platform::load(lib, caps, new, &glib)?)
		};
		let proxy = webkit::ProxyApi::load(lib)
			.and_then(|settings| Ok((settings, WpeProxy::load(lib)?)))
			.inspect_err(|why| tracing::debug!(error = %why, "WPE WebKit proxies no page"))
			.ok();
		let preconnect = WpePreconnect::load(lib).ok();
		Ok(Self {
			glib,
			webkit,
			wpe_kit,
			new,
			backend,
			sessions: RefCell::default(),
			routes: Routes::default(),
			proxy,
			preconnect,
			#[cfg(not(windows))]
			audio: webkit::FeatureSet::load(lib, &[c"AudioOutput"]),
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
		let world = world.map_or(std::ptr::null(), CStr::as_ptr);
		// SAFETY: a live manager and NUL-terminated names.
		unsafe {
			(self
				.wpe_kit
				.webkit_user_content_manager_register_script_message_handler)(
				manager, name.as_ptr(), world
			);
		}
	}

	/// Removes handler `name` of `world`.
	pub fn unregister_handler(&self, manager: *mut c_void, name: &CStr, world: Option<&CStr>) {
		let world = world.map_or(std::ptr::null(), CStr::as_ptr);
		// SAFETY: as above.
		unsafe {
			(self
				.wpe_kit
				.webkit_user_content_manager_unregister_script_message_handler)(
				manager, name.as_ptr(), world
			);
		}
	}

	/// Web view `view`'s network session.
	pub fn network_session(&self, view: *mut c_void) -> *mut c_void {
		// SAFETY: a live view.
		unsafe { (self.wpe_kit.webkit_web_view_get_network_session)(view) }
	}

	/// The cookie manager of `view`'s network session.
	pub fn cookie_manager(&self, view: *mut c_void) -> *mut c_void {
		// SAFETY: a live view's session.
		unsafe {
			(self.wpe_kit.webkit_network_session_get_cookie_manager)(self.network_session(view))
		}
	}

	/// Accepts `certificate` for `host` in `view`'s network session.
	pub fn allow_certificate(&self, view: *mut c_void, certificate: *mut c_void, host: &CStr) {
		// SAFETY: a live session, a `GTlsCertificate` and a host name.
		unsafe {
			(self
				.wpe_kit
				.webkit_network_session_allow_tls_certificate_for_host)(
				self.network_session(view),
				certificate,
				host.as_ptr(),
			);
		}
	}

	/// Puts `text` (and `html`) where WebKit's `Paste` reads: libwpe's
	/// pasteboard, or WPE Platform's display clipboard.
	pub fn stage_paste(&self, text: &str, html: Option<&str>) {
		tracing::debug!(
			bytes = text.len(),
			html_bytes = html.map_or_default(str::len),
			"web paste staged"
		);
		match &self.backend {
			#[cfg(target_os = "linux")]
			Backend::Fdo { wpe, .. } => {
				let string =
					|s: &str| PasteboardString { data: s.as_ptr().cast(), length: s.len() as u64 };
				let mut pairs = vec![PasteboardPair {
					kind:  string(stencil_filetype::mime::TEXT_PLAIN_UTF8),
					value: string(text),
				}];
				if let Some(html) = html {
					pairs.push(PasteboardPair {
						kind:  string(stencil_filetype::mime::TEXT_HTML_UTF8),
						value: string(html),
					});
				}
				let mut map = PasteboardMap { pairs: pairs.as_ptr(), length: pairs.len() as u64 };
				// SAFETY: libwpe copies the strings, which outlive the call.
				unsafe {
					let pasteboard = (wpe.wpe_pasteboard_get_singleton)();
					if !pasteboard.is_null() {
						(wpe.wpe_pasteboard_write)(pasteboard, &mut map);
					}
				}
			},
			Backend::Platform(platform) => platform.stage_paste(&self.glib, text, html),
		}
	}

	/// Installs the host callback receiving local WPE Platform clipboard writes
	/// (no-op on legacy `WPEBackend-fdo`, which keeps its own pasteboard).
	#[cfg_attr(
		not(target_os = "linux"),
		allow(
			dead_code,
			reason = "only Linux installs a host clipboard sink on the in-process engine"
		)
	)]
	pub fn set_clipboard_write(&self, write: impl Fn(&ClipboardData) + 'static) {
		match &self.backend {
			#[cfg(target_os = "linux")]
			Backend::Fdo { .. } => {
				let _ = write;
			},
			Backend::Platform(_) => Platform::set_clipboard_write(write),
		}
	}

	/// Whether local clipboard writes are bridged directly through WPE Platform.
	pub fn bridges_clipboard_writes(&self) -> bool {
		match &self.backend {
			#[cfg(target_os = "linux")]
			Backend::Fdo { .. } => false,
			Backend::Platform(_) => Platform::has_clipboard_write(),
		}
	}

	/// The network session of the persistent store kept in `dir`
	/// ([`store_dir`]; made once), keeping its cookies with its data
	/// ([`webkit::keep_cookies`]) and saving its downloads
	/// ([`webkit::save_downloads`]).
	fn session(&self, dir: &str) -> *mut c_void {
		if let Some(&session) = self.sessions.borrow().get(dir) {
			return session as *mut c_void;
		}
		let (data_dir, cache) = store_dirs(dir);
		let path = |dir: Option<&std::path::Path>| dir.map(|d| glib::c_string(&d.to_string_lossy()));
		let (data, cache) = (path(data_dir.as_deref()), path(cache.as_deref()));
		let ptr = |s: &Option<std::ffi::CString>| s.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
		// SAFETY: NUL-terminated directories (or null: WebKit's defaults).
		let session = unsafe { (self.wpe_kit.webkit_network_session_new)(ptr(&data), ptr(&cache)) };
		if let Some(data) = &data_dir {
			// SAFETY: a live session, which owns its cookie manager.
			let cookies = unsafe { (self.wpe_kit.webkit_network_session_get_cookie_manager)(session) };
			webkit::keep_cookies(&self.webkit, cookies, data);
		}
		webkit::save_downloads(&self.glib, session);
		tracing::debug!("web network session created");
		self
			.sessions
			.borrow_mut()
			.insert(dir.to_owned(), session as usize);
		session
	}

	/// Sends network `session`'s connections through `proxy`, or the
	/// system's way without one.
	fn route(&self, session: *mut c_void, proxy: Option<WebProxy<'_>>) {
		let Some((settings, set)) = &self.proxy else {
			tracing::warn!("this WPE WebKit cannot proxy a page; it loads directly");
			return;
		};
		webkit::with_proxy(settings, proxy, |mode, raw| {
			// SAFETY: a live session and settings (null for the system's way),
			// which it copies.
			unsafe { (set.webkit_network_session_set_proxy_settings)(session, mode, raw) };
		});
	}

	/// Erases every cookie, storage and cache entry of the persistent store
	/// kept in `dir` ([`store_dir`]), then runs `then`.
	pub fn clear(&'static self, dir: &str, then: impl FnOnce() + 'static) {
		let session = self.session(dir);
		// SAFETY: a live session, which owns its manager.
		let manager =
			unsafe { (self.wpe_kit.webkit_network_session_get_website_data_manager)(session) };
		webkit::clear_data(&self.webkit, &self.glib, manager, DATA_ALL, then);
	}

	/// Readies the persistent store kept in `dir` ([`store_dir`]) for a page
	/// about to load `url`: its session connects to the server (TCP, and TLS
	/// for `https`) where this WPE WebKit can ([`WpePreconnect`]), else
	/// looks the host name up. Addresses that are not `http` or `https`, and
	/// IP addresses for the lookup, are ignored.
	pub fn warm(&self, dir: &str, url: &str) {
		let Some(origin) = super::origin(url) else {
			return;
		};
		if !super::warm_due(dir, &origin) {
			return;
		}
		if let Some(api) = &self.preconnect {
			let origin = glib::c_string(&origin);
			tracing::debug!("web engine preconnecting");
			// SAFETY: a live session and a NUL-terminated address.
			unsafe { (api.webkit_network_session_preconnect)(self.session(dir), origin.as_ptr()) };
		} else if let Some(host) = super::origin_host(&origin) {
			let host = glib::c_string(&host);
			tracing::debug!("web engine looking a host up");
			// SAFETY: a live session and a NUL-terminated host name.
			unsafe {
				(self.wpe_kit.webkit_network_session_prefetch_dns)(self.session(dir), host.as_ptr());
			}
		}
	}

	/// A page keeping its data in `store` (its persistent session, or an
	/// ephemeral one of its own), loading through `proxy` when given (set
	/// on that session).
	pub fn page(
		&'static self,
		store: WebStore<'_>,
		proxy: Option<WebProxy<'_>>,
		report: Report,
		sink: Sink,
	) -> Result<Page, String> {
		let (report, sink, painting) = painted(report, sink);
		let (raw, surface) = match &self.backend {
			#[cfg(target_os = "linux")]
			Backend::Fdo { wpe, fdo, legacy } => {
				let state = Rc::new(State {
					fdo,
					sink,
					exportable: Cell::new(std::ptr::null_mut()),
					listeners: RefCell::new(Vec::new()),
				});
				let data = Rc::into_raw(Rc::clone(&state)).cast_mut().cast::<c_void>();
				// SAFETY: `CLIENT` is static; `data` (a reference on `state`)
				// lives until the backend's destroy notification drops it.
				let exportable =
					unsafe { (fdo.wpe_view_backend_exportable_fdo_create)(&CLIENT, data, 1, 1) };
				if exportable.is_null() {
					// SAFETY: the reference made above, unused.
					drop(unsafe { Rc::from_raw(data.cast::<State>()) });
					return Err(stencil_i18n::tr!("web_error.wpe_backend").into_owned());
				}
				state.exportable.set(exportable);
				// SAFETY: a live exportable.
				let backend =
					unsafe { (fdo.wpe_view_backend_exportable_fdo_get_view_backend)(exportable) };
				// SAFETY: WebKit takes the backend and calls `backend_destroyed`
				// with `data` once done with it.
				let view_backend = unsafe {
					(legacy.webkit_web_view_backend_new)(backend, Some(backend_destroyed), data)
				};
				let raw = self.web_view(store, proxy, c"backend", view_backend)?;
				let surface = FdoSurface {
					wpe,
					fdo,
					state,
					backend,
					buttons: Cell::new(0),
					button: Cell::new((0, 0)),
					touches: RefCell::new(Vec::new()),
				};
				(raw, Surface::Fdo(surface))
			},
			Backend::Platform(platform) => {
				let raw = self.web_view(store, proxy, c"display", platform.display())?;
				match platform.surface(&self.glib, raw, sink) {
					Ok(surface) => (raw, Surface::Platform(surface)),
					Err(e) => {
						// SAFETY: the new view's only reference, unused.
						unsafe { self.glib.unref(raw) };
						return Err(e);
					},
				}
			},
		};
		// SAFETY: a new view of this engine, whose reference is handed over.
		let view = unsafe { View::new(&self.webkit, &self.glib, raw, report, false, Some(painting)) };
		#[cfg(target_os = "linux")]
		if let Surface::Fdo(surface) = &surface {
			// SAFETY: a live backend.
			unsafe {
				(surface.wpe.wpe_view_backend_add_activity_state)(surface.backend, VISIBLE | IN_WINDOW);
			}
		}
		Ok(Page { view, surface })
	}

	/// A web view drawing through `backend` (the construct property naming
	/// it, and its value: a view backend or a display), keeping its data
	/// in `store` (its persistent session, or an ephemeral one of its own)
	/// and loading through `proxy` when given.
	fn web_view(
		&self,
		store: WebStore<'_>,
		proxy: Option<WebProxy<'_>>,
		backend: &CStr,
		value: *mut c_void,
	) -> Result<*mut c_void, String> {
		let dir = store_dir(store);
		let session = match &dir {
			Some(dir) => self.session(dir),
			None => {
				// SAFETY: a plain constructor; the reference is ours.
				let session = unsafe { (self.wpe_kit.webkit_network_session_new_ephemeral)() };
				webkit::save_downloads(&self.glib, session);
				session
			},
		};
		let rerouted = match &dir {
			Some(dir) => self.routes.change(dir, proxy),
			None => proxy.is_some(),
		};
		if rerouted {
			self.route(session, proxy);
		}
		// SAFETY: the web view type with its construct properties, the list
		// NUL-terminated; a view backend is handed over, a display referenced.
		let raw = unsafe {
			(self.new)(
				(self.wpe_kit.webkit_web_view_get_type)(),
				backend.as_ptr(),
				value,
				c"network-session".as_ptr(),
				session,
				std::ptr::null::<c_char>(),
			)
		};
		if dir.is_none() {
			// SAFETY: the ephemeral session's reference made above; the view
			// keeps its own.
			unsafe { self.glib.unref(session) };
		}
		if raw.is_null() {
			return Err(stencil_i18n::tr!("web_error.wpe_view").into_owned());
		}
		// SAFETY: a live view; its settings object lives with it.
		unsafe {
			let settings = (self.webkit.webkit_web_view_get_settings)(raw);
			let extras = i32::from(crate::webview_policy().inspectable);
			(self.webkit.webkit_settings_set_enable_developer_extras)(settings, extras);
			#[cfg(not(windows))]
			if let Some(audio) = &self.audio {
				audio.set_enabled(settings, true);
			}
		}
		Ok(raw)
	}
}

/// `report` and `sink` with a flag the view sets as a navigation commits
/// ([`View::new`]): the first frame `sink` shows after that is reported
/// ([`WebViewEvent::Painted`](crate::WebViewEvent::Painted)).
fn painted(report: Report, sink: Sink) -> (Report, Sink, Rc<Cell<bool>>) {
	let report = Rc::new(report);
	let painting = Rc::new(Cell::new(false));
	let frame = {
		let (report, painting, frame) = (Rc::clone(&report), Rc::clone(&painting), sink.frame);
		Box::new(move |shown: super::engine::Frame<'_>| {
			frame(shown);
			if painting.replace(false) {
				report(crate::WebViewEvent::Painted);
			}
		})
	};
	let sink = Sink {
		frame,
		gone: sink.gone,
		#[cfg(target_os = "macos")]
		screen: sink.screen,
	};
	(Box::new(move |event| report(event)), sink, painting)
}

/// What the backend's callbacks reach: the frame sink and the exportable.
#[cfg(target_os = "linux")]
struct State {
	/// WPEBackend-fdo.
	fdo:        &'static Fdo,
	/// Where frames go.
	sink:       Sink,
	/// The exportable backend.
	exportable: Cell<*mut c_void>,
	/// Destroy listeners on the GPU buffers seen.
	listeners:  RefCell<Vec<*mut Listener>>,
}

#[cfg(target_os = "linux")]
impl Drop for State {
	fn drop(&mut self) {
		for listener in self.listeners.take() {
			// SAFETY: a listener still linked into its resource's signal (it
			// unlinks itself from this list when notified).
			unsafe {
				(self.fdo.wl_list_remove)(&raw mut (*listener).link);
				drop(Box::from_raw(listener));
			}
		}
	}
}

/// One WPE page.
pub struct Page {
	/// The view (dropped first: it releases the backend).
	view:    View,
	/// What it draws into and takes input through.
	surface: Surface,
}

/// What a page draws into and takes input through.
enum Surface {
	/// A libwpe view backend of WPEBackend-fdo's.
	#[cfg(target_os = "linux")]
	Fdo(FdoSurface),
	/// A WPE Platform view.
	Platform(wpe_platform::Surface),
}

/// Forwards a call to the page's surface.
macro_rules! surface {
	($page:expr, $surface:ident => $call:expr) => {
		match &$page.surface {
			#[cfg(target_os = "linux")]
			Surface::Fdo($surface) => $call,
			Surface::Platform($surface) => $call,
		}
	};
}

impl Page {
	/// The shared view.
	pub const fn view(&self) -> &View {
		&self.view
	}

	/// Lays out at `width` × `height` CSS px at `scale` device px per CSS px.
	pub fn resize(&self, width: u32, height: u32, scale: f64) {
		surface!(self, surface => surface.resize(width, height, scale));
	}

	/// Shows or hides the page.
	pub fn set_visible(&self, visible: bool) {
		surface!(self, surface => surface.set_visible(visible));
	}

	/// Focuses or blurs the page.
	pub fn set_focused(&self, focused: bool) {
		surface!(self, surface => surface.set_focused(focused));
	}

	/// Feeds `input` to the page.
	pub fn input(&self, input: &Input) {
		surface!(self, surface => surface.input(input));
	}

	/// The last frame is on screen.
	pub fn frame_done(&self) {
		surface!(self, surface => surface.frame_done());
	}

	/// Hands GPU buffer `key` back.
	pub fn release(&self, key: usize) {
		surface!(self, surface => surface.release(key));
	}

	/// Has the web process present into `window` itself, or (`None`) hand
	/// frames over again; whether the engine can
	/// ([`Surface::present_into`](super::wpe_platform::Surface::present_into)).
	#[cfg(windows)]
	pub fn present_into(&self, window: Option<usize>) -> bool {
		surface!(self, surface => surface.present_into(window))
	}
}

/// A page's libwpe view backend.
#[cfg(target_os = "linux")]
struct FdoSurface {
	/// libwpe.
	wpe:     &'static Wpe,
	/// WPEBackend-fdo.
	fdo:     &'static Fdo,
	/// The backend's callbacks' state.
	state:   Rc<State>,
	/// The libwpe view backend.
	backend: *mut c_void,
	/// Buttons held (as [`Buttons`]).
	buttons: Cell<Buttons>,
	/// The last button event's button and state (motion events repeat it).
	button:  Cell<(u32, u32)>,
	/// Touch points down.
	touches: RefCell<Vec<TouchPoint>>,
}

#[cfg(target_os = "linux")]
impl FdoSurface {
	/// Lays out at `width` × `height` CSS px at `scale` device px per CSS px.
	fn resize(&self, width: u32, height: u32, scale: f64) {
		let wpe = self.wpe;
		// SAFETY: a live backend.
		unsafe {
			(wpe.wpe_view_backend_dispatch_set_device_scale_factor)(self.backend, scale as f32);
			(wpe.wpe_view_backend_dispatch_set_size)(self.backend, width.max(1), height.max(1));
		}
	}

	/// Shows or hides the page.
	fn set_visible(&self, visible: bool) {
		let wpe = self.wpe;
		// SAFETY: a live backend.
		unsafe {
			if visible {
				(wpe.wpe_view_backend_add_activity_state)(self.backend, VISIBLE);
			} else {
				(wpe.wpe_view_backend_remove_activity_state)(self.backend, VISIBLE);
			}
		}
	}

	/// Focuses or blurs the page.
	fn set_focused(&self, focused: bool) {
		let wpe = self.wpe;
		// SAFETY: a live backend.
		unsafe {
			if focused {
				(wpe.wpe_view_backend_add_activity_state)(self.backend, FOCUSED);
			} else {
				(wpe.wpe_view_backend_remove_activity_state)(self.backend, FOCUSED);
			}
		}
	}

	/// Feeds `input` to the page.
	fn input(&self, input: &Input) {
		let wpe = self.wpe;
		let time = (now() * 1000.0) as u64 as u32;
		match *input {
			Input::Motion { x, y, buttons, held } => {
				self.buttons.set(buttons);
				let (button, state) = self.button.get();
				let mut event = PointerEvent {
					kind: POINTER_MOTION,
					time,
					x: x.round() as c_int,
					y: y.round() as c_int,
					button,
					state,
					modifiers: modifiers(held, buttons),
				};
				// SAFETY: a live backend and a filled event.
				unsafe { (wpe.wpe_view_backend_dispatch_pointer_event)(self.backend, &mut event) };
			},
			Input::Button { x, y, button, pressed, buttons, held, .. } => {
				self.buttons.set(buttons);
				let button = match button {
					PointerButton::Primary => 1,
					PointerButton::Secondary => 2,
					PointerButton::Auxiliary => 3,
					PointerButton::Back => 8,
					PointerButton::Forward => 9,
				};
				self.button.set((button, u32::from(pressed)));
				let mut event = PointerEvent {
					kind: POINTER_BUTTON,
					time,
					x: x.round() as c_int,
					y: y.round() as c_int,
					button,
					state: u32::from(pressed),
					modifiers: modifiers(held, buttons),
				};
				// SAFETY: as above.
				unsafe { (wpe.wpe_view_backend_dispatch_pointer_event)(self.backend, &mut event) };
			},
			Input::Leave => {
				let mut event = PointerEvent {
					kind: POINTER_MOTION,
					time,
					x: -1,
					y: -1,
					button: 0,
					state: 0,
					modifiers: 0,
				};
				// SAFETY: as above.
				unsafe { (wpe.wpe_view_backend_dispatch_pointer_event)(self.backend, &mut event) };
			},
			Input::Scroll { step: WheelStep::End, .. } => {},
			Input::Scroll { x, y, dx, dy, held, .. } => {
				// WebKit's wheel deltas point the other way (content moving).
				let mut event = AxisEvent {
					kind: AXIS_SMOOTH_2D,
					time,
					x: x.round() as c_int,
					y: y.round() as c_int,
					axis: 0,
					value: 0,
					modifiers: modifiers(held, self.buttons.get()),
					x_axis: -dx,
					y_axis: -dy,
				};
				// SAFETY: as above; a 2D event read through its base.
				unsafe {
					(wpe.wpe_view_backend_dispatch_axis_event)(self.backend, (&raw mut event).cast());
				}
			},
			Input::Key { code, sym, pressed, held, .. } => {
				let mut event = KeyboardEvent {
					time,
					key_code: sym,
					hardware_key_code: code + 8,
					pressed,
					modifiers: modifiers(held, 0),
				};
				// SAFETY: as above.
				unsafe { (wpe.wpe_view_backend_dispatch_keyboard_event)(self.backend, &mut event) };
			},
			Input::Touch { id, phase, x, y } => {
				let kind = match phase {
					TouchPhase::Down => 1,
					TouchPhase::Motion => 2,
					TouchPhase::Up => 3,
				};
				let point = TouchPoint { kind, time, id, x: x.round() as i32, y: y.round() as i32 };
				let mut touches = self.touches.borrow_mut();
				match touches.iter_mut().find(|t| t.id == id) {
					Some(t) => *t = point,
					None => touches.push(point),
				}
				let mut event = TouchEvent {
					points: touches.as_ptr(),
					count: touches.len() as u64,
					kind,
					id,
					time,
					modifiers: 0,
				};
				// SAFETY: as above; `touches` outlives the call.
				unsafe { (wpe.wpe_view_backend_dispatch_touch_event)(self.backend, &mut event) };
				if phase == TouchPhase::Up {
					touches.retain(|t| t.id != id);
				}
			},
		}
	}

	/// The last frame is on screen.
	fn frame_done(&self) {
		// SAFETY: a live exportable.
		unsafe {
			(self
				.fdo
				.wpe_view_backend_exportable_fdo_dispatch_frame_complete)(
				self.state.exportable.get()
			);
		}
	}

	/// Hands GPU buffer `key` back.
	fn release(&self, key: usize) {
		// SAFETY: a live exportable; `key` is a buffer resource it exported
		// (an unknown one is ignored).
		unsafe {
			(self
				.fdo
				.wpe_view_backend_exportable_fdo_dispatch_release_buffer)(
				self.state.exportable.get(),
				key as *mut c_void,
			);
		}
	}
}

/// Loads libwpe and WPEBackend-fdo (`fdo_lib`) for WPE WebKit `lib` and
/// sets the backend up for GPU buffers (`caps` and [`gpu_disabled`]
/// permitting) or shared memory.
#[cfg(target_os = "linux")]
fn load_fdo(lib: Library, fdo_lib: Library, caps: Caps) -> Result<Backend, String> {
	let wpe = Wpe::load(lib)?;
	let fdo = Fdo::load(fdo_lib)?;
	let legacy = Legacy::load(lib)?;
	// SAFETY: plain initialization calls, once per process.
	unsafe {
		if !(wpe.wpe_loader_init)(c"libWPEBackend-fdo-1.0.so.1".as_ptr()) {
			return Err(stencil_i18n::tr!("web_error.wpe_lib").into_owned());
		}
		let gpu = caps.dmabuf
			&& !gpu_disabled()
			&& egl::display(caps.display)
				.is_some_and(|display| (fdo.wpe_fdo_initialize_for_egl_display)(display));
		if !gpu && caps.dmabuf && !gpu_disabled() {
			tracing::warn!("WPE WebKit has no EGL on the host's display, frames use shm");
		}
		if !gpu && !(fdo.wpe_fdo_initialize_shm)() {
			return Err(stencil_i18n::tr!("web_error.wpe_start").into_owned());
		}
		tracing::debug!(gpu, dmabuf = caps.dmabuf, "WPE WebKit loaded with WPEBackend-fdo");
	}
	Ok(Backend::Fdo { wpe, fdo, legacy })
}

/// Whether WebKit's GPU switches (`WEBKIT_DISABLE_COMPOSITING_MODE`,
/// `WEBKIT_DISABLE_DMABUF_RENDERER`) are on: set to anything but `0`, as
/// WebKitGTK reads them.
#[cfg(target_os = "linux")]
pub fn gpu_disabled() -> bool {
	["WEBKIT_DISABLE_COMPOSITING_MODE", "WEBKIT_DISABLE_DMABUF_RENDERER"]
		.into_iter()
		.any(|name| std::env::var_os(name).is_some_and(|value| value != "0"))
}

/// Where a page's Web Inspector is: the index of WebKit's inspector server,
/// which lists the inspectable pages, when the app was started with
/// `WEBKIT_INSPECTOR_HTTP_SERVER` (which WebKit reads at its first web
/// context), else how to get one.
pub fn inspector() -> WebInspector {
	match std::env::var("WEBKIT_INSPECTOR_HTTP_SERVER") {
		Ok(addr) if !addr.is_empty() => WebInspector::Page(format!("http://{addr}/")),
		_ => WebInspector::Unavailable(stencil_i18n::tr!("webview.inspector.wpe").into_owned()),
	}
}

/// libwpe's modifier bits for `held` and `buttons`.
#[cfg(target_os = "linux")]
const fn modifiers(held: Held, buttons: Buttons) -> u32 {
	let mut bits = 0;
	if held.ctrl {
		bits |= 1;
	}
	if held.shift {
		bits |= 2;
	}
	if held.alt {
		bits |= 4;
	}
	if held.meta {
		bits |= 8;
	}
	if buttons & 1 != 0 {
		bits |= 1 << 20;
	}
	if buttons & 2 != 0 {
		bits |= 1 << 21;
	}
	if buttons & 4 != 0 {
		bits |= 1 << 22;
	}
	bits
}

/// WebKit is done with the view backend: destroys the exportable and drops
/// the callbacks' reference.
#[cfg(target_os = "linux")]
unsafe extern "C" fn backend_destroyed(data: *mut c_void) {
	// SAFETY: `data` is the reference `Engine::page` handed over.
	let state = unsafe { Rc::from_raw(data.cast::<State>()) };
	tracing::debug!("WPE view backend destroyed");
	// SAFETY: the live exportable, destroyed once.
	unsafe { (state.fdo.wpe_view_backend_exportable_fdo_destroy)(state.exportable.get()) };
}

/// A `wl_drm` buffer: not shown (Mesa offers GPU buffers as `linux-dmabuf`);
/// released and the page let on.
#[cfg(target_os = "linux")]
unsafe extern "C" fn export_buffer_resource(data: *mut c_void, resource: *mut c_void) {
	// SAFETY: `data` is the callbacks' state, alive while the exportable is.
	let state = unsafe { &*data.cast::<State>() };
	static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
	if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
		tracing::warn!("WPE WebKit exported a wl_drm buffer, which is not shown");
	}
	// SAFETY: the live exportable and the resource it exported.
	unsafe {
		(state
			.fdo
			.wpe_view_backend_exportable_fdo_dispatch_release_buffer)(
			state.exportable.get(), resource
		);
		(state
			.fdo
			.wpe_view_backend_exportable_fdo_dispatch_frame_complete)(state.exportable.get());
	}
}

/// A GPU frame: shown as is; its key is the nested buffer resource, whose
/// destruction is watched so the presenter drops its own buffer.
#[cfg(target_os = "linux")]
unsafe extern "C" fn export_dmabuf_resource(data: *mut c_void, resource: *const DmabufResource) {
	// SAFETY: as above; `resource` is valid during the call.
	let (state, resource) = unsafe { (&*data.cast::<State>(), &*resource) };
	let key = resource.buffer_resource as usize;
	let watched = state.listeners.borrow().iter().any(|&l| {
		// SAFETY: listeners in the list are alive.
		unsafe { (*l).key == key }
	});
	if !watched {
		let listener = Box::into_raw(Box::new(Listener {
			link: WlList { prev: std::ptr::null_mut(), next: std::ptr::null_mut() },
			notify: buffer_destroyed,
			page: std::ptr::from_ref(state),
			key,
		}));
		// SAFETY: a live resource; the listener stays allocated until it
		// is notified or the state unlinks it.
		unsafe { (state.fdo.wl_resource_add_destroy_listener)(resource.buffer_resource, listener) };
		state.listeners.borrow_mut().push(listener);
	}
	let planes = (0..usize::from(resource.n_planes.min(4)))
		.map(|i| Plane {
			fd:       resource.fds[i],
			offset:   resource.offsets[i],
			stride:   resource.strides[i],
			modifier: resource.modifiers[i],
		})
		.collect();
	(state.sink.frame)(Frame::Dmabuf(Dmabuf {
		key,
		width: resource.width,
		height: resource.height,
		format: resource.format,
		planes,
	}));
}

/// A GPU buffer's resource is going.
#[cfg(target_os = "linux")]
unsafe extern "C" fn buffer_destroyed(listener: *mut Listener, _: *mut c_void) {
	// SAFETY: a listener `export_dmabuf_resource` made; libwayland unlinks
	// nothing itself, so it is unlinked here, then freed.
	unsafe {
		let state = &*(*listener).page;
		let key = (*listener).key;
		(state.fdo.wl_list_remove)(&raw mut (*listener).link);
		state.listeners.borrow_mut().retain(|&l| l != listener);
		drop(Box::from_raw(listener));
		(state.sink.gone)(key);
	}
}

/// A shared-memory frame: copied, then handed back at once.
#[cfg(target_os = "linux")]
unsafe extern "C" fn export_shm_buffer(data: *mut c_void, exported: *mut c_void) {
	// SAFETY: as above.
	let state = unsafe { &*data.cast::<State>() };
	let fdo = state.fdo;
	// SAFETY: the exported buffer is valid until released below; its
	// memory is read between begin and end of access.
	unsafe {
		let buffer = (fdo.wpe_fdo_shm_exported_buffer_get_shm_buffer)(exported);
		if !buffer.is_null() {
			(fdo.wl_shm_buffer_begin_access)(buffer);
			let width = (fdo.wl_shm_buffer_get_width)(buffer).max(0) as u32;
			let height = (fdo.wl_shm_buffer_get_height)(buffer).max(0) as u32;
			let stride = (fdo.wl_shm_buffer_get_stride)(buffer).max(0) as u32;
			let pixels = (fdo.wl_shm_buffer_get_data)(buffer).cast::<u8>();
			if !pixels.is_null() && width > 0 && height > 0 && stride >= width * 4 {
				let format = if (fdo.wl_shm_buffer_get_format)(buffer) == SHM_XRGB {
					Format::Xrgb8888
				} else {
					Format::Argb8888
				};
				let data = std::slice::from_raw_parts(pixels, stride as usize * height as usize);
				(state.sink.frame)(Frame::Shm(Shm { width, height, stride, format, data }));
			}
			(fdo.wl_shm_buffer_end_access)(buffer);
		}
		(fdo.wpe_view_backend_exportable_fdo_dispatch_release_shm_exported_buffer)(
			state.exportable.get(),
			exported,
		);
	}
}
