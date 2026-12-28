//! Driven pages ([`WebCall`]) on both engines: a [`Driver`] per web view,
//! made by its first call, runs the calls and handles what the page asks of
//! its host — `script-dialog`, `run-file-chooser`, `authenticate`,
//! `load-failed-with-tls-errors`, `decide-policy`, the session's
//! `download-started` — reporting it ([`WebPageEvent`]) and applying the
//! settings calls made, as the macOS driver does with `WKWebView`'s delegates
//! (the same engine: the scripts and policies are [`crate::webdrive`]'s).
//!
//! Script messages: `WebKitGTK`'s and WPE's `script-message-received` says
//! neither the world nor the frame a message came from, so the driver's own
//! scripts, run first in every document in both worlds, wrap the `stencil`
//! and `stencilFrame` handlers' `postMessage` to post through a private
//! handler of their world (`stencilPage`, `stencilHost`) with the frame's
//! address, whether it is the main frame and its index path from the top
//! (`frames[i]…`). A frame's name maps to that path.
//!
//! [`WebCall::Eval`] in the main frame is
//! `webkit_web_view_call_async_javascript_function` (the engine's
//! `callAsyncJavaScript`) of [`eval_body`]. Neither engine evaluates in other
//! frames, so a call for a named frame goes there as a `postMessage` from the
//! main frame's isolated world, tagged with a token only the host's scripts
//! know; the frame's isolated-world listener (registered before the page's
//! own, it stops the message reaching them) runs it there — in the page's
//! world through an inline `<script>`, which the frame's content security
//! policy may refuse (the call then fails saying so) — and posts the result
//! back. Documents loaded before the page was first driven get the wrappers
//! in their main frame at once; their child frames take part from their next
//! load.

use std::{
	cell::{Cell, RefCell},
	collections::{HashMap, VecDeque},
	ffi::{CString, c_char, c_int, c_uint, c_void},
	path::PathBuf,
	rc::{Rc, Weak},
	sync::LazyLock,
};

use stencil_encoding::hex;

use super::{
	Clipboard, Web, capture,
	engine::{Buttons, Engine},
	glib::{self, GError, GList, Glib},
	play,
	webkit::{self, Report, json_string},
};
use crate::{
	ClipboardData, DialogKind, DownloadState, Rect, WebAnswer, WebCall, WebCookie, WebEdit,
	WebPageEvent, WebScript, WebViewEvent, WebWorld,
	webdrive::{
		ARGS, AllowedHosts, FRAME, MESSAGE, eval_body, fnv, host_of, tagged, unique_path, web_scratch,
	},
	webview::SCRIPT_WORLD,
};

/// The private handler the page world's wrappers post through.
const PAGE_HOST: &str = "stencilPage";
/// The private handler the isolated world's wrappers (and frame answers)
/// post through.
const ISOLATED_HOST: &str = "stencilHost";

/// `WEBKIT_USER_CONTENT_INJECT_ALL_FRAMES`.
const ALL_FRAMES: c_uint = 0;
/// `WEBKIT_USER_CONTENT_INJECT_TOP_FRAME`.
const TOP_FRAME: c_uint = 1;
/// `WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START`.
const AT_START: c_uint = 0;
/// `WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_END`.
const AT_END: c_uint = 1;
/// `WEBKIT_POLICY_DECISION_TYPE_NAVIGATION_ACTION`.
const NAVIGATION_ACTION: c_uint = 0;
/// `WEBKIT_POLICY_DECISION_TYPE_RESPONSE`.
const RESPONSE: c_uint = 2;
/// `WEBKIT_LOAD_STARTED`.
const LOAD_STARTED: c_uint = 0;
/// `WEBKIT_LOAD_COMMITTED`.
const LOAD_COMMITTED: c_uint = 2;
/// `WEBKIT_LOAD_FINISHED`.
const LOAD_FINISHED: c_uint = 3;
/// `WEBKIT_CREDENTIAL_PERSISTENCE_FOR_SESSION`.
const FOR_SESSION: c_uint = 1;
/// `WEBKIT_NETWORK_ERROR_CANCELLED`.
const CANCELLED: c_int = 302;
/// `WEBKIT_POLICY_ERROR_FRAME_LOAD_INTERRUPTED_BY_POLICY_CHANGE`.
const INTERRUPTED_BY_POLICY: c_int = 102;

/// The script wrapping a world's handlers (`__HOST__`: its private handler)
/// and, in the isolated world, taking calls for its frame (`__CALLS__`).
const WRAPPERS: &str = r"(() => {
const handlers = globalThis.webkit && webkit.messageHandlers;
const host = handlers && handlers.__HOST__;
if (!host) return;
const stencil = handlers.stencil;
if (stencil && Object.prototype.hasOwnProperty.call(stencil, 'postMessage')) return;
const post = host.postMessage.bind(host);
const where = () => {
	let path = '';
	try {
		const parts = [];
		for (let w = window; w !== w.parent; w = w.parent) {
			const parent = w.parent;
			let i = 0;
			while (i < parent.length && parent[i] !== w) i++;
			if (i === parent.length) throw 0;
			parts.unshift(i);
		}
		path = parts.join('.');
	} catch (e) { path = '-'; }
	return (window === top ? '1' : '0') + path + '\n' + location.href + '\n';
};
for (const [name, kind] of [['stencil', 'm'], ['stencilFrame', 'f']]) {
	const handler = handlers[name];
	if (handler) Object.defineProperty(handler, 'postMessage', {
		configurable: true, writable: true,
		value: function (body) { if (typeof body === 'string') post(kind + where() + body); },
	});
}
__CALLS__
})();";

/// The isolated world's part of [`WRAPPERS`]: runs the calls the main frame
/// posts to this frame (`__TOKEN__`) and posts their tagged results.
const CALLS: &str = r"const AsyncFunction = (async () => {}).constructor;
const inPage = (body, args) => new Promise((resolve, reject) => {
	const nonce = 'stencil' + Math.random().toString(36).slice(2) + Date.now().toString(36);
	let started = false;
	const listen = (event) => {
		const detail = String(event.detail);
		if (detail === 's') { started = true; return; }
		document.removeEventListener(nonce, listen, true);
		resolve(detail.slice(1));
	};
	document.addEventListener(nonce, listen, true);
	const script = document.createElement('script');
	script.textContent = '(async () => { const say = (d) => document.dispatchEvent(new CustomEvent('
		+ JSON.stringify(nonce) + ', { detail: d })); say(\'s\'); say(\'r\' + await (async function (__ARGS__) {\n'
		+ body + '\n})(' + JSON.stringify(args) + ')); })();';
	(document.head || document.documentElement).appendChild(script);
	script.remove();
	if (!started) {
		document.removeEventListener(nonce, listen, true);
		reject(new Error('the frame\'s content security policy keeps scripts out of its page world'));
	}
});
addEventListener('message', (event) => {
	const data = event.data;
	const call = data !== null && typeof data === 'object' ? data['__TOKEN__'] : undefined;
	if (call === undefined) return;
	event.stopImmediatePropagation();
	(async () => {
		let result;
		try {
			result = call.world === 'page'
				? await inPage(call.body, call.args)
				: await new AsyncFunction('__ARGS__', call.body)(call.args);
		} catch (e) {
			result = 'e' + (e && e.name || 'Error') + ': ' + (e && e.message || String(e));
		}
		post('a' + call.id + '\n' + result);
	})();
}, true);";

/// Posts a call (`[path, call]`, [`ARGS`]) from the main frame's isolated
/// world to the frame at `path`.
const ROUTE: &str = r"const [path, call] = JSON.parse(__ARGS__);
let w = window;
for (const i of path) { w = w.frames[i]; if (!w) throw new Error('eval: the frame is gone'); }
w.postMessage({ '__TOKEN__': call }, '*');";

/// Waits for the page's next two animation frames (what played input
/// changed is drawn by then).
pub const SETTLE: &str =
	"await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));";

/// Arms the main frame's isolated world to keep what a `copy` or `cut`
/// (`__KIND__`) puts on the clipboard: the page's own data when its
/// handler set some, else the selection's text and HTML.
const KEEP_COPY: &str = r"window.__stencilCopy = null;
addEventListener('__KIND__', (e) => {
	const t = e.clipboardData;
	if (e.defaultPrevented && t) { window.__stencilCopy = [t.getData('text/plain'), t.getData('text/html')]; return; }
	const a = document.activeElement;
	if (a instanceof HTMLTextAreaElement || (a instanceof HTMLInputElement && a.selectionStart !== null)) {
		window.__stencilCopy = [a.value.slice(a.selectionStart, a.selectionEnd), ''];
		return;
	}
	const s = getSelection();
	let html = '';
	if (s && s.rangeCount) {
		const d = document.createElement('div');
		for (let i = 0; i < s.rangeCount; i++) d.appendChild(s.getRangeAt(i).cloneContents());
		html = d.innerHTML;
	}
	window.__stencilCopy = [s ? s.toString() : '', html];
}, { once: true });";

/// The token tagging this process's frame calls.
static TOKEN: LazyLock<String> = LazyLock::new(|| {
	let mut bytes = [0u8; 16];
	if getrandom::fill(&mut bytes).is_err() {
		tracing::warn!("no system randomness for the web call token, using the clock");
		let time = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.unwrap_or_default()
			.as_nanos();
		bytes = (time ^ u128::from(std::process::id())).to_le_bytes();
	}
	let mut token = String::from("stencil_");
	hex::encode_into(&bytes, &mut token);
	token
});

