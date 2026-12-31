//! WPE WebKit through WPE Platform (2.54 and later), where libwpe and
//! WPEBackend-fdo are not installed: a display and a view of the host's own
//! (subclasses of `WPEDisplay` and `WPEView`, registered here) take the
//! buffers the web process draws and hand them to the presenter as the fdo
//! exportable did: GPU buffers (`WPEBufferDMABuf`, allocated on the GPU
//! behind the host's EGL display) when that display imports `linux-dmabuf`
//! and the presenter takes them, else shared memory (`WPEBufferSHM`), each
//! released once the presenter is done with it. Input goes in as
//! `WPEEvent`s, in CSS px. Each view sits in a toplevel of WPE's headless
//! platform, which only keeps state (size, scale, active), so WebKit sees
//! it in a window; the display's clipboard (`StencilWPEClipboard`) both
//! receives staged pastes ([`Platform::stage_paste`]) and mirrors local
//! WebKit writes to the host clipboard ([`Platform::set_clipboard_write`]).

use std::{
	cell::{Cell, RefCell},
	ffi::{CStr, c_char, c_int, c_uint, c_void},
	sync::OnceLock,
};

use stencil_input::Held;

#[cfg(target_os = "macos")]
use super::engine::IoSurface;
#[cfg(not(target_os = "linux"))]
use super::engine::{Clock, Tick};
#[cfg(target_os = "linux")]
use super::wpe::gpu_disabled;
use super::{
	engine::{
		Buttons, Caps, Dmabuf, Format, Frame, Input, Plane, Shm, Sink, TouchPhase, WheelStep,
		second_end,
	},
	glib::{self, GError, Glib, ObjectClass},
	now,
	webkit::line_step,
	wpe::ObjectNew,
};
#[cfg(target_os = "linux")]
use crate::linux::web::egl;
use crate::{
	ClipboardData, PointerButton,
	dl::{Library, api},
};

api! {
	/// WPE WebKit's version.
	struct Version {
		fn webkit_get_major_version() -> c_uint;
		fn webkit_get_minor_version() -> c_uint;
	}
}

api! {
	/// WPE Platform and the parts of GObject's type system it needs
	/// (reached through WPE WebKit, which links both).
	struct Api {
		fn webkit_web_view_get_wpe_view(*mut c_void) -> *mut c_void;
		fn g_type_check_instance_is_a(*mut c_void, usize) -> c_int;
		fn g_object_set_data(*mut c_void, *const c_char, *mut c_void);
		fn g_object_get_data(*mut c_void, *const c_char) -> *mut c_void;
		fn g_object_weak_ref(*mut c_void, WeakNotify, *mut c_void);
		fn g_object_weak_unref(*mut c_void, WeakNotify, *mut c_void);
		fn g_bytes_get_data(*mut c_void, *mut usize) -> *const c_void;
		fn wpe_clipboard_get_type() -> usize;
		fn wpe_display_get_type() -> usize;
		fn wpe_view_get_type() -> usize;
		fn wpe_toplevel_headless_get_type() -> usize;
		fn wpe_buffer_shm_get_type() -> usize;
		fn wpe_display_connect(*mut c_void, *mut *mut GError) -> c_int;
		fn wpe_display_set_available_input_devices(*mut c_void, c_uint);
		fn wpe_display_get_clipboard(*mut c_void) -> *mut c_void;
		fn wpe_clipboard_set_content(*mut c_void, *mut c_void);
		fn wpe_clipboard_content_new() -> *mut c_void;
		fn wpe_clipboard_content_set_text(*mut c_void, *const c_char);
		fn wpe_clipboard_content_set_bytes(*mut c_void, *const c_char, *mut c_void);
		fn wpe_clipboard_content_get_text(*mut c_void) -> *const c_char;
		fn wpe_clipboard_content_get_bytes(*mut c_void, *const c_char) -> *mut c_void;
		fn wpe_clipboard_content_unref(*mut c_void);
		fn wpe_drm_device_new(*const c_char, *const c_char) -> *mut c_void;
		fn wpe_view_get_toplevel(*mut c_void) -> *mut c_void;
		fn wpe_view_get_width(*mut c_void) -> c_int;
		fn wpe_view_get_height(*mut c_void) -> c_int;
		fn wpe_view_resized(*mut c_void, c_int, c_int);
		fn wpe_view_set_visible(*mut c_void, c_int);
		fn wpe_view_map(*mut c_void);
		fn wpe_view_focus_in(*mut c_void);
		fn wpe_view_focus_out(*mut c_void);
		fn wpe_view_buffer_rendered(*mut c_void, *mut c_void);
		fn wpe_view_buffer_released(*mut c_void, *mut c_void);
		fn wpe_view_event(*mut c_void, *mut c_void);
		fn wpe_toplevel_resized(*mut c_void, c_int, c_int);
		fn wpe_toplevel_scale_changed(*mut c_void, f64);
		fn wpe_event_pointer_button_new(c_int, *mut c_void, c_int, u32, c_uint, c_uint, f64, f64, c_uint) -> *mut c_void;
		fn wpe_event_pointer_move_new(c_int, *mut c_void, c_int, u32, c_uint, f64, f64, f64, f64) -> *mut c_void;
		fn wpe_event_scroll_new(*mut c_void, c_int, u32, c_uint, f64, f64, c_int, c_int, f64, f64) -> *mut c_void;
		fn wpe_event_keyboard_new(c_int, *mut c_void, c_int, u32, c_uint, c_uint, c_uint) -> *mut c_void;
		fn wpe_event_touch_new(c_int, *mut c_void, c_int, u32, c_uint, u32, f64, f64) -> *mut c_void;
		fn wpe_event_unref(*mut c_void);
		fn wpe_buffer_get_width(*mut c_void) -> c_int;
		fn wpe_buffer_get_height(*mut c_void) -> c_int;
		fn wpe_buffer_shm_get_data(*mut c_void) -> *mut c_void;
		fn wpe_buffer_shm_get_stride(*mut c_void) -> c_uint;
	}
}

api! {
	/// WPE Platform's GPU buffers (`WPEBufferDMABuf`): file descriptors, so
	/// only its Unix builds have them.
	struct DmabufApi {
		fn wpe_buffer_dma_buf_get_type() -> usize;
		fn wpe_buffer_dma_buf_get_format(*mut c_void) -> u32;
		fn wpe_buffer_dma_buf_get_n_planes(*mut c_void) -> u32;
		fn wpe_buffer_dma_buf_get_fd(*mut c_void, u32) -> c_int;
		fn wpe_buffer_dma_buf_get_offset(*mut c_void, u32) -> u32;
		fn wpe_buffer_dma_buf_get_stride(*mut c_void, u32) -> u32;
		fn wpe_buffer_dma_buf_get_modifier(*mut c_void) -> u64;
	}
}

#[cfg(target_os = "macos")]
api! {
	/// WPE Platform's macOS GPU buffers (`WPEBufferIOSurface`), which only
	/// a build that draws pages into `IOSurface`s has.
	struct SurfaceApi {
		fn wpe_buffer_iosurface_get_type() -> usize;
		fn wpe_buffer_iosurface_get_surface(*mut c_void) -> *mut c_void;
	}
}

#[cfg(windows)]
api! {
	/// WPE Platform's Windows presentation: the web process draws a view's
	/// frames straight into a window of the host's. Only a build that can
	/// has it.
	struct WindowApi {
		fn wpe_view_set_native_window(*mut c_void, *mut c_void);
	}
}

#[cfg(not(target_os = "linux"))]
api! {
	/// WPE Platform's screens and their sync observers, which the host
	/// subclasses to pace pages by its display's refreshes.
	struct ScreenApi {
		fn wpe_screen_get_type() -> usize;
		fn wpe_screen_sync_observer_get_type() -> usize;
		fn wpe_screen_set_size(*mut c_void, c_int, c_int);
		fn wpe_screen_set_scale(*mut c_void, f64);
		fn wpe_screen_set_refresh_rate(*mut c_void, c_int);
	}
}

/// `GWeakNotify`.
type WeakNotify = unsafe extern "C" fn(*mut c_void, *mut c_void);

/// `WPEViewClass::render_buffer`.
type RenderBuffer =
	unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void, c_uint, *mut *mut GError) -> c_int;

