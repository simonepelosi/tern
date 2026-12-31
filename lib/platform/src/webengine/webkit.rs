//! What both engines share: WPE WebKit and WebKitGTK export the same
//! `WebKitWebView` API under the same names, so one table ([`Api`], loaded
//! from whichever library the engine opened) and one wrapper ([`View`])
//! navigate, read and report a page for both. Only creating the view,
//! getting its frames and feeding it input differ ([`super::wpe`],
//! [`super::gtk`]).
//!
//! Page driving (`super::drive`) builds on this too:
//! `webkit_web_view_call_async_javascript_function`
//! (page or named script world), the user content manager's scripts and
//! `script-message-received` handlers have the same names in both
//! libraries, so they join [`Api`] and [`View`] once for both engines.

use std::{
	cell::Cell,
	ffi::{CStr, CString, c_char, c_int, c_uint, c_void},
	path::{Path, PathBuf},
	rc::Rc,
};

use super::{
	engine::Engine,
	glib::{self, AsyncReady, GError, GList, Glib},
};
use crate::{
	WebContextMenu, WebNav, WebProxy, WebViewEvent, dl::api, webdrive::unique_path,
	webview::SCRIPT_WORLD,
};

api! {
	/// The `WebKitWebView` functions both engines export.
	pub struct Api {
		fn webkit_web_view_load_uri(*mut c_void, *const c_char);
		fn webkit_web_view_go_back(*mut c_void);
		fn webkit_web_view_go_forward(*mut c_void);
		fn webkit_web_view_reload(*mut c_void);
		fn webkit_web_view_stop_loading(*mut c_void);
		fn webkit_web_view_get_find_controller(*mut c_void) -> *mut c_void;
		fn webkit_find_controller_search(*mut c_void, *const c_char, c_uint, c_uint);
		fn webkit_find_controller_search_next(*mut c_void);
		fn webkit_find_controller_search_previous(*mut c_void);
		fn webkit_find_controller_search_finish(*mut c_void);
		fn webkit_web_view_get_title(*mut c_void) -> *const c_char;
		fn webkit_web_view_get_uri(*mut c_void) -> *const c_char;
		fn webkit_web_view_get_estimated_load_progress(*mut c_void) -> f64;
		fn webkit_web_view_is_loading(*mut c_void) -> c_int;
		fn webkit_web_view_can_go_back(*mut c_void) -> c_int;
		fn webkit_web_view_can_go_forward(*mut c_void) -> c_int;
		fn webkit_web_view_get_back_forward_list(*mut c_void) -> *mut c_void;
		fn webkit_navigation_policy_decision_get_navigation_action(*mut c_void) -> *mut c_void;
		fn webkit_navigation_action_get_request(*mut c_void) -> *mut c_void;
		fn webkit_uri_request_get_uri(*mut c_void) -> *const c_char;
		fn webkit_policy_decision_ignore(*mut c_void);
		fn webkit_network_error_quark() -> u32;
		fn webkit_policy_error_quark() -> u32;
		fn webkit_web_view_call_async_javascript_function(*mut c_void, *const c_char, isize, *mut c_void, *const c_char, *const c_char, *mut c_void, AsyncReady, *mut c_void);
		fn webkit_web_view_call_async_javascript_function_finish(*mut c_void, *mut c_void, *mut *mut GError) -> *mut c_void;
		fn jsc_value_is_string(*mut c_void) -> c_int;
		fn jsc_value_to_string(*mut c_void) -> *mut c_char;
		fn webkit_web_view_get_user_content_manager(*mut c_void) -> *mut c_void;
		fn webkit_user_script_new(*const c_char, c_uint, c_uint, *const *const c_char, *const *const c_char) -> *mut c_void;
		fn webkit_user_script_new_for_world(*const c_char, c_uint, c_uint, *const c_char, *const *const c_char, *const *const c_char) -> *mut c_void;
		fn webkit_user_script_unref(*mut c_void);
		fn webkit_user_content_manager_add_script(*mut c_void, *mut c_void);
		fn webkit_user_content_manager_remove_script(*mut c_void, *mut c_void);
		fn webkit_user_content_manager_add_filter(*mut c_void, *mut c_void);
		fn webkit_user_content_manager_remove_filter(*mut c_void, *mut c_void);
		fn webkit_user_content_filter_store_new(*const c_char) -> *mut c_void;
		fn webkit_user_content_filter_store_save(*mut c_void, *const c_char, *mut c_void, *mut c_void, AsyncReady, *mut c_void);
		fn webkit_user_content_filter_store_save_finish(*mut c_void, *mut c_void, *mut *mut GError) -> *mut c_void;
		fn webkit_user_content_filter_unref(*mut c_void);
		fn webkit_web_view_execute_editing_command(*mut c_void, *const c_char);
		fn webkit_web_view_execute_editing_command_with_argument(*mut c_void, *const c_char, *const c_char);
		fn webkit_web_view_get_settings(*mut c_void) -> *mut c_void;
		fn webkit_web_view_set_is_muted(*mut c_void, c_int);
		fn webkit_settings_set_user_agent(*mut c_void, *const c_char);
		fn webkit_settings_set_enable_developer_extras(*mut c_void, c_int);
		fn webkit_settings_get_default_charset(*mut c_void) -> *const c_char;
		fn webkit_settings_set_default_charset(*mut c_void, *const c_char);
		fn webkit_script_dialog_get_dialog_type(*mut c_void) -> c_uint;
		fn webkit_script_dialog_get_message(*mut c_void) -> *const c_char;
		fn webkit_script_dialog_prompt_get_default_text(*mut c_void) -> *const c_char;
		fn webkit_script_dialog_confirm_set_confirmed(*mut c_void, c_int);
		fn webkit_script_dialog_prompt_set_text(*mut c_void, *const c_char);
		fn webkit_script_dialog_close(*mut c_void);
		fn webkit_script_dialog_ref(*mut c_void) -> *mut c_void;
		fn webkit_script_dialog_unref(*mut c_void);
		fn webkit_file_chooser_request_get_select_multiple(*mut c_void) -> c_int;
		fn webkit_file_chooser_request_select_files(*mut c_void, *const *const c_char);
		fn webkit_file_chooser_request_cancel(*mut c_void);
		fn webkit_download_get_web_view(*mut c_void) -> *mut c_void;
		fn webkit_download_get_request(*mut c_void) -> *mut c_void;
		fn webkit_download_set_destination(*mut c_void, *const c_char);
		fn webkit_download_cancel(*mut c_void);
		fn webkit_response_policy_decision_get_response(*mut c_void) -> *mut c_void;
		fn webkit_response_policy_decision_is_main_frame_main_resource(*mut c_void) -> c_int;
		fn webkit_response_policy_decision_is_mime_type_supported(*mut c_void) -> c_int;
		fn webkit_uri_response_get_uri(*mut c_void) -> *const c_char;
		fn webkit_uri_response_get_status_code(*mut c_void) -> c_uint;
		fn webkit_uri_response_get_mime_type(*mut c_void) -> *const c_char;
		fn webkit_uri_response_get_http_headers(*mut c_void) -> *mut c_void;
		fn soup_message_headers_foreach(*mut c_void, HeaderEach, *mut c_void);
		fn webkit_policy_decision_use(*mut c_void);
		fn webkit_policy_decision_download(*mut c_void);
		fn webkit_authentication_request_is_retry(*mut c_void) -> c_int;
		fn webkit_authentication_request_get_scheme(*mut c_void) -> c_uint;
		fn webkit_authentication_request_authenticate(*mut c_void, *mut c_void);
		fn webkit_credential_new(*const c_char, *const c_char, c_uint) -> *mut c_void;
		fn webkit_credential_free(*mut c_void);
		fn webkit_cookie_manager_get_all_cookies(*mut c_void, *mut c_void, AsyncReady, *mut c_void);
		fn webkit_cookie_manager_get_all_cookies_finish(*mut c_void, *mut c_void, *mut *mut GError) -> *mut GList;
		fn webkit_cookie_manager_add_cookie(*mut c_void, *mut c_void, *mut c_void, AsyncReady, *mut c_void);
		fn webkit_cookie_manager_add_cookie_finish(*mut c_void, *mut c_void, *mut *mut GError) -> c_int;
		fn webkit_cookie_manager_delete_cookie(*mut c_void, *mut c_void, *mut c_void, AsyncReady, *mut c_void);
		fn webkit_cookie_manager_delete_cookie_finish(*mut c_void, *mut c_void, *mut *mut GError) -> c_int;
		fn webkit_cookie_manager_set_persistent_storage(*mut c_void, *const c_char, c_uint);
		fn soup_cookie_new(*const c_char, *const c_char, *const c_char, *const c_char, c_int) -> *mut c_void;
		fn soup_cookie_free(*mut c_void);
		fn soup_cookie_get_name(*mut c_void) -> *const c_char;
		fn soup_cookie_get_value(*mut c_void) -> *const c_char;
		fn soup_cookie_get_domain(*mut c_void) -> *const c_char;
		fn soup_cookie_get_path(*mut c_void) -> *const c_char;
		fn soup_cookie_get_expires(*mut c_void) -> *mut c_void;
		fn soup_cookie_get_http_only(*mut c_void) -> c_int;
		fn soup_cookie_get_secure(*mut c_void) -> c_int;
		fn soup_cookie_get_same_site_policy(*mut c_void) -> c_uint;
		fn soup_cookie_set_expires(*mut c_void, *mut c_void);
		fn soup_cookie_set_http_only(*mut c_void, c_int);
		fn soup_cookie_set_secure(*mut c_void, c_int);
		fn soup_cookie_set_same_site_policy(*mut c_void, c_uint);
		fn webkit_website_data_manager_clear(*mut c_void, c_uint, i64, *mut c_void, AsyncReady, *mut c_void);
		fn webkit_website_data_manager_clear_finish(*mut c_void, *mut c_void, *mut *mut GError) -> c_int;
		fn webkit_hit_test_result_get_context(*mut c_void) -> c_uint;
		fn webkit_hit_test_result_get_link_uri(*mut c_void) -> *const c_char;
		fn webkit_hit_test_result_get_image_uri(*mut c_void) -> *const c_char;
	}
}

