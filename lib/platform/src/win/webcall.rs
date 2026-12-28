//! Driven pages ([`WebCall`]) on `WebView2`: a [`Driver`] per web view, made
//! by its first call, runs the calls and handles what the page asks of its
//! host, reporting it ([`WebPageEvent`]) and applying the settings calls
//! made, as the macOS and Linux drivers do. Calls made before the web view's
//! controller exists, or while the driver sets itself up, wait and run in
//! order once it has.
//!
//! Most of it goes through the web view's own `DevTools` protocol session
//! (`CallDevToolsProtocolMethod`, events from
//! `GetDevToolsProtocolEventReceiver`): [`WebCall::Eval`] is
//! `Runtime.evaluate` of [`eval_body`], awaiting its promise, in the main
//! frame's page world, a named frame's page world (its execution context,
//! known from `Runtime.executionContextCreated`) or the host's isolated
//! world [`SCRIPT_WORLD`] (`Page.createIsolatedWorld`: one per frame and
//! document, the world the isolated scripts run in, so its globals persist
//! for the document's life); trusted input is `Input.dispatchMouseEvent`,
//! `Input.dispatchKeyEvent` (keys carry their Windows virtual key, so
//! Enter submits and the page's editing key bindings apply) and
//! `Input.insertText`, with focus emulated so a page takes keys without
//! taking the keyboard from the app; [`WebCall::Edit`] plays the editing
//! chords Chromium binds on Windows (Ctrl+A, Z, Y, C, X, V), which reach
//! the page alone ([`Driver::new`]'s `playing`); images are
//! `Page.captureScreenshot` (in document CSS px, beyond the viewport for the
//! whole document) and PDFs `Page.printToPDF`; the appearance and the media
//! type are `Emulation.setEmulatedMedia`; file choosers are intercepted
//! (`Page.setInterceptFileChooserDialog`) and answered with
//! `DOM.setFileInputFiles`; responses are `Network.responseReceived`.
//!
//! `WebView2`'s own API does the rest: page-world scripts
//! (`AddScriptToExecuteOnDocumentCreated`; it has no isolated worlds, so
//! isolated-world scripts are `Page.addScriptToEvaluateOnNewDocument` in
//! [`SCRIPT_WORLD`]), cookies (`CookieManager`), the user agent
//! (`ICoreWebView2Settings2`), dialogs (`ScriptDialogOpening`, held open by
//! its deferral while the default dialogs are off), downloads
//! (`DownloadStarting`), allowed hosts (`NavigationStarting` and
//! `FrameNavigationStarting` cancel navigations, a `*`
//! `WebResourceRequested` filter answers other hosts' subresources 403),
//! HTTP basic authentication (`BasicAuthenticationRequested`), certificate
//! errors (`ServerCertificateErrorDetected`), commits (`ContentLoading`)
//! and loads (`NavigationCompleted`).
//!
//! Script messages: Chromium has no `webkit.messageHandlers`, so the
//! driver's own script, run first in every document in both worlds, gives
//! each world `webkit.messageHandlers.stencil` and `.stencilFrame` (defining
//! `webkit` where the page has none), posting through a `DevTools` binding
//! ([`BINDING`], `Runtime.addBinding`) whether its frame is the main one,
//! its address and the text. The binding's event names the execution
//! context the message came from, so its world and frame come from the
//! engine, not from the page.
//!
//! Frames: the protocol session reaches the frames the page's own process
//! renders. Cross-site frames that site isolation puts in processes of their
//! own belong to other sessions: their scripts' messages reach nobody, and
//! [`WebCall::Eval`] cannot run there. A main-frame-only script, or one run
//! once the document is parsed, runs wrapped in a block or function, so its
//! top-level `let`, `const` and `class` declarations stay its own.

use std::{
	cell::{Cell, RefCell},
	collections::{HashMap, VecDeque},
	path::PathBuf,
	rc::{Rc, Weak},
};

use serde_json::{Value, json};
use stencil_encoding::base64::{Engine as _, STANDARD};
use webview2_com::{
	AddScriptToExecuteOnDocumentCreatedCompletedHandler, BasicAuthenticationRequestedEventHandler,
	CallDevToolsProtocolMethodCompletedHandler, ClearServerCertificateErrorActionsCompletedHandler,
	ContentLoadingEventHandler, DevToolsProtocolEventReceivedEventHandler,
	DownloadStartingEventHandler, ExecuteScriptCompletedHandler, FindStartCompletedHandler,
	GetCookiesCompletedHandler,
	Microsoft::Web::WebView2::Win32::{
		COREWEBVIEW2_COOKIE_SAME_SITE_KIND, COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX,
		COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE, COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT,
		COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON, COREWEBVIEW2_DOWNLOAD_STATE,
		COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED, COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED,
		COREWEBVIEW2_SCRIPT_DIALOG_KIND, COREWEBVIEW2_SCRIPT_DIALOG_KIND_ALERT,
		COREWEBVIEW2_SCRIPT_DIALOG_KIND_CONFIRM, COREWEBVIEW2_SCRIPT_DIALOG_KIND_PROMPT,
		COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW,
		COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL, ICoreWebView2, ICoreWebView2_2, ICoreWebView2_4,
		ICoreWebView2_10, ICoreWebView2_14, ICoreWebView2_28, ICoreWebView2Cookie,
		ICoreWebView2CookieList, ICoreWebView2CookieManager, ICoreWebView2Deferral,
		ICoreWebView2DevToolsProtocolEventReceiver, ICoreWebView2DownloadStartingEventArgs,
		ICoreWebView2Environment15, ICoreWebView2Find, ICoreWebView2NavigationStartingEventArgs,
		ICoreWebView2ScriptDialogOpeningEventArgs, ICoreWebView2Settings, ICoreWebView2Settings2,
		ICoreWebView2WebResourceRequestedEventArgs,
	},
	NavigationCompletedEventHandler, NavigationStartingEventHandler,
	ScriptDialogOpeningEventHandler, ServerCertificateErrorDetectedEventHandler,
	StateChangedEventHandler, WebResourceRequestedEventHandler, take_pwstr,
};
use windows::{
	Win32::System::Com::IStream,
	core::{BOOL, HSTRING, Interface, PWSTR},
};

use super::{webfile::Scope, webview::report, window::Shared};
use crate::{
	DRect, DialogKind, DownloadState, ImageEncoding, Modifiers, PointerAction, PointerButton, Rect,
	WebAnswer, WebCall, WebCookie, WebEdit, WebInput, WebPageEvent, WebScript, WebViewEvent,
	WebViewId, WebWorld,
	webdrive::{
		ARGS, AllowedHosts, EXTENT, FRAME, MAX_PIXELS, MESSAGE, eval_body, host_of, tagged,
		unique_path,
	},
	webview::SCRIPT_WORLD,
};

/// The `DevTools` binding the driver's script posts messages through.
const BINDING: &str = "__stencilPost";

/// The script giving a world the `stencil` and `stencilFrame` message
/// handlers (`__MESSAGE__`, `__FRAME__`), which post through [`BINDING`]
/// (`__BINDING__`) the message's kind (`m`, `f`), whether the frame is the
/// main one (`1`, `0`), its address and the text ([`posted`]).
const HANDLERS: &str = r"(() => {
const post = (kind, body) => {
	const binding = globalThis.__BINDING__;
	if (typeof binding === 'function' && typeof body === 'string')
		binding(kind + (window === top ? '1' : '0') + '\n' + location.href + '\n' + body);
};
let kit = globalThis.webkit;
if (kit === undefined) {
	kit = {};
	Object.defineProperty(globalThis, 'webkit', { value: kit, configurable: true, writable: true });
}
if (kit === null || typeof kit !== 'object') return;
const handlers = kit.messageHandlers || (kit.messageHandlers = {});
handlers.__MESSAGE__ = { postMessage: (body) => post('m', body) };
handlers.__FRAME__ = { postMessage: (body) => post('f', body) };
})();";

/// A dialog held for [`WebCall::Dialog`].
struct Held {
	/// The event that opened it.
	args:     ICoreWebView2ScriptDialogOpeningEventArgs,
	/// What keeps it open.
	deferral: ICoreWebView2Deferral,
	/// Which dialog.
	kind:     DialogKind,
	/// A prompt's default answer.
	default:  Option<String>,
}

/// A script of the app's ([`WebCall::Scripts`]), by what its registration
/// answered.
enum Registered {
	/// `AddScriptToExecuteOnDocumentCreated`'s id (the page's world).
	Page(String),
	/// `Page.addScriptToEvaluateOnNewDocument`'s identifier (the isolated
	/// world).
	Isolated(String),
}

/// An execution context of the page (`Runtime.executionContextCreated`).
struct Context {
	/// The frame it belongs to.
	frame: String,
	/// It is the frame's page world.
	page:  bool,
}

/// What a driver keeps between calls.
#[derive(Default)]
struct State {
	/// The driver is set up: calls run at once.
	ready:         bool,
	/// Calls waiting for the driver to be set up.
	queue:         VecDeque<(u64, WebCall)>,
	/// Why the page cannot be driven, once known.
	failed:        Option<String>,
	/// The main frame's `DevTools` id.
	main_frame:    Option<String>,
	/// The page's execution contexts by their ids.
	contexts:      HashMap<i64, Context>,
	/// Frames the page named ([`WebPageEvent::Frame`]): their `DevTools` ids.
	frames:        HashMap<String, String>,
	/// The mouse buttons played input holds down (`DevTools` button bits).
	buttons:       u32,
	/// Dialogs are held for [`WebCall::Dialog`].
	dialogs:       bool,
	/// The dialog held.
	dialog:        Option<Held>,
	/// The file input whose chooser is held (its backend node id).
	chooser:       Option<i64>,
	/// Where downloads go.
	downloads:     Option<PathBuf>,
	/// The last download id given.
	last_load:     u64,
	/// The hosts navigations and loads may go to.
	allow:         Option<AllowedHosts>,
	/// The `*` resource filter is registered.
	filtering:     bool,
	/// HTTP authentication's user name and password.
	credentials:   Option<(String, String)>,
	/// Invalid TLS certificates are accepted.
	insecure:      bool,
	/// `WebView2`'s own user agent.
	default_agent: Option<String>,
	/// The appearance pages see (`None`: the system's).
	dark:          Option<bool>,
	/// The CSS media type pages see (`None`: the engine's).
	media:         Option<String>,
	/// The app's scripts in force.
	scripts:       Vec<Registered>,
	/// Bumped by every [`WebCall::Scripts`]: a registration answering for an
	/// older call is removed again.
	script_calls:  u64,
}