/// `WPEViewClass` (WPE Platform 2.54).
#[repr(C)]
#[allow(dead_code, reason = "GLib makes class structures; the host only writes into them")]
struct ViewClass {
	/// `GObjectClass`.
	parent:          ObjectClass,
	/// `buffers_changed`.
	buffers_changed: *mut c_void,
	/// `render_buffer`.
	render_buffer:   Option<RenderBuffer>,
	/// `lock_pointer` to `get_accessible`, then the padding.
	rest:            [*mut c_void; 7 + 32],
}

/// `WPEDisplayClass::connect`.
type Connect = unsafe extern "C" fn(*mut c_void, *mut *mut GError) -> c_int;

/// `WPEDisplayClass` (WPE Platform 2.54).
#[repr(C)]
#[allow(dead_code, reason = "GLib makes class structures; the host only writes into them")]
struct DisplayClass {
	/// `GObjectClass`.
	parent: ObjectClass,
	/// `connect`.
	connect: Option<Connect>,
	/// `create_view`.
	create_view: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
	/// `get_egl_display`.
	get_egl_display: Option<unsafe extern "C" fn(*mut c_void, *mut *mut GError) -> *mut c_void>,
	/// `get_keymap`.
	get_keymap: *mut c_void,
	/// `get_clipboard`.
	get_clipboard: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
	/// `get_preferred_buffer_formats`.
	get_preferred_buffer_formats: *mut c_void,
	/// `get_n_screens`.
	get_n_screens: Option<unsafe extern "C" fn(*mut c_void) -> c_uint>,
	/// `get_screen`.
	get_screen: Option<unsafe extern "C" fn(*mut c_void, c_uint) -> *mut c_void>,
	/// `get_drm_device`.
	get_drm_device: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
	/// `use_explicit_sync`.
	use_explicit_sync: *mut c_void,
	/// `create_input_method_context`.
	create_input_method_context: *mut c_void,
	/// `create_toplevel`.
	create_toplevel: Option<unsafe extern "C" fn(*mut c_void, c_uint) -> *mut c_void>,
	/// `create_gamepad_manager`.
	create_gamepad_manager: *mut c_void,
	/// Padding.
	padding: [*mut c_void; 32],
}

/// `WPEClipboardClass::changed`.
type ClipboardChanged = unsafe extern "C" fn(*mut c_void, *mut c_void, c_int, *mut c_void);

/// `WPEClipboardClass` (WPE Platform 2.54).
#[repr(C)]
#[allow(dead_code, reason = "GLib makes class structures; the host only writes into them")]
struct ClipboardClass {
	/// `GObjectClass`.
	parent:  ObjectClass,
	/// `read`.
	read:    *mut c_void,
	/// `changed`.
	changed: Option<ClipboardChanged>,
	/// Padding.
	padding: [*mut c_void; 8],
}

/// `WPEScreenClass` (WPE Platform 2.54).
#[cfg(not(target_os = "linux"))]
#[repr(C)]
#[allow(dead_code, reason = "GLib makes class structures; the host only writes into them")]
struct ScreenClass {
	/// `GObjectClass`.
	parent:            ObjectClass,
	/// `invalidate`.
	invalidate:        *mut c_void,
	/// `get_sync_observer`.
	get_sync_observer: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
	/// Padding.
	padding:           [*mut c_void; 8],
}

/// `WPEScreenSyncObserverClass` (WPE Platform 2.54).
#[cfg(not(target_os = "linux"))]
#[repr(C)]
#[allow(dead_code, reason = "GLib makes class structures; the host only writes into them")]
struct SyncClass {
	/// `GObjectClass`.
	parent:  ObjectClass,
	/// `start`: the first callback was added.
	start:   Option<unsafe extern "C" fn(*mut c_void)>,
	/// `stop`: the last callback was removed.
	stop:    Option<unsafe extern "C" fn(*mut c_void)>,
	/// `sync`: calls the callbacks (the parent's; any thread).
	sync:    Option<unsafe extern "C" fn(*mut c_void)>,
	/// Padding.
	padding: [*mut c_void; 8],
}

/// The id of the host's one screen (0 is WebKit's "no display").
#[cfg(not(target_os = "linux"))]
const SCREEN_ID: c_uint = 1;

/// The host's screen, whose sync observer paces pages by the display's
/// refreshes.
#[cfg(not(target_os = "linux"))]
struct Screen {
	/// The `WPEScreen` (kept for the process), as an address.
	handle:   usize,
	/// Its `WPEScreenSyncObserver` (kept for the process), as an address.
	observer: usize,
	/// The display's clock.
	clock:    Clock,
}

/// `WPEEventType`s.
mod event {
	use std::ffi::c_int;

	/// `WPE_EVENT_POINTER_DOWN`.
	pub const POINTER_DOWN: c_int = 1;
	/// `WPE_EVENT_POINTER_UP`.
	pub const POINTER_UP: c_int = 2;
	/// `WPE_EVENT_POINTER_MOVE`.
	pub const POINTER_MOVE: c_int = 3;
	/// `WPE_EVENT_POINTER_LEAVE`.
	pub const POINTER_LEAVE: c_int = 5;
	/// `WPE_EVENT_KEYBOARD_KEY_DOWN`.
	pub const KEY_DOWN: c_int = 7;
	/// `WPE_EVENT_KEYBOARD_KEY_UP`.
	pub const KEY_UP: c_int = 8;
	/// `WPE_EVENT_TOUCH_DOWN`.
	pub const TOUCH_DOWN: c_int = 9;
	/// `WPE_EVENT_TOUCH_UP`.
	pub const TOUCH_UP: c_int = 10;
	/// `WPE_EVENT_TOUCH_MOVE`.
	pub const TOUCH_MOVE: c_int = 11;
}

/// `WPE_INPUT_SOURCE_MOUSE`.
const SOURCE_MOUSE: c_int = 0;
/// `WPE_INPUT_SOURCE_KEYBOARD`.
const SOURCE_KEYBOARD: c_int = 2;
/// `WPE_INPUT_SOURCE_TOUCHSCREEN`.
const SOURCE_TOUCHSCREEN: c_int = 3;
/// `WPE_AVAILABLE_INPUT_DEVICE_MOUSE | WPE_AVAILABLE_INPUT_DEVICE_KEYBOARD`.
const MOUSE_AND_KEYBOARD: c_uint = 1 | 2;
/// What WebKit multiplies a mouse's precise scroll deltas by (libwpe took
/// them as they were).
const SCROLL_MULTIPLIER: f64 = 2.5;
/// The view's data key for its page's [`State`].
const STATE_KEY: &CStr = c"stencil-wpe-page";

/// What the classes' functions reach, set once before the display is made.
struct Shared {
	/// WPE Platform.
	api:            Api,
	/// `g_object_new`.
	new:            ObjectNew,
	/// The host's view type.
	view_type:      usize,
	/// `WPEToplevelHeadless`.
	toplevel_type:  usize,
	/// The host's clipboard type (`StencilWPEClipboard`).
	clipboard_type: usize,
	/// `WPEBufferDMABuf`'s functions and type; `None` in a build without
	/// GPU buffers (Windows).
	dmabuf:         Option<(DmabufApi, usize)>,
	/// `WPEBufferSHM`.
	shm_type:       usize,
	/// GPU buffers: the host's `EGLDisplay` and the `WPEDRMDevice` behind it
	/// (kept for the process), as addresses; `None`: shared memory only.
	gpu:            Option<(usize, usize)>,
	/// The host's screen; `None`: pages run on the engine's own timer.
	#[cfg(not(target_os = "linux"))]
	screen:         Option<Screen>,
	/// `WPEBufferIOSurface`'s functions and type; `None` in a build that
	/// sends shared memory only.
	#[cfg(target_os = "macos")]
	iosurface:      Option<(SurfaceApi, usize)>,
	/// Presenting into the host's windows; `None` in a build that sends
	/// shared memory only.
	#[cfg(windows)]
	window:         Option<WindowApi>,
}

/// The process's WPE Platform types and functions.
static SHARED: OnceLock<Shared> = OnceLock::new();

/// The parent `WPEClipboardClass::changed` handler, chained to before mirroring
/// writes.
static PARENT_CLIPBOARD_CHANGED: OnceLock<ClipboardChanged> = OnceLock::new();

/// The singleton `StencilWPEClipboard` created for the primary display, as an
/// address.
static CLIPBOARD: OnceLock<usize> = OnceLock::new();

/// Callback receiving local WPE clipboard writes on the main thread.
type ClipboardWrite = Box<dyn Fn(&ClipboardData)>;