api! {
	/// WebKit's network proxy settings, which both engines export (each
	/// sets them its own way: `super::gtk`, `super::wpe`).
	pub struct ProxyApi {
		fn webkit_network_proxy_settings_new(*const c_char, *const *const c_char) -> *mut c_void;
		fn webkit_network_proxy_settings_free(*mut c_void);
	}
}

#[cfg(not(windows))]
api! {
	/// WebKit's feature toggle API (optional on older system builds).
	struct FeatureApi {
		fn webkit_settings_get_all_features() -> *mut c_void;
		fn webkit_feature_list_get_length(*mut c_void) -> usize;
		fn webkit_feature_list_get(*mut c_void, usize) -> *mut c_void;
		fn webkit_feature_get_identifier(*mut c_void) -> *const c_char;
		fn webkit_feature_ref(*mut c_void) -> *mut c_void;
		fn webkit_feature_unref(*mut c_void);
		fn webkit_feature_list_unref(*mut c_void);
		fn webkit_settings_set_feature_enabled(*mut c_void, *mut c_void, c_int);
	}
}

/// Retained `WebKitFeature` handles looked up once per engine and toggled on
/// each view's `WebKitSettings`.
#[cfg(not(windows))]
pub struct FeatureSet {
	api:      FeatureApi,
	features: Vec<*mut c_void>,
}

#[cfg(not(windows))]
impl FeatureSet {
	/// Looks up every feature whose identifier is in `names`, retaining only
	/// the matched handles after releasing the list. Returns `None` when the
	/// library lacks the feature API or matches none of `names`.
	pub fn load(lib: crate::dl::Library, names: &[&CStr]) -> Option<Self> {
		let api = FeatureApi::load(lib).ok()?;
		// SAFETY: the list owns its entries and their identifier strings.
		// Each matched entry gets its own reference before the list goes.
		let features = unsafe {
			let list = (api.webkit_settings_get_all_features)();
			if list.is_null() {
				return None;
			}
			let mut found = Vec::new();
			for i in 0..(api.webkit_feature_list_get_length)(list) {
				let entry = (api.webkit_feature_list_get)(list, i);
				let id = (api.webkit_feature_get_identifier)(entry);
				if !id.is_null() && names.contains(&CStr::from_ptr(id)) {
					found.push((api.webkit_feature_ref)(entry));
				}
			}
			(api.webkit_feature_list_unref)(list);
			found
		};
		(!features.is_empty()).then_some(Self { api, features })
	}

	/// Enables or disables every retained feature on `settings`.
	///
	/// # Safety
	///
	/// `settings` must be a live `WebKitSettings` pointer from the same
	/// library `load` opened.
	pub unsafe fn set_enabled(&self, settings: *mut c_void, enabled: bool) {
		let on = c_int::from(enabled);
		for &feature in &self.features {
			// SAFETY: `settings` is live per the caller's contract and each
			// `feature` is retained by `self`.
			unsafe { (self.api.webkit_settings_set_feature_enabled)(settings, feature, on) };
		}
	}
}

#[cfg(not(windows))]
impl Drop for FeatureSet {
	fn drop(&mut self) {
		for &feature in &self.features {
			// SAFETY: each handle is a reference taken by `load`.
			unsafe { (self.api.webkit_feature_unref)(feature) };
		}
	}
}

/// `WEBKIT_NETWORK_PROXY_MODE_CUSTOM`.
pub const PROXY_CUSTOM: c_uint = 2;

/// View px WebKit scrolls per wheel tick when it does not step by the
/// view's size (`Scrollbar::pixelsPerLineStep()`).
pub const LINE_STEP: f64 = 40.0;

/// View px the GTK and WPE ports scroll per tick of a mouse's wheel along an
/// axis `view` px long (`Scrollbar::pixelsPerLineStep(int)`): `view^(2/3)` in
/// whole px, [`LINE_STEP`] before the view has a size.
pub fn line_step(view: f64) -> f64 {
	if view >= 1.0 {
		view.trunc().powf(2.0 / 3.0).trunc()
	} else {
		LINE_STEP
	}
}