/// What the driver's handlers and callbacks reach.
struct Inner {
	/// The web view.
	id:        WebViewId,
	/// Its window.
	shared:    Weak<Shared>,
	/// The local file it shows, if any (its private origin).
	file:      Rc<RefCell<Option<Scope>>>,
	/// Key events played and not yet handled: the window leaves their
	/// accelerators to the page.
	playing:   Rc<Cell<u32>>,
	/// The page, once its controller exists.
	web:       RefCell<Option<ICoreWebView2>>,
	/// The `DevTools` event receivers subscribed to.
	receivers: RefCell<Vec<ICoreWebView2DevToolsProtocolEventReceiver>>,
	/// The rest.
	state:     RefCell<State>,
}

/// A driven page.
#[derive(Clone)]
pub struct Driver(Rc<Inner>);

impl Driver {
	/// Starts driving web view `id` of `shared`'s window, showing `file`'s
	/// scope; key events it plays count in `playing` until handled. Its
	/// calls wait for [`Self::attach`].
	pub fn new(
		id: WebViewId,
		shared: Weak<Shared>,
		file: Rc<RefCell<Option<Scope>>>,
		playing: Rc<Cell<u32>>,
	) -> Self {
		tracing::debug!(id = id.0, "web view driver made");
		Self(Rc::new(Inner {
			id,
			shared,
			file,
			playing,
			web: RefCell::new(None),
			receivers: RefCell::default(),
			state: RefCell::default(),
		}))
	}

	/// Drives `web`, the page's controller having arrived: subscribes to
	/// what it reports, installs the driver's script and sets up its
	/// `DevTools` session, then runs the calls that waited.
	pub fn attach(&self, web: &ICoreWebView2) {
		let inner = &self.0;
		if inner.web.borrow().is_some() {
			return;
		}
		inner.web.replace(Some(web.clone()));
		let _span = tracing::debug_span!("web_drive_start", id = inner.id.0).entered();
		if let Err(e) = inner.start(web) {
			tracing::warn!(
				id = inner.id.0,
				code = e.code().0,
				error = %e,
				"WebView2 refused the web view driver's handlers"
			);
			self.fail(&format!("the page cannot be driven: {}", e.message()));
		}
	}

	/// Runs `op`; `None` when the answer follows as [`WebViewEvent::Answer`].
	pub fn call(&self, call: u64, op: WebCall) -> Option<Result<WebAnswer, String>> {
		let inner = &self.0;
		{
			let mut state = inner.state.borrow_mut();
			if let Some(why) = &state.failed {
				return Some(Err(why.clone()));
			}
			if !state.ready {
				tracing::debug!(
					id = inner.id.0,
					call,
					kind = op_kind(&op),
					"web call waits for the page"
				);
				state.queue.push_back((call, op));
				return None;
			}
		}
		inner.run(call, op)
	}

	/// The page will not open (`why`): the calls waiting and every later one
	/// fail.
	pub fn fail(&self, why: &str) {
		let queued = {
			let mut state = self.0.state.borrow_mut();
			state.failed = Some(why.to_owned());
			std::mem::take(&mut state.queue)
		};
		tracing::debug!(
			id = self.0.id.0,
			waiting = queued.len(),
			error = why,
			"web view driver failed"
		);
		for (call, _) in queued {
			self.0.answer(call, Err(why.to_owned()));
		}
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

impl Inner {
	/// The page.
	fn web(&self) -> Option<ICoreWebView2> {
		self.web.borrow().clone()
	}

	/// Answers call `call`.
	fn answer(&self, call: u64, result: Result<WebAnswer, String>) {
		tracing::debug!(id = self.id.0, call, ok = result.is_ok(), "web call answered");
		report(&self.shared, self.id, WebViewEvent::Answer { call, result });
	}

	/// Reports `event`.
	fn page(&self, event: WebPageEvent) {
		report(&self.shared, self.id, WebViewEvent::Page(event));
	}

	/// The address the app knows for `url` (its `file:` URL for the page's
	/// private origin).
	fn shown(&self, url: String) -> String {
		match self.file.borrow().as_ref() {
			Some(scope) => scope.shown(url),
			None => url,
		}
	}

	/// `web`'s address, as the app knows it.
	fn address(&self, web: &ICoreWebView2) -> windows::core::Result<String> {
		// SAFETY: a plain read of a live web view; WebView2 allocates the text.
		let url = read_text(|text| unsafe { web.Source(text) })?;
		Ok(self.shown(url))
	}

	/// Subscribes to the `DevTools` events and the page's own, gives both
	/// worlds the message handlers and sets up the `DevTools` session; ready
	/// once the main frame is known.
	fn start(self: &Rc<Self>, web: &ICoreWebView2) -> windows::core::Result<()> {
		let events: [(&str, OnEvent); 7] = [
			("Runtime.executionContextCreated", on_context_created),
			("Runtime.executionContextDestroyed", on_context_destroyed),
			("Runtime.executionContextsCleared", on_contexts_cleared),
			("Runtime.bindingCalled", on_binding),
			("Page.frameNavigated", on_frame_navigated),
			("Page.fileChooserOpened", on_file_chooser),
			("Network.responseReceived", on_response),
		];
		for (event, on) in events {
			self.listen(web, event, on)?;
		}
		self.subscribe(web)?;
		let agent = settings2(web).and_then(|settings| {
			// SAFETY: a plain read of a live web view's settings; WebView2
			// allocates the text.
			read_text(|text| unsafe { settings.UserAgent(text) })
		});
		match agent {
			Ok(agent) => self.state.borrow_mut().default_agent = Some(agent),
			Err(e) => tracing::debug!(error = %e, "cannot read WebView2's user agent"),
		}
		let handlers = HANDLERS
			.replace("__BINDING__", BINDING)
			.replace("__MESSAGE__", MESSAGE)
			.replace("__FRAME__", FRAME);
		let registered =
			AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|result, _id| {
				if let Err(e) = result {
					tracing::warn!(error = %e, "WebView2 refused the driver's page script");
				}
				Ok(())
			}));
		let ran = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
		let source = HSTRING::from(handlers.as_str());
		// SAFETY: a live web view on its own thread; the handlers run later
		// on it.
		unsafe {
			web.AddScriptToExecuteOnDocumentCreated(&source, &registered)?;
			web.ExecuteScript(&source, &ran)?;
		}
		setup(web, "Runtime.addBinding", &json!({ "name": BINDING }));
		setup(web, "Page.enable", &json!({}));
		setup(web, "Runtime.enable", &json!({}));
		setup(web, "Network.enable", &json!({}));
		setup(web, "Emulation.setFocusEmulationEnabled", &json!({ "enabled": true }));
		setup(web, "Page.setInterceptFileChooserDialog", &json!({ "enabled": true }));
		setup(
			web,
			"Page.addScriptToEvaluateOnNewDocument",
			&json!({ "source": handlers, "worldName": SCRIPT_WORLD, "runImmediately": true }),
		);
		let this = Rc::downgrade(self);
		cdp(web, "Page.getFrameTree", &json!({}), move |tree| {
			let Some(this) = this.upgrade() else {
				return;
			};
			match tree {
				Ok(tree) => {
					this.state.borrow_mut().main_frame = tree
						.pointer("/frameTree/frame/id")
						.and_then(Value::as_str)
						.map(str::to_owned);
				},
				Err(why) => tracing::warn!(error = %why, "cannot read the page's frames"),
			}
			this.ready();
		});
		Ok(())
	}

	/// The driver is set up: runs the calls that waited, in order (calls
	/// made meanwhile queue behind them), then the later ones at once.
	fn ready(self: &Rc<Self>) {
		tracing::debug!(id = self.id.0, "web view driver ready");
		loop {
			let next = {
				let mut state = self.state.borrow_mut();
				let next = state.queue.pop_front();
				if next.is_none() {
					state.ready = true;
				}
				next
			};
			let Some((call, op)) = next else {
				break;
			};
			if let Some(result) = self.run(call, op) {
				self.answer(call, result);
			}
		}
	}