/// A download being saved.
struct Download {
	/// The engine's `WebKitDownload` (a reference of ours).
	engine: *mut c_void,
	/// Its id in reports.
	id:     u64,
	/// Where it comes from.
	url:    String,
	/// Where it is saved, once decided.
	path:   Option<PathBuf>,
}

/// What a driver keeps between calls.
#[derive(Default)]
struct Drive {
	/// WebKit's find signals have no request id. Only the front query
	/// runs, so a late signal cannot be mistaken for a newer search.
	find:        VecDeque<(u64, String, Option<bool>)>,
	/// Frames the page named ([`WebPageEvent::Frame`]): their index paths
	/// from the top (empty: the main frame), `None` when unreachable.
	frames:      HashMap<String, Option<Vec<u32>>>,
	/// Calls running in other frames, answered by their messages.
	frame_calls: Vec<u64>,
	/// Dialogs are held for [`WebCall::Dialog`].
	dialogs:     bool,
	/// The dialog held (a `WebKitScriptDialog` reference).
	dialog:      Option<*mut c_void>,
	/// The file chooser held (a `WebKitFileChooserRequest` reference).
	chooser:     Option<*mut c_void>,
	/// Where downloads go (`None`: the store's default,
	/// [`webkit::save_downloads`]).
	downloads:   Option<PathBuf>,
	/// Downloads in progress.
	loads:       Vec<Download>,
	/// The last download id given.
	last_load:   u64,
	/// The hosts navigations may go to.
	allow:       Option<AllowedHosts>,
	/// The content filter in force for them (a reference of ours).
	filter:      Option<*mut c_void>,
	/// Bumped by every [`WebCall::Allow`]: a filter compiled for an older
	/// call is dropped.
	allow_calls: u64,
	/// HTTP authentication's user name and password.
	credentials: Option<(String, String)>,
	/// Invalid TLS certificates are accepted.
	insecure:    bool,
	/// The driver's own scripts (references of ours).
	own_scripts: Vec<*mut c_void>,
	/// The app's scripts ([`WebCall::Scripts`], references of ours).
	scripts:     Vec<*mut c_void>,
	/// The main frame's load since it started failed.
	load_failed: bool,
	/// The address of a failed load whose error page the engine loads next.
	error_page:  Option<String>,
	/// The load under way is the engine's error page (not reported).
	error_shown: bool,
}

/// What the driver's signal handlers and callbacks reach.
pub struct Inner {
	/// The engine.
	pub engine:  &'static Engine,
	/// Its shared WebKit functions.
	pub api:     &'static webkit::Api,
	/// GLib.
	pub glib:    &'static Glib,
	/// The `WebKitWebView` (alive while the driver is: it closes first).
	pub view:    *mut c_void,
	/// Its user content manager.
	manager:     *mut c_void,
	/// What emits its downloads (its store's session or context, which the
	/// view keeps alive).
	source:      *mut c_void,
	/// The web view.
	pub web:     Weak<Web>,
	/// The system clipboard.
	clipboard:   Rc<dyn Clipboard>,
	/// Where the page reports.
	report:      Report,
	/// The mouse buttons played input left down.
	pub buttons: Cell<Buttons>,
	/// The rest.
	drive:       RefCell<Drive>,
}

/// A driven page.
pub struct Driver {
	/// Its state.
	inner: Rc<Inner>,
}

impl Driver {
	/// Starts driving `web`'s page, reporting through `report`; `None`
	/// without a page.
	pub fn new(
		engine: &'static Engine,
		web: &Rc<Web>,
		clipboard: impl Clipboard + 'static,
		report: impl Fn(WebViewEvent) + 'static,
	) -> Option<Self> {
		let view = {
			let page = web.page.borrow();
			let view = page.as_ref()?.view()?;
			view.drive();
			view.raw()
		};
		let api = engine.webkit();
		// SAFETY: a live view.
		let manager = unsafe { (api.webkit_web_view_get_user_content_manager)(view) };
		let inner = Rc::new(Inner {
			engine,
			api,
			glib: engine.glib(),
			view,
			manager,
			source: engine.downloads_source(view),
			web: Rc::downgrade(web),
			clipboard: Rc::new(clipboard),
			report: Box::new(report),
			buttons: Cell::new(0),
			drive: RefCell::new(Drive::default()),
		});
		{
			let _span = tracing::debug_span!("web_drive_start").entered();
			inner.start();
		}
		tracing::debug!(id = web.id.0, "web view driver started");
		Some(Self { inner })
	}

	/// Runs `op`; `None` when the answer follows as [`WebViewEvent::Answer`].
	pub fn call(&self, call: u64, op: WebCall) -> Option<Result<WebAnswer, String>> {
		self.inner.call(call, op)
	}

	/// Answers what it holds with the engine's answers and stops handling
	/// the page.
	pub fn close(&self) {
		self.inner.close();
	}
}

/// The name of what `op` asks, for the log (never its payload).
const fn op_kind(op: &WebCall) -> &'static str {
	match op {
		WebCall::Find { .. } => "find",
		WebCall::Eval { .. } => "eval",
		WebCall::Capture { .. } => "capture",
		WebCall::Pdf => "pdf",
		WebCall::Input(_) => "input",
		WebCall::Edit(_) => "edit",
		WebCall::Cookies => "cookies",
		WebCall::SetCookie(_) => "set_cookie",
		WebCall::DeleteCookie { .. } => "delete_cookie",
		WebCall::Scripts(_) => "scripts",
		WebCall::Agent(_) => "agent",
		WebCall::Appearance(_) => "appearance",
		WebCall::Media(_) => "media",
		WebCall::Dialogs(_) => "dialogs",
		WebCall::Dialog { .. } => "dialog",
		WebCall::Files(_) => "files",
		WebCall::Downloads(_) => "downloads",
		WebCall::Allow(_) => "allow",
		WebCall::Credentials(_) => "credentials",
		WebCall::Insecure(_) => "insecure",
	}
}

/// Connects `handler` (cast to a `GCallback`) to `instance`'s `signal`.
macro_rules! connect {
	($glib:expr, $instance:expr, $signal:expr, $handler:expr, $data:expr) => {
		// SAFETY: the handler matches the signal's signature; `data` is the
		// driver, which disconnects every handler before it goes.
		unsafe {
			let handler: glib::Callback = std::mem::transmute($handler as *const ());
			$glib.connect($instance, $signal, handler, $data, None);
		}
	};
}

impl Inner {
	/// The handlers' data: the driver itself.
	const fn data(&self) -> *mut c_void {
		std::ptr::from_ref(self).cast_mut().cast()
	}

	/// Reports `event`.
	pub fn page(&self, event: WebPageEvent) {
		(self.report)(WebViewEvent::Page(event));
	}

	/// Answers call `call`.
	pub fn answer(&self, call: u64, result: Result<WebAnswer, String>) {
		tracing::debug!(call, ok = result.is_ok(), "web call answered");
		(self.report)(WebViewEvent::Answer { call, result });
	}

	/// The page's address.
	fn address(&self) -> String {
		// SAFETY: a live view.
		unsafe { glib::text((self.api.webkit_web_view_get_uri)(self.view)) }.unwrap_or_default()
	}

	/// Registers the handlers, installs the driver's scripts (and runs them
	/// in the current document's main frame) and connects the signals.
	fn start(self: &Rc<Self>) {
		let world = CString::new(SCRIPT_WORLD).unwrap_or_default();
		let name = |n: &str| CString::new(n).unwrap_or_default();
		for (handler, world) in [
			(name(MESSAGE), None),
			(name(FRAME), None),
			(name(PAGE_HOST), None),
			(name(MESSAGE), Some(world.as_c_str())),
			(name(FRAME), Some(world.as_c_str())),
			(name(ISOLATED_HOST), Some(world.as_c_str())),
		] {
			self.engine.register_handler(self.manager, &handler, world);
		}
		let page = WRAPPERS
			.replace("__HOST__", PAGE_HOST)
			.replace("__CALLS__", "");
		let isolated = WRAPPERS
			.replace("__HOST__", ISOLATED_HOST)
			.replace("__CALLS__", CALLS)
			.replace("__TOKEN__", &TOKEN)
			.replace("__ARGS__", ARGS);
		let own = vec![
			self.user_script(&page, WebWorld::Page, true, false),
			self.user_script(&isolated, WebWorld::Isolated, true, false),
		];
		for &script in &own {
			// SAFETY: a live manager and script.
			unsafe { (self.api.webkit_user_content_manager_add_script)(self.manager, script) };
		}
		self.drive.borrow_mut().own_scripts = own;
		self.run(&page, None, WebWorld::Page, |_| {});
		self.run(&isolated, None, WebWorld::Isolated, |_| {});
		let data = self.data();
		let (glib, view, manager) = (self.glib, self.view, self.manager);
		// SAFETY: the live view owns its find controller.
		let find = unsafe { (self.api.webkit_web_view_get_find_controller)(view) };
		connect!(glib, find, c"found-text", found as unsafe extern "C" fn(_, _, _), data);
		connect!(glib, find, c"failed-to-find-text", not_found as unsafe extern "C" fn(_, _), data);
		connect!(
			glib,
			manager,
			c"script-message-received::stencilHost",
			on_isolated_message as unsafe extern "C" fn(_, _, _),
			data
		);
		connect!(
			glib,
			manager,
			c"script-message-received::stencilPage",
			on_page_message as unsafe extern "C" fn(_, _, _),
			data
		);
		connect!(
			glib,
			manager,
			c"script-message-received::stencil",
			on_bare_message as unsafe extern "C" fn(_, _, _),
			data
		);
		connect!(
			glib,
			manager,
			c"script-message-received::stencilFrame",
			on_bare_frame as unsafe extern "C" fn(_, _, _),
			data
		);
		connect!(glib, view, c"script-dialog", on_dialog as unsafe extern "C" fn(_, _, _) -> _, data);
		connect!(
			glib,
			view,
			c"run-file-chooser",
			on_chooser as unsafe extern "C" fn(_, _, _) -> _,
			data
		);
		connect!(
			glib,
			view,
			c"authenticate",
			on_authenticate as unsafe extern "C" fn(_, _, _) -> _,
			data
		);
		connect!(
			glib,
			view,
			c"load-failed-with-tls-errors",
			on_tls_error as unsafe extern "C" fn(_, _, _, _, _) -> _,
			data
		);
		connect!(
			glib,
			view,
			c"decide-policy",
			on_decide_policy as unsafe extern "C" fn(_, _, _, _) -> _,
			data
		);
		connect!(glib, view, c"load-changed", on_load_changed as unsafe extern "C" fn(_, _, _), data);
		connect!(
			glib,
			view,
			c"load-failed",
			on_load_failed as unsafe extern "C" fn(_, _, _, _, _) -> _,
			data
		);
		if !self.source.is_null() {
			connect!(
				glib,
				self.source,
				c"download-started",
				on_download as unsafe extern "C" fn(_, _, _),
				data
			);
		}
	}