/// Hands `set` network proxy settings sending every connection of a store
/// through `proxy` (no host excepted; its credentials in the proxy's URI,
/// which libsoup answers the proxy's `407` with), freed once set.
pub fn with_proxy(api: &ProxyApi, proxy: WebProxy<'_>, set: impl FnOnce(*mut c_void)) {
	let uri = glib::c_string(&proxy_uri(proxy));
	let none: [*const c_char; 1] = [std::ptr::null()];
	// SAFETY: a NUL-terminated URI and an empty NUL-terminated list, which
	// the settings copy.
	let settings = unsafe { (api.webkit_network_proxy_settings_new)(uri.as_ptr(), none.as_ptr()) };
	if settings.is_null() {
		tracing::warn!("WebKit made no proxy settings; the page loads directly");
		return;
	}
	set(settings);
	// SAFETY: the settings made above, which the setter copied.
	unsafe { (api.webkit_network_proxy_settings_free)(settings) };
}

/// `proxy` as a URI: `http://user:password@127.0.0.1:port`, the credentials
/// percent-encoded.
fn proxy_uri(proxy: WebProxy<'_>) -> String {
	use std::fmt::Write as _;

	let encode = |text: &str| {
		text.bytes().fold(String::new(), |mut out, byte| {
			if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
				out.push(char::from(byte));
			} else {
				let _ = write!(out, "%{byte:02X}");
			}
			out
		})
	};
	format!("http://{}:{}@127.0.0.1:{}", encode(proxy.user), encode(proxy.password), proxy.port)
}

/// Erases every entry of `types` (the engine's `WEBKIT_WEBSITE_DATA_ALL`)
/// that website data `manager` keeps, whenever it was made, then runs
/// `then` (also when it failed, which is logged).
pub fn clear_data(
	api: &'static Api,
	glib: &'static Glib,
	manager: *mut c_void,
	types: c_uint,
	then: impl FnOnce() + 'static,
) {
	let (callback, data) = glib::ready(move |manager, result| {
		let mut error: *mut GError = std::ptr::null_mut();
		// SAFETY: the call's manager and result.
		let cleared =
			unsafe { (api.webkit_website_data_manager_clear_finish)(manager, result, &raw mut error) };
		if cleared == 0 {
			// SAFETY: an error of ours (or null).
			let why = unsafe { glib::take_error(glib, error, "refused") };
			tracing::warn!(error = %why, "cannot erase website data");
		} else {
			tracing::debug!("website data erased");
		}
		then();
	});
	// SAFETY: a live manager; a timespan of 0 takes every entry, whenever
	// made; no cancellable; GIO calls `callback` once with `data`.
	unsafe {
		(api.webkit_website_data_manager_clear)(
			manager,
			types,
			0,
			std::ptr::null_mut(),
			callback,
			data,
		);
	}
}

/// `WEBKIT_COOKIE_PERSISTENT_STORAGE_SQLITE`.
const COOKIES_SQLITE: c_uint = 1;

/// Keeps the cookies of a persistent store in a SQLite file in `data`, its
/// data directory (made when missing), through its `cookies` manager:
/// WebKit holds a store's cookies in memory alone, so they would go with
/// the process, unless told where to keep them.
pub fn keep_cookies(api: &Api, cookies: *mut c_void, data: &Path) {
	if let Err(e) = std::fs::create_dir_all(data) {
		tracing::warn!(error = %e, "cannot create a web store's directory to keep its cookies");
		return;
	}
	let file = glib::c_string(&data.join("cookies.sqlite").to_string_lossy());
	// SAFETY: a live cookie manager of a persistent store and a
	// NUL-terminated path, which it copies.
	unsafe {
		(api.webkit_cookie_manager_set_persistent_storage)(cookies, file.as_ptr(), COOKIES_SQLITE);
	}
}

/// Saves the downloads of a store (`source`: its network session or web
/// context, which emits `download-started`) into the user's Downloads
/// folder, each under a name no file there has yet, unless a driven page's
/// own directory took it first (`super::drive`, whose handlers run before
/// these). WebKit's default saves into the home folder where no Downloads
/// folder is set up, and fails once a file of the name is there.
pub fn save_downloads(glib: &Glib, source: *mut c_void) {
	// SAFETY: a live session or context, whose `download-started` passes
	// the download; the handler takes no data.
	unsafe {
		let started: glib::Callback =
			std::mem::transmute(on_download_started as unsafe extern "C" fn(_, _, _));
		glib.connect_after(source, c"download-started", started, std::ptr::null_mut());
	}
}

/// A store's `download-started`: the download's destination is decided
/// here ([`on_destination`]) unless a handler before it decides.
unsafe extern "C" fn on_download_started(
	_source: *mut c_void,
	download: *mut c_void,
	_data: *mut c_void,
) {
	let Some(engine) = Engine::loaded() else {
		return;
	};
	// SAFETY: GObject passes the live download; the handler takes no data.
	unsafe {
		let destination: glib::Callback =
			std::mem::transmute(on_destination as unsafe extern "C" fn(_, _, _) -> _);
		engine.glib().connect(
			download,
			c"decide-destination",
			destination,
			std::ptr::null_mut(),
			None,
		);
	}
}

/// A download's `decide-destination`: a new file named after `name` (the
/// suggested name) in the user's Downloads folder ([`downloads_dir`]).
unsafe extern "C" fn on_destination(
	download: *mut c_void,
	name: *const c_char,
	_data: *mut c_void,
) -> c_int {
	let Some(engine) = Engine::loaded() else {
		return 0;
	};
	let Some(dir) = downloads_dir(engine.glib()) else {
		return 0;
	};
	if let Err(e) = std::fs::create_dir_all(&dir) {
		tracing::warn!(error = %e, "cannot create the Downloads folder");
		return 0;
	}
	// SAFETY: GObject passes the suggested name.
	let name = unsafe { glib::text(name) }.unwrap_or_default();
	let path = glib::c_string(&unique_path(&dir, &name).to_string_lossy());
	// SAFETY: a live download; WebKit copies the path.
	unsafe { (engine.webkit().webkit_download_set_destination)(download, path.as_ptr()) };
	tracing::debug!("web download saving into the Downloads folder");
	1
}

/// The user's Downloads folder: the system's (XDG's `XDG_DOWNLOAD_DIR` on
/// Linux), else `Downloads` in the home folder.
fn downloads_dir(glib: &Glib) -> Option<PathBuf> {
	// SAFETY: GLib owns the name it returns.
	unsafe { glib::text((glib.api.g_get_user_special_dir)(glib::USER_DIRECTORY_DOWNLOAD)) }
		.map(PathBuf::from)
		.or_else(|| stencil_os::user::home().map(|home| home.join("Downloads")))
}

/// Whether a navigation response that is no attachment is saved rather
/// than shown: content the engine cannot show, as browsers save it
/// (WebKit's default drops it), but a `204`, which holds nothing.
pub const fn saves(shows: bool, status: u16) -> bool {
	/// `SOUP_STATUS_NO_CONTENT`.
	const NO_CONTENT: u16 = 204;
	!shows && status != NO_CONTENT
}