	/// Calls `on` with the parameters of every `DevTools` `event`.
	fn listen(
		self: &Rc<Self>,
		web: &ICoreWebView2,
		event: &str,
		on: fn(&Self, &Value),
	) -> windows::core::Result<()> {
		let this = Rc::downgrade(self);
		let handler = DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_, args| {
			let (Some(this), Some(args)) = (this.upgrade(), args) else {
				return Ok(());
			};
			// SAFETY: a plain read of the event's arguments; WebView2
			// allocates the text.
			let text = read_text(|text| unsafe { args.ParameterObjectAsJson(text) })?;
			match serde_json::from_str::<Value>(&text) {
				Ok(params) => on(&this, &params),
				Err(e) => tracing::debug!(error = %e, "unreadable DevTools event"),
			}
			Ok(())
		}));
		let mut token = 0_i64;
		// SAFETY: subscribing on a live web view on its own thread; closing
		// its controller drops the handler.
		let receiver = unsafe {
			let receiver = web.GetDevToolsProtocolEventReceiver(&HSTRING::from(event))?;
			receiver.add_DevToolsProtocolEventReceived(&handler, &mut token)?;
			receiver
		};
		self.receivers.borrow_mut().push(receiver);
		Ok(())
	}

	/// Subscribes to the page's dialogs, navigations, resource requests,
	/// commits, loads, downloads, authentication challenges and certificate
	/// errors (the last three where the runtime has them).
	fn subscribe(self: &Rc<Self>, web: &ICoreWebView2) -> windows::core::Result<()> {
		let mut token = 0_i64;
		let this = Rc::downgrade(self);
		let dialog = ScriptDialogOpeningEventHandler::create(Box::new(move |_, args| {
			match (this.upgrade(), args) {
				(Some(this), Some(args)) => this.dialog_opening(&args),
				_ => Ok(()),
			}
		}));
		let this = Rc::downgrade(self);
		let navigation = NavigationStartingEventHandler::create(Box::new(move |_, args| {
			match (this.upgrade(), args) {
				(Some(this), Some(args)) => this.navigation_starting(&args),
				_ => Ok(()),
			}
		}));
		let this = Rc::downgrade(self);
		let frame_navigation =
			NavigationStartingEventHandler::create(Box::new(move |_, args| {
				match (this.upgrade(), args) {
					(Some(this), Some(args)) => this.navigation_starting(&args),
					_ => Ok(()),
				}
			}));
		let this = Rc::downgrade(self);
		let resource = WebResourceRequestedEventHandler::create(Box::new(move |web, args| {
			match (this.upgrade(), web, args) {
				(Some(this), Some(web), Some(args)) => this.resource_requested(&web, &args),
				_ => Ok(()),
			}
		}));
		let this = Rc::downgrade(self);
		let committed = ContentLoadingEventHandler::create(Box::new(move |web, args| {
			let (Some(this), Some(web), Some(args)) = (this.upgrade(), web, args) else {
				return Ok(());
			};
			let mut error = BOOL::default();
			// SAFETY: a plain read of the event's arguments.
			unsafe { args.IsErrorPage(&mut error)? };
			if !error.as_bool() {
				let url = this.address(&web)?;
				this.page(WebPageEvent::Committed(url));
			}
			Ok(())
		}));
		let this = Rc::downgrade(self);
		let loaded = NavigationCompletedEventHandler::create(Box::new(move |web, args| {
			let (Some(this), Some(web), Some(args)) = (this.upgrade(), web, args) else {
				return Ok(());
			};
			let mut success = BOOL::default();
			// SAFETY: a plain read of the event's arguments.
			unsafe { args.IsSuccess(&mut success)? };
			if success.as_bool() {
				let url = this.address(&web)?;
				this.page(WebPageEvent::Loaded(url));
			}
			Ok(())
		}));
		// SAFETY: subscribing on a live web view on its own thread; closing
		// its controller drops the handlers.
		unsafe {
			web.add_ScriptDialogOpening(&dialog, &mut token)?;
			web.add_NavigationStarting(&navigation, &mut token)?;
			web.add_FrameNavigationStarting(&frame_navigation, &mut token)?;
			web.add_WebResourceRequested(&resource, &mut token)?;
			web.add_ContentLoading(&committed, &mut token)?;
			web.add_NavigationCompleted(&loaded, &mut token)?;
		}
		if let Ok(web) = web.cast::<ICoreWebView2_4>() {
			let this = Rc::downgrade(self);
			let download = DownloadStartingEventHandler::create(Box::new(move |_, args| {
				match (this.upgrade(), args) {
					(Some(this), Some(args)) => this.download_starting(&args),
					_ => Ok(()),
				}
			}));
			// SAFETY: as above.
			unsafe { web.add_DownloadStarting(&download, &mut token)? };
		} else {
			tracing::debug!("this WebView2 runtime reports no downloads");
		}
		if let Ok(web) = web.cast::<ICoreWebView2_10>() {
			let this = Rc::downgrade(self);
			let challenge =
				BasicAuthenticationRequestedEventHandler::create(Box::new(move |_, args| {
					let (Some(this), Some(args)) = (this.upgrade(), args) else {
						return Ok(());
					};
					let credentials = this.state.borrow().credentials.clone();
					if let Some((user, password)) = credentials {
						tracing::debug!("web authentication challenge answered");
						// SAFETY: answering the event's challenge on its thread.
						unsafe {
							let response = args.Response()?;
							response.SetUserName(&HSTRING::from(user.as_str()))?;
							response.SetPassword(&HSTRING::from(password.as_str()))?;
						}
					}
					Ok(())
				}));
			// SAFETY: as above.
			unsafe { web.add_BasicAuthenticationRequested(&challenge, &mut token)? };
		} else {
			tracing::debug!("this WebView2 runtime reports no authentication challenges");
		}
		if let Ok(web) = web.cast::<ICoreWebView2_14>() {
			let this = Rc::downgrade(self);
			let certificate =
				ServerCertificateErrorDetectedEventHandler::create(Box::new(move |_, args| {
					let (Some(this), Some(args)) = (this.upgrade(), args) else {
						return Ok(());
					};
					if this.state.borrow().insecure {
						tracing::debug!("an invalid web certificate accepted");
						// SAFETY: answering the event on its thread.
						unsafe {
							args.SetAction(COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW)?;
						}
					}
					Ok(())
				}));
			// SAFETY: as above.
			unsafe { web.add_ServerCertificateErrorDetected(&certificate, &mut token)? };
		} else {
			tracing::debug!("this WebView2 runtime reports no certificate errors");
		}
		Ok(())
	}

	/// A JavaScript dialog opens: held (and reported) while dialogs are
	/// reported. The event only comes while the default dialogs are off,
	/// which [`WebCall::Dialogs`] turns with it.
	fn dialog_opening(
		&self,
		args: &ICoreWebView2ScriptDialogOpeningEventArgs,
	) -> windows::core::Result<()> {
		if !self.state.borrow().dialogs {
			return Ok(());
		}
		let mut kind = COREWEBVIEW2_SCRIPT_DIALOG_KIND::default();
		// SAFETY: plain reads of the event's arguments (WebView2 allocates
		// the texts, `read_text` frees them) and its deferral, which keeps
		// the dialog open until completed.
		let (message, default, url, deferral) = unsafe {
			args.Kind(&mut kind)?;
			(
				read_text(|text| args.Message(text))?,
				read_text(|text| args.DefaultText(text))?,
				read_text(|text| args.Uri(text))?,
				args.GetDeferral()?,
			)
		};
		let kind = match kind {
			COREWEBVIEW2_SCRIPT_DIALOG_KIND_ALERT => DialogKind::Alert,
			COREWEBVIEW2_SCRIPT_DIALOG_KIND_CONFIRM => DialogKind::Confirm,
			COREWEBVIEW2_SCRIPT_DIALOG_KIND_PROMPT => DialogKind::Prompt,
			_ => DialogKind::BeforeUnload,
		};
		let default = (kind == DialogKind::Prompt).then_some(default);
		let held = Held { args: args.clone(), deferral, kind, default: default.clone() };
		let earlier = self.state.borrow_mut().dialog.replace(held);
		if let Some(earlier) = earlier
			&& let Err(e) = finish(earlier, false, None)
		{
			tracing::debug!(error = %e, "cannot dismiss an earlier web dialog");
		}
		tracing::debug!(id = self.id.0, ?kind, "web dialog held");
		self.page(WebPageEvent::Dialog { kind, message, default, url });
		Ok(())
	}

	/// Whether the active [`WebCall::Allow`] policy keeps `uri` out.
	fn blocks(&self, uri: &str) -> bool {
		self
			.state
			.borrow()
			.allow
			.as_ref()
			.is_some_and(|allow| !allow.permits(uri))
	}

	/// A navigation of the page or a frame starts: canceled and reported
	/// when [`WebCall::Allow`] keeps its host out.
	fn navigation_starting(
		&self,
		args: &ICoreWebView2NavigationStartingEventArgs,
	) -> windows::core::Result<()> {
		if self.state.borrow().allow.is_none() {
			return Ok(());
		}
		// SAFETY: a plain read of the event's arguments.
		let uri = read_text(|text| unsafe { args.Uri(text) })?;
		if !self.blocks(&uri) {
			return Ok(());
		}
		// SAFETY: canceling the navigation the event reports, on its thread.
		unsafe { args.SetCancel(true)? };
		tracing::debug!(host = ?host_of(&uri), "web navigation blocked");
		self.page(WebPageEvent::Blocked(uri));
		Ok(())
	}

	/// A request through the `*` filter ([`WebCall::Allow`]): answered 403
	/// when its host is kept out, else left to load.
	fn resource_requested(
		&self,
		web: &ICoreWebView2,
		args: &ICoreWebView2WebResourceRequestedEventArgs,
	) -> windows::core::Result<()> {
		if self.state.borrow().allow.is_none() {
			return Ok(());
		}
		// SAFETY: plain reads of the event's request.
		let uri = unsafe {
			let request = args.Request()?;
			read_text(|text| request.Uri(text))?
		};
		if !self.blocks(&uri) {
			return Ok(());
		}
		// SAFETY: builds the response on the web view's own environment and
		// hands it to the event, on the web view's thread.
		unsafe {
			let env = web.cast::<ICoreWebView2_2>()?.Environment()?;
			let response = env.CreateWebResourceResponse(
				None::<&IStream>,
				403,
				&HSTRING::from("Blocked"),
				&HSTRING::new(),
			)?;
			args.SetResponse(&response)?;
		}
		tracing::trace!(host = ?host_of(&uri), "web subresource blocked");
		Ok(())
	}

	/// A download starts: saved into [`WebCall::Downloads`]' directory under
	/// a name no file has yet, without `WebView2`'s download UI, and reported
	/// until it ends; left to `WebView2` without a directory.
	fn download_starting(
		self: &Rc<Self>,
		args: &ICoreWebView2DownloadStartingEventArgs,
	) -> windows::core::Result<()> {
		let Some(dir) = self.state.borrow().downloads.clone() else {
			return Ok(());
		};
		// SAFETY: plain reads of the event's arguments and its download;
		// WebView2 allocates the texts.
		let (operation, url, suggested) = unsafe {
			let operation = args.DownloadOperation()?;
			let url = read_text(|text| operation.Uri(text))?;
			let suggested = read_text(|text| args.ResultFilePath(text))?;
			(operation, url, suggested)
		};
		if let Err(e) = std::fs::create_dir_all(&dir) {
			tracing::debug!(error = %e, "cannot make the downloads directory");
		}
		let path = unique_path(&dir, &suggested);
		// SAFETY: answering the event on its thread.
		unsafe {
			args.SetResultFilePath(&HSTRING::from(path.as_os_str()))?;
			args.SetHandled(true)?;
		}
		let id = {
			let mut state = self.state.borrow_mut();
			state.last_load += 1;
			state.last_load
		};
		let this = Rc::downgrade(self);
		let (from, to) = (url.clone(), path.clone());
		let changed = StateChangedEventHandler::create(Box::new(move |operation, _| {
			let (Some(this), Some(operation)) = (this.upgrade(), operation) else {
				return Ok(());
			};
			let mut state = COREWEBVIEW2_DOWNLOAD_STATE::default();
			// SAFETY: a plain read of a live download.
			unsafe { operation.State(&mut state)? };
			let state = match state {
				COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED => DownloadState::Finished,
				COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED => {
					let mut reason = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default();
					// SAFETY: as above.
					unsafe { operation.InterruptReason(&mut reason)? };
					DownloadState::Failed(format!(
						"the download was interrupted (WebView2 reason {})",
						reason.0
					))
				},
				_ => return Ok(()),
			};
			tracing::debug!(id, ?state, "web download ended");
			this.page(WebPageEvent::Download { id, url: from.clone(), path: Some(to.clone()), state });
			Ok(())
		}));
		let mut token = 0_i64;
		// SAFETY: subscribing on a live download on its thread.
		unsafe { operation.add_StateChanged(&changed, &mut token)? };
		tracing::debug!(id, "web download started");
		self.page(WebPageEvent::Download {
			id,
			url,
			path: Some(path),
			state: DownloadState::Started,
		});
		Ok(())
	}

	/// Runs `op`.
	fn run(self: &Rc<Self>, call: u64, op: WebCall) -> Option<Result<WebAnswer, String>> {
		let _span = tracing::debug_span!("web_call", call, kind = op_kind(&op)).entered();
		tracing::debug!(id = self.id.0, call, kind = op_kind(&op), "web call");
		let Some(web) = self.web() else {
			return Some(Err(stencil_i18n::tr!("web_error.page_not_open").into_owned()));
		};
		let done = Some(Ok(WebAnswer::Done));
		match op {
			WebCall::Eval { function, args, world, frame } => {
				self.eval(&web, call, &function, &args, world, frame)
			},
			WebCall::Capture { rect, full, scale, format } => {
				self.capture(&web, call, rect.map(Rect::as_drect), full, scale, format)
			},
			WebCall::Pdf => {
				let this = Rc::downgrade(self);
				cdp(&web, "Page.printToPDF", &json!({ "printBackground": true }), move |answer| {
					if let Some(this) = this.upgrade() {
						let result = answer.and_then(|a| decoded(&a, "pdf")).map(WebAnswer::Pdf);
						this.answer(call, result);
					}
				});
				None
			},
			WebCall::Input(steps) => {
				self.play(&web, steps.into(), call);
				None
			},
			WebCall::Edit(edit) => {
				self.play(&web, chord(edit), call);
				None
			},
			WebCall::Cookies => self.cookies(&web, call),
			WebCall::SetCookie(cookie) => Some(set_cookie(&web, &cookie)),
			WebCall::DeleteCookie { name, domain, path } => {
				let deleted = cookie_manager(&web).and_then(|manager| {
					// SAFETY: a delete through the web view's own manager, on
					// its thread.
					let deleted = unsafe {
						manager.DeleteCookiesWithDomainAndPath(
							&HSTRING::from(name.as_str()),
							&HSTRING::from(domain.as_str()),
							&HSTRING::from(path.as_str()),
						)
					};
					deleted.map_err(|e| format!("delete_cookie: {}", e.message()))
				});
				Some(deleted.map(|()| WebAnswer::Done))
			},
			WebCall::Scripts(scripts) => self.set_scripts(&web, call, &scripts),
			WebCall::Agent(agent) => {
				let agent = agent.or_else(|| self.state.borrow().default_agent.clone());
				let Some(agent) = agent else {
					return Some(Err(String::from("agent: WebView2's own user agent is unknown")));
				};
				let set = settings2(&web).and_then(|settings| {
					// SAFETY: a live web view's settings on its thread; WebView2
					// copies the agent.
					unsafe { settings.SetUserAgent(&HSTRING::from(agent.as_str())) }
				});
				Some(
					set.map(|()| WebAnswer::Done)
						.map_err(|e| format!("agent: {}", e.message())),
				)
			},
			WebCall::Appearance(dark) => {
				self.state.borrow_mut().dark = dark;
				self.emulate(&web, call, "appearance");
				None
			},
			WebCall::Media(media) => {
				self.state.borrow_mut().media = media;
				self.emulate(&web, call, "media");
				None
			},
			WebCall::Dialogs(on) => {
				let held = {
					let mut state = self.state.borrow_mut();
					state.dialogs = on;
					if on { None } else { state.dialog.take() }
				};
				if let Some(held) = held
					&& let Err(e) = finish(held, false, None)
				{
					tracing::debug!(error = %e, "cannot dismiss the held web dialog");
				}
				let set = settings(&web).and_then(|settings| {
					// SAFETY: a live web view's settings on its thread.
					unsafe { settings.SetAreDefaultScriptDialogsEnabled(!on) }
				});
				Some(
					set.map(|()| WebAnswer::Done)
						.map_err(|e| format!("dialogs: {}", e.message())),
				)
			},
			WebCall::Dialog { accept, text } => {
				let held = self.state.borrow_mut().dialog.take();
				Some(match held {
					Some(held) => finish(held, accept, text)
						.map(|()| WebAnswer::Done)
						.map_err(|e| format!("dialog: {}", e.message())),
					None => Err(stencil_i18n::tr!("web_error.no_open_dialog").into_owned()),
				})
			},
			WebCall::Files(paths) => {
				let held = self.state.borrow_mut().chooser.take();
				let Some(node) = held else {
					return Some(Err(stencil_i18n::tr!("web_error.no_file_chooser").into_owned()));
				};
				let Some(paths) = paths else {
					tracing::debug!("web file chooser canceled");
					return done;
				};
				let files: Vec<String> = paths
					.iter()
					.map(|p| p.to_string_lossy().into_owned())
					.collect();
				let this = Rc::downgrade(self);
				let params = json!({ "files": files, "backendNodeId": node });
				cdp(&web, "DOM.setFileInputFiles", &params, move |answer| {
					if let Some(this) = this.upgrade() {
						let result = answer
							.map(|_| WebAnswer::Done)
							.map_err(|why| format!("files: {why}"));
						this.answer(call, result);
					}
				});
				None
			},
			WebCall::Downloads(dir) => {
				self.state.borrow_mut().downloads = dir;
				done
			},
			WebCall::Allow(hosts) => Some(self.allow(&web, hosts)),
			WebCall::Credentials(credentials) => {
				self.state.borrow_mut().credentials = credentials;
				done
			},
			WebCall::Insecure(insecure) => self.insecure(&web, call, insecure),
			WebCall::Find { text, backwards } => self.find(&web, call, &text, backwards),
		}
	}

	/// [`WebCall::Find`] through `ICoreWebView2Find`, its own find bar
	/// suppressed: a query answers once `Start` populated the count, a step
	/// at once with the match it moves to (the session wraps).
	fn find(
		self: &Rc<Self>,
		web: &ICoreWebView2,
		call: u64,
		text: &str,
		backwards: Option<bool>,
	) -> Option<Result<WebAnswer, String>> {
		let failed = |e: windows::core::Error| Some(Err(format!("find: {}", e.message())));
		let Ok(finder) = web.cast::<ICoreWebView2_28>().and_then(|web| {
			// SAFETY: a live web view on its own thread.
			unsafe { web.Find() }
		}) else {
			return Some(Err(String::from("find: this WebView2 runtime cannot find")));
		};
		if text.is_empty() {
			// SAFETY: as above; stopping a session that never started is a
			// no-op.
			return match unsafe { finder.Stop() } {
				Ok(()) => Some(Ok(WebAnswer::Done)),
				Err(e) => failed(e),
			};
		}
		if let Some(backwards) = backwards {
			// SAFETY: as above.
			let stepped = unsafe {
				if backwards {
					finder.FindPrevious()
				} else {
					finder.FindNext()
				}
			};
			return match stepped {
				Ok(()) => Some(Ok(find_answer(&finder, Some(backwards)))),
				Err(e) => failed(e),
			};
		}
		let options = web
			.cast::<ICoreWebView2_2>()
			.and_then(|web| {
				// SAFETY: as above.
				unsafe { web.Environment() }
			})
			.and_then(|env| env.cast::<ICoreWebView2Environment15>())
			.and_then(|env| {
				// SAFETY: as above.
				let options = unsafe { env.CreateFindOptions()? };
				// SAFETY: setters on options this thread made.
				unsafe {
					options.SetFindTerm(&HSTRING::from(text))?;
					options.SetIsCaseSensitive(false)?;
					options.SetShouldHighlightAllMatches(true)?;
					options.SetSuppressDefaultFindDialog(true)?;
				}
				Ok(options)
			});
		let options = match options {
			Ok(options) => options,
			Err(e) => return failed(e),
		};
		let this = Rc::downgrade(self);
		let started = finder.clone();
		let handler = FindStartCompletedHandler::create(Box::new(move |result| {
			if let Some(this) = this.upgrade() {
				let result = result
					.map(|()| find_answer(&started, None))
					.map_err(|e| format!("find: {}", e.message()));
				this.answer(call, result);
			}
			Ok(())
		}));
		// A new query starts from the top, not the last session's match.
		// SAFETY: a live web view on its own thread; the handler runs later
		// on it.
		let start = unsafe {
			finder
				.Stop()
				.and_then(|()| finder.Start(&options, &handler))
		};
		match start {
			Ok(()) => None,
			Err(e) => failed(e),
		}
	}

	/// [`WebCall::Eval`]: in the main frame's page world as it is, in a named
	/// frame's page world by its execution context, in a frame's isolated
	/// world (the main frame's without a name) through the context
	/// `Page.createIsolatedWorld` answers.
	fn eval(
		self: &Rc<Self>,
		web: &ICoreWebView2,
		call: u64,
		function: &str,
		args: &str,
		world: WebWorld,
		frame: Option<String>,
	) -> Option<Result<WebAnswer, String>> {
		let frame = match frame {
			None => None,
			Some(name) => match self.state.borrow().frames.get(&name) {
				Some(id) => Some(id.clone()),
				None => return Some(Err(format!("eval: no frame named {name:?}"))),
			},
		};
		let expression = format!(
			"(async () => {{\nconst {ARGS} = {};\n{}\n}})()",
			Value::String(args.to_owned()),
			eval_body(function)
		);
		let this = Rc::downgrade(self);
		let done = move |answer: Result<Value, String>| {
			if let Some(this) = this.upgrade() {
				this.answer(call, evaluated(answer).and_then(|text| tagged(&text)));
			}
		};
		match world {
			WebWorld::Page => {
				let context = match &frame {
					None => None,
					Some(frame) => {
						let state = self.state.borrow();
						let found = state
							.contexts
							.iter()
							.find(|(_, c)| c.page && c.frame == *frame)
							.map(|(id, _)| *id);
						drop(state);
						match found {
							Some(id) => Some(id),
							None => {
								return Some(Err(String::from(
									"eval: the frame cannot be reached (another process renders it)",
								)));
							},
						}
					},
				};
				evaluate(web, &expression, context, done);
			},
			WebWorld::Isolated => {
				let frame = frame.or_else(|| self.state.borrow().main_frame.clone());
				let Some(frame) = frame else {
					return Some(Err(String::from("eval: the page has no main frame yet")));
				};
				let page = web.clone();
				let params = json!({ "frameId": frame, "worldName": SCRIPT_WORLD });
				cdp(web, "Page.createIsolatedWorld", &params, move |answer| {
					match answer.map(|a| a["executionContextId"].as_i64()) {
						Ok(Some(context)) => evaluate(&page, &expression, Some(context), done),
						Ok(None) => {
							done(Err(String::from("eval: the frame's isolated world did not open")));
						},
						Err(why) => done(Err(format!("eval: {why}"))),
					}
				});
			},
		}
		None
	}

	/// [`WebCall::Capture`]: measures the page, then has `DevTools` capture
	/// the area in document CSS px at `scale` device px per CSS px.
	fn capture(
		self: &Rc<Self>,
		web: &ICoreWebView2,
		call: u64,
		rect: Option<DRect>,
		full: bool,
		scale: f64,
		format: ImageEncoding,
	) -> Option<Result<WebAnswer, String>> {
		let _span = tracing::debug_span!("web_capture", full, scale).entered();
		if !(scale.is_finite() && scale > 0.0) {
			tracing::debug!(scale, "capture refused: the scale is not positive");
			return Some(Err(format!("capture: the scale must be positive, not {scale}")));
		}
		let measure = format!(
			"[innerWidth, innerHeight, devicePixelRatio, scrollX, scrollY].join() + ',' + {EXTENT}"
		);
		let this = Rc::downgrade(self);
		let page = web.clone();
		let params = json!({ "expression": measure, "returnByValue": true });
		cdp(web, "Runtime.evaluate", &params, move |answer| {
			let Some(this) = this.upgrade() else {
				return;
			};
			let framed = evaluated(answer).and_then(|text| {
				let parts: Option<Vec<f64>> = text.split(',').map(|p| p.parse().ok()).collect();
				let metrics = parts
					.and_then(|parts| <[f64; 7]>::try_from(parts).ok())
					.ok_or_else(|| String::from("capture: the page's size is unknown"))?;
				clip(metrics, rect, full, scale)
			});
			let area = match framed {
				Ok(area) => area,
				Err(why) => {
					tracing::debug!(error = %why, "capture refused");
					this.answer(call, Err(why));
					return;
				},
			};
			let encoding = match format {
				ImageEncoding::Png => "png",
				ImageEncoding::Jpeg(_) => "jpeg",
			};
			let mut params = json!({
				"format": encoding,
				"clip": area,
				"captureBeyondViewport": full,
				"fromSurface": true,
			});
			if let ImageEncoding::Jpeg(quality) = format {
				params["quality"] = json!(quality.clamp(1, 100));
			}
			let later = Rc::downgrade(&this);
			cdp(&page, "Page.captureScreenshot", &params, move |answer| {
				if let Some(this) = later.upgrade() {
					this.answer(call, answer.and_then(|a| image(&a, format)));
				}
			});
		});
		None
	}

	/// Plays `steps` in order, then answers call `call`.
	fn play(self: &Rc<Self>, web: &ICoreWebView2, mut steps: VecDeque<WebInput>, call: u64) {
		let Some(step) = steps.pop_front() else {
			self.answer(call, Ok(WebAnswer::Done));
			return;
		};
		let (method, params, key) = match step {
			WebInput::Mouse { action, x, y, button: pressed, clicks, mods } => {
				let (name, bit) = button(pressed);
				let buttons = {
					let mut state = self.state.borrow_mut();
					match action {
						PointerAction::Down => state.buttons |= bit,
						PointerAction::Up => state.buttons &= !bit,
						PointerAction::Move => {},
					}
					state.buttons
				};
				let (kind, name, clicks) = match action {
					PointerAction::Move => ("mouseMoved", held(buttons), 0),
					PointerAction::Down => ("mousePressed", name, clicks),
					PointerAction::Up => ("mouseReleased", name, clicks),
				};
				let params = json!({
					"type": kind,
					"x": x,
					"y": y,
					"button": name,
					"buttons": buttons,
					"clickCount": clicks,
					"modifiers": modifiers(mods),
				});
				("Input.dispatchMouseEvent", params, false)
			},
			WebInput::Wheel { x, y, dx, dy, mods } => {
				let buttons = self.state.borrow().buttons;
				let params = json!({
					"type": "mouseWheel",
					"x": x,
					"y": y,
					"deltaX": dx,
					"deltaY": dy,
					"buttons": buttons,
					"modifiers": modifiers(mods),
				});
				("Input.dispatchMouseEvent", params, false)
			},
			WebInput::Key { down, key, code, text, mods } => {
				let params = key_event(down, &key, code.as_deref(), text.as_deref(), mods);
				("Input.dispatchKeyEvent", params, true)
			},
			WebInput::Text(text) => ("Input.insertText", json!({ "text": text }), false),
		};
		let playing = Rc::clone(&self.playing);
		if key {
			playing.update(|n| n + 1);
		}
		let this = Rc::downgrade(self);
		let page = web.clone();
		cdp(web, method, &params, move |answer| {
			if key {
				playing.update(|n| n.saturating_sub(1));
			}
			let Some(this) = this.upgrade() else {
				return;
			};
			match answer {
				Ok(_) => this.play(&page, steps, call),
				Err(why) => {
					tracing::debug!(error = %why, "web input refused");
					this.answer(call, Err(format!("input: {why}")));
				},
			}
		});
	}

	/// [`WebCall::Cookies`]: every cookie of the web view's profile.
	fn cookies(
		self: &Rc<Self>,
		web: &ICoreWebView2,
		call: u64,
	) -> Option<Result<WebAnswer, String>> {
		let manager = match cookie_manager(web) {
			Ok(manager) => manager,
			Err(why) => return Some(Err(why)),
		};
		let this = Rc::downgrade(self);
		let handler = GetCookiesCompletedHandler::create(Box::new(move |result, list| {
			if let Some(this) = this.upgrade() {
				let cookies = result
					.and_then(|()| list.ok_or_else(windows::core::Error::empty))
					.and_then(|list| cookie_list(&list))
					.map(WebAnswer::Cookies)
					.map_err(|e| format!("cookies: {}", e.message()));
				this.answer(call, cookies);
			}
			Ok(())
		}));
		// SAFETY: a read through the web view's own manager (an empty address:
		// every cookie); the handler runs later on this thread.
		match unsafe { manager.GetCookies(&HSTRING::new(), &handler) } {
			Ok(()) => None,
			Err(e) => Some(Err(format!("cookies: {}", e.message()))),
		}
	}

	/// [`WebCall::Scripts`]: removes the app's scripts, then registers
	/// `scripts` (page-world ones with `WebView2`, isolated-world ones with
	/// `DevTools`), answering once all are registered.
	fn set_scripts(
		self: &Rc<Self>,
		web: &ICoreWebView2,
		call: u64,
		scripts: &[WebScript],
	) -> Option<Result<WebAnswer, String>> {
		let (old, generation) = {
			let mut state = self.state.borrow_mut();
			state.script_calls += 1;
			(std::mem::take(&mut state.scripts), state.script_calls)
		};
		for registered in old {
			unregister(web, registered);
		}
		if scripts.is_empty() {
			return Some(Ok(WebAnswer::Done));
		}
		/// The registrations still to answer, and the first failure.
		type Waiting = Rc<RefCell<(usize, Option<String>)>>;
		let waiting: Waiting = Rc::new(RefCell::new((scripts.len(), None)));
		let settle = move |this: &Rc<Self>, waiting: &Waiting, result: Result<Registered, String>| {
			let current = this.state.borrow().script_calls == generation;
			match result {
				Ok(registered) if current => this.state.borrow_mut().scripts.push(registered),
				Ok(registered) => {
					if let Some(web) = this.web() {
						unregister(&web, registered);
					}
				},
				Err(why) => {
					tracing::warn!(error = %why, "a web script was not registered");
					waiting.borrow_mut().1.get_or_insert(why);
				},
			}
			let finished = {
				let mut waiting = waiting.borrow_mut();
				waiting.0 -= 1;
				(waiting.0 == 0).then(|| waiting.1.take())
			};
			if let Some(failure) = finished {
				this.answer(call, failure.map_or(Ok(WebAnswer::Done), Err));
			}
		};
		for script in scripts {
			let source = wrap(script);
			let this = Rc::downgrade(self);
			let unstarted = Rc::clone(&waiting);
			let waiting = Rc::clone(&waiting);
			match script.world {
				WebWorld::Page => {
					let handler = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(
						move |result, id| {
							if let Some(this) = this.upgrade() {
								let result = result
									.map(|()| Registered::Page(id))
									.map_err(|e| format!("scripts: {}", e.message()));
								settle(&this, &waiting, result);
							}
							Ok(())
						},
					));
					// SAFETY: a live web view on its own thread; the handler
					// runs later on it.
					let started = unsafe {
						web.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(source.as_str()), &handler)
					};
					if let Err(e) = started {
						settle(self, &unstarted, Err(format!("scripts: {}", e.message())));
					}
				},
				WebWorld::Isolated => {
					let params = json!({ "source": source, "worldName": SCRIPT_WORLD });
					cdp(web, "Page.addScriptToEvaluateOnNewDocument", &params, move |answer| {
						if let Some(this) = this.upgrade() {
							let result = answer.and_then(|a| {
								a["identifier"]
									.as_str()
									.map(|id| Registered::Isolated(id.to_owned()))
									.ok_or_else(|| String::from("scripts: no identifier"))
							});
							settle(&this, &waiting, result);
						}
					});
				},
			}
		}
		None
	}

	/// Applies the appearance and media type pages see
	/// (`Emulation.setEmulatedMedia`), answering call `call` (`what` names it
	/// in errors).
	fn emulate(self: &Rc<Self>, web: &ICoreWebView2, call: u64, what: &'static str) {
		let (dark, media) = {
			let state = self.state.borrow();
			(state.dark, state.media.clone())
		};
		let features: Vec<Value> = dark
			.map(|dark| {
				let scheme = if dark { "dark" } else { "light" };
				json!({ "name": "prefers-color-scheme", "value": scheme })
			})
			.into_iter()
			.collect();
		let params = json!({ "media": media.unwrap_or_default(), "features": features });
		let this = Rc::downgrade(self);
		cdp(web, "Emulation.setEmulatedMedia", &params, move |answer| {
			if let Some(this) = this.upgrade() {
				let result = answer
					.map(|_| WebAnswer::Done)
					.map_err(|why| format!("{what}: {why}"));
				this.answer(call, result);
			}
		});
	}

	/// [`WebCall::Allow`]: keeps `hosts`, registering the `*` resource filter
	/// while there are any (removing it without).
	fn allow(&self, web: &ICoreWebView2, hosts: Option<Vec<String>>) -> Result<WebAnswer, String> {
		let hosts = hosts.map(AllowedHosts::new).transpose()?;
		let filter = hosts.is_some();
		let filtering = self.state.borrow().filtering;
		if filter != filtering {
			// SAFETY: (un)registering a resource filter on a live web view on
			// its thread.
			let result = unsafe {
				let every = windows::core::w!("*");
				if filter {
					web.AddWebResourceRequestedFilter(every, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)
				} else {
					web.RemoveWebResourceRequestedFilter(every, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)
				}
			};
			if let Err(e) = result {
				tracing::warn!(error = %e, filter, "WebView2 refused the allowed-hosts filter");
				return Err(format!("allow: {}", e.message()));
			}
		}
		let mut state = self.state.borrow_mut();
		state.filtering = filter;
		state.allow = hosts;
		Ok(WebAnswer::Done)
	}

	/// [`WebCall::Insecure`]: accepts invalid certificates from now on, or
	/// stops, forgetting the ones accepted.
	fn insecure(
		self: &Rc<Self>,
		web: &ICoreWebView2,
		call: u64,
		insecure: bool,
	) -> Option<Result<WebAnswer, String>> {
		let was = std::mem::replace(&mut self.state.borrow_mut().insecure, insecure);
		if insecure || !was {
			return Some(Ok(WebAnswer::Done));
		}
		let Ok(web) = web.cast::<ICoreWebView2_14>() else {
			return Some(Ok(WebAnswer::Done));
		};
		let this = Rc::downgrade(self);
		let handler =
			ClearServerCertificateErrorActionsCompletedHandler::create(Box::new(move |result| {
				if let Some(this) = this.upgrade() {
					let result = result
						.map(|()| WebAnswer::Done)
						.map_err(|e| format!("insecure: {}", e.message()));
					this.answer(call, result);
				}
				Ok(())
			}));
		// SAFETY: a live web view on its own thread; the handler runs later
		// on it.
		match unsafe { web.ClearServerCertificateErrorActions(&handler) } {
			Ok(()) => None,
			Err(e) => Some(Err(format!("insecure: {}", e.message()))),
		}
	}
}