thread_local! {
	/// Host clipboard sink receiving local WebKit writes.
	static CLIPBOARD_WRITE: RefCell<Option<ClipboardWrite>> = const { RefCell::new(None) };
	/// Whether [`Platform::stage_paste`] is writing to the WPE clipboard.
	static STAGING_PASTE: Cell<bool> = const { Cell::new(false) };
}

/// Restores [`STAGING_PASTE`] on drop so staged pastes never mirror back.
struct StagingGuard(bool);

impl StagingGuard {
	/// Marks the current scope as staging a host paste onto WPE's clipboard.
	fn enter() -> Self {
		Self(STAGING_PASTE.with(|flag| flag.replace(true)))
	}
}

impl Drop for StagingGuard {
	fn drop(&mut self) {
		STAGING_PASTE.with(|flag| flag.set(self.0));
	}
}

/// WPE Platform, set up: the host's display.
pub struct Platform {
	/// What the classes' functions reach.
	shared:  &'static Shared,
	/// The host's `WPEDisplay` (kept for the process).
	display: *mut c_void,
}

impl Platform {
	/// Registers the host's display and view types on WPE WebKit 2.54 or
	/// later (whose class layouts they follow) and makes the display, on
	/// the GPU behind the host's EGL display (`caps` and [`gpu_disabled`]
	/// permitting) or for shared memory.
	pub fn load(lib: Library, caps: Caps, new: ObjectNew, glib: &Glib) -> Result<Self, String> {
		let version = Version::load(lib)?;
		// SAFETY: plain getters.
		let (major, minor) =
			unsafe { ((version.webkit_get_major_version)(), (version.webkit_get_minor_version)()) };
		if (major, minor) < (2, 54) {
			return Err(format!(
				"libWPEBackend-fdo-1.0.so.1 not found, which WPE WebKit {major}.{minor} needs (2.54 \
				 and later run without it)"
			));
		}
		let api = Api::load(lib)?;
		// GPU buffers are `linux-dmabuf`s: the other hosts' frames are
		// shared memory.
		#[cfg(not(target_os = "linux"))]
		let (Caps { clock }, wanted, gpu) = (caps, false, None);
		#[cfg(not(target_os = "linux"))]
		let screen = clock.and_then(|clock| {
			screen(lib, glib, new, clock)
				.inspect_err(|why| tracing::warn!(why, "pages run on WPE WebKit's own frame timer"))
				.ok()
		});
		#[cfg(target_os = "linux")]
		let wanted = caps.dmabuf && !gpu_disabled();
		#[cfg(target_os = "linux")]
		let gpu = wanted
			.then(|| egl::display(caps.display))
			.flatten()
			.and_then(|display| {
				let nodes = egl::drm_nodes(caps.display)?;
				let primary = nodes.primary.as_ref()?;
				let render = nodes
					.render
					.as_ref()
					.map_or(std::ptr::null(), |n| n.as_ptr());
				// SAFETY: NUL-terminated paths (the render node may be null),
				// copied.
				let device = unsafe { (api.wpe_drm_device_new)(primary.as_ptr(), render) };
				(!device.is_null()).then_some((display as usize, device as usize))
			});
		if wanted && gpu.is_none() {
			tracing::warn!("WPE WebKit has no EGL device on the host's display, frames use shm");
		}
		// SAFETY: type getters.
		let (display_parent, view_parent, clipboard_parent, toplevel_type, shm_type) = unsafe {
			(
				(api.wpe_display_get_type)(),
				(api.wpe_view_get_type)(),
				(api.wpe_clipboard_get_type)(),
				(api.wpe_toplevel_headless_get_type)(),
				(api.wpe_buffer_shm_get_type)(),
			)
		};
		let dmabuf = DmabufApi::load(lib).ok().map(|gpu| {
			// SAFETY: a type getter.
			let kind = unsafe { (gpu.wpe_buffer_dma_buf_get_type)() };
			(gpu, kind)
		});
		let view_type =
			glib.register(view_parent, c"StencilWPEView", size_of::<ViewClass>(), view_class_init)?;
		let clipboard_type = glib.register(
			clipboard_parent,
			c"StencilWPEClipboard",
			size_of::<ClipboardClass>(),
			clipboard_class_init,
		)?;
		let display_type = glib.register(
			display_parent,
			c"StencilWPEDisplay",
			size_of::<DisplayClass>(),
			display_class_init,
		)?;
		SHARED
			.set(Shared {
				api,
				new,
				view_type,
				toplevel_type,
				clipboard_type,
				dmabuf,
				shm_type,
				gpu,
				#[cfg(not(target_os = "linux"))]
				screen,
				#[cfg(target_os = "macos")]
				iosurface: SurfaceApi::load(lib).ok().map(|surfaces| {
					// SAFETY: a type getter.
					let kind = unsafe { (surfaces.wpe_buffer_iosurface_get_type)() };
					(surfaces, kind)
				}),
				#[cfg(windows)]
				window: WindowApi::load(lib).ok(),
			})
			.map_err(|_| String::from("WPE Platform is already set up"))?;
		let shared = SHARED.get().ok_or("WPE Platform is not set up")?;
		// SAFETY: the display type registered above, without properties
		// (the list NUL-terminated). The first display made is WPE's
		// primary one, whose clipboard WebKit uses.
		let display = unsafe { new(display_type, std::ptr::null::<c_char>()) };
		if display.is_null() {
			return Err(stencil_i18n::tr!("web_error.wpe_display").into_owned());
		}
		let mut error = std::ptr::null_mut();
		// SAFETY: a live display; `error` is filled on failure.
		if unsafe { (shared.api.wpe_display_connect)(display, &mut error) } == 0 {
			// SAFETY: the error WPE handed over.
			return Err(unsafe { glib::take_error(glib, error, "WPE Platform cannot connect") });
		}
		// SAFETY: a live display.
		unsafe {
			(shared.api.wpe_display_set_available_input_devices)(display, MOUSE_AND_KEYBOARD);
		}
		tracing::debug!(gpu = gpu.is_some(), major, minor, "WPE Platform loaded");
		Ok(Self { shared, display })
	}

	/// The host's `WPEDisplay`, which web views are made on.
	pub const fn display(&self) -> *mut c_void {
		self.display
	}

	/// Puts `text` (and `html`) on the display's clipboard, which WebKit's
	/// `Paste` reads.
	pub fn stage_paste(&self, glib: &Glib, text: &str, html: Option<&str>) {
		let _guard = StagingGuard::enter();
		let api = &self.shared.api;
		let text = glib::c_string(text);
		// SAFETY: a live display, whose clipboard lives with it; the content
		// copies the text and references the bytes, both released here.
		unsafe {
			let content = (api.wpe_clipboard_content_new)();
			(api.wpe_clipboard_content_set_text)(content, text.as_ptr());
			if let Some(html) = html {
				let bytes = (glib.api.g_bytes_new)(html.as_ptr().cast(), html.len());
				(api.wpe_clipboard_content_set_bytes)(content, c"text/html".as_ptr(), bytes);
				(glib.api.g_bytes_unref)(bytes);
			}
			(api.wpe_clipboard_set_content)((api.wpe_display_get_clipboard)(self.display), content);
			(api.wpe_clipboard_content_unref)(content);
		}
	}

	/// Installs the host callback that receives local WebKit clipboard writes.
	pub fn set_clipboard_write(write: impl Fn(&ClipboardData) + 'static) {
		CLIPBOARD_WRITE.with(|slot| *slot.borrow_mut() = Some(Box::new(write)));
	}

	/// Whether a host clipboard-write sink is currently installed.
	pub fn has_clipboard_write() -> bool {
		CLIPBOARD_WRITE.with(|slot| slot.borrow().is_some())
	}

	/// The surface of `web_view` (made on [`display`](Self::display)): its
	/// view, whose frames go to `sink`, shown.
	pub fn surface(
		&self,
		glib: &'static Glib,
		web_view: *mut c_void,
		sink: Sink,
	) -> Result<Surface, String> {
		let shared = self.shared;
		// SAFETY: a live web view, which owns its view.
		let view = unsafe { (shared.api.webkit_web_view_get_wpe_view)(web_view) };
		if view.is_null() {
			return Err(stencil_i18n::tr!("web_error.wpe_missing_view").into_owned());
		}
		// SAFETY: a live view; this reference is the state's.
		let view = unsafe { (glib.api.g_object_ref)(view) };
		let state = Box::new(State {
			shared,
			glib,
			view,
			sink,
			shown: Cell::new(std::ptr::null_mut()),
			watched: RefCell::new(Vec::new()),
		});
		// SAFETY: a live view; the state stays at this address until its
		// drop clears the data.
		unsafe {
			(shared.api.g_object_set_data)(
				view,
				STATE_KEY.as_ptr(),
				(&raw const *state).cast_mut().cast(),
			);
			(shared.api.wpe_view_map)(view);
		}
		Ok(Surface { state, scale: Cell::new(1.0), pointer: Cell::new(None), buttons: Cell::new(0) })
	}
}