/// `SoupMessageHeadersForeachFunc`: a header's name and value, the data.
pub type HeaderEach = unsafe extern "C" fn(*const c_char, *const c_char, *mut c_void);

/// `WEBKIT_LOAD_COMMITTED`.
const LOAD_COMMITTED: c_uint = 2;
/// `WEBKIT_LOAD_FINISHED`.
const LOAD_FINISHED: c_uint = 3;
/// `WEBKIT_POLICY_DECISION_TYPE_NAVIGATION_ACTION`.
const NAVIGATION_ACTION: c_uint = 0;
/// `WEBKIT_POLICY_DECISION_TYPE_NEW_WINDOW_ACTION`.
const NEW_WINDOW_ACTION: c_uint = 1;
/// `WEBKIT_POLICY_DECISION_TYPE_RESPONSE`.
const RESPONSE: c_uint = 2;
/// `WEBKIT_NETWORK_ERROR_CANCELLED`.
const CANCELED: c_int = 302;
/// `WEBKIT_POLICY_ERROR_FRAME_LOAD_INTERRUPTED_BY_POLICY_CHANGE`: the response
/// is nothing the view shows (a download, a file it cannot display), so the
/// navigation was dropped and the page stays.
const INTERRUPTED: c_int = 102;
/// `WEBKIT_WEB_PROCESS_EXCEEDED_MEMORY_LIMIT`.
const EXCEEDED_MEMORY_LIMIT: c_uint = 1;
/// `WEBKIT_WEB_PROCESS_TERMINATED_BY_API`.
const TERMINATED_BY_API: c_uint = 2;
/// `WEBKIT_HIT_TEST_RESULT_CONTEXT_LINK`.
const HIT_LINK: c_uint = 1 << 2;
/// `WEBKIT_HIT_TEST_RESULT_CONTEXT_IMAGE`.
const HIT_IMAGE: c_uint = 1 << 3;
/// `WEBKIT_HIT_TEST_RESULT_CONTEXT_EDITABLE`.
const HIT_EDITABLE: c_uint = 1 << 5;
/// `WEBKIT_HIT_TEST_RESULT_CONTEXT_SELECTION`.
const HIT_SELECTION: c_uint = 1 << 7;
/// `WEBKIT_USER_CONTENT_INJECT_ALL_FRAMES`.
const ALL_FRAMES: c_uint = 0;
/// `WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START`.
const AT_START: c_uint = 0;

/// The script message handler [`MEDIA_WATCH`] posts through, in the app's
/// script world ([`SCRIPT_WORLD`]), out of the page's reach.
pub const MEDIA_HANDLER: &CStr = c"stencilMedia";
/// [`MEDIA_HANDLER`]'s messages.
const MEDIA_MESSAGE: &CStr = c"script-message-received::stencilMedia";

/// Posts to [`MEDIA_HANDLER`] once a document's audio or video, having
/// started to play, still has nothing loaded (`readyState` 0, a source
/// given) [`MEDIA_WAIT_MS`] later and was not paused meanwhile: WebKitGTK
/// never loads media in its offscreen windows ([`View::watch_media`]).
/// `play` does not bubble, so it is caught on its way down.
const MEDIA_WATCH: &str = r"(() => {
const handlers = globalThis.webkit && webkit.messageHandlers;
const handler = handlers && handlers.stencilMedia;
if (!handler) return;
let told = false;
addEventListener('play', (event) => {
	const media = event.target;
	if (told || !(media instanceof HTMLMediaElement)) return;
	setTimeout(() => {
		if (told || media.paused || media.readyState !== HTMLMediaElement.HAVE_NOTHING) return;
		if (!media.src && !media.srcObject && !media.querySelector('source[src]')) return;
		told = true;
		handler.postMessage('');
	}, __WAIT__);
}, true);
})();";

/// How long [`MEDIA_WATCH`] gives media to start loading (ms).
const MEDIA_WAIT_MS: u32 = 2000;

/// Answers, within [`COPY_WAIT_MS`], the plain text the page's next copy
/// or cut puts on its clipboard: what a handler that took it over set, else
/// the selection of the focused field or of the focused (same-origin) frame;
/// `null` when none comes, nothing is selected or the field is a password.
/// It listens where the copy reaches last, so it sees the page's handlers.
const WATCH_COPY: &str = r"let d = document;
while (d.activeElement && d.activeElement.contentDocument) d = d.activeElement.contentDocument;
const w = d.defaultView || window;
return await new Promise((done) => {
	const read = (e) => {
		if (e.defaultPrevented) return e.clipboardData ? e.clipboardData.getData('text/plain') : null;
		const a = d.activeElement;
		if (a && (a.tagName === 'TEXTAREA' || (a.tagName === 'INPUT' && a.selectionStart !== null))) {
			return a.type === 'password' ? null : a.value.slice(a.selectionStart, a.selectionEnd);
		}
		const s = d.getSelection();
		return s ? s.toString() : null;
	};
	let timer = 0;
	const on = (e) => finish(read(e));
	const finish = (text) => {
		w.removeEventListener('copy', on);
		w.removeEventListener('cut', on);
		clearTimeout(timer);
		done(text);
	};
	w.addEventListener('copy', on);
	w.addEventListener('cut', on);
	timer = setTimeout(() => finish(null), __WAIT__);
});";

/// How long [`WATCH_COPY`] waits for the copy (ms): the key behind it may
/// go through an input method first.
const COPY_WAIT_MS: u32 = 1000;

/// Pastes `text`, `html` and `png` (a PNG image in base64; an empty string
/// stands for none) as a paste does: a `paste` event carrying them as its
/// `clipboardData` at the focused element of the focused (same-origin)
/// frame, or at the selection in an editable host, else at the body; unless
/// a handler prevents it, the text goes in as typed (`insertText`, as
/// WebKit's own default inserts it). Answers `pasted`, or `frame` when the
/// focus is in a frame of another origin, which the script cannot reach.
const PASTE: &str = r"let d = document;
while (d.activeElement && d.activeElement.contentDocument) d = d.activeElement.contentDocument;
let t = d.activeElement;
if (t && ['IFRAME', 'FRAME', 'OBJECT'].includes(t.tagName)) return 'frame';
while (t && t.shadowRoot && t.shadowRoot.activeElement) t = t.shadowRoot.activeElement;
if (t === d.body || t === d.documentElement) t = null;
const s = d.getSelection();
if ((!t || t.isContentEditable) && s && s.rangeCount) {
	const n = s.getRangeAt(0).startContainer;
	const e = n.nodeType === 1 ? n : n.parentElement;
	if (e && (!t || t.contains(e))) t = e;
}
t = t || d.body || d.documentElement;
const w = d.defaultView || window;
const data = new w.DataTransfer();
if (text) data.setData('text/plain', text);
if (html) data.setData('text/html', html);
if (png) {
	const b = w.atob(png);
	const bytes = new Uint8Array(b.length);
	for (let i = 0; i < b.length; i++) bytes[i] = b.charCodeAt(i);
	data.items.add(new w.File([bytes], 'image.png', { type: 'image/png' }));
}
const e = new w.ClipboardEvent('paste', { bubbles: true, cancelable: true, composed: true, clipboardData: data });
if (t.dispatchEvent(e) && text) d.execCommand('insertText', false, text);
return 'pasted';";