/// What `finder`'s session counts: its matches and the active one,
/// one-based. A step reads the index before the engine moved it, so it
/// moves it here as the session does (wrapping).
fn find_answer(finder: &ICoreWebView2Find, stepped: Option<bool>) -> WebAnswer {
	let (mut count, mut active) = (0i32, -1i32);
	// SAFETY: reads of a live find session on its own thread; a failed read
	// keeps the defaults (no matches).
	unsafe {
		let _ = finder.MatchCount(&mut count);
		let _ = finder.ActiveMatchIndex(&mut active);
	}
	let count = usize::try_from(count).unwrap_or_default();
	let active = usize::try_from(active)
		.ok()
		.filter(|&i| (1..=count).contains(&i));
	let current = match (stepped, active) {
		(Some(true), Some(i)) => Some(if i == 1 { count } else { i - 1 }),
		(Some(false), Some(i)) => Some(i % count + 1),
		(_, active) => active.or((count > 0).then_some(1)),
	};
	WebAnswer::Find { count, current }
}

/// Handles one `DevTools` event's parameters ([`Inner::start`] subscribes
/// them).
type OnEvent = fn(&Inner, &Value);

/// `Runtime.executionContextCreated`: a world of a frame's document.
fn on_context_created(inner: &Inner, params: &Value) {
	let context = &params["context"];
	let (Some(id), Some(frame)) =
		(context["id"].as_i64(), context.pointer("/auxData/frameId").and_then(Value::as_str))
	else {
		return;
	};
	let page = context
		.pointer("/auxData/isDefault")
		.and_then(Value::as_bool)
		.unwrap_or(false);
	inner
		.state
		.borrow_mut()
		.contexts
		.insert(id, Context { frame: frame.to_owned(), page });
}