/// Makes the host's screen and its sync observer, of types registered here,
/// for `clock`'s display.
#[cfg(not(target_os = "linux"))]
fn screen(lib: Library, glib: &Glib, new: ObjectNew, clock: Clock) -> Result<Screen, String> {
	let screens = ScreenApi::load(lib)?;
	// SAFETY: type getters.
	let (screen_parent, sync_parent) =
		unsafe { ((screens.wpe_screen_get_type)(), (screens.wpe_screen_sync_observer_get_type)()) };
	let sync_type = glib.register(
		sync_parent,
		c"StencilWPEScreenSync",
		size_of::<SyncClass>(),
		sync_class_init,
	)?;
	let screen_type = glib.register(
		screen_parent,
		c"StencilWPEScreen",
		size_of::<ScreenClass>(),
		screen_class_init,
	)?;
	// SAFETY: the types registered above; the screen's `id` is a `guint`
	// construct property, and both lists are NUL-terminated.
	let (screen, observer) = unsafe {
		(
			new(screen_type, c"id".as_ptr(), SCREEN_ID, std::ptr::null::<c_char>()),
			new(sync_type, std::ptr::null::<c_char>()),
		)
	};
	if screen.is_null() || observer.is_null() {
		return Err(stencil_i18n::tr!("web_error.wpe_screen").into_owned());
	}
	// SAFETY: a live screen; the refresh rate is in mHz.
	unsafe {
		(screens.wpe_screen_set_size)(screen, clock.size.0, clock.size.1);
		(screens.wpe_screen_set_scale)(screen, clock.scale);
		(screens.wpe_screen_set_refresh_rate)(screen, (clock.hz * 1000.0).round() as c_int);
	}
	Ok(Screen { handle: screen.addr(), observer: observer.addr(), clock })
}

/// The host's screen, once WPE Platform is set up with one.
#[cfg(not(target_os = "linux"))]
fn host_screen() -> Option<&'static Screen> {
	SHARED.get()?.screen.as_ref()
}

/// Fills the screen class in: its sync observer is the host's.
#[cfg(not(target_os = "linux"))]
unsafe extern "C" fn screen_class_init(class: *mut c_void, _: *mut c_void) {
	// SAFETY: the class structure GLib made at the parent's size, which
	// `register` checked covers `ScreenClass`.
	unsafe { (*class.cast::<ScreenClass>()).get_sync_observer = Some(screen_sync_observer) };
}

/// The screen's sync observer (the screen does not own a reference).
#[cfg(not(target_os = "linux"))]
unsafe extern "C" fn screen_sync_observer(_: *mut c_void) -> *mut c_void {
	host_screen().map_or(std::ptr::null_mut(), |screen| screen.observer as *mut c_void)
}

/// Fills the sync observer class in: the host's clock runs while WebKit
/// observes; `sync` stays the parent's, which calls WebKit back.
#[cfg(not(target_os = "linux"))]
unsafe extern "C" fn sync_class_init(class: *mut c_void, _: *mut c_void) {
	let class = class.cast::<SyncClass>();
	// SAFETY: as above, for `SyncClass`.
	unsafe {
		(*class).start = Some(sync_start);
		(*class).stop = Some(sync_stop);
	}
}

/// WebKit observes the display's refreshes: the host's clock fires its
/// tick on each.
#[cfg(not(target_os = "linux"))]
unsafe extern "C" fn sync_start(observer: *mut c_void) {
	let Some(screen) = host_screen() else {
		return;
	};
	// SAFETY: a live instance of the host's observer type, which starts with
	// the address of its class, a `SyncClass`.
	let sync = unsafe { (**observer.cast::<*const SyncClass>()).sync };
	if let Some(sync) = sync {
		(screen.clock.run)(Some(Tick { observer: observer.addr(), sync }));
	}
}

/// WebKit no longer observes the display's refreshes.
#[cfg(not(target_os = "linux"))]
unsafe extern "C" fn sync_stop(_: *mut c_void) {
	if let Some(screen) = host_screen() {
		(screen.clock.run)(None);
	}
}

/// The display's one screen, the host's.
#[cfg(not(target_os = "linux"))]
const unsafe extern "C" fn display_n_screens(_: *mut c_void) -> c_uint {
	1
}

/// The host's screen (the display has no other; not a new reference).
#[cfg(not(target_os = "linux"))]
unsafe extern "C" fn display_screen(_: *mut c_void, index: c_uint) -> *mut c_void {
	host_screen()
		.filter(|_| index == 0)
		.map_or(std::ptr::null_mut(), |screen| screen.handle as *mut c_void)
}

/// Fills the display class in: connecting succeeds at once, views are the
/// host's, toplevels headless, the clipboard bridges to the host's; with GPU
/// buffers, the host's EGL display and its device; with a clock, the host's
/// screen.
unsafe extern "C" fn display_class_init(class: *mut c_void, _: *mut c_void) {
	let gpu = SHARED.get().is_some_and(|shared| shared.gpu.is_some());
	let class = class.cast::<DisplayClass>();
	// SAFETY: the class structure GLib made at the parent's size, which
	// `register` checked covers `DisplayClass`.
	unsafe {
		(*class).connect = Some(display_connect);
		(*class).create_view = Some(display_create_view);
		(*class).create_toplevel = Some(display_create_toplevel);
		(*class).get_clipboard = Some(display_get_clipboard);
		if gpu {
			(*class).get_egl_display = Some(display_egl);
			(*class).get_drm_device = Some(display_drm_device);
		}
		#[cfg(not(target_os = "linux"))]
		if host_screen().is_some() {
			(*class).get_n_screens = Some(display_n_screens);
			(*class).get_screen = Some(display_screen);
		}
	}
}

/// Fills the view class in: buffers go to the page's presenter.
unsafe extern "C" fn view_class_init(class: *mut c_void, _: *mut c_void) {
	// SAFETY: as above, for `ViewClass`.
	unsafe { (*class.cast::<ViewClass>()).render_buffer = Some(view_render_buffer) };
}

/// Fills the clipboard class in: saves the parent `changed` handler and
/// intercepts local clipboard writes so they can reach the host clipboard.
unsafe extern "C" fn clipboard_class_init(class: *mut c_void, _: *mut c_void) {
	let class = class.cast::<ClipboardClass>();
	// SAFETY: the class structure GLib made at the parent's size, which
	// `register` checked covers `ClipboardClass`.
	unsafe {
		if let Some(parent) = (*class).changed {
			let _ = PARENT_CLIPBOARD_CHANGED.set(parent);
		}
		(*class).changed = Some(clipboard_changed);
	}
}

/// Returns the display's singleton `StencilWPEClipboard` (borrowed;
/// `wpe_display_get_clipboard` sinks/refs the returned pointer).
unsafe extern "C" fn display_get_clipboard(display: *mut c_void) -> *mut c_void {
	if let Some(&cached) = CLIPBOARD.get() {
		return cached as *mut c_void;
	}
	let Some(shared) = SHARED.get() else {
		return std::ptr::null_mut();
	};
	// SAFETY: the clipboard type registered in `Platform::load` with its
	// `display` construct property, NUL-terminated.
	let clipboard = unsafe {
		(shared.new)(shared.clipboard_type, c"display".as_ptr(), display, std::ptr::null::<c_char>())
	};
	if clipboard.is_null() {
		return std::ptr::null_mut();
	}
	let _ = CLIPBOARD.set(clipboard.addr());
	clipboard
}