/// Where a view's page reports go.
pub type Report = Box<dyn Fn(WebViewEvent)>;

/// What a view's signal handlers need.
struct Hooks {
	/// The engine's functions.
	api:      &'static Api,
	/// GLib.
	glib:     &'static Glib,
	/// The view (for its back-forward list's handler).
	view:     *mut c_void,
	/// Where events go.
	report:   Report,
	/// Set as a navigation commits, for the frame sink to report its first
	/// frame ([`WebViewEvent::Painted`]); `None` where the engine draws
	/// the page itself (WebKitGTK): a finished load stands in.
	painting: Option<Rc<Cell<bool>>>,
	/// A driver decides the page's navigation responses ([`View::drive`]).
	driven:   Cell<bool>,
	/// The encoding pages naming none read in, as the view started:
	/// [`read_unnamed_as_utf8`] restores it after a local file.
	charset:  CString,
}

/// One `WebKitWebView` (a reference the wrapper owns) and the handlers
/// reporting its title, address, loading, failures, history, new-window
/// requests (which open nothing here), context menu requests (which show
/// nothing here: the app draws the menu) and the death of its web process.
pub struct View {
	/// The engine's functions.
	api:   &'static Api,
	/// GLib.
	glib:  &'static Glib,
	/// The view.
	raw:   *mut c_void,
	/// Its back-forward list (owned by the view).
	list:  *mut c_void,
	/// The handlers' data, freed once they are disconnected.
	hooks: *mut Hooks,
}

impl View {
	/// Wraps `raw` (a reference the caller hands over) and reports what its
	/// page does through `report`. `gdk_event`: its `context-menu` signal
	/// passes a `GdkEvent` before the hit test result (WebKitGTK 4.1; WPE
	/// WebKit 2.0's passes none). `painting` is set as each navigation
	/// commits, for whoever shows its frames to report the first
	/// ([`WebViewEvent::Painted`]); without it, the view reports
	/// [`WebViewEvent::Painted`] as a load finishes.
	///
	/// # Safety
	/// `raw` is a live `WebKitWebView` of the engine `api` was loaded from.
	pub unsafe fn new(
		api: &'static Api,
		glib: &'static Glib,
		raw: *mut c_void,
		report: Report,
		gdk_event: bool,
		painting: Option<Rc<Cell<bool>>>,
	) -> Self {
		// SAFETY: a live view owns its settings, whose charset is a C string.
		let charset = unsafe {
			CStr::from_ptr((api.webkit_settings_get_default_charset)((api
				.webkit_web_view_get_settings)(
				raw
			)))
		}
		.to_owned();
		let hooks = Box::into_raw(Box::new(Hooks {
			api,
			glib,
			view: raw,
			report,
			painting,
			driven: Cell::new(false),
			charset,
		}));
		let data = hooks.cast::<c_void>();
		// SAFETY: a live view; each handler matches its signal's signature
		// and `data` lives until `Drop` disconnects them.
		unsafe {
			let notify: glib::Callback =
				std::mem::transmute(on_notify as unsafe extern "C" fn(_, _, _));
			glib.connect(raw, c"notify::title", notify, data, None);
			glib.connect(raw, c"notify::uri", notify, data, None);
			glib.connect(raw, c"notify::estimated-load-progress", notify, data, None);
			let changed: glib::Callback =
				std::mem::transmute(on_load_changed as unsafe extern "C" fn(_, _, _));
			glib.connect(raw, c"load-changed", changed, data, None);
			let failed: glib::Callback =
				std::mem::transmute(on_load_failed as unsafe extern "C" fn(_, _, _, _, _) -> _);
			glib.connect(raw, c"load-failed", failed, data, None);
			let policy: glib::Callback =
				std::mem::transmute(on_decide_policy as unsafe extern "C" fn(_, _, _, _) -> _);
			glib.connect(raw, c"decide-policy", policy, data, None);
			let terminated: glib::Callback =
				std::mem::transmute(on_terminated as unsafe extern "C" fn(_, _, _));
			glib.connect(raw, c"web-process-terminated", terminated, data, None);
			let context_menu: glib::Callback = if gdk_event {
				std::mem::transmute::<unsafe extern "C" fn(_, _, _, _, _) -> _, glib::Callback>(
					on_context_menu_gdk,
				)
			} else {
				std::mem::transmute::<unsafe extern "C" fn(_, _, _, _) -> _, glib::Callback>(
					on_context_menu,
				)
			};
			glib.connect(raw, c"context-menu", context_menu, data, None);
		}
		// SAFETY: a live view owns its list.
		let list = unsafe { (api.webkit_web_view_get_back_forward_list)(raw) };
		if !list.is_null() {
			// SAFETY: as above, on the list.
			unsafe {
				let history: glib::Callback =
					std::mem::transmute(on_history as unsafe extern "C" fn(_, _, _, _));
				glib.connect(list, c"changed", history, data, None);
			}
		}
		Self { api, glib, raw, list, hooks }
	}

	/// The `WebKitWebView`.
	pub const fn raw(&self) -> *mut c_void {
		self.raw
	}

	/// Mute the whole page, including cross-origin frames.
	#[cfg(not(windows))]
	pub fn set_muted(&self, muted: bool) {
		// SAFETY: `raw` is this live WebKit view.
		unsafe { (self.api.webkit_web_view_set_is_muted)(self.raw, i32::from(muted)) };
	}

	/// Leaves the page's navigation responses to its driver
	/// (`super::drive`), whose `decide-policy` handler runs after this
	/// view's: it reports each before deciding it.
	pub fn drive(&self) {
		// SAFETY: the hooks live as long as the view.
		unsafe { (*self.hooks).driven.set(true) };
	}

	/// Loads `url`.
	pub fn load(&self, url: &str) {
		let url = glib::c_string(url);
		// SAFETY: a live view; WebKit copies the address.
		unsafe { (self.api.webkit_web_view_load_uri)(self.raw, url.as_ptr()) };
	}

	/// Moves through history, reloads or stops.
	pub fn go(&self, nav: WebNav) {
		let call = match nav {
			WebNav::Back => self.api.webkit_web_view_go_back,
			WebNav::Forward => self.api.webkit_web_view_go_forward,
			WebNav::Reload => self.api.webkit_web_view_reload,
			WebNav::Stop => self.api.webkit_web_view_stop_loading,
		};
		// SAFETY: a live view.
		unsafe { call(self.raw) };
	}

	/// Runs WebKit editing command `command` (`PasteAsPlainText`…).
	pub fn edit(&self, command: &CStr) {
		// SAFETY: a live view and a NUL-terminated command.
		unsafe { (self.api.webkit_web_view_execute_editing_command)(self.raw, command.as_ptr()) };
	}