/// `Runtime.executionContextDestroyed`.
fn on_context_destroyed(inner: &Inner, params: &Value) {
	if let Some(id) = params["executionContextId"].as_i64() {
		inner.state.borrow_mut().contexts.remove(&id);
	}
}

/// `Runtime.executionContextsCleared`.
fn on_contexts_cleared(inner: &Inner, _params: &Value) {
	inner.state.borrow_mut().contexts.clear();
}

/// `Runtime.bindingCalled`: a message a world's handlers posted
/// ([`HANDLERS`]), from the world and frame of its execution context.
fn on_binding(inner: &Inner, params: &Value) {
	if params["name"].as_str() != Some(BINDING) {
		return;
	}
	let Some(payload) = params["payload"].as_str() else {
		return;
	};
	let Some((kind, main, url, body)) = posted(payload) else {
		tracing::debug!(bytes = payload.len(), "malformed web script message");
		return;
	};
	let (world, frame) = {
		let state = inner.state.borrow();
		let context = params["executionContextId"]
			.as_i64()
			.and_then(|id| state.contexts.get(&id));
		match context {
			Some(c) => (
				if c.page {
					WebWorld::Page
				} else {
					WebWorld::Isolated
				},
				Some(c.frame.clone()),
			),
			None => (WebWorld::Page, None),
		}
	};
	tracing::trace!(bytes = payload.len(), %kind, "web script message");
	let (url, body) = (url.to_owned(), body.to_owned());
	if kind == 'f' {
		if let Some(frame) = frame {
			inner.state.borrow_mut().frames.insert(body.clone(), frame);
		}
		inner.page(WebPageEvent::Frame { name: body, main, url });
	} else {
		inner.page(WebPageEvent::Message { body, world, main, url });
	}
}