/// Forwards local WebKit clipboard writes to the installed host sink after
/// chaining up to `WPEClipboard`'s own `changed` handler.
unsafe extern "C" fn clipboard_changed(
	clipboard: *mut c_void,
	formats: *mut c_void,
	is_local: c_int,
	content: *mut c_void,
) {
	if let Some(parent) = PARENT_CLIPBOARD_CHANGED.get() {
		// SAFETY: parent vfunc invoked with the arguments WPE passed.
		unsafe { parent(clipboard, formats, is_local, content) };
	}
	if content.is_null() {
		return;
	}
	let Some(shared) = SHARED.get() else {
		return;
	};
	dispatch_local_write(is_local != 0, || {
		// SAFETY: `content` is non-null and borrowed for the duration of
		// `changed`.
		unsafe { extract_clipboard(&shared.api, content) }
	});
}

/// Raw flavor slices read from a `WPEClipboardContent`.
#[derive(Default)]
struct ClipboardParts<'a> {
	/// Text set via `wpe_clipboard_content_set_text`.
	text:       Option<String>,
	/// `text/plain;charset=utf-8` bytes.
	plain_utf8: Option<&'a [u8]>,
	/// `text/plain` bytes.
	plain:      Option<&'a [u8]>,
	/// `text/html` bytes.
	html:       Option<&'a [u8]>,
	/// `text/html;charset=utf-8` bytes.
	html_utf8:  Option<&'a [u8]>,
	/// Non-empty pass-through custom flavors.
	custom:     Vec<(String, Vec<u8>)>,
}

/// Filters a `text/uri-list` payload, dropping comments, control characters,
/// and `file:` URIs so web pages cannot expose local filesystem paths.
fn sanitize_uri_list(bytes: &[u8]) -> Option<Vec<u8>> {
	let text = std::str::from_utf8(bytes)
		.ok()?
		.trim_start_matches('\u{feff}')
		.trim_end_matches('\0');
	let kept: Vec<&str> = text
		.lines()
		.map(str::trim)
		.filter(|line| {
			!line.is_empty()
				&& !line.starts_with('#')
				&& !line
					.chars()
					.any(|c| c.is_control() || matches!(c, '\u{feff}' | '\u{2028}' | '\u{2029}'))
				&& !line
					.as_bytes()
					.get(..5)
					.is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"file:"))
		})
		.collect();
	if kept.is_empty() {
		return None;
	}
	let mut out = kept.join("\r\n");
	out.push_str("\r\n");
	Some(out.into_bytes())
}

/// Builds [`ClipboardData`] from raw WPE clipboard flavors, returning `None`
/// when no supported flavor is present (while preserving explicit empty text).
fn clipboard_data_from_parts(parts: ClipboardParts<'_>) -> Option<ClipboardData> {
	let utf8 = |bytes: Option<&[u8]>| {
		bytes
			.filter(|b| !b.is_empty())
			.and_then(|b| std::str::from_utf8(b).ok())
			.map(str::to_owned)
	};
	let text = parts
		.text
		.or_else(|| utf8(parts.plain_utf8))
		.or_else(|| utf8(parts.plain));
	let html = utf8(parts.html).or_else(|| utf8(parts.html_utf8));
	let custom = parts
		.custom
		.into_iter()
		.filter_map(|(mime, bytes)| {
			if mime == stencil_filetype::mime::TEXT_URI_LIST {
				sanitize_uri_list(&bytes).map(|filtered| (mime, filtered))
			} else if bytes.is_empty() {
				None
			} else {
				Some((mime, bytes))
			}
		})
		.collect();
	let data = ClipboardData { text, html, custom, ..ClipboardData::default() };
	(!data.is_empty()).then_some(data)
}

/// Reads supported flavors from a borrowed `WPEClipboardContent`.
///
/// # Safety
/// `content` must be a live `WPEClipboardContent`.
unsafe fn extract_clipboard(api: &Api, content: *mut c_void) -> Option<ClipboardData> {
	use stencil_filetype::mime;

	// SAFETY: `wpe_clipboard_content_get_text` returns a borrowed NUL-terminated
	// UTF-8 string or null, owned by `content`.
	let text = unsafe {
		let ptr = (api.wpe_clipboard_content_get_text)(content);
		(!ptr.is_null()).then(|| CStr::from_ptr(ptr).to_string_lossy().into_owned())
	};
	// SAFETY: `wpe_clipboard_content_get_bytes` returns a borrowed `GBytes` or
	// null, owned by `content`; `g_bytes_get_data` stays valid for `content`.
	let bytes_of = |kind: &str| unsafe {
		let name = glib::c_string(kind);
		let bytes = (api.wpe_clipboard_content_get_bytes)(content, name.as_ptr());
		if bytes.is_null() {
			return None;
		}
		let mut len = 0usize;
		let data = (api.g_bytes_get_data)(bytes, &mut len);
		(!data.is_null() && len > 0).then(|| std::slice::from_raw_parts(data.cast::<u8>(), len))
	};
	let mut custom = Vec::new();
	for kind in [mime::IMAGE_PNG, mime::IMAGE_SVG_XML, mime::TEXT_URI_LIST] {
		if let Some(bytes) = bytes_of(kind) {
			custom.push((String::from(kind), bytes.to_vec()));
		}
	}
	let (plain_utf8, plain) = if text.is_some() {
		(None, None)
	} else {
		let plain_utf8 = bytes_of(mime::TEXT_PLAIN_UTF8);
		let plain = if plain_utf8.is_some_and(|b| std::str::from_utf8(b).is_ok()) {
			None
		} else {
			bytes_of(mime::TEXT_PLAIN)
		};
		(plain_utf8, plain)
	};
	let html = bytes_of(mime::TEXT_HTML);
	let html_utf8 = if html.is_some_and(|b| !b.is_empty() && std::str::from_utf8(b).is_ok()) {
		None
	} else {
		bytes_of(mime::TEXT_HTML_UTF8)
	};
	clipboard_data_from_parts(ClipboardParts { text, plain_utf8, plain, html, html_utf8, custom })
}

/// Invokes the installed host clipboard sink for a local, non-staged write.
fn dispatch_local_write(is_local: bool, read: impl FnOnce() -> Option<ClipboardData>) {
	if !is_local || STAGING_PASTE.with(Cell::get) {
		return;
	}
	CLIPBOARD_WRITE.with(|slot| {
		let Ok(slot) = slot.try_borrow() else {
			return;
		};
		let Some(write) = slot.as_ref() else {
			return;
		};
		let Some(data) = read() else {
			return;
		};
		tracing::debug!(
			text_bytes = data.text.as_ref().map_or_default(String::len),
			html_bytes = data.html.as_ref().map_or_default(String::len),
			custom = data.custom.len(),
			"WPE clipboard write mirrored to system clipboard"
		);
		write(&data);
	});
}

/// The display has nothing to connect to.
const unsafe extern "C" fn display_connect(_: *mut c_void, _: *mut *mut GError) -> c_int {
	1
}

/// A new view of the host's type on `display`.
unsafe extern "C" fn display_create_view(display: *mut c_void) -> *mut c_void {
	let Some(shared) = SHARED.get() else {
		return std::ptr::null_mut();
	};
	// SAFETY: the view type with its construct property, the list
	// NUL-terminated.
	unsafe {
		(shared.new)(shared.view_type, c"display".as_ptr(), display, std::ptr::null::<c_char>())
	}
}

/// A new headless toplevel on `display` (its size and state only).
unsafe extern "C" fn display_create_toplevel(display: *mut c_void, _: c_uint) -> *mut c_void {
	let Some(shared) = SHARED.get() else {
		return std::ptr::null_mut();
	};
	// SAFETY: as above, for `WPEToplevelHeadless`.
	unsafe {
		(shared.new)(shared.toplevel_type, c"display".as_ptr(), display, std::ptr::null::<c_char>())
	}
}

/// The host's EGL display (installed only with GPU buffers).
unsafe extern "C" fn display_egl(_: *mut c_void, _: *mut *mut GError) -> *mut c_void {
	SHARED
		.get()
		.and_then(|shared| shared.gpu)
		.map_or(std::ptr::null_mut(), |(display, _)| display as *mut c_void)
}

/// The GPU behind the host's EGL display (installed only with GPU buffers;
/// the display keeps it).
unsafe extern "C" fn display_drm_device(_: *mut c_void) -> *mut c_void {
	SHARED
		.get()
		.and_then(|shared| shared.gpu)
		.map_or(std::ptr::null_mut(), |(_, device)| device as *mut c_void)
}