	/// Pastes `text`, `html` and PNG image `png` into the page through a
	/// `paste` event of its own ([`PASTE`]), without the engine's clipboard:
	/// its handlers read them from the event's `clipboardData`, and unless
	/// one prevents it the text is inserted. A page focused in a frame the
	/// script cannot reach (or whose script fails) gets the text inserted
	/// without the event.
	pub fn paste(&self, text: &str, html: Option<&str>, png: Option<&[u8]>) {
		let png = png.map_or_default(base64);
		let arguments =
			[(c"text", text), (c"html", html.unwrap_or_default()), (c"png", png.as_str())];
		let api = self.api;
		let typed = (!text.is_empty()).then(|| glib::c_string(text));
		self.call(PASTE, &arguments, move |view, answer| {
			match answer {
				Ok(Some(answer)) if answer == "pasted" => return,
				Ok(_) => tracing::debug!("paste in a frame of another origin typed instead"),
				Err(why) => tracing::debug!(error = %why, "paste event failed, typed instead"),
			}
			if let Some(text) = typed {
				// SAFETY: the call's view, alive while its result is read.
				unsafe { insert_text(api, view, &text) };
			}
		});
	}

	/// The view's user content manager (its own, made with it).
	pub fn content_manager(&self) -> *mut c_void {
		// SAFETY: a live view.
		unsafe { (self.api.webkit_web_view_get_user_content_manager)(self.raw) }
	}

	/// Reports [`WebViewEvent::MediaBlocked`] when a document of the page
	/// plays audio or video that never loads ([`MEDIA_WATCH`], run at the
	/// start of every frame's documents in the app's script world). Only
	/// WebKitGTK's pages watch: WebKit loads media only for a view in a
	/// window on screen, and theirs sit in offscreen windows (WPE WebKit's
	/// play it). The caller registers [`MEDIA_HANDLER`] in [`SCRIPT_WORLD`]
	/// on [`Self::content_manager`], as each engine registers handlers its
	/// own way.
	pub fn watch_media(&self) {
		let manager = self.content_manager();
		if manager.is_null() {
			return;
		}
		let source = glib::c_string(&MEDIA_WATCH.replace("__WAIT__", &MEDIA_WAIT_MS.to_string()));
		let world = glib::c_string(SCRIPT_WORLD);
		let none = std::ptr::null();
		// SAFETY: a live manager (the view's, alive as long as it), a
		// NUL-terminated source and world name, no allow or block lists; the
		// manager keeps the script itself, so ours is released; the handler
		// matches `script-message-received` and `hooks` lives until `Drop`
		// disconnects it.
		unsafe {
			let script = (self.api.webkit_user_script_new_for_world)(
				source.as_ptr(),
				ALL_FRAMES,
				AT_START,
				world.as_ptr(),
				none,
				none,
			);
			if script.is_null() {
				return;
			}
			(self.api.webkit_user_content_manager_add_script)(manager, script);
			(self.api.webkit_user_script_unref)(script);
			let media: glib::Callback = std::mem::transmute(on_media as unsafe extern "C" fn(_, _, _));
			self
				.glib
				.connect(manager, MEDIA_MESSAGE, media, self.hooks.cast(), None);
		}
	}

	/// Calls `then` with the plain text the page's next copy or cut (within
	/// a second) puts on the engine's clipboard, `None` without one
	/// ([`WATCH_COPY`]). Ask before the key that copies goes in.
	pub fn watch_copy(&self, then: impl FnOnce(Option<String>) + 'static) {
		let body = WATCH_COPY.replace("__WAIT__", &COPY_WAIT_MS.to_string());
		self.call(&body, &[], move |_, answer| {
			then(answer.unwrap_or_else(|why| {
				tracing::debug!(error = %why, "cannot read a page's copy");
				None
			}));
		});
	}

	/// Types `text` where the page edits, as an input method commits it:
	/// no key events.
	#[cfg(target_os = "macos")]
	pub fn insert_text(&self, text: &str) {
		let text = glib::c_string(text);
		// SAFETY: a live view of the engine `api` was loaded from.
		unsafe { insert_text(self.api, self.raw, &text) };
	}

	/// Runs the function body `body` in the page's main world and calls
	/// `then` with the string it returns; `None` for another value, or when
	/// it fails.
	#[cfg(target_os = "macos")]
	pub fn eval_text(&self, body: &str, then: impl FnOnce(Option<String>) + 'static) {
		self.call(body, &[], move |_, answer| then(answer.ok().flatten()));
	}

	/// Runs `body` in the page's main world with string `arguments` (its
	/// variables), then calls `then` with the view and the string the
	/// script answers (`None` for another value), or why it failed.
	fn call(
		&self,
		body: &str,
		arguments: &[(&CStr, &str)],
		then: impl FnOnce(*mut c_void, Result<Option<String>, String>) + 'static,
	) {
		let (api, glib) = (self.api, self.glib);
		let (callback, data) = glib::ready(move |view, result| {
			let mut error: *mut GError = std::ptr::null_mut();
			// SAFETY: the call's view and result; the value and error are
			// ours to release.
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
			then(view, answer);
		});
		let body = glib::c_string(body);
		let g = &glib.api;
		// SAFETY: a live view; the arguments dictionary is built (WebKit
		// copies the keys; each value is floating, taken by the dictionary),
		// sunk, read during the call and released; WebKit calls `callback`
		// once.
		unsafe {
			// WPE WebKit runs nothing with null arguments.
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
				self.raw,
				body.as_ptr(),
				-1,
				arguments,
				std::ptr::null(),
				std::ptr::null(),
				std::ptr::null_mut(),
				callback,
				data,
			);
			(g.g_variant_unref)(arguments);
		}
	}
}

impl Drop for View {
	fn drop(&mut self) {
		// SAFETY: the view (and the list it owns) are alive until the unref
		// below; with the handlers gone nothing reads `hooks`.
		unsafe {
			if !self.list.is_null() {
				self.glib.disconnect_data(self.list, self.hooks.cast());
			}
			let manager = self.content_manager();
			if !manager.is_null() {
				self.glib.disconnect_data(manager, self.hooks.cast());
			}
			self.glib.disconnect_data(self.raw, self.hooks.cast());
			drop(Box::from_raw(self.hooks));
			self.glib.unref(self.raw);
		}
	}
}

/// Inserts `text` where `view`'s page edits, as if typed (WebKit's
/// `InsertText`).
///
/// # Safety
/// `view` is a live `WebKitWebView` of the engine `api` was loaded from.
unsafe fn insert_text(api: &Api, view: *mut c_void, text: &CStr) {
	// SAFETY: per the caller; WebKit copies the command and text.
	unsafe {
		(api.webkit_web_view_execute_editing_command_with_argument)(
			view,
			c"InsertText".as_ptr(),
			text.as_ptr(),
		);
	}
}

/// `text` as a JSON (and JavaScript) string literal.
pub fn json_string(text: &str) -> String {
	let mut out = String::with_capacity(text.len() + 2);
	out.push('"');
	for c in text.chars() {
		match c {
			'"' => out.push_str("\\\""),
			'\\' => out.push_str("\\\\"),
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			'\t' => out.push_str("\\t"),
			'\u{2028}' => out.push_str("\\u2028"),
			'\u{2029}' => out.push_str("\\u2029"),
			c if u32::from(c) < 0x20 => {
				use std::fmt::Write as _;
				let _ = write!(out, "\\u{:04x}", u32::from(c));
			},
			c => out.push(c),
		}
	}
	out.push('"');
	out
}