/// `Page.frameNavigated`: the main frame's id, should it change.
fn on_frame_navigated(inner: &Inner, params: &Value) {
	let frame = &params["frame"];
	if frame.get("parentId").is_none()
		&& let Some(id) = frame["id"].as_str()
	{
		inner.state.borrow_mut().main_frame = Some(id.to_owned());
	}
}

/// `Page.fileChooserOpened`: a file input asks for files, held for
/// [`WebCall::Files`].
fn on_file_chooser(inner: &Inner, params: &Value) {
	let Some(node) = params["backendNodeId"].as_i64() else {
		tracing::debug!("a web file chooser without its input");
		return;
	};
	let multiple = params["mode"].as_str() == Some("selectMultiple");
	inner.state.borrow_mut().chooser = Some(node);
	tracing::debug!(multiple, "web file chooser held");
	inner.page(WebPageEvent::Chooser { multiple, directories: false });
}

/// `Network.responseReceived`: a document's response, of the main frame or
/// a frame.
fn on_response(inner: &Inner, params: &Value) {
	if params["type"].as_str() != Some("Document") {
		return;
	}
	let response = &params["response"];
	let main = {
		let state = inner.state.borrow();
		state.main_frame.is_some() && params["frameId"].as_str() == state.main_frame.as_deref()
	};
	let headers: Vec<(String, String)> = response["headers"].as_object().map_or_default(|headers| {
		headers
			.iter()
			.map(|(name, value)| (name.clone(), value.as_str().unwrap_or_default().to_owned()))
			.collect()
	});
	let url = inner.shown(response["url"].as_str().unwrap_or_default().to_owned());
	let status = response["status"]
		.as_u64()
		.and_then(|s| u16::try_from(s).ok())
		.unwrap_or(0);
	let mime = response["mimeType"].as_str().unwrap_or_default().to_owned();
	inner.page(WebPageEvent::Response { url, status, mime, headers, main });
}

/// The parts of a message [`HANDLERS`] posted: its kind (`m` a message, `f`
/// a frame's name), whether its frame is the main one, its frame's address
/// and its text.
fn posted(payload: &str) -> Option<(char, bool, &str, &str)> {
	let mut chars = payload.chars();
	let kind = chars.next().filter(|k| matches!(k, 'm' | 'f'))?;
	let main = match chars.next()? {
		'1' => true,
		'0' => false,
		_ => return None,
	};
	let (url, body) = chars.as_str().strip_prefix('\n')?.split_once('\n')?;
	Some((kind, main, url, body))
}

/// The string a `WebView2` getter writes through `read` (allocated by
/// `WebView2`, freed here).
fn read_text(
	read: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>,
) -> windows::core::Result<String> {
	let mut text = PWSTR::null();
	read(&raw mut text)?;
	Ok(take_pwstr(text))
}

/// `web`'s settings.
fn settings(web: &ICoreWebView2) -> windows::core::Result<ICoreWebView2Settings> {
	// SAFETY: a live web view on its own thread.
	unsafe { web.Settings() }
}

/// `web`'s settings with the user agent.
fn settings2(web: &ICoreWebView2) -> windows::core::Result<ICoreWebView2Settings2> {
	settings(web)?.cast()
}

/// `web`'s cookie manager (its profile's).
fn cookie_manager(web: &ICoreWebView2) -> Result<ICoreWebView2CookieManager, String> {
	web.cast::<ICoreWebView2_2>()
		.and_then(|web| {
			// SAFETY: a live web view on its own thread.
			unsafe { web.CookieManager() }
		})
		.map_err(|e| format!("cookies: {}", e.message()))
}

/// The cookies of `list`.
fn cookie_list(list: &ICoreWebView2CookieList) -> windows::core::Result<Vec<WebCookie>> {
	let mut count = 0_u32;
	// SAFETY: plain reads of a live cookie list.
	unsafe { list.Count(&mut count)? };
	(0..count)
		.map(|i| {
			// SAFETY: an index the list counts.
			let cookie = unsafe { list.GetValueAtIndex(i)? };
			cookie_of(&cookie)
		})
		.collect()
}