/// WebKit hands `view` a frame: it goes to the page's presenter, or, with
/// the page gone, back at once.
unsafe extern "C" fn view_render_buffer(
	view: *mut c_void,
	buffer: *mut c_void,
	_: *const c_void,
	_: c_uint,
	_: *mut *mut GError,
) -> c_int {
	let Some(shared) = SHARED.get() else {
		return 1;
	};
	// SAFETY: a live view; its data is its page's state, or null once the
	// page is gone.
	let state = unsafe { (shared.api.g_object_get_data)(view, STATE_KEY.as_ptr()) };
	if state.is_null() {
		// SAFETY: a live view and the buffer it was handed.
		unsafe {
			(shared.api.wpe_view_buffer_rendered)(view, buffer);
			(shared.api.wpe_view_buffer_released)(view, buffer);
		}
	} else {
		// SAFETY: the state `Platform::surface` set, alive until it clears
		// the data.
		unsafe { (*state.cast::<State>()).render(buffer) };
	}
	1
}

/// A watched GPU buffer was destroyed.
unsafe extern "C" fn buffer_finalized(data: *mut c_void, buffer: *mut c_void) {
	// SAFETY: the state that watched it, which stops watching before it
	// goes.
	let state = unsafe { &*data.cast::<State>() };
	let key = buffer as usize;
	state.watched.borrow_mut().retain(|&k| k != key);
	(state.sink.gone)(key);
}

/// What a page's view reaches while it renders: the frame sink and the
/// buffers handed over.
struct State {
	/// WPE Platform.
	shared:  &'static Shared,
	/// GLib.
	glib:    &'static Glib,
	/// The `WPEView` (a reference of its own).
	view:    *mut c_void,
	/// Where frames go.
	sink:    Sink,
	/// The buffer last handed to the presenter (a reference), until its
	/// frame is on screen.
	shown:   Cell<*mut c_void>,
	/// GPU buffers handed over, watched (weak references) for their
	/// destruction.
	watched: RefCell<Vec<usize>>,
}

impl State {
	/// Hands `buffer` to the presenter: a GPU buffer as is (released when
	/// the presenter is done with it), shared memory copied and released at
	/// once.
	fn render(&self, buffer: *mut c_void) {
		let api = &self.shared.api;
		// SAFETY: a live buffer; the reference is dropped once its frame is
		// done.
		let previous = self
			.shown
			.replace(unsafe { (self.glib.api.g_object_ref)(buffer) });
		if !previous.is_null() {
			// SAFETY: the reference taken for the previous frame.
			unsafe { self.glib.unref(previous) };
		}
		// SAFETY: a live buffer and a type it may be.
		let is = |kind: usize| unsafe { (api.g_type_check_instance_is_a)(buffer, kind) != 0 };
		let gpu = self
			.shared
			.dmabuf
			.as_ref()
			.filter(|(_, kind)| is(*kind))
			.map(|(gpu, _)| gpu);
		#[cfg(target_os = "macos")]
		if let Some((surfaces, _)) = self.shared.iosurface.as_ref().filter(|(_, kind)| is(*kind)) {
			self.iosurface(surfaces, buffer);
			return;
		}
		let shm = is(self.shared.shm_type);
		let handed = if let Some(gpu) = gpu {
			self.dmabuf(gpu, buffer);
			true
		} else {
			let copied = shm && self.shm(buffer);
			if !shm {
				static LOGGED: std::sync::atomic::AtomicBool =
					std::sync::atomic::AtomicBool::new(false);
				if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
					tracing::warn!("WPE WebKit rendered a buffer that is neither dmabuf nor shm");
				}
			}
			// SAFETY: the live view and the buffer it was handed, copied (or
			// not shown).
			unsafe { (api.wpe_view_buffer_released)(self.view, buffer) };
			copied
		};
		if !handed {
			self.frame_done();
		}
	}

	/// Watches GPU buffer `buffer` for its destruction, so the presenter
	/// drops what it kept of it; its key.
	fn watch(&self, buffer: *mut c_void) -> usize {
		let key = buffer as usize;
		if !self.watched.borrow().contains(&key) {
			// SAFETY: a live buffer; the state stops watching before it goes.
			unsafe {
				(self.shared.api.g_object_weak_ref)(
					buffer,
					buffer_finalized,
					std::ptr::from_ref(self).cast_mut().cast(),
				);
			}
			self.watched.borrow_mut().push(key);
		}
		key
	}

	/// Hands `IOSurface` buffer `buffer` over, watched.
	#[cfg(target_os = "macos")]
	fn iosurface(&self, surfaces: &SurfaceApi, buffer: *mut c_void) {
		let api = &self.shared.api;
		let key = self.watch(buffer);
		// SAFETY: a live `WPEBufferIOSurface`, which keeps its surface.
		let frame = unsafe {
			IoSurface {
				key,
				width: (api.wpe_buffer_get_width)(buffer).max(0) as u32,
				height: (api.wpe_buffer_get_height)(buffer).max(0) as u32,
				surface: (surfaces.wpe_buffer_iosurface_get_surface)(buffer),
			}
		};
		(self.sink.frame)(Frame::IoSurface(frame));
	}

	/// Hands GPU buffer `buffer` over, its destruction watched so the
	/// presenter drops its own buffer.
	fn dmabuf(&self, gpu: &DmabufApi, buffer: *mut c_void) {
		let api = &self.shared.api;
		let key = self.watch(buffer);
		// SAFETY: a live `WPEBufferDMABuf` and its planes.
		let frame = unsafe {
			let modifier = (gpu.wpe_buffer_dma_buf_get_modifier)(buffer);
			let planes = (0..(gpu.wpe_buffer_dma_buf_get_n_planes)(buffer).min(4))
				.map(|i| Plane {
					fd: (gpu.wpe_buffer_dma_buf_get_fd)(buffer, i),
					offset: (gpu.wpe_buffer_dma_buf_get_offset)(buffer, i),
					stride: (gpu.wpe_buffer_dma_buf_get_stride)(buffer, i),
					modifier,
				})
				.collect();
			Dmabuf {
				key,
				width: (api.wpe_buffer_get_width)(buffer).max(0) as u32,
				height: (api.wpe_buffer_get_height)(buffer).max(0) as u32,
				format: (gpu.wpe_buffer_dma_buf_get_format)(buffer),
				planes,
			}
		};
		(self.sink.frame)(Frame::Dmabuf(frame));
	}

	/// Copies shared-memory buffer `buffer` to the presenter; whether it
	/// had pixels to copy.
	fn shm(&self, buffer: *mut c_void) -> bool {
		let api = &self.shared.api;
		// SAFETY: a live `WPEBufferSHM`; its bytes live with it, and are read
		// before it is released.
		unsafe {
			let bytes = (api.wpe_buffer_shm_get_data)(buffer);
			if bytes.is_null() {
				return false;
			}
			let mut size = 0;
			let pixels = (api.g_bytes_get_data)(bytes, &mut size).cast::<u8>();
			let width = (api.wpe_buffer_get_width)(buffer).max(0) as u32;
			let height = (api.wpe_buffer_get_height)(buffer).max(0) as u32;
			let stride = (api.wpe_buffer_shm_get_stride)(buffer);
			let len = stride as usize * height as usize;
			if pixels.is_null() || width == 0 || height == 0 || stride < width * 4 || size < len {
				return false;
			}
			let data = std::slice::from_raw_parts(pixels, len);
			// `WPE_PIXEL_FORMAT_ARGB8888`, the only one: premultiplied, blue
			// first in memory.
			(self.sink.frame)(Frame::Shm(Shm {
				width,
				height,
				stride,
				format: Format::Argb8888,
				data,
			}));
		}
		true
	}

	/// The last frame is on screen: WebKit may draw the next.
	fn frame_done(&self) {
		let buffer = self.shown.replace(std::ptr::null_mut());
		if buffer.is_null() {
			return;
		}
		// SAFETY: the live view and the buffer referenced since it was handed
		// over, released here.
		unsafe {
			(self.shared.api.wpe_view_buffer_rendered)(self.view, buffer);
			self.glib.unref(buffer);
		}
	}

	/// Hands GPU buffer `key` back (one no longer watched is gone).
	fn release(&self, key: usize) {
		if self.watched.borrow().contains(&key) {
			// SAFETY: the live view and a live buffer it was handed.
			unsafe { (self.shared.api.wpe_view_buffer_released)(self.view, key as *mut c_void) };
		}
	}
}