/// `bytes` in base64 with padding (what a script's `atob` reads).
fn base64(bytes: &[u8]) -> String {
	/// The digits.
	const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
	let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
	for chunk in bytes.chunks(3) {
		let byte = |i: usize| u32::from(chunk.get(i).copied().unwrap_or_default());
		let group = (byte(0) << 16) | (byte(1) << 8) | byte(2);
		for digit in 0..4 {
			if digit <= chunk.len() {
				out.push(char::from(DIGITS[((group >> (18 - 6 * digit)) & 63) as usize]));
			} else {
				out.push('=');
			}
		}
	}
	out
}

impl Hooks {
	/// The view's history state.
	unsafe fn history(&self, view: *mut c_void) -> WebViewEvent {
		// SAFETY: per the caller, a live view.
		unsafe {
			WebViewEvent::History {
				back:    (self.api.webkit_web_view_can_go_back)(view) != 0,
				forward: (self.api.webkit_web_view_can_go_forward)(view) != 0,
			}
		}
	}
}

/// `notify::title`, `notify::uri`, `notify::estimated-load-progress`. A
/// progress below 1 outside a load is no load starting but the reset that
/// follows a web process's death (after its `web-process-terminated`),
/// which would clear the failure that reported.
unsafe extern "C" fn on_notify(view: *mut c_void, pspec: *mut c_void, data: *mut c_void) {
	/// `GParamSpec`'s head: its type instance, then its name.
	#[repr(C)]
	struct ParamSpec {
		/// `GTypeInstance`.
		instance: *mut c_void,
		/// The property's name.
		name:     *const c_char,
	}
	// SAFETY: GObject passes the live view, the property's spec and the
	// data connected with it.
	unsafe {
		let hooks = &*data.cast::<Hooks>();
		let name = glib::text((*pspec.cast::<ParamSpec>()).name).unwrap_or_default();
		let api = hooks.api;
		let event = match name.as_str() {
			"title" => WebViewEvent::Title(
				glib::text((api.webkit_web_view_get_title)(view)).unwrap_or_default(),
			),
			"uri"
				if let Some(uri) = glib::text((api.webkit_web_view_get_uri)(view))
					&& !uri.is_empty() =>
			{
				WebViewEvent::Url(uri)
			},
			"estimated-load-progress" => {
				let progress = (api.webkit_web_view_get_estimated_load_progress)(view);
				if progress < 1.0 && (api.webkit_web_view_is_loading)(view) == 0 {
					return;
				}
				WebViewEvent::Progress(progress)
			},
			_ => return,
		};
		(hooks.report)(event);
	}
}

/// `load-changed`: a commit waits for its first frame
/// ([`Hooks::painting`]); a finished load reports its progress and history
/// (and stands in for the first frame where none comes here).
unsafe extern "C" fn on_load_changed(view: *mut c_void, event: c_uint, data: *mut c_void) {
	// SAFETY: GObject passes the live view and its handler's data.
	let hooks = unsafe { &*data.cast::<Hooks>() };
	match (event, &hooks.painting) {
		(LOAD_COMMITTED, Some(painting)) => painting.set(true),
		(LOAD_FINISHED, painting) => {
			if painting.is_none() {
				(hooks.report)(WebViewEvent::Painted);
			}
			(hooks.report)(WebViewEvent::Progress(1.0));
			// SAFETY: as above.
			(hooks.report)(unsafe { hooks.history(view) });
		},
		_ => {},
	}
}

/// `load-failed`: the engine's message, unless the load was canceled (a
/// new navigation, stop). The engine still shows its error page.
unsafe extern "C" fn on_load_failed(
	_view: *mut c_void,
	_event: c_uint,
	_uri: *const c_char,
	error: *mut GError,
	data: *mut c_void,
) -> c_int {
	// SAFETY: GObject passes the error (owned by the emitter) and the data.
	unsafe {
		let hooks = &*data.cast::<Hooks>();
		if error.is_null() {
			return 0;
		}
		let canceled =
			(*error).domain == (hooks.api.webkit_network_error_quark)() && (*error).code == CANCELED;
		let dropped =
			(*error).domain == (hooks.api.webkit_policy_error_quark)() && (*error).code == INTERRUPTED;
		if !canceled && !dropped && !hooks.glib.media_handover(error) {
			tracing::debug!(code = (*error).code, "web page load failed");
			let message = glib::text((*error).message).unwrap_or_default();
			(hooks.report)(WebViewEvent::Failed(message));
		}
	}
	0
}

/// `web-process-terminated`: the page's web process crashed (a renderer
/// failing to start on the GPU, say) or went over its memory limit. Only
/// that process is gone: the view shows nothing more until a reload or
/// another load starts a new one, which WebKit leaves to the app (it does
/// not reload on its own), so the death is reported ([`WebViewEvent::Gone`]).
unsafe extern "C" fn on_terminated(_view: *mut c_void, reason: c_uint, data: *mut c_void) {
	let message = match reason {
		TERMINATED_BY_API => return,
		EXCEEDED_MEMORY_LIMIT => stencil_i18n::tr!("webview.memory_limit"),
		_ => stencil_i18n::tr!("webview.crashed"),
	};
	tracing::warn!(reason, "the web process of a page terminated");
	// SAFETY: GObject passes the data connected with the handler.
	let hooks = unsafe { &*data.cast::<Hooks>() };
	(hooks.report)(WebViewEvent::Gone(message.into_owned()));
}

/// `script-message-received::stencilMedia` ([`MEDIA_WATCH`]): a document's
/// audio or video never loaded.
unsafe extern "C" fn on_media(_manager: *mut c_void, _message: *mut c_void, data: *mut c_void) {
	tracing::debug!("a page's media never loaded (WebKitGTK)");
	// SAFETY: GObject passes the data connected with the handler.
	let hooks = unsafe { &*data.cast::<Hooks>() };
	(hooks.report)(WebViewEvent::MediaBlocked(
		stencil_i18n::tr!("webview.gtk_media_blocked").into_owned(),
	));
}