/// A `WebView2` cookie as a [`WebCookie`].
fn cookie_of(cookie: &ICoreWebView2Cookie) -> windows::core::Result<WebCookie> {
	let mut expires = 0.0;
	let (mut http_only, mut secure, mut session) =
		(BOOL::default(), BOOL::default(), BOOL::default());
	let mut same_site = COREWEBVIEW2_COOKIE_SAME_SITE_KIND::default();
	// SAFETY: plain reads of a live cookie; WebView2 allocates the texts,
	// `read_text` frees them.
	let (name, value, domain, path) = unsafe {
		cookie.Expires(&mut expires)?;
		cookie.IsHttpOnly(&mut http_only)?;
		cookie.IsSecure(&mut secure)?;
		cookie.IsSession(&mut session)?;
		cookie.SameSite(&mut same_site)?;
		(
			read_text(|text| cookie.Name(text))?,
			read_text(|text| cookie.Value(text))?,
			read_text(|text| cookie.Domain(text))?,
			read_text(|text| cookie.Path(text))?,
		)
	};
	let same_site = match same_site {
		COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX => "Lax",
		COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT => "Strict",
		_ => "None",
	};
	Ok(WebCookie {
		name,
		value,
		domain,
		path,
		expires: (!session.as_bool()).then_some(expires),
		http_only: http_only.as_bool(),
		secure: secure.as_bool(),
		same_site: Some(same_site.to_owned()),
	})
}

/// [`WebCall::SetCookie`] through `web`'s cookie manager.
fn set_cookie(web: &ICoreWebView2, cookie: &WebCookie) -> Result<WebAnswer, String> {
	let manager = cookie_manager(web)?;
	let same_site =
		cookie
			.same_site
			.as_deref()
			.and_then(|kind| match kind.to_ascii_lowercase().as_str() {
				"lax" => Some(COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX),
				"strict" => Some(COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT),
				"none" => Some(COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE),
				_ => None,
			});
	// SAFETY: a cookie made and stored through the web view's own manager,
	// on its thread.
	let stored = (|| unsafe {
		let made = manager.CreateCookie(
			&HSTRING::from(cookie.name.as_str()),
			&HSTRING::from(cookie.value.as_str()),
			&HSTRING::from(cookie.domain.as_str()),
			&HSTRING::from(cookie.path.as_str()),
		)?;
		if let Some(expires) = cookie.expires {
			made.SetExpires(expires)?;
		}
		made.SetIsHttpOnly(cookie.http_only)?;
		made.SetIsSecure(cookie.secure)?;
		if let Some(same_site) = same_site {
			made.SetSameSite(same_site)?;
		}
		manager.AddOrUpdateCookie(&made)
	})();
	stored
		.map(|()| WebAnswer::Done)
		.map_err(|e| format!("set_cookie: {}", e.message()))
}

/// Removes one of the app's scripts.
fn unregister(web: &ICoreWebView2, registered: Registered) {
	match registered {
		Registered::Page(id) => {
			// SAFETY: a live web view on its own thread.
			if let Err(e) = unsafe { web.RemoveScriptToExecuteOnDocumentCreated(&HSTRING::from(id)) } {
				tracing::debug!(error = %e, "cannot remove a web script");
			}
		},
		Registered::Isolated(id) => {
			setup(web, "Page.removeScriptToEvaluateOnNewDocument", &json!({ "identifier": id }));
		},
	}
}

/// `script`'s source as registered: in a block run only in the main frame
/// unless it is for every frame, deferred to `DOMContentLoaded` when it
/// runs once the document is parsed.
fn wrap(script: &WebScript) -> String {
	let mut source = script.source.clone();
	if script.at_end {
		source = format!(
			"(() => {{\nconst run = () => {{\n{source}\n}};\nif (document.readyState === 'loading') \
			 document.addEventListener('DOMContentLoaded', run, {{ once: true }});\nelse \
			 run();\n}})();"
		);
	}
	if !script.all_frames {
		source = format!("if (window === window.top) {{\n{source}\n}}");
	}
	source
}

/// Finishes a held dialog: accepted (a prompt with `text`, else its
/// default) or dismissed.
fn finish(held: Held, accept: bool, text: Option<String>) -> windows::core::Result<()> {
	let accepted = if accept {
		let text = (held.kind == DialogKind::Prompt)
			.then(|| text.or_else(|| held.default.clone()).unwrap_or_default());
		// SAFETY: the held event's arguments, on their thread, before its
		// deferral completes.
		unsafe {
			let answered = match text {
				Some(text) => held.args.SetResultText(&HSTRING::from(text)),
				None => Ok(()),
			};
			answered.and_then(|()| held.args.Accept())
		}
	} else {
		Ok(())
	};
	// SAFETY: completing the deferral that kept the dialog open, once.
	let completed = unsafe { held.deferral.Complete() };
	accepted.and(completed)
}

/// Calls the `DevTools` protocol's `method` with `params` on `web`, then
/// `then` with its result object or why it failed (at once when the call
/// cannot start).
fn cdp(
	web: &ICoreWebView2,
	method: &'static str,
	params: &Value,
	then: impl FnOnce(Result<Value, String>) + 'static,
) {
	let then = Rc::new(Cell::new(Some(then)));
	let later = Rc::clone(&then);
	let handler =
		CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |result, json| {
			let answer = match result {
				Ok(()) => serde_json::from_str::<Value>(&json)
					.map_err(|e| format!("{method}: the answer does not read ({e})")),
				Err(e) => Err(protocol_error(method, &e, &json)),
			};
			if let Some(then) = later.take() {
				then(answer);
			}
			Ok(())
		}));
	// SAFETY: a live web view on its own thread; the handler runs later on
	// it.
	let started = unsafe {
		web.CallDevToolsProtocolMethod(
			&HSTRING::from(method),
			&HSTRING::from(params.to_string()),
			&handler,
		)
	};
	if let Err(e) = started {
		tracing::debug!(method, code = e.code().0, error = %e, "a DevTools call did not start");
		if let Some(then) = then.take() {
			then(Err(format!("{method}: {}", e.message())));
		}
	}
}

/// [`cdp`] for a call whose answer only matters when it fails (logged).
fn setup(web: &ICoreWebView2, method: &'static str, params: &Value) {
	cdp(web, method, params, move |answer| {
		if let Err(why) = answer {
			tracing::warn!(method, error = %why, "a DevTools call of the web view driver failed");
		}
	});
}

/// Why `DevTools` call `method` failed: the protocol's message in `json`, else
/// the `WebView2` error.
fn protocol_error(method: &str, error: &windows::core::Error, json: &str) -> String {
	let message = serde_json::from_str::<Value>(json)
		.ok()
		.and_then(|v| v["message"].as_str().map(str::to_owned));
	match message {
		Some(message) => format!("{method}: {message}"),
		None => format!("{method}: {}", error.message()),
	}
}

/// `Runtime.evaluate` of `expression` in execution context `context` (the
/// main frame's page world for `None`), awaiting its promise, then `then`.
fn evaluate(
	web: &ICoreWebView2,
	expression: &str,
	context: Option<i64>,
	then: impl FnOnce(Result<Value, String>) + 'static,
) {
	let mut params =
		json!({ "expression": expression, "awaitPromise": true, "returnByValue": true });
	if let Some(context) = context {
		params["contextId"] = json!(context);
	}
	cdp(web, "Runtime.evaluate", &params, then);
}

/// The string an evaluation answered, or what it threw (only a function
/// that does not parse throws past [`eval_body`]).
fn evaluated(answer: Result<Value, String>) -> Result<String, String> {
	let answer = answer?;
	if let Some(details) = answer.get("exceptionDetails") {
		let message = details
			.pointer("/exception/description")
			.and_then(Value::as_str)
			.or_else(|| details["text"].as_str())
			.unwrap_or("the script failed");
		tracing::debug!("a web evaluation threw");
		return Err(message.to_owned());
	}
	answer
		.pointer("/result/value")
		.and_then(Value::as_str)
		.map(str::to_owned)
		.ok_or_else(|| String::from("eval: the page gave no result"))
}

/// The bytes of a `DevTools` answer's base64 `data` (`what` names the call
/// in errors).
fn decoded(answer: &Value, what: &str) -> Result<Vec<u8>, String> {
	let data = answer["data"]
		.as_str()
		.ok_or_else(|| format!("{what}: the page gave no data"))?;
	STANDARD
		.decode(data)
		.map_err(|e| format!("{what}: the data does not decode ({e})"))
}

/// A `Page.captureScreenshot` answer as [`WebAnswer::Image`], its size read
/// from the image itself.
fn image(answer: &Value, format: ImageEncoding) -> Result<WebAnswer, String> {
	let data = decoded(answer, "capture")?;
	let info = stencil_image::info(&data).map_err(|e| format!("capture: {e}"))?;
	Ok(WebAnswer::Image {
		data,
		mime: format.file_type().mime(),
		width: info.width,
		height: info.height,
	})
}

/// The `Page.captureScreenshot` clip (document CSS px, and its scale over
/// the device's) of `rect` (viewport CSS px; `None`: the viewport) or of the
/// whole document (`full`) at `scale` device px per CSS px, from the page's
/// `[viewport width, viewport height, device pixel ratio, scroll x, scroll
/// y, document width, document height]`.
fn clip(metrics: [f64; 7], rect: Option<DRect>, full: bool, scale: f64) -> Result<Value, String> {
	let [width, height, ratio, x, y, document_width, document_height] = metrics;
	let area = if full {
		DRect { x: 0.0, y: 0.0, w: document_width, h: document_height }
	} else {
		rect.map_or(DRect { x, y, w: width, h: height }, |r| DRect {
			x: r.x + x,
			y: r.y + y,
			w: r.w,
			h: r.h,
		})
	};
	let (pixels_wide, pixels_high) = ((area.w * scale).round(), (area.h * scale).round());
	if pixels_wide < 1.0 || pixels_high < 1.0 || pixels_wide * pixels_high > MAX_PIXELS {
		return Err(format!("capture: a {pixels_wide}×{pixels_high} px image is out of range"));
	}
	let ratio = if ratio > 0.0 { ratio } else { 1.0 };
	Ok(json!({
		"x": area.x,
		"y": area.y,
		"width": area.w,
		"height": area.h,
		"scale": scale / ratio,
	}))
}