impl Drop for State {
	fn drop(&mut self) {
		let api = &self.shared.api;
		let data = std::ptr::from_mut(self).cast::<c_void>();
		// SAFETY: the buffers still watched are alive (their destruction
		// stops the watch); the view is alive through the state's reference,
		// dropped last.
		unsafe {
			for key in self.watched.take() {
				(api.g_object_weak_unref)(key as *mut c_void, buffer_finalized, data);
			}
			let shown = self.shown.replace(std::ptr::null_mut());
			if !shown.is_null() {
				self.glib.unref(shown);
			}
			(api.g_object_set_data)(self.view, STATE_KEY.as_ptr(), std::ptr::null_mut());
			self.glib.unref(self.view);
		}
	}
}

/// One page's view.
pub struct Surface {
	/// What its view reaches (boxed: the view and its buffers point at it).
	state:   Box<State>,
	/// Device px per CSS px.
	scale:   Cell<f64>,
	/// The pointer's last position in CSS px, while over the page.
	pointer: Cell<Option<crate::DVec2>>,
	/// Buttons held (as [`Buttons`]).
	buttons: Cell<Buttons>,
}

impl Surface {
	/// Has the web process present the page's frames straight into `window`
	/// (an `HWND`, as an address) with a swap chain of its own, or (`None`)
	/// hand them over as buffers again, the window keeping the last frame
	/// presented into it. Whether this build of the engine can: one that
	/// cannot goes on handing buffers over.
	#[cfg(windows)]
	pub fn present_into(&self, window: Option<usize>) -> bool {
		let Some(windows) = &self.state.shared.window else {
			return false;
		};
		let window = window.map_or(std::ptr::null_mut(), |window| window as *mut c_void);
		// SAFETY: a live view; the window is the host's own, or null.
		unsafe { (windows.wpe_view_set_native_window)(self.state.view, window) };
		true
	}

	/// Lays out at `width` × `height` CSS px at `scale` device px per CSS px.
	pub fn resize(&self, width: u32, height: u32, scale: f64) {
		let api = &self.state.shared.api;
		let view = self.state.view;
		let scale = if scale > 0.0 { scale } else { 1.0 };
		self.scale.set(scale);
		let size = |n: u32| c_int::try_from(n.max(1)).unwrap_or(c_int::MAX);
		let (width, height) = (size(width), size(height));
		// SAFETY: a live view and its toplevel, if any.
		unsafe {
			let toplevel = (api.wpe_view_get_toplevel)(view);
			if !toplevel.is_null() {
				(api.wpe_toplevel_scale_changed)(toplevel, scale);
				(api.wpe_toplevel_resized)(toplevel, width, height);
			}
			(api.wpe_view_resized)(view, width, height);
		}
	}

	/// Shows or hides the page.
	pub fn set_visible(&self, visible: bool) {
		let api = &self.state.shared.api;
		// SAFETY: a live view.
		unsafe { (api.wpe_view_set_visible)(self.state.view, c_int::from(visible)) };
	}

	/// Focuses or blurs the page.
	pub fn set_focused(&self, focused: bool) {
		let api = &self.state.shared.api;
		// SAFETY: a live view.
		unsafe {
			if focused {
				(api.wpe_view_focus_in)(self.state.view);
			} else {
				(api.wpe_view_focus_out)(self.state.view);
			}
		}
	}

	/// Feeds `input` (device px) to the page (CSS px).
	pub fn input(&self, input: &Input) {
		let time = (now() * 1000.0) as u64 as u32;
		self.dispatch(input, time);
		if let Input::Scroll { x, y, held, step: step @ WheelStep::End, .. } = *input {
			let held = second_end(held);
			self.dispatch(&Input::Scroll { x, y, dx: 0.0, dy: 0.0, held, step }, time);
		}
	}

	/// Hands the view the event `input` makes at `time` (ms).
	fn dispatch(&self, input: &Input, time: u32) {
		let api = &self.state.shared.api;
		let view = self.state.view;
		let scale = self.scale.get();
		// SAFETY: every constructor takes the live view and plain values,
		// and returns a new event, handed to the view and released below.
		let event = unsafe {
			match *input {
				Input::Motion { x, y, buttons, held } => {
					self.buttons.set(buttons);
					let at = crate::DVec2::new(x / scale, y / scale);
					let delta = self
						.pointer
						.replace(Some(at))
						.map_or_default(|prev| at - prev);
					(api.wpe_event_pointer_move_new)(
						event::POINTER_MOVE,
						view,
						SOURCE_MOUSE,
						time,
						modifiers(held, buttons),
						at.x,
						at.y,
						delta.x,
						delta.y,
					)
				},
				Input::Button { x, y, button, pressed, buttons, clicks, held } => {
					self.buttons.set(buttons);
					let at = crate::DVec2::new(x / scale, y / scale);
					// A capture-loss release must not shift the next move's origin.
					if pressed || clicks != 0 {
						self.pointer.set(Some(at));
					}
					let button = match button {
						PointerButton::Primary => 1,
						PointerButton::Auxiliary => 2,
						PointerButton::Secondary => 3,
						PointerButton::Back => 4,
						PointerButton::Forward => 5,
					};
					(api.wpe_event_pointer_button_new)(
						if pressed {
							event::POINTER_DOWN
						} else {
							event::POINTER_UP
						},
						view,
						SOURCE_MOUSE,
						time,
						modifiers(held, buttons),
						button,
						at.x,
						at.y,
						if pressed { clicks.max(1) } else { 0 },
					)
				},
				Input::Leave => {
					self.pointer.set(None);
					(api.wpe_event_pointer_move_new)(
						event::POINTER_LEAVE,
						view,
						SOURCE_MOUSE,
						time,
						0,
						-1.0,
						-1.0,
						0.0,
						0.0,
					)
				},
				Input::Scroll { x, y, dx, dy, held, step } => {
					let axis = |d: f64, view: c_int| wheel_delta(step, d / scale, f64::from(view));
					let dx = axis(dx, (api.wpe_view_get_width)(view));
					let dy = axis(dy, (api.wpe_view_get_height)(view));
					(api.wpe_event_scroll_new)(
						view,
						SOURCE_MOUSE,
						time,
						modifiers(held, self.buttons.get()),
						dx,
						dy,
						c_int::from(step != WheelStep::Notch),
						c_int::from(step == WheelStep::End),
						x / scale,
						y / scale,
					)
				},
				Input::Key { code, sym, pressed, held, .. } => (api.wpe_event_keyboard_new)(
					if pressed {
						event::KEY_DOWN
					} else {
						event::KEY_UP
					},
					view,
					SOURCE_KEYBOARD,
					time,
					modifiers(held, 0),
					code + 8,
					sym,
				),
				Input::Touch { id, phase, x, y } => (api.wpe_event_touch_new)(
					match phase {
						TouchPhase::Down => event::TOUCH_DOWN,
						TouchPhase::Motion => event::TOUCH_MOVE,
						TouchPhase::Up => event::TOUCH_UP,
					},
					view,
					SOURCE_TOUCHSCREEN,
					time,
					0,
					id as u32,
					x / scale,
					y / scale,
				),
			}
		};
		if event.is_null() {
			return;
		}
		// SAFETY: a live view and the new event, released after.
		unsafe {
			(api.wpe_view_event)(view, event);
			(api.wpe_event_unref)(event);
		}
	}

	/// The last frame is on screen.
	pub fn frame_done(&self) {
		self.state.frame_done();
	}

	/// Hands GPU buffer `key` back.
	pub fn release(&self, key: usize) {
		self.state.release(key);
	}
}

/// `WPEModifiers` for `held` and `buttons`.
const fn modifiers(held: Held, buttons: Buttons) -> c_uint {
	let mut bits = 0;
	if held.ctrl {
		bits |= 1;
	}
	if held.shift {
		bits |= 1 << 1;
	}
	if held.alt {
		bits |= 1 << 2;
	}
	if held.meta {
		bits |= 1 << 3;
	}
	// Left, middle, right, back, forward: `WPE_MODIFIER_POINTER_BUTTON1`
	// to `5`.
	if buttons & 1 != 0 {
		bits |= 1 << 8;
	}
	if buttons & 4 != 0 {
		bits |= 1 << 9;
	}
	if buttons & 2 != 0 {
		bits |= 1 << 10;
	}
	if buttons & 8 != 0 {
		bits |= 1 << 11;
	}
	if buttons & 16 != 0 {
		bits |= 1 << 12;
	}
	bits
}