/// `context-menu` (WPE WebKit 2.0): the page asked for its context menu.
/// The engine's own never shows (WebKitGTK cannot pop one up from an
/// offscreen window, WPE WebKit has none to show): what is under the
/// pointer is reported for the app to draw one
/// ([`WebViewEvent::ContextMenu`], placed by the window).
unsafe extern "C" fn on_context_menu(
	view: *mut c_void,
	_menu: *mut c_void,
	hit: *mut c_void,
	data: *mut c_void,
) -> c_int {
	// SAFETY: GObject passes the live view, its hit test result (alive for
	// the emission) and the data connected with the handler.
	unsafe {
		let hooks = &*data.cast::<Hooks>();
		let api = hooks.api;
		let context = if hit.is_null() {
			0
		} else {
			(api.webkit_hit_test_result_get_context)(hit)
		};
		let uri = |flag: c_uint, get: unsafe extern "C" fn(*mut c_void) -> *const c_char| {
			if context & flag == 0 {
				return None;
			}
			glib::text(get(hit)).filter(|uri| !uri.is_empty())
		};
		tracing::debug!(context, "page context menu asked for");
		(hooks.report)(WebViewEvent::ContextMenu(WebContextMenu {
			at:        crate::Vec2::ZERO,
			link:      uri(HIT_LINK, api.webkit_hit_test_result_get_link_uri),
			image:     uri(HIT_IMAGE, api.webkit_hit_test_result_get_image_uri),
			editable:  context & HIT_EDITABLE != 0,
			selection: context & HIT_SELECTION != 0,
			back:      (api.webkit_web_view_can_go_back)(view) != 0,
			forward:   (api.webkit_web_view_can_go_forward)(view) != 0,
		}));
	}
	1
}

/// `context-menu` (WebKitGTK 4.1, whose signal passes the `GdkEvent` that
/// asked for it): [`on_context_menu`].
unsafe extern "C" fn on_context_menu_gdk(
	view: *mut c_void,
	menu: *mut c_void,
	_event: *mut c_void,
	hit: *mut c_void,
	data: *mut c_void,
) -> c_int {
	// SAFETY: as GObject passes them to the handler.
	unsafe { on_context_menu(view, menu, hit, data) }
}

/// `decide-policy`: a navigation sets the encoding its page reads in when it
/// names none ([`read_unnamed_as_utf8`]) and goes on to WebKit's default; a
/// new-window request is reported and ignored; a navigation response the
/// engine cannot show is saved ([`saves`]) unless the page is driven
/// ([`View::drive`]).
unsafe extern "C" fn on_decide_policy(
	_view: *mut c_void,
	decision: *mut c_void,
	kind: c_uint,
	data: *mut c_void,
) -> c_int {
	// SAFETY: GObject passes the data.
	let hooks = unsafe { &*data.cast::<Hooks>() };
	match kind {
		NAVIGATION_ACTION => {
			// SAFETY: GObject passes a navigation decision for this kind.
			unsafe { read_unnamed_as_utf8(hooks, decision) };
			0
		},
		// SAFETY: GObject passes a navigation decision for this kind.
		NEW_WINDOW_ACTION => unsafe { new_window(hooks, decision) },
		// SAFETY: GObject passes a response decision for this kind.
		RESPONSE if !hooks.driven.get() => unsafe { save_unshown(hooks.api, decision) },
		_ => 0,
	}
}

/// A response `decision`: saved when [`saves`] says so (handled), else
/// WebKit's default (which saves attachments).
///
/// # Safety
/// `decision` is a live response policy decision.
unsafe fn save_unshown(api: &Api, decision: *mut c_void) -> c_int {
	// SAFETY: per the caller; the response is borrowed.
	let (shows, status) = unsafe {
		let response = (api.webkit_response_policy_decision_get_response)(decision);
		(
			(api.webkit_response_policy_decision_is_mime_type_supported)(decision) != 0,
			u16::try_from((api.webkit_uri_response_get_status_code)(response)).unwrap_or(0),
		)
	};
	if !saves(shows, status) {
		return 0;
	}
	// SAFETY: per the caller.
	unsafe { (api.webkit_policy_decision_download)(decision) };
	tracing::debug!("web response saved: the engine cannot show it");
	1
}

/// The address navigation `decision` goes to; null when it has none.
///
/// # Safety
/// `decision` is a live navigation policy decision; the address lives as
/// long as it does.
unsafe fn navigation_uri(api: &Api, decision: *mut c_void) -> *const c_char {
	// SAFETY: per the caller.
	unsafe {
		let action = (api.webkit_navigation_policy_decision_get_navigation_action)(decision);
		let request = if action.is_null() {
			std::ptr::null_mut()
		} else {
			(api.webkit_navigation_action_get_request)(action)
		};
		if request.is_null() {
			std::ptr::null()
		} else {
			(api.webkit_uri_request_get_uri)(request)
		}
	}
}

/// Before navigation `decision` loads its page, has the page read in UTF-8
/// when it names no encoding (no BOM, `<meta charset>` or Content-Type
/// charset) and is a local file, which carries no Content-Type; else in the
/// view's default ([`Hooks::charset`]). In that default (windows-1252 under
/// Western locales) an HTML file saved as UTF-8 shows `·` as `Â·`. The
/// setting reaches the web process loading the page before the page does.
///
/// # Safety
/// `decision` is a live navigation policy decision of `hooks`' view.
unsafe fn read_unnamed_as_utf8(hooks: &Hooks, decision: *mut c_void) {
	let api = hooks.api;
	// SAFETY: per the caller; a non-null address is a C string.
	let local = unsafe {
		let uri = navigation_uri(api, decision);
		!uri.is_null() && CStr::from_ptr(uri).to_bytes().starts_with(b"file:")
	};
	let charset = if local {
		c"utf-8"
	} else {
		hooks.charset.as_c_str()
	};
	// SAFETY: a live view owns its settings; the setter copies the name and
	// does nothing when it is the current one.
	unsafe {
		(api.webkit_settings_set_default_charset)(
			(api.webkit_web_view_get_settings)(hooks.view),
			charset.as_ptr(),
		);
	}
}

/// A new-window request `decision`: reported and ignored (handled).
///
/// # Safety
/// `decision` is a live navigation policy decision.
unsafe fn new_window(hooks: &Hooks, decision: *mut c_void) -> c_int {
	// SAFETY: per the caller.
	unsafe {
		let api = hooks.api;
		let uri = glib::text(navigation_uri(api, decision));
		(api.webkit_policy_decision_ignore)(decision);
		tracing::debug!(has_uri = uri.is_some(), "new window request ignored");
		if let Some(uri) = uri {
			(hooks.report)(WebViewEvent::NewWindow(uri));
		}
	}
	1
}

/// The back-forward list's `changed`.
unsafe extern "C" fn on_history(
	_list: *mut c_void,
	_added: *mut c_void,
	_removed: *mut c_void,
	data: *mut c_void,
) {
	// SAFETY: GObject passes the data, whose view owns the list.
	unsafe {
		let hooks = &*data.cast::<Hooks>();
		(hooks.report)(hooks.history(hooks.view));
	}
}

#[cfg(test)]
mod tests {
	use super::{base64, json_string};

	#[test]
	fn base64_pads_like_atob_reads() {
		assert_eq!(base64(b""), "");
		assert_eq!(base64(b"f"), "Zg==");
		assert_eq!(base64(b"fo"), "Zm8=");
		assert_eq!(base64(b"foo"), "Zm9v");
		assert_eq!(base64(b"foobar"), "Zm9vYmFy");
		assert_eq!(base64(&[0xff, 0xfe, 0x00]), "//4A");
	}

	#[test]
	fn json_strings_escape_what_json_must() {
		assert_eq!(json_string("a\"b\\c\n\u{1}\u{2028}"), r#""a\"b\\c\n\u0001\u2028""#);
	}
}