/// The key chord Chromium binds `edit` to on Windows, down and up.
fn chord(edit: WebEdit) -> VecDeque<WebInput> {
	let key = match edit {
		WebEdit::Copy => "c",
		WebEdit::Cut => "x",
		WebEdit::Paste => "v",
		WebEdit::SelectAll => "a",
		WebEdit::Undo => "z",
		WebEdit::Redo => "y",
	};
	let mods = Modifiers { secondary: true, ..Modifiers::default() };
	VecDeque::from([true, false].map(|down| WebInput::Key {
		down,
		key: key.to_owned(),
		code: None,
		text: None,
		mods,
	}))
}

/// `DevTools`' modifier bits: Alt 1, Ctrl 2, Meta (⌘) 4, Shift 8.
const fn modifiers(mods: Modifiers) -> u32 {
	(mods.alt as u32)
		| ((mods.secondary as u32) << 1)
		| ((mods.primary as u32) << 2)
		| ((mods.shift as u32) << 3)
}

/// `DevTools`' name and bit for `button`.
const fn button(button: PointerButton) -> (&'static str, u32) {
	match button {
		PointerButton::Primary => ("left", 1),
		PointerButton::Secondary => ("right", 2),
		PointerButton::Auxiliary => ("middle", 4),
		PointerButton::Back => ("back", 8),
		PointerButton::Forward => ("forward", 16),
	}
}

/// The button a move holds: the first of `buttons` down, else none.
fn held(buttons: u32) -> &'static str {
	[("left", 1_u32), ("right", 2), ("middle", 4), ("back", 8), ("forward", 16)]
		.into_iter()
		.find(|(_, bit)| buttons & bit != 0)
		.map_or("none", |(name, _)| name)
}

/// The `Input.dispatchKeyEvent` parameters of DOM key `key` going down or
/// up: its code (`code`, else the US layout's), its Windows virtual key (so
/// the page's key bindings and Enter's submit apply) and, for a press that
/// types, its text (`text`, else the key's character, `\r` for Enter; none
/// while Ctrl, Alt or ⌘ is held).
fn key_event(
	down: bool,
	key: &str,
	code: Option<&str>,
	text: Option<&str>,
	mods: Modifiers,
) -> Value {
	let (known, vk) = key_code(key);
	let code = code.map(str::to_owned).or(known).unwrap_or_default();
	let text = if down {
		text.map(str::to_owned).or_else(|| {
			let typed = if key == "Enter" {
				Some(String::from("\r"))
			} else {
				(key.chars().count() == 1).then(|| key.to_owned())
			};
			typed.filter(|_| !(mods.secondary || mods.alt || mods.primary))
		})
	} else {
		None
	};
	let location = if code.starts_with("Numpad") {
		3
	} else if matches!(key, "Shift" | "Control" | "Alt" | "Meta") {
		if code.ends_with("Right") { 2 } else { 1 }
	} else {
		0
	};
	let kind = match (down, &text) {
		(false, _) => "keyUp",
		(true, Some(_)) => "keyDown",
		(true, None) => "rawKeyDown",
	};
	let mut event = json!({
		"type": kind,
		"modifiers": modifiers(mods),
		"key": key,
		"code": code,
		"windowsVirtualKeyCode": vk,
		"nativeVirtualKeyCode": vk,
		"location": location,
		"isKeypad": location == 3,
		"autoRepeat": false,
	});
	if let Some(text) = text {
		event["unmodifiedText"] = json!(text);
		event["text"] = json!(text);
	}
	event
}

/// DOM key `key`'s code on a US keyboard and its Windows virtual key (0 for
/// a key it does not have).
fn key_code(key: &str) -> (Option<String>, u32) {
	let named: (&str, u32) = match key {
		"Enter" => ("Enter", 0x0d),
		"Tab" => ("Tab", 0x09),
		"Backspace" => ("Backspace", 0x08),
		"Escape" => ("Escape", 0x1b),
		" " => ("Space", 0x20),
		"Delete" => ("Delete", 0x2e),
		"Insert" => ("Insert", 0x2d),
		"Home" => ("Home", 0x24),
		"End" => ("End", 0x23),
		"PageUp" => ("PageUp", 0x21),
		"PageDown" => ("PageDown", 0x22),
		"ArrowLeft" => ("ArrowLeft", 0x25),
		"ArrowUp" => ("ArrowUp", 0x26),
		"ArrowRight" => ("ArrowRight", 0x27),
		"ArrowDown" => ("ArrowDown", 0x28),
		"Shift" => ("ShiftLeft", 0x10),
		"Control" => ("ControlLeft", 0x11),
		"Alt" => ("AltLeft", 0x12),
		"Meta" => ("MetaLeft", 0x5b),
		"CapsLock" => ("CapsLock", 0x14),
		"ContextMenu" => ("ContextMenu", 0x5d),
		"Pause" => ("Pause", 0x13),
		"PrintScreen" => ("PrintScreen", 0x2c),
		"NumLock" => ("NumLock", 0x90),
		"ScrollLock" => ("ScrollLock", 0x91),
		_ => ("", 0),
	};
	if named.1 != 0 {
		return (Some(named.0.to_owned()), named.1);
	}
	if let Some(n) = key
		.strip_prefix('F')
		.and_then(|n| n.parse::<u32>().ok())
		.filter(|n| (1..=24).contains(n))
	{
		return (Some(key.to_owned()), 0x6f + n);
	}
	let mut chars = key.chars();
	let (Some(c), None) = (chars.next(), chars.next()) else {
		return (None, 0);
	};
	if c.is_ascii_alphabetic() {
		let upper = c.to_ascii_uppercase();
		return (Some(format!("Key{upper}")), u32::from(upper));
	}
	if c.is_ascii_digit() {
		return (Some(format!("Digit{c}")), u32::from(c));
	}
	let (code, vk) = match c {
		')' => ("Digit0", 0x30),
		'!' => ("Digit1", 0x31),
		'@' => ("Digit2", 0x32),
		'#' => ("Digit3", 0x33),
		'$' => ("Digit4", 0x34),
		'%' => ("Digit5", 0x35),
		'^' => ("Digit6", 0x36),
		'&' => ("Digit7", 0x37),
		'*' => ("Digit8", 0x38),
		'(' => ("Digit9", 0x39),
		';' | ':' => ("Semicolon", 0xba),
		'=' | '+' => ("Equal", 0xbb),
		',' | '<' => ("Comma", 0xbc),
		'-' | '_' => ("Minus", 0xbd),
		'.' | '>' => ("Period", 0xbe),
		'/' | '?' => ("Slash", 0xbf),
		'`' | '~' => ("Backquote", 0xc0),
		'[' | '{' => ("BracketLeft", 0xdb),
		'\\' | '|' => ("Backslash", 0xdc),
		']' | '}' => ("BracketRight", 0xdd),
		'\'' | '"' => ("Quote", 0xde),
		_ => return (None, 0),
	};
	(Some(code.to_owned()), vk)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn keys_carry_their_virtual_key_and_type_only_without_shortcut_modifiers() {
		let none = Modifiers::default();
		let a = key_event(true, "a", None, None, none);
		assert_eq!((a["type"].as_str(), a["code"].as_str()), (Some("keyDown"), Some("KeyA")));
		assert_eq!((a["windowsVirtualKeyCode"].as_u64(), a["text"].as_str()), (Some(65), Some("a")));
		let enter = key_event(true, "Enter", None, None, none);
		assert_eq!(enter["text"].as_str(), Some("\r"), "Enter types a return, which submits");
		let left = key_event(true, "ArrowLeft", None, None, none);
		assert_eq!((left["type"].as_str(), left["location"].as_u64()), (Some("rawKeyDown"), Some(0)));
		let ctrl = Modifiers { secondary: true, ..none };
		let select = key_event(true, "a", None, None, ctrl);
		assert_eq!(select["type"].as_str(), Some("rawKeyDown"), "a chord types nothing");
		assert_eq!(select["modifiers"].as_u64(), Some(2));
		let shift = key_event(true, "Shift", Some("ShiftRight"), None, none);
		assert_eq!(shift["location"].as_u64(), Some(2));
		let up = key_event(false, "a", None, Some("a"), none);
		assert_eq!((up["type"].as_str(), up.get("text")), (Some("keyUp"), None));
		assert_eq!(key_code("F5"), (Some(String::from("F5")), 0x74));
		assert_eq!(key_code("?"), (Some(String::from("Slash")), 0xbf));
		assert_eq!(key_code("é"), (None, 0));
	}

	#[test]
	fn posted_messages_split_into_kind_frame_address_and_text() {
		assert_eq!(
			posted("m1\nhttps://a.test/\nhello\nworld"),
			Some(('m', true, "https://a.test/", "hello\nworld"))
		);
		assert_eq!(posted("f0\nabout:blank\nside"), Some(('f', false, "about:blank", "side")));
		assert_eq!(posted("x1\nu\nb"), None, "an unknown kind");
		assert_eq!(posted("m1https://a.test/"), None, "no address line");
	}

	#[test]
	fn captures_clip_in_document_pixels_at_the_scale_over_the_device_ratio() {
		let metrics = [800.0, 600.0, 2.0, 10.0, 300.0, 1200.0, 5000.0];
		let viewport = clip(metrics, None, false, 2.0).expect("viewport");
		assert_eq!(
			viewport,
			json!({ "x": 10.0, "y": 300.0, "width": 800.0, "height": 600.0, "scale": 1.0 })
		);
		let area = DRect { x: 5.0, y: 5.0, w: 20.0, h: 10.0 };
		let part = clip(metrics, Some(area), false, 1.0).expect("area");
		assert_eq!(
			(part["x"].as_f64(), part["y"].as_f64(), part["scale"].as_f64()),
			(Some(15.0), Some(305.0), Some(0.5))
		);
		let whole = clip(metrics, Some(area), true, 1.0).expect("document");
		assert_eq!((whole["x"].as_f64(), whole["height"].as_f64()), (Some(0.0), Some(5000.0)));
		assert!(clip(metrics, Some(DRect { w: 0.0, ..area }), false, 1.0).is_err());
		assert!(clip(metrics, None, true, 100.0).is_err(), "past the most pixels");
	}

	#[test]
	fn scripts_for_the_main_frame_or_the_parsed_document_are_wrapped() {
		let script = |all_frames, at_end| WebScript {
			source: String::from("go();"),
			world: WebWorld::Page,
			all_frames,
			at_end,
		};
		assert_eq!(wrap(&script(true, false)), "go();");
		assert!(wrap(&script(false, false)).starts_with("if (window === window.top) {"));
		let late = wrap(&script(true, true));
		assert!(late.contains("DOMContentLoaded") && late.contains("go();"));
	}
}