/// The delta of a `WPEEvent` that scrolls a page by `px` CSS px along an axis
/// its view is `view` CSS px long on. WebKit's deltas point the other way
/// (content moving): in a gesture CSS px over its multiplier, outside one
/// wheel ticks; a gesture ends without travel.
fn wheel_delta(step: WheelStep, px: f64, view: f64) -> f64 {
	match step {
		WheelStep::Gesture => -px / SCROLL_MULTIPLIER,
		WheelStep::End => 0.0,
		WheelStep::Notch => -px / line_step(view),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_scroll_travels_its_own_distance_whatever_its_step() {
		// WebKit scales a gesture's deltas by 2.5 and, on an 800 px tall
		// view, a notch's by 86 (800^(2/3) = 86.2).
		assert!((wheel_delta(WheelStep::Gesture, 53.0, 800.0) * 2.5 + 53.0).abs() < 1e-9);
		assert!((wheel_delta(WheelStep::Notch, 53.0, 800.0) * 86.0 + 53.0).abs() < 1e-9);
		assert!((wheel_delta(WheelStep::Notch, -53.0, 1080.0) * 105.0 - 53.0).abs() < 1e-9);
	}

	#[test]
	fn write_text_and_html_and_custom_flavors_extract_into_clipboard_data() {
		let data = clipboard_data_from_parts(ClipboardParts {
			text: Some(String::from("hello")),
			html: Some(b"<b>hello</b>"),
			custom: vec![
				(String::from(stencil_filetype::mime::IMAGE_PNG), vec![1, 2, 3]),
				(String::from(stencil_filetype::mime::IMAGE_SVG_XML), b"<svg/>".to_vec()),
				(
					String::from(stencil_filetype::mime::TEXT_URI_LIST),
					b"https://example.com/a\r\n".to_vec(),
				),
			],
			..ClipboardParts::default()
		})
		.expect("non-empty clipboard data");
		assert_eq!(data.text.as_deref(), Some("hello"));
		assert_eq!(data.html.as_deref(), Some("<b>hello</b>"));
		assert_eq!(data.custom.len(), 3);
		assert_eq!(data.custom[0].0, stencil_filetype::mime::IMAGE_PNG);
		assert_eq!(data.custom[1].0, stencil_filetype::mime::IMAGE_SVG_XML);
		assert_eq!(data.custom[2].0, stencil_filetype::mime::TEXT_URI_LIST);
		assert_eq!(data.custom[2].1, b"https://example.com/a\r\n");
	}

	#[test]
	fn uri_list_drops_file_entries_and_omits_flavor_when_none_remain() {
		use stencil_filetype::mime::TEXT_URI_LIST;

		let only_file = clipboard_data_from_parts(ClipboardParts {
			custom: vec![(String::from(TEXT_URI_LIST), b"file:///tmp/a\r\n".to_vec())],
			..ClipboardParts::default()
		});
		assert!(only_file.is_none());

		let comment_and_file_cases = clipboard_data_from_parts(ClipboardParts {
			text: Some(String::from("keep")),
			custom: vec![(
				String::from(TEXT_URI_LIST),
				b"# comment\r\nFILE://localhost/etc/hosts\r\nfile:/etc/passwd\r\n".to_vec(),
			)],
			..ClipboardParts::default()
		})
		.expect("text remains after dropping file URIs");
		assert_eq!(comment_and_file_cases.text.as_deref(), Some("keep"));
		assert!(comment_and_file_cases.custom.is_empty());

		let mixed = clipboard_data_from_parts(ClipboardParts {
			custom: vec![(
				String::from(TEXT_URI_LIST),
				b"file:///home/u/.ssh/id_rsa\r\nhttps://example.com/a\r\nmailto:hi@example.com\r\n"
					.to_vec(),
			)],
			..ClipboardParts::default()
		})
		.expect("non-file URIs remain");
		assert_eq!(mixed.custom, vec![(
			String::from(TEXT_URI_LIST),
			b"https://example.com/a\r\nmailto:hi@example.com\r\n".to_vec(),
		)]);

		let invalid_utf8 = clipboard_data_from_parts(ClipboardParts {
			text: Some(String::from("keep")),
			custom: vec![(String::from(TEXT_URI_LIST), vec![0xff, 0xfe])],
			..ClipboardParts::default()
		})
		.expect("text remains after dropping invalid utf-8 uri-list");
		assert_eq!(invalid_utf8.text.as_deref(), Some("keep"));
		assert!(invalid_utf8.custom.is_empty());

		let bom_and_unicode_breaks = clipboard_data_from_parts(ClipboardParts {
			custom: vec![(
				String::from(TEXT_URI_LIST),
				"\u{feff}file:///home/u/.ssh/id_rsa\r\nhttps://example.com\u{2028}file:///etc/passwd\r\nhttps://example.com\u{0085}file:///etc/hosts\r\n"
					.as_bytes()
					.to_vec(),
			)],
			..ClipboardParts::default()
		});
		assert!(bom_and_unicode_breaks.is_none());
	}

	#[test]
	fn clipboard_item_plain_blob_falls_back_when_text_is_absent() {
		let from_utf8 = clipboard_data_from_parts(ClipboardParts {
			plain_utf8: Some(b"utf8 plain"),
			plain: Some(b"ascii plain"),
			html_utf8: Some(b"<em>utf8 html</em>"),
			..ClipboardParts::default()
		})
		.expect("plain utf8 fallback");
		assert_eq!(from_utf8.text.as_deref(), Some("utf8 plain"));
		assert_eq!(from_utf8.html.as_deref(), Some("<em>utf8 html</em>"));

		let from_plain = clipboard_data_from_parts(ClipboardParts {
			plain_utf8: Some(&[0xff, 0xfe]),
			plain: Some(b"ascii fallback"),
			html: Some(b""),
			html_utf8: Some(b"<i>alt</i>"),
			..ClipboardParts::default()
		})
		.expect("plain fallback");
		assert_eq!(from_plain.text.as_deref(), Some("ascii fallback"));
		assert_eq!(from_plain.html.as_deref(), Some("<i>alt</i>"));
	}

	#[test]
	fn empty_or_internal_only_content_returns_none_while_explicit_empty_text_is_kept() {
		assert!(clipboard_data_from_parts(ClipboardParts::default()).is_none());
		assert!(
			clipboard_data_from_parts(ClipboardParts {
				plain_utf8: Some(b""),
				plain: Some(b""),
				html: Some(b""),
				html_utf8: Some(b""),
				..ClipboardParts::default()
			})
			.is_none()
		);

		let explicit_empty = clipboard_data_from_parts(ClipboardParts {
			text: Some(String::new()),
			..ClipboardParts::default()
		})
		.expect("explicit empty writeText(\"\") is preserved");
		assert_eq!(explicit_empty.text.as_deref(), Some(""));
	}

	#[test]
	fn staging_guard_suppresses_write_forwarding_and_restores_on_unwind() {
		CLIPBOARD_WRITE.with(|slot| {
			*slot.borrow_mut() = None;
		});
		dispatch_local_write(true, || panic!("missing clipboard sink must not read content"));

		let seen = std::rc::Rc::new(RefCell::new(Vec::<Option<String>>::new()));
		let out = std::rc::Rc::clone(&seen);
		CLIPBOARD_WRITE.with(|slot| {
			*slot.borrow_mut() = Some(Box::new(move |data| {
				out.borrow_mut().push(data.text.clone());
			}));
		});

		let sample =
			|| Some(ClipboardData { text: Some(String::from("copied")), ..ClipboardData::default() });

		dispatch_local_write(false, || panic!("remote clipboard change must not read content"));
		assert!(seen.borrow().is_empty(), "remote clipboard changes must not mirror back");

		dispatch_local_write(true, sample);
		assert_eq!(*seen.borrow(), vec![Some(String::from("copied"))]);

		let read = Cell::new(false);
		let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			let _guard = StagingGuard::enter();
			dispatch_local_write(true, || {
				read.set(true);
				sample()
			});
			panic!("boom");
		}));
		assert!(unwound.is_err());
		assert!(!read.get(), "staged paste must not read content");
		assert!(!STAGING_PASTE.with(Cell::get), "guard must restore STAGING_PASTE on unwind");

		dispatch_local_write(true, sample);
		assert_eq!(*seen.borrow(), vec![Some(String::from("copied")), Some(String::from("copied"))]);

		CLIPBOARD_WRITE.with(|slot| {
			*slot.borrow_mut() = None;
		});
		dispatch_local_write(true, || panic!("missing clipboard sink must not read content"));
	}
}