	/// A user script of `source` for `world`, in every frame or the main
	/// one, at the document's start or end (a reference of the caller's).
	fn user_script(
		&self,
		source: &str,
		world: WebWorld,
		all_frames: bool,
		at_end: bool,
	) -> *mut c_void {
		let source = glib::c_string(source);
		let frames = if all_frames { ALL_FRAMES } else { TOP_FRAME };
		let time = if at_end { AT_END } else { AT_START };
		let none = std::ptr::null();
		// SAFETY: a NUL-terminated source and world name; no allow or block
		// lists.
		unsafe {
			match world {
				WebWorld::Page => {
					(self.api.webkit_user_script_new)(source.as_ptr(), frames, time, none, none)
				},
				WebWorld::Isolated => {
					let world = CString::new(SCRIPT_WORLD).unwrap_or_default();
					(self.api.webkit_user_script_new_for_world)(
						source.as_ptr(),
						frames,
						time,
						world.as_ptr(),
						none,
						none,
					)
				},
			}
		}
	}

	/// Runs async function `body` in the main frame's `world`, with `args`
	/// (text) as [`ARGS`], then `then` with its result: its text when it
	/// is a string, `None` otherwise, or the error.
	pub fn run(
		self: &Rc<Self>,
		body: &str,
		args: Option<&str>,
		world: WebWorld,
		then: impl FnOnce(Result<Option<String>, String>) + 'static,
	) {
		let (api, glib) = (self.api, self.glib);
		let (callback, data) = glib::ready(move |view, result| {
			let mut error: *mut GError = std::ptr::null_mut();
			// SAFETY: the call's view and result; the value and error are
			// ours to release.
			let outcome = unsafe {
				let value = (api.webkit_web_view_call_async_javascript_function_finish)(
					view,
					result,
					&raw mut error,
				);
				if value.is_null() {
					tracing::debug!(
						code = if error.is_null() { 0 } else { (*error).code },
						"web script evaluation failed"
					);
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
			then(outcome);
		});
		let body = glib::c_string(body);
		let world_name = CString::new(SCRIPT_WORLD).unwrap_or_default();
		let world_ptr = match world {
			WebWorld::Page => std::ptr::null(),
			WebWorld::Isolated => world_name.as_ptr(),
		};
		let g = &glib.api;
		// SAFETY: a live view; the arguments dictionary is built, sunk,
		// read during the call and released; WebKit calls `callback` once.
		unsafe {
			// A null `arguments` makes WPE WebKit skip the body entirely (the
			// wrapper scripts then install nothing), so the dictionary is
			// always built (`ARGS` holds the argument list, or none).
			let dict = (g.g_variant_dict_new)(std::ptr::null_mut());
			let key = glib::c_string(ARGS);
			let text = glib::c_string(args.unwrap_or("[]"));
			(g.g_variant_dict_insert_value)(
				dict,
				key.as_ptr(),
				(g.g_variant_new_string)(text.as_ptr()),
			);
			let arguments = (g.g_variant_ref_sink)((g.g_variant_dict_end)(dict));
			(g.g_variant_dict_unref)(dict);
			(api.webkit_web_view_call_async_javascript_function)(
				self.view,
				body.as_ptr(),
				-1,
				arguments,
				world_ptr,
				std::ptr::null(),
				std::ptr::null_mut(),
				callback,
				data,
			);
			(g.g_variant_unref)(arguments);
		}
	}

	/// Runs `body` like [`run`](Self::run), then `then` once it answered or
	/// after `ms` milliseconds, whichever comes first (a page held by a
	/// dialog answers nothing meanwhile).
	pub fn run_patiently(
		self: &Rc<Self>,
		body: &str,
		world: WebWorld,
		ms: u32,
		then: impl FnOnce() + 'static,
	) {
		/// What runs once.
		type Once = Rc<Cell<Option<Box<dyn FnOnce()>>>>;
		let once: Once = Rc::new(Cell::new(Some(Box::new(then))));
		let timer = Rc::new(Cell::new(None));
		let (on_time, on_answer) = (Rc::clone(&once), once);
		let fired = Rc::clone(&timer);
		let id = self.glib.after(ms, move || {
			fired.set(None);
			if let Some(then) = on_time.take() {
				tracing::debug!(ms, "web page did not answer in time");
				then();
			}
		});
		timer.set(Some(id));
		let glib = self.glib;
		self.run(body, None, world, move |_| {
			if let Some(id) = timer.take() {
				glib.cancel(id);
			}
			if let Some(then) = on_answer.take() {
				then();
			}
		});
	}

	/// Runs `op`.
	fn call(self: &Rc<Self>, call: u64, op: WebCall) -> Option<Result<WebAnswer, String>> {
		let _span = tracing::debug_span!("web_call", call, kind = op_kind(&op)).entered();
		tracing::debug!(call, kind = op_kind(&op), "web call");
		let done = Some(Ok(WebAnswer::Done));
		match op {
			WebCall::Find { text, backwards } => {
				let mut drive = self.drive.borrow_mut();
				drive.find.push_back((call, text, backwards));
				if drive.find.len() == 1 {
					drop(drive);
					self.find_next();
				}
				None
			},
			WebCall::Eval { function, args, world, frame } => {
				self.eval(call, &function, &args, world, frame)
			},
			WebCall::Capture { rect, full, scale, format } => {
				capture::capture(self, rect.map(Rect::as_drect), full, scale, format, call)
			},
			WebCall::Pdf => capture::pdf(self, call),
			WebCall::Input(steps) => play::play(self, steps, call),
			WebCall::Edit(edit) => self.edit(call, edit),
			WebCall::Cookies => {
				self.cookies(move |inner, result| {
					let result = result
						.map(|list| WebAnswer::Cookies(list.iter().map(|c| inner.cookie(*c)).collect()));
					inner.answer(call, result);
				});
				None
			},
			WebCall::SetCookie(cookie) => self.set_cookie(call, &cookie),
			WebCall::DeleteCookie { name, domain, path } => {
				self.delete_cookie(call, name, domain, path);
				None
			},
			WebCall::Scripts(scripts) => {
				self.set_scripts(&scripts);
				done
			},
			WebCall::Agent(agent) => {
				let agent = agent.map(|a| glib::c_string(&a));
				// SAFETY: a live view's settings; WebKit copies the agent (null:
				// its own).
				unsafe {
					let settings = (self.api.webkit_web_view_get_settings)(self.view);
					(self.api.webkit_settings_set_user_agent)(
						settings,
						agent.as_ref().map_or(std::ptr::null(), |a| a.as_ptr()),
					);
				}
				done
			},
			WebCall::Appearance(dark) => match self.engine.set_dark(dark) {
				Ok(()) => {
					// The page restyles with its next frame.
					let this = Rc::downgrade(self);
					self.run_patiently(SETTLE, WebWorld::Isolated, 500, move || {
						if let Some(this) = this.upgrade() {
							this.answer(call, Ok(WebAnswer::Done));
						}
					});
					None
				},
				Err(why) => Some(Err(why)),
			},
			WebCall::Media(_) => Some(Err(String::from(
				"media: WebKitGTK and WPE WebKit have no CSS media type override",
			))),
			WebCall::Dialogs(report) => {
				let held = {
					let mut drive = self.drive.borrow_mut();
					drive.dialogs = report;
					if report { None } else { drive.dialog.take() }
				};
				if let Some(held) = held {
					self.default_dialog(held);
				}
				done
			},
			WebCall::Dialog { accept, text } => {
				let held = self.drive.borrow_mut().dialog.take();
				match held {
					Some(held) => {
						self.answer_dialog(held, accept, text);
						done
					},
					None => Some(Err(stencil_i18n::tr!("web_error.no_open_dialog").into_owned())),
				}
			},
			WebCall::Files(paths) => {
				let held = self.drive.borrow_mut().chooser.take();
				let Some(request) = held else {
					return Some(Err(stencil_i18n::tr!("web_error.no_file_chooser").into_owned()));
				};
				self.answer_chooser(request, paths);
				done
			},
			WebCall::Downloads(dir) => {
				self.drive.borrow_mut().downloads = dir;
				done
			},
			WebCall::Allow(hosts) => self.allow(call, hosts),
			WebCall::Credentials(credentials) => {
				self.drive.borrow_mut().credentials = credentials;
				done
			},
			WebCall::Insecure(insecure) => {
				self.drive.borrow_mut().insecure = insecure;
				done
			},
		}
	}

	/// Starts the next queued find, or clears the last one's highlights.
	fn find_next(&self) {
		/// `WEBKIT_FIND_OPTIONS_CASE_INSENSITIVE |
		/// WEBKIT_FIND_OPTIONS_WRAP_AROUND`.
		const CASE_INSENSITIVE_WRAP: c_uint = 1 | 16;
		loop {
			let Some((call, text, backwards)) = self.drive.borrow().find.front().cloned() else {
				return;
			};
			// SAFETY: a live view owns its find controller.
			let controller = unsafe { (self.api.webkit_web_view_get_find_controller)(self.view) };
			if text.is_empty() {
				// SAFETY: as above; ending a search that never ran is a no-op.
				unsafe { (self.api.webkit_find_controller_search_finish)(controller) };
				self.drive.borrow_mut().find.pop_front();
				self.answer(call, Ok(WebAnswer::Done));
				continue;
			}
			// SAFETY: as above; WebKit copies the text and reports the result
			// later through `found-text` / `failed-to-find-text`.
			unsafe {
				match backwards {
					Some(true) => (self.api.webkit_find_controller_search_previous)(controller),
					Some(false) => (self.api.webkit_find_controller_search_next)(controller),
					None => {
						let text = glib::c_string(&text);
						(self.api.webkit_find_controller_search)(
							controller,
							text.as_ptr(),
							CASE_INSENSITIVE_WRAP,
							c_uint::MAX,
						);
					},
				}
			}
			return;
		}
	}

	/// The front find's result: `count` matches.
	fn found(&self, count: c_uint) {
		let finished = self.drive.borrow_mut().find.pop_front();
		if let Some((call, ..)) = finished {
			let count = usize::try_from(count).unwrap_or(usize::MAX);
			self.answer(call, Ok(WebAnswer::Find { count, current: None }));
			self.find_next();
		}
	}

	/// [`WebCall::Eval`]: in the main frame directly, in another through
	/// its isolated world's listener.
	fn eval(
		self: &Rc<Self>,
		call: u64,
		function: &str,
		args: &str,
		world: WebWorld,
		frame: Option<String>,
	) -> Option<Result<WebAnswer, String>> {
		let path = match frame {
			None => Vec::new(),
			Some(name) => match self.drive.borrow().frames.get(&name) {
				Some(Some(path)) => path.clone(),
				Some(None) => {
					return Some(Err(format!("eval: the frame named {name:?} cannot be reached")));
				},
				None => return Some(Err(format!("eval: no frame named {name:?}"))),
			},
		};
		let body = eval_body(function);
		let this = Rc::downgrade(self);
		if path.is_empty() {
			self.run(&body, Some(args), world, move |outcome| {
				let Some(this) = this.upgrade() else {
					return;
				};
				let result = match outcome {
					Ok(Some(text)) => tagged(&text),
					Ok(None) => Err(String::from("eval: the page gave no result")),
					Err(why) => Err(why),
				};
				this.answer(call, result);
			});
			return None;
		}
		let world_name = match world {
			WebWorld::Page => "page",
			WebWorld::Isolated => "isolated",
		};
		let path_json = path
			.iter()
			.map(u32::to_string)
			.collect::<Vec<_>>()
			.join(",");
		let routed = format!(
			// The id as text: call ids pass 2^53, past JavaScript's exact
			// integers.
			"[[{path_json}],{{\"id\":\"{call}\",\"body\":{},\"args\":{},\"world\":\"{world_name}\"}}]",
			json_string(&body),
			json_string(args),
		);
		self.drive.borrow_mut().frame_calls.push(call);
		let route = ROUTE.replace("__TOKEN__", &TOKEN).replace("__ARGS__", ARGS);
		self.run(&route, Some(&routed), WebWorld::Isolated, move |outcome| {
			if let (Some(this), Err(why)) = (this.upgrade(), outcome) {
				let pending = {
					let mut drive = this.drive.borrow_mut();
					let at = drive.frame_calls.iter().position(|c| *c == call);
					at.map(|at| drive.frame_calls.swap_remove(at))
				};
				if pending.is_some() {
					this.answer(call, Err(why));
				}
			}
		});
		None
	}

	/// A message a world's wrappers posted through its private handler.
	fn wrapped(&self, text: &str, world: WebWorld) {
		let Some(kind) = text.chars().next() else {
			tracing::debug!("empty web script message");
			return;
		};
		tracing::trace!(bytes = text.len(), %kind, "web script message");
		let rest = &text[kind.len_utf8()..];
		if kind == 'a' {
			if world != WebWorld::Isolated {
				return;
			}
			let Some((id, result)) = rest.split_once('\n') else {
				tracing::debug!(bytes = text.len(), "malformed web script message");
				return;
			};
			let Ok(call) = id.parse::<u64>() else {
				tracing::debug!(bytes = text.len(), "malformed web script message");
				return;
			};
			let pending = {
				let mut drive = self.drive.borrow_mut();
				let at = drive.frame_calls.iter().position(|c| *c == call);
				at.map(|at| drive.frame_calls.swap_remove(at))
			};
			if pending.is_some() {
				self.answer(call, tagged(result));
			}
			return;
		}
		let mut parts = rest.splitn(3, '\n');
		let (Some(head), Some(url), Some(body)) = (parts.next(), parts.next(), parts.next()) else {
			tracing::debug!(bytes = text.len(), "malformed web script message");
			return;
		};
		let main = head.starts_with('1');
		let path = head.get(1..).unwrap_or_default();
		let (url, body) = (url.to_owned(), body.to_owned());
		match kind {
			'm' => self.page(WebPageEvent::Message { body, world, main, url }),
			'f' => {
				let path = if path == "-" {
					None
				} else if path.is_empty() {
					Some(Vec::new())
				} else {
					path
						.split('.')
						.map(|i| i.parse().ok())
						.collect::<Option<Vec<u32>>>()
				};
				self.drive.borrow_mut().frames.insert(body.clone(), path);
				self.page(WebPageEvent::Frame { name: body, main, url });
			},
			_ => {},
		}
	}

	/// A message posted to a handler directly, past the wrappers (from a
	/// document that predates the driver, or a page reaching around them):
	/// its frame is unknown, its world taken to be the page's.
	fn bare(&self, body: String, frame: bool) {
		let url = self.address();
		if frame {
			self
				.drive
				.borrow_mut()
				.frames
				.entry(body.clone())
				.or_insert(None);
			self.page(WebPageEvent::Frame { name: body, main: false, url });
		} else {
			self.page(WebPageEvent::Message { body, world: WebWorld::Page, main: true, url });
		}
	}

	/// The text of a script message's value, when it is a string.
	///
	/// # Safety
	/// `argument` is the live argument of `script-message-received`.
	unsafe fn message_text(&self, argument: *mut c_void) -> Option<String> {
		let value = self.engine.message_value(argument);
		// SAFETY: per the caller, a live `JSCValue`; the text is ours.
		unsafe {
			if value.is_null() || (self.api.jsc_value_is_string)(value) == 0 {
				return None;
			}
			glib::take_text(self.glib, (self.api.jsc_value_to_string)(value))
		}
	}

	/// [`WebCall::Edit`]. On backends that bridge clipboard writes directly,
	/// copy and cut just run the editing command; otherwise they keep what the
	/// page's `copy`/`cut` event put on the clipboard and put it on the system
	/// clipboard. Paste puts the system clipboard on the engine's, then pastes.
	fn edit(self: &Rc<Self>, call: u64, edit: WebEdit) -> Option<Result<WebAnswer, String>> {
		let command = match edit {
			WebEdit::Copy => "Copy",
			WebEdit::Cut => "Cut",
			WebEdit::Paste => "Paste",
			WebEdit::SelectAll => "SelectAll",
			WebEdit::Undo => "Undo",
			WebEdit::Redo => "Redo",
		};
		match edit {
			WebEdit::Copy | WebEdit::Cut => {
				let this = Rc::downgrade(self);
				if self.engine.bridges_clipboard_writes() {
					self.command(command);
					// The caller can read the clipboard as soon as we answer. Wait
					// for the page, not the timeout in `after_round_trip`.
					self.run("", None, WebWorld::Isolated, move |result| {
						if let Some(this) = this.upgrade() {
							this.answer(call, result.map(|_| WebAnswer::Done));
						}
					});
					return None;
				}
				let kind = if edit == WebEdit::Copy { "copy" } else { "cut" };
				let keep = KEEP_COPY.replace("__KIND__", kind);
				self.run(&keep, None, WebWorld::Isolated, move |_| {
					let Some(this) = this.upgrade() else {
						return;
					};
					this.command(command);
					this.read_copy(call);
				});
				None
			},
			WebEdit::Paste => {
				let clip = self.clipboard.read();
				if let Some(text) = &clip.text {
					self.engine.stage_paste(text, clip.html.as_deref());
				}
				self.command(command);
				self.after_round_trip(call);
				None
			},
			WebEdit::Undo | WebEdit::Redo if matches!(self.engine, Engine::Wpe(_)) => {
				Some(Err(String::from("edit: WPE WebKit keeps no undo history (WebKitGTK does)")))
			},
			WebEdit::SelectAll | WebEdit::Undo | WebEdit::Redo => {
				self.command(command);
				self.after_round_trip(call);
				None
			},
		}
	}

	/// Runs editing command `command`.
	fn command(&self, command: &str) {
		let command = glib::c_string(command);
		// SAFETY: a live view and a NUL-terminated command.
		unsafe { (self.api.webkit_web_view_execute_editing_command)(self.view, command.as_ptr()) };
	}

	/// Answers `call` once the page handled what was sent before.
	fn after_round_trip(self: &Rc<Self>, call: u64) {
		let this = Rc::downgrade(self);
		self.run_patiently("", WebWorld::Isolated, 500, move || {
			if let Some(this) = this.upgrade() {
				this.answer(call, Ok(WebAnswer::Done));
			}
		});
	}

	/// Puts what the copy kept on the system clipboard, then answers.
	fn read_copy(self: &Rc<Self>, call: u64) {
		let this = Rc::downgrade(self);
		let text = "return window.__stencilCopy ? window.__stencilCopy[0] : null;";
		self.run(text, None, WebWorld::Isolated, move |text| {
			let Some(this) = this.upgrade() else {
				return;
			};
			let Ok(Some(text)) = text else {
				// Nothing was copied (no selection): the clipboard stays.
				this.answer(call, Ok(WebAnswer::Done));
				return;
			};
			let html = "return window.__stencilCopy ? window.__stencilCopy[1] : null;";
			let again = Rc::downgrade(&this);
			this.run(html, None, WebWorld::Isolated, move |html| {
				let Some(this) = again.upgrade() else {
					return;
				};
				let html = html.ok().flatten().filter(|h| !h.is_empty());
				tracing::debug!(
					bytes = text.len(),
					html_bytes = html.as_ref().map_or_default(String::len),
					"web copy placed on the clipboard"
				);
				let data = ClipboardData { text: Some(text), html, ..ClipboardData::default() };
				this.clipboard.write(&data);
				this.answer(call, Ok(WebAnswer::Done));
			});
		});
	}

	/// Replaces the app's scripts.
	fn set_scripts(&self, scripts: &[WebScript]) {
		tracing::debug!(count = scripts.len(), "web scripts replaced");
		let made: Vec<_> = scripts
			.iter()
			.map(|s| self.user_script(&s.source, s.world, s.all_frames, s.at_end))
			.collect();
		let old = std::mem::replace(&mut self.drive.borrow_mut().scripts, made.clone());
		// SAFETY: a live manager; the old scripts are references of ours.
		unsafe {
			for script in old {
				(self.api.webkit_user_content_manager_remove_script)(self.manager, script);
				(self.api.webkit_user_script_unref)(script);
			}
			for script in made {
				(self.api.webkit_user_content_manager_add_script)(self.manager, script);
			}
		}
	}

	/// Every cookie of the page's store, handed to `then` (as `SoupCookie`s
	/// alive during the call).
	fn cookies(
		self: &Rc<Self>,
		then: impl FnOnce(&Rc<Self>, Result<Vec<*mut c_void>, String>) + 'static,
	) {
		let manager = self.engine.cookie_manager(self.view);
		let this = Rc::downgrade(self);
		let (callback, data) = glib::ready(move |manager, result| {
			let Some(this) = this.upgrade() else {
				return;
			};
			let mut error: *mut GError = std::ptr::null_mut();
			// SAFETY: the call's manager and result; the list and its cookies
			// are ours, freed after `then`.
			unsafe {
				let list = (this.api.webkit_cookie_manager_get_all_cookies_finish)(
					manager,
					result,
					&raw mut error,
				);
				if list.is_null() && !error.is_null() {
					then(&this, Err(format!("cookies: {}", glib::take_error(this.glib, error, ""))));
					return;
				}
				let mut cookies = Vec::new();
				let mut link: *mut GList = list;
				while !link.is_null() {
					cookies.push((*link).data);
					link = (*link).next;
				}
				then(&this, Ok(cookies.clone()));
				for cookie in cookies {
					(this.api.soup_cookie_free)(cookie);
				}
				(this.glib.api.g_list_free)(list);
			}
		});
		// SAFETY: a live manager; WebKit calls `callback` once.
		unsafe {
			(self.api.webkit_cookie_manager_get_all_cookies)(
				manager,
				std::ptr::null_mut(),
				callback,
				data,
			);
		}
	}

	/// `SoupCookie` `cookie` as a [`WebCookie`].
	fn cookie(&self, cookie: *mut c_void) -> WebCookie {
		let api = self.api;
		// SAFETY: a live cookie; its strings and date are borrowed.
		unsafe {
			let text = |s: *const c_char| glib::text(s).unwrap_or_default();
			let expires = (api.soup_cookie_get_expires)(cookie);
			let expires =
				(!expires.is_null()).then(|| (self.glib.api.g_date_time_to_unix)(expires) as f64);
			let same_site = match (api.soup_cookie_get_same_site_policy)(cookie) {
				0 => "None",
				1 => "Lax",
				_ => "Strict",
			};
			WebCookie {
				name: text((api.soup_cookie_get_name)(cookie)),
				value: text((api.soup_cookie_get_value)(cookie)),
				domain: text((api.soup_cookie_get_domain)(cookie)),
				path: text((api.soup_cookie_get_path)(cookie)),
				expires,
				http_only: (api.soup_cookie_get_http_only)(cookie) != 0,
				secure: (api.soup_cookie_get_secure)(cookie) != 0,
				same_site: Some(String::from(same_site)),
			}
		}
	}

	/// [`WebCall::SetCookie`].
	fn set_cookie(
		self: &Rc<Self>,
		call: u64,
		cookie: &WebCookie,
	) -> Option<Result<WebAnswer, String>> {
		if cookie.name.is_empty() || cookie.domain.is_empty() {
			return Some(Err(format!(
				"the cookie {:?} of {:?} is not valid",
				cookie.name, cookie.domain
			)));
		}
		let api = self.api;
		let g = &self.glib.api;
		let text = glib::c_string;
		let (name, value, domain) = (text(&cookie.name), text(&cookie.value), text(&cookie.domain));
		let path = text(if cookie.path.is_empty() {
			"/"
		} else {
			&cookie.path
		});
		let policy = match cookie
			.same_site
			.as_deref()
			.map(str::to_ascii_lowercase)
			.as_deref()
		{
			Some("strict") => Some(2),
			Some("lax") => Some(1),
			Some("none") => Some(0),
			_ => None,
		};
		let this = Rc::downgrade(self);
		let (callback, data) = glib::ready(move |manager, result| {
			let Some(this) = this.upgrade() else {
				return;
			};
			let mut error: *mut GError = std::ptr::null_mut();
			// SAFETY: the call's manager and result.
			let added = unsafe {
				(this.api.webkit_cookie_manager_add_cookie_finish)(manager, result, &raw mut error)
			};
			let result = if added != 0 {
				Ok(WebAnswer::Done)
			} else {
				// SAFETY: an error of ours (or null).
				Err(format!("set cookie: {}", unsafe { glib::take_error(this.glib, error, "refused") }))
			};
			this.answer(call, result);
		});
		// SAFETY: a fresh cookie of valid strings, copied by WebKit during the
		// call, then freed; a live manager.
		unsafe {
			let soup = (api.soup_cookie_new)(
				name.as_ptr(),
				value.as_ptr(),
				domain.as_ptr(),
				path.as_ptr(),
				-1,
			);
			if soup.is_null() {
				return Some(Err(format!(
					"the cookie {:?} of {:?} is not valid",
					cookie.name, cookie.domain
				)));
			}
			if let Some(expires) = cookie.expires {
				let date = (g.g_date_time_new_from_unix_utc)(expires as i64);
				if !date.is_null() {
					(api.soup_cookie_set_expires)(soup, date);
					(g.g_date_time_unref)(date);
				}
			}
			(api.soup_cookie_set_http_only)(soup, c_int::from(cookie.http_only));
			(api.soup_cookie_set_secure)(soup, c_int::from(cookie.secure));
			if let Some(policy) = policy {
				(api.soup_cookie_set_same_site_policy)(soup, policy);
			}
			let manager = self.engine.cookie_manager(self.view);
			(api.webkit_cookie_manager_add_cookie)(
				manager,
				soup,
				std::ptr::null_mut(),
				callback,
				data,
			);
			(api.soup_cookie_free)(soup);
		}
		None
	}

	/// [`WebCall::DeleteCookie`]: the stored cookie of that name, domain and
	/// path, if any.
	fn delete_cookie(self: &Rc<Self>, call: u64, name: String, domain: String, path: String) {
		self.cookies(move |this, result| {
			let cookies = match result {
				Ok(cookies) => cookies,
				Err(why) => {
					this.answer(call, Err(why));
					return;
				},
			};
			let found = cookies.into_iter().find(|&c| {
				let c = this.cookie(c);
				c.name == name && c.domain == domain && c.path == path
			});
			let Some(found) = found else {
				this.answer(call, Ok(WebAnswer::Done));
				return;
			};
			let report = this.glib;
			let api = this.api;
			let weak = Rc::downgrade(this);
			let answer = move |result| {
				if let Some(this) = weak.upgrade() {
					this.answer(call, result);
				}
			};
			let (callback, data) = glib::ready(move |manager, result| {
				let mut error: *mut GError = std::ptr::null_mut();
				// SAFETY: the call's manager and result.
				let deleted = unsafe {
					(api.webkit_cookie_manager_delete_cookie_finish)(manager, result, &raw mut error)
				};
				let result = if deleted != 0 || error.is_null() {
					Ok(WebAnswer::Done)
				} else {
					// SAFETY: an error of ours.
					Err(format!("delete cookie: {}", unsafe {
						glib::take_error(report, error, "refused")
					}))
				};
				answer(result);
			});
			let manager = this.engine.cookie_manager(this.view);
			// SAFETY: a live manager and cookie (copied during the call).
			unsafe {
				(api.webkit_cookie_manager_delete_cookie)(
					manager,
					found,
					std::ptr::null_mut(),
					callback,
					data,
				);
			}
		});
	}

	/// [`WebCall::Allow`]: in force (answered) once its content filter
	/// compiled; `None` lifts the limits at once.
	fn allow(
		self: &Rc<Self>,
		call: u64,
		hosts: Option<Vec<String>>,
	) -> Option<Result<WebAnswer, String>> {
		tracing::debug!(hosts = hosts.as_ref().map(Vec::len), "web navigation limits set");
		let generation = {
			let mut drive = self.drive.borrow_mut();
			drive.allow_calls += 1;
			drive.allow_calls
		};
		let Some(hosts) = hosts else {
			let mut drive = self.drive.borrow_mut();
			drive.allow = None;
			if let Some(old) = drive.filter.take() {
				// SAFETY: a filter this driver added, released once.
				unsafe {
					(self.api.webkit_user_content_manager_remove_filter)(self.manager, old);
					(self.api.webkit_user_content_filter_unref)(old);
				}
			}
			return Some(Ok(WebAnswer::Done));
		};
		let (hosts, dir) = match AllowedHosts::new(hosts).and_then(|hosts| {
			web_scratch()
				.map(|dir| (hosts, dir))
				.map_err(|e| format!("allow: {e}"))
		}) {
			Ok(prepared) => prepared,
			Err(e) => return Some(Err(e)),
		};
		let rules = hosts.rules();
		let id = glib::c_string(&format!("allow-{:016x}", fnv(&rules)));
		let path = glib::c_string(&dir.path().to_string_lossy());
		let this = Rc::downgrade(self);
		let (api, glib) = (self.api, self.glib);
		let (callback, data) = glib::ready(move |store, result| {
			let mut error: *mut GError = std::ptr::null_mut();
			// SAFETY: the call's store and result; the filter owns its mapped
			// data.
			let filter = unsafe {
				(api.webkit_user_content_filter_store_save_finish)(store, result, &raw mut error)
			};
			// SAFETY: the store `allow` made, released once its call is done.
			unsafe { glib.unref(store) };
			drop(dir);
			let this = this.upgrade();
			let current = this
				.as_ref()
				.filter(|this| this.drive.borrow().allow_calls == generation);
			let answer = if let Some(this) = current
				&& !filter.is_null()
			{
				let mut drive = this.drive.borrow_mut();
				drive.allow = Some(hosts);
				// SAFETY: a live manager; the filters are references of ours.
				unsafe {
					if let Some(old) = drive.filter.replace(filter) {
						(api.webkit_user_content_manager_remove_filter)(this.manager, old);
						(api.webkit_user_content_filter_unref)(old);
					}
					(api.webkit_user_content_manager_add_filter)(this.manager, filter);
				}
				Ok(WebAnswer::Done)
			} else if filter.is_null() {
				// SAFETY: an error of ours (or null).
				Err(format!("allow: {}", unsafe {
					glib::take_error(glib, error, "the rules did not compile")
				}))
			} else {
				// SAFETY: the compiled filter has not been installed.
				unsafe { (api.webkit_user_content_filter_unref)(filter) };
				Err(String::from("allow: superseded by a newer call"))
			};
			if let Some(this) = this {
				this.answer(call, answer);
			}
		});
		// SAFETY: a fresh store at a directory of ours, and the rules as
		// bytes (copied by GLib); WebKit calls `callback` once.
		unsafe {
			let store = (self.api.webkit_user_content_filter_store_new)(path.as_ptr());
			let bytes = (self.glib.api.g_bytes_new)(rules.as_ptr().cast(), rules.len());
			(self.api.webkit_user_content_filter_store_save)(
				store,
				id.as_ptr(),
				bytes,
				std::ptr::null_mut(),
				callback,
				data,
			);
			(self.glib.api.g_bytes_unref)(bytes);
		}
		None
	}

	// ------------------------------------------------------------ dialogs

	/// Answers held dialog `dialog` (a reference of ours): accepted (a
	/// prompt with `text`, else its default) or dismissed.
	fn answer_dialog(&self, dialog: *mut c_void, accept: bool, text: Option<String>) {
		let api = self.api;
		// SAFETY: a live dialog of ours, closed and released once.
		unsafe {
			match (api.webkit_script_dialog_get_dialog_type)(dialog) {
				1 | 3 => (api.webkit_script_dialog_confirm_set_confirmed)(dialog, c_int::from(accept)),
				2 if accept => {
					let default = glib::text((api.webkit_script_dialog_prompt_get_default_text)(dialog));
					let text = glib::c_string(&text.or(default).unwrap_or_default());
					(api.webkit_script_dialog_prompt_set_text)(dialog, text.as_ptr());
				},
				_ => {},
			}
			(api.webkit_script_dialog_close)(dialog);
			(api.webkit_script_dialog_unref)(dialog);
		}
	}

	/// Answers held dialog `dialog` as the engine does: an alert dismissed,
	/// a confirm or prompt refused, a page left.
	fn default_dialog(&self, dialog: *mut c_void) {
		// SAFETY: a live dialog.
		let kind = unsafe { (self.api.webkit_script_dialog_get_dialog_type)(dialog) };
		self.answer_dialog(dialog, kind == 0 || kind == 3, None);
	}

	/// Answers held chooser `request` (a reference of ours) with `paths`, or
	/// cancels it.
	fn answer_chooser(&self, request: *mut c_void, paths: Option<Vec<PathBuf>>) {
		// SAFETY: a live request of ours, answered and released once; the
		// list is NUL-terminated and outlives the call.
		unsafe {
			match paths {
				Some(paths) => {
					let paths: Vec<CString> = paths
						.iter()
						.map(|p| glib::c_string(&p.to_string_lossy()))
						.collect();
					let mut list: Vec<*const c_char> = paths.iter().map(|p| p.as_ptr()).collect();
					list.push(std::ptr::null());
					(self.api.webkit_file_chooser_request_select_files)(request, list.as_ptr());
				},
				None => (self.api.webkit_file_chooser_request_cancel)(request),
			}
			self.glib.unref(request);
		}
	}

	// ------------------------------------------------------------ closing

	/// Answers what it holds as the engine would, disconnects and removes
	/// what it added.
	fn close(&self) {
		tracing::debug!("web view driver closed");
		let (dialog, chooser, loads, frame_calls, filter, own, scripts) = {
			let mut drive = self.drive.borrow_mut();
			(
				drive.dialog.take(),
				drive.chooser.take(),
				std::mem::take(&mut drive.loads),
				std::mem::take(&mut drive.frame_calls),
				drive.filter.take(),
				std::mem::take(&mut drive.own_scripts),
				std::mem::take(&mut drive.scripts),
			)
		};
		if let Some(dialog) = dialog {
			self.default_dialog(dialog);
		}
		if let Some(chooser) = chooser {
			self.answer_chooser(chooser, None);
		}
		for call in frame_calls {
			self.answer(call, Err(String::from("eval: the page is gone")));
		}
		let data = self.data();
		let world = CString::new(SCRIPT_WORLD).unwrap_or_default();
		// SAFETY: the objects this driver connected to are alive (the view
		// closes after it; the manager is the view's, the source its
		// store's, which the view holds); what it added is removed and its
		// references released.
		unsafe {
			self.glib.disconnect_data(self.view, data);
			self
				.glib
				.disconnect_data((self.api.webkit_web_view_get_find_controller)(self.view), data);
			self.glib.disconnect_data(self.manager, data);
			if !self.source.is_null() {
				self.glib.disconnect_data(self.source, data);
			}
			for load in loads {
				self.glib.disconnect_data(load.engine, data);
				self.glib.unref(load.engine);
			}
			for script in own.into_iter().chain(scripts) {
				(self.api.webkit_user_content_manager_remove_script)(self.manager, script);
				(self.api.webkit_user_script_unref)(script);
			}
			if let Some(filter) = filter {
				(self.api.webkit_user_content_manager_remove_filter)(self.manager, filter);
				(self.api.webkit_user_content_filter_unref)(filter);
			}
		}
		for (name, in_world) in [
			(MESSAGE, false),
			(FRAME, false),
			(PAGE_HOST, false),
			(MESSAGE, true),
			(FRAME, true),
			(ISOLATED_HOST, true),
		] {
			let name = CString::new(name).unwrap_or_default();
			self
				.engine
				.unregister_handler(self.manager, &name, in_world.then_some(world.as_c_str()));
		}
	}
}

/// `WebKitFindController::found-text`.
unsafe extern "C" fn found(_: *mut c_void, count: c_uint, data: *mut c_void) {
	// SAFETY: connected with the driver's data while it lives.
	unsafe { inner(data) }.found(count);
}

/// `WebKitFindController::failed-to-find-text`.
unsafe extern "C" fn not_found(_: *mut c_void, data: *mut c_void) {
	// SAFETY: connected with the driver's data while it lives.
	unsafe { inner(data) }.found(0);
}

/// The driver a handler's data is.
///
/// # Safety
/// `data` is a driver's [`Inner::data`], connected while it lives.
unsafe fn inner<'a>(data: *mut c_void) -> &'a Inner {
	// SAFETY: per the caller.
	unsafe { &*data.cast::<Inner>() }
}

/// `script-message-received::stencilHost`: the isolated world's wrappers.
unsafe extern "C" fn on_isolated_message(
	_manager: *mut c_void,
	value: *mut c_void,
	data: *mut c_void,
) {
	// SAFETY: GObject passes the driver connected and the live value.
	unsafe {
		let inner = inner(data);
		if let Some(text) = inner.message_text(value) {
			inner.wrapped(&text, WebWorld::Isolated);
		}
	}
}

/// `script-message-received::stencilPage`: the page world's wrappers.
unsafe extern "C" fn on_page_message(_manager: *mut c_void, value: *mut c_void, data: *mut c_void) {
	// SAFETY: as above.
	unsafe {
		let inner = inner(data);
		if let Some(text) = inner.message_text(value) {
			inner.wrapped(&text, WebWorld::Page);
		}
	}
}

/// `script-message-received::stencil` past the wrappers.
unsafe extern "C" fn on_bare_message(_manager: *mut c_void, value: *mut c_void, data: *mut c_void) {
	// SAFETY: as above.
	unsafe {
		let inner = inner(data);
		if let Some(text) = inner.message_text(value) {
			inner.bare(text, false);
		}
	}
}

/// `script-message-received::stencilFrame` past the wrappers.
unsafe extern "C" fn on_bare_frame(_manager: *mut c_void, value: *mut c_void, data: *mut c_void) {
	// SAFETY: as above.
	unsafe {
		let inner = inner(data);
		if let Some(text) = inner.message_text(value) {
			inner.bare(text, true);
		}
	}
}

/// `script-dialog`: held and reported while dialogs are reported, else
/// answered as the engine does; never shown.
unsafe extern "C" fn on_dialog(
	_view: *mut c_void,
	dialog: *mut c_void,
	data: *mut c_void,
) -> c_int {
	// SAFETY: GObject passes the driver connected and the live dialog.
	let inner = unsafe { inner(data) };
	let api = inner.api;
	if !inner.drive.borrow().dialogs {
		// SAFETY: a reference for `default_dialog` to close and release.
		unsafe { (api.webkit_script_dialog_ref)(dialog) };
		inner.default_dialog(dialog);
		return 1;
	}
	// SAFETY: the live dialog, kept by a reference of ours until answered.
	let (kind, message, default) = unsafe {
		let kind = (api.webkit_script_dialog_get_dialog_type)(dialog);
		let message = glib::text((api.webkit_script_dialog_get_message)(dialog)).unwrap_or_default();
		let default = (kind == 2)
			.then(|| glib::text((api.webkit_script_dialog_prompt_get_default_text)(dialog)))
			.flatten();
		(api.webkit_script_dialog_ref)(dialog);
		(kind, message, default)
	};
	tracing::debug!(kind, "web dialog held");
	let earlier = inner.drive.borrow_mut().dialog.replace(dialog);
	if let Some(earlier) = earlier {
		inner.default_dialog(earlier);
	}
	let kind = match kind {
		0 => DialogKind::Alert,
		1 => DialogKind::Confirm,
		2 => DialogKind::Prompt,
		_ => DialogKind::BeforeUnload,
	};
	inner.page(WebPageEvent::Dialog { kind, message, default, url: inner.address() });
	1
}

/// `run-file-chooser`: held for [`WebCall::Files`].
unsafe extern "C" fn on_chooser(
	_view: *mut c_void,
	request: *mut c_void,
	data: *mut c_void,
) -> c_int {
	// SAFETY: GObject passes the driver connected and the live request,
	// kept by a reference of ours until answered.
	let (inner, multiple) = unsafe {
		let inner = inner(data);
		(inner.glib.api.g_object_ref)(request);
		(inner, (inner.api.webkit_file_chooser_request_get_select_multiple)(request) != 0)
	};
	tracing::debug!(multiple, "web file chooser held");
	let earlier = inner.drive.borrow_mut().chooser.replace(request);
	if let Some(earlier) = earlier {
		inner.answer_chooser(earlier, None);
	}
	// Neither engine says whether the input takes directories.
	inner.page(WebPageEvent::Chooser { multiple, directories: false });
	1
}

/// `authenticate`: the credentials for HTTP authentication (once), the
/// engine's default otherwise.
unsafe extern "C" fn on_authenticate(
	_view: *mut c_void,
	request: *mut c_void,
	data: *mut c_void,
) -> c_int {
	// SAFETY: GObject passes the driver connected and the live request.
	let inner = unsafe { inner(data) };
	let api = inner.api;
	let credentials = inner.drive.borrow().credentials.clone();
	// SAFETY: as above.
	let (retry, scheme) = unsafe {
		(
			(api.webkit_authentication_request_is_retry)(request) != 0,
			(api.webkit_authentication_request_get_scheme)(request),
		)
	};
	// HTTP Basic, Digest, NTLM and Negotiate take a user name and password;
	// server trust and client certificates do not.
	let http = matches!(scheme, 2 | 3 | 5 | 6);
	tracing::debug!(
		retry,
		scheme,
		has_credentials = credentials.is_some(),
		"web authentication requested"
	);
	match credentials {
		Some((user, password)) if http && !retry => {
			let (user, password) = (glib::c_string(&user), glib::c_string(&password));
			// SAFETY: a fresh credential, copied by the request, then freed.
			unsafe {
				let credential =
					(api.webkit_credential_new)(user.as_ptr(), password.as_ptr(), FOR_SESSION);
				(api.webkit_authentication_request_authenticate)(request, credential);
				(api.webkit_credential_free)(credential);
			}
			1
		},
		_ => 0,
	}
}

/// `load-failed-with-tls-errors`: while insecure, the certificate is
/// accepted for its host and the address loaded again.
unsafe extern "C" fn on_tls_error(
	view: *mut c_void,
	uri: *const c_char,
	certificate: *mut c_void,
	_errors: c_uint,
	data: *mut c_void,
) -> c_int {
	// SAFETY: GObject passes the driver connected, the failing address and
	// the certificate.
	let (inner, uri) = unsafe { (inner(data), glib::text(uri).unwrap_or_default()) };
	if !inner.drive.borrow().insecure {
		return 0;
	}
	let Some(host) = host_of(&uri) else {
		return 0;
	};
	tracing::debug!(%host, "accepting an invalid certificate");
	let host = glib::c_string(&host);
	inner.engine.allow_certificate(view, certificate, &host);
	// This load ends without its document (no `load` event to report)…
	inner.drive.borrow_mut().load_failed = true;
	// …and is made again once WebKit is done failing it.
	let api = inner.api;
	let uri = glib::c_string(&uri);
	// SAFETY: the view outlives the driver, whose handlers are this one's;
	// a reference keeps it for the timer.
	unsafe { (inner.glib.api.g_object_ref)(view) };
	let glib = inner.glib;
	glib.after(0, move || {
		// SAFETY: the view the reference above keeps alive; WebKit copies
		// the address.
		unsafe {
			(api.webkit_web_view_load_uri)(view, uri.as_ptr());
			glib.unref(view);
		}
	});
	1
}

/// `decide-policy`: navigations to hosts [`WebCall::Allow`] leaves out are
/// blocked; navigation responses are reported and shown or saved.
unsafe extern "C" fn on_decide_policy(
	_view: *mut c_void,
	decision: *mut c_void,
	kind: c_uint,
	data: *mut c_void,
) -> c_int {
	// SAFETY: GObject passes the driver connected and a decision of `kind`.
	let inner = unsafe { inner(data) };
	match kind {
		// SAFETY: as above.
		NAVIGATION_ACTION => unsafe { inner.decide_action(decision) },
		// SAFETY: as above.
		RESPONSE => unsafe { inner.decide_response(decision) },
		_ => 0,
	}
}

impl Inner {
	/// A navigation action: blocked (reported) when its host is not allowed.
	///
	/// # Safety
	/// `decision` is a live navigation policy decision.
	unsafe fn decide_action(&self, decision: *mut c_void) -> c_int {
		let api = self.api;
		// SAFETY: per the caller.
		let uri = unsafe {
			let action = (api.webkit_navigation_policy_decision_get_navigation_action)(decision);
			let request = if action.is_null() {
				std::ptr::null_mut()
			} else {
				(api.webkit_navigation_action_get_request)(action)
			};
			if request.is_null() {
				None
			} else {
				glib::text((api.webkit_uri_request_get_uri)(request))
			}
		};
		let blocked = self
			.drive
			.borrow()
			.allow
			.as_ref()
			.is_some_and(|allow| !allow.permits(uri.as_deref().unwrap_or_default()));
		if !blocked {
			return 0;
		}
		// SAFETY: per the caller.
		unsafe { (api.webkit_policy_decision_ignore)(decision) };
		let uri = uri.unwrap_or_default();
		tracing::debug!(host = ?host_of(&uri), "web navigation blocked");
		self.page(WebPageEvent::Blocked(uri));
		1
	}

	/// A navigation response: reported, then saved when it is an attachment
	/// or [`webkit::saves`] says so, else shown.
	///
	/// # Safety
	/// `decision` is a live response policy decision.
	unsafe fn decide_response(&self, decision: *mut c_void) -> c_int {
		/// Collects one header.
		unsafe extern "C" fn each(name: *const c_char, value: *const c_char, data: *mut c_void) {
			// SAFETY: soup passes the header's strings and our vector.
			unsafe {
				let headers = &mut *data.cast::<Vec<(String, String)>>();
				headers
					.push((glib::text(name).unwrap_or_default(), glib::text(value).unwrap_or_default()));
			}
		}
		let api = self.api;
		// SAFETY: per the caller; the response and its headers are borrowed.
		let (url, status, mime, headers, main, shows) = unsafe {
			let response = (api.webkit_response_policy_decision_get_response)(decision);
			let mut headers: Vec<(String, String)> = Vec::new();
			let fields = (api.webkit_uri_response_get_http_headers)(response);
			if !fields.is_null() {
				(api.soup_message_headers_foreach)(fields, each, (&raw mut headers).cast());
			}
			(
				glib::text((api.webkit_uri_response_get_uri)(response)).unwrap_or_default(),
				u16::try_from((api.webkit_uri_response_get_status_code)(response)).unwrap_or(0),
				glib::text((api.webkit_uri_response_get_mime_type)(response)).unwrap_or_default(),
				headers,
				(api.webkit_response_policy_decision_is_main_frame_main_resource)(decision) != 0,
				(api.webkit_response_policy_decision_is_mime_type_supported)(decision) != 0,
			)
		};
		let attachment = headers.iter().any(|(k, v)| {
			k.eq_ignore_ascii_case("content-disposition")
				&& v
					.trim_start()
					.to_ascii_lowercase()
					.starts_with("attachment")
		});
		let save = attachment || webkit::saves(shows, status);
		self.page(WebPageEvent::Response { url, status, mime, headers, main });
		// SAFETY: per the caller.
		unsafe {
			if save {
				(api.webkit_policy_decision_download)(decision);
			} else {
				(api.webkit_policy_decision_use)(decision);
			}
		}
		1
	}
}

/// `load-changed`: a committed main-frame navigation (its document's
/// frames are new) and a finished load are reported.
unsafe extern "C" fn on_load_changed(view: *mut c_void, event: c_uint, data: *mut c_void) {
	// SAFETY: GObject passes the driver connected.
	let inner = unsafe { inner(data) };
	// SAFETY: a live view.
	let url = unsafe { glib::text((inner.api.webkit_web_view_get_uri)(view)) }.unwrap_or_default();
	match event {
		LOAD_STARTED => {
			let mut drive = inner.drive.borrow_mut();
			drive.load_failed = false;
			drive.error_shown = drive.error_page.take().is_some_and(|failed| failed == url);
		},
		LOAD_COMMITTED if inner.drive.borrow().error_shown => {},
		LOAD_FINISHED if std::mem::take(&mut inner.drive.borrow_mut().error_shown) => {},
		LOAD_COMMITTED => {
			tracing::debug!(host = ?host_of(&url), "web page committed");
			let calls = {
				let mut drive = inner.drive.borrow_mut();
				drive.frames.clear();
				std::mem::take(&mut drive.frame_calls)
			};
			for call in calls {
				inner.answer(call, Err(String::from("eval: the frame's document went away")));
			}
			inner.page(WebPageEvent::Committed(url));
		},
		LOAD_FINISHED if !std::mem::take(&mut inner.drive.borrow_mut().load_failed) => {
			tracing::debug!(host = ?host_of(&url), "web page loaded");
			inner.page(WebPageEvent::Loaded(url));
		},
		_ => {},
	}
}

/// `load-failed`: the finished load that follows is no `load` event, and
/// the error page the engine then loads (unless the load was canceled or
/// turned into a download or dropped by a policy) is no page of the site's.
unsafe extern "C" fn on_load_failed(
	_view: *mut c_void,
	_event: c_uint,
	uri: *const c_char,
	error: *mut GError,
	data: *mut c_void,
) -> c_int {
	// SAFETY: GObject passes the driver connected, the failing address and
	// the (borrowed) error.
	let (inner, uri, quiet, media) = unsafe {
		let inner = inner(data);
		let api = inner.api;
		let quiet = !error.is_null()
			&& (((*error).domain == (api.webkit_network_error_quark)() && (*error).code == CANCELLED)
				|| ((*error).domain == (api.webkit_policy_error_quark)()
					&& (*error).code == INTERRUPTED_BY_POLICY));
		let media = inner.glib.media_handover(error);
		(inner, glib::text(uri), quiet, media)
	};
	// A media file's document load hands over to the media document.
	if media {
		return 0;
	}
	let mut drive = inner.drive.borrow_mut();
	drive.load_failed = true;
	drive.error_page = if quiet { None } else { uri };
	0
}

/// `download-started` (of the store's session or context): this page's
/// downloads are saved into [`WebCall::Downloads`]' directory and reported
/// while it is set, else left to the store's default
/// ([`webkit::save_downloads`]).
unsafe extern "C" fn on_download(_source: *mut c_void, download: *mut c_void, data: *mut c_void) {
	// SAFETY: GObject passes the driver connected and the live download.
	let inner = unsafe { inner(data) };
	let api = inner.api;
	// SAFETY: as above.
	if unsafe { (api.webkit_download_get_web_view)(download) } != inner.view {
		return;
	}
	let mut drive = inner.drive.borrow_mut();
	if drive.downloads.is_none() {
		return;
	}
	drive.last_load += 1;
	// SAFETY: a live download; its request is borrowed; the reference
	// taken is released once it ends (or the driver closes).
	let url = unsafe {
		(inner.glib.api.g_object_ref)(download);
		let request = (api.webkit_download_get_request)(download);
		if request.is_null() {
			String::new()
		} else {
			glib::text((api.webkit_uri_request_get_uri)(request)).unwrap_or_default()
		}
	};
	let id = drive.last_load;
	drive
		.loads
		.push(Download { engine: download, id, url, path: None });
	drop(drive);
	let glib = inner.glib;
	let data = inner.data();
	connect!(
		glib,
		download,
		c"decide-destination",
		on_destination as unsafe extern "C" fn(_, _, _) -> _,
		data
	);
	connect!(glib, download, c"finished", on_download_finished as unsafe extern "C" fn(_, _), data);
	connect!(glib, download, c"failed", on_download_failed as unsafe extern "C" fn(_, _, _), data);
}

/// `decide-destination`: a new file in the downloads directory (reported as
/// started).
unsafe extern "C" fn on_destination(
	download: *mut c_void,
	name: *const c_char,
	data: *mut c_void,
) -> c_int {
	// SAFETY: GObject passes the driver connected, the download and the
	// suggested name.
	let (inner, name) = unsafe { (inner(data), glib::text(name).unwrap_or_default()) };
	let event = {
		let mut drive = inner.drive.borrow_mut();
		let dir = drive.downloads.clone();
		let load = drive.loads.iter_mut().find(|l| l.engine == download);
		match (dir, load) {
			(Some(dir), Some(load))
				if std::fs::create_dir_all(&dir)
					.inspect_err(|e| {
						tracing::warn!(
							path = %dir.display(),
							error = %e,
							"cannot create the downloads directory"
						);
					})
					.is_ok() =>
			{
				let path = unique_path(&dir, &name);
				load.path = Some(path.clone());
				Some((path, load.id, load.url.clone()))
			},
			_ => None,
		}
	};
	let Some((path, id, url)) = event else {
		tracing::debug!("web download canceled: no destination");
		// SAFETY: a live download.
		unsafe { (inner.api.webkit_download_cancel)(download) };
		return 1;
	};
	let destination = glib::c_string(&path.to_string_lossy());
	// SAFETY: a live download; WebKit copies the path.
	unsafe { (inner.api.webkit_download_set_destination)(download, destination.as_ptr()) };
	tracing::debug!(id, "web download started");
	inner.page(WebPageEvent::Download { id, url, path: Some(path), state: DownloadState::Started });
	1
}

impl Inner {
	/// `download` finished or failed: reported and forgotten.
	fn download_ended(&self, download: *mut c_void, state: DownloadState) {
		let load = {
			let mut drive = self.drive.borrow_mut();
			let at = drive.loads.iter().position(|l| l.engine == download);
			at.map(|at| drive.loads.swap_remove(at))
		};
		let Some(load) = load else {
			return;
		};
		// SAFETY: the download is alive while it emits; the handlers go and
		// the reference taken in `on_download` is released.
		unsafe {
			self.glib.disconnect_data(download, self.data());
			self.glib.unref(download);
		}
		tracing::debug!(
			id = load.id,
			failed = matches!(&state, DownloadState::Failed(_)),
			"web download ended"
		);
		self.page(WebPageEvent::Download { id: load.id, url: load.url, path: load.path, state });
	}
}

/// A download's `finished`.
unsafe extern "C" fn on_download_finished(download: *mut c_void, data: *mut c_void) {
	// SAFETY: GObject passes the driver connected.
	unsafe { inner(data) }.download_ended(download, DownloadState::Finished);
}

/// A download's `failed` (its `finished` follows, finding it forgotten).
unsafe extern "C" fn on_download_failed(
	download: *mut c_void,
	error: *mut GError,
	data: *mut c_void,
) {
	// SAFETY: GObject passes the driver connected and the (borrowed) error.
	let (inner, message) = unsafe {
		let message = if error.is_null() {
			None
		} else {
			glib::text((*error).message)
		};
		(inner(data), message.unwrap_or_else(|| String::from("the download failed")))
	};
	inner.download_ended(download, DownloadState::Failed(message));
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn hosts_come_out_of_addresses() {
		assert_eq!(host_of("https://Example.com:8443/a?b#c").as_deref(), Some("example.com"));
		assert_eq!(host_of("http://user:pw@host.test/").as_deref(), Some("host.test"));
		assert_eq!(host_of("http://[::1]:8080/").as_deref(), Some("::1"));
		assert_eq!(host_of("file:///tmp/a.html"), None);
		assert_eq!(host_of("about:blank"), None);
	}
}
