//! Web views ([`crate::WebViewId`]): `WebView2` controllers hosted in child
//! windows of the app's window, placed at the rectangles the app gives
//! (points, converted to the window's pixels, and again when its DPI
//! changes).
//!
//! `WebView2` creates everything asynchronously on the window's thread: the
//! first web view starts the window's environment (its user data under
//! `%LOCALAPPDATA%\<app id>\WebView2`), each web view then its controller.
//! Until a controller exists its web view keeps what the app asked for
//! (address, place, visibility, focus) and applies it on arrival. Title,
//! address, history, loading, failures, focus and new-window requests
//! (which open nothing here) reach the app as [`Event::WebView`]; where the
//! app allows it ([`WebViews::set_popups`]) a popup the user asked for is
//! `WebView2`'s to open instead, in a window of its own that keeps
//! `window.opener`. `WebView2`
//! reports no scrolling: a script of the app's in the top frame
//! ([`crate::webview::SCROLL_SCRIPT`]) posts the page's scroll offset through
//! `chrome.webview`, reported as [`WebViewEvent::Scrolled`]. `WebView2`
//! registers that script asynchronously, so a web view loads nothing until
//! the registration completed: its first page runs the script too. The
//! favicon `WebView2` finds for a page is reported as [`WebViewEvent::Icon`].
//!
//! Keys: while a web view has focus, its accelerator keys (⌃ and ⌥ chords,
//! function keys, Escape and the keys that type nothing) go through the
//! window's own key handling first — the app's shortcuts, then its menu
//! accelerators — and only the ones left reach the page. A page that leaves
//! Escape to the app ([`WebViewLook::escapes`]) gives it only chords,
//! function keys and a plain Escape first ([`app_first`]): the app uses up
//! what reaches it while such a page has the keyboard, and the arrows,
//! Delete, Home and End are the page's.
//!
//! Callbacks: `WebView2` supports no nested message loop or modal UI inside
//! its event handlers (they would stay on the stack indefinitely), and
//! `ICoreWebView2Controller::Close` pumps messages itself. The app runs
//! inside those handlers (an accelerator key, a title, a focus change), so
//! while one is on the stack every window leaves the host actions that enter
//! such loops (dialogs, menus, drags, closing windows) to `WM_WEBVIEW`
//! ([`web_callback`]), and a removed web view is hidden at once and
//! closed from the message loop ([`WebViews::reap`]).
//!
//! Each controller lives in a container child window of its own
//! (`StencilWebFrame`), which carries the [`WebViewLook`]: `SetWindowPos`
//! stacks the containers, `SetWindowRgn` shapes one (rounded corners, the
//! clip, holes; aliased edges), and a disabled container passes clicks and
//! the wheel to the app's window. An HWND can be neither transformed nor
//! translucent: such a page hides (the app shows a still instead).
//! `CapturePreview` takes stills as PNG, decoded on the user pool
//! (`stencil_thread::pool`).
//!
//! A page becomes driven with its first [`WebCall`](crate::WebCall): a
//! [`Driver`] ([`super::webcall`]) runs its calls once the controller
//! exists. Key events it plays skip the window's key handling, so a chord
//! it types (Ctrl+A, Ctrl+V) reaches the page rather than the app.

use std::{
	cell::{Cell, RefCell},
	rc::{Rc, Weak},
	sync::{Arc, LazyLock},
};

use stencil_thread::{Qos, pool};
use webview2_com::{
	AcceleratorKeyPressedEventHandler, AddScriptToExecuteOnDocumentCreatedCompletedHandler,
	CapturePreviewCompletedHandler, ContentLoadingEventHandler,
	CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
	DocumentTitleChangedEventHandler, FaviconChangedEventHandler, FocusChangedEventHandler,
	HistoryChangedEventHandler,
	Microsoft::Web::WebView2::Win32::{
		COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, COREWEBVIEW2_KEY_EVENT_KIND,
		COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN,
		COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC, COREWEBVIEW2_PROCESS_FAILED_KIND,
		COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
		COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
		COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE, COREWEBVIEW2_WEB_ERROR_STATUS,
		COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED,
		COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED, COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN,
		COREWEBVIEW2_WEB_RESOURCE_CONTEXT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
		COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT, CreateCoreWebView2EnvironmentWithOptions,
		GetAvailableCoreWebView2BrowserVersionString, ICoreWebView2, ICoreWebView2_2,
		ICoreWebView2_15, ICoreWebView2Controller, ICoreWebView2Environment,
		ICoreWebView2EnvironmentOptions, ICoreWebView2NavigationCompletedEventArgs2,
		ICoreWebView2NewWindowRequestedEventArgs, ICoreWebView2ProcessFailedEventArgs2,
	},
	NavigationCompletedEventHandler, NavigationStartingEventHandler, NewWindowRequestedEventHandler,
	ProcessFailedEventHandler, SourceChangedEventHandler, WebMessageReceivedEventHandler,
	WebResourceRequestedEventHandler, take_pwstr,
};
use windows::{
	Win32::{
		Foundation::{HGLOBAL, HWND, RECT},
		System::Com::StructuredStorage::{CreateStreamOnHGlobal, GetHGlobalFromStream},
	},
	core::{BOOL, HSTRING, Interface, PCWSTR, PWSTR},
};
use windows_sys::Win32::{
	Foundation::POINT,
	Graphics::Gdi::{
		CombineRgn, CreateRectRgn, CreateRoundRectRgn, DeleteObject, HRGN, RGN_AND, RGN_DIFF, RGN_OR,
		SetWindowRgn,
	},
	System::{
		LibraryLoader::GetModuleHandleW,
		Memory::{GlobalLock, GlobalSize, GlobalUnlock},
	},
	UI::{
		Input::KeyboardAndMouse::{
			EnableWindow, GetFocus, GetKeyState, SetFocus, VK_ESCAPE, VK_F1, VK_F24, VK_LBUTTON,
			VK_MBUTTON, VK_RBUTTON,
		},
		WindowsAndMessaging::{
			CreateWindowExW, DefWindowProcW, DestroyWindow, GetMessagePos, HWND_TOP, IsChild, MSG,
			PostMessageW, RegisterClassW, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
			SWP_NOZORDER, SetWindowPos, ShowWindow, WM_KEYDOWN, WM_SYSKEYDOWN, WNDCLASSW, WS_CHILD,
			WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WindowFromPoint,
		},
	},
};

#[cfg(feature = "webview-drive")]
use super::webcall::Driver;
use super::{
	input,
	webfile::Scope,
	window::{Shared, WM_WEBVIEW, web_callback},
};
use crate::{
	DRect, Event, Rect, WebInspector, WebNav, WebViewEvent, WebViewId, WebViewLook, WebViewSnapshot,
};
#[cfg(feature = "webview-drive")]
use crate::{WebAnswer, WebCall};

/// The container windows' class.
const FRAME_CLASS: PCWSTR = windows::core::w!("StencilWebFrame");

/// Stills decoded on the user pool, waiting for the window's thread
/// ([`WM_WEBVIEW`]).
type Stills = Arc<parking_lot::Mutex<Vec<(WebViewId, WebViewSnapshot)>>>;

/// The window's `WebView2` environment.
enum Env {
	/// Not asked for yet.
	Idle,
	/// Being created.
	Creating,
	/// Ready for controllers.
	Ready(ICoreWebView2Environment),
	/// `WebView2` is unavailable (no runtime installed): why.
	Failed(String),
}

/// One web view: what the app asked for, and its controller once created.
struct Entry {
	/// The id the app knows it by.
	id:         WebViewId,
	/// Its container window (the controller's parent).
	frame:      windows_sys::Win32::Foundation::HWND,
	/// How it shows.
	look:       Rc<WebViewLook>,
	/// An address to load once the controller exists and the scroll script
	/// is registered ([`Entry::scripted`]).
	pending:    Option<String>,
	/// `WebView2` finished registering the scroll script (or refused it):
	/// `AddScriptToExecuteOnDocumentCreated` completes asynchronously and
	/// runs the script only in documents created after that, so loads wait
	/// in [`Entry::pending`] until then and the first page gets it too.
	scripted:   bool,
	/// Its place in points.
	rect:       DRect,
	/// Shown.
	visible:    bool,
	/// Focus was asked for and has not landed: the controller does not exist
	/// yet, or the page is not shown (`MoveFocus` fails on a hidden window).
	focus:      bool,
	/// The container has a region (rounded corners or holes).
	shaped:     bool,
	/// The controller, once created.
	controller: Option<ICoreWebView2Controller>,
	/// Its web view, once created.
	web:        Option<ICoreWebView2>,
	/// The local file it shows, if any (shared with its request handler).
	file:       Rc<RefCell<Option<Scope>>>,
	/// Key events its driver played and the page has not handled yet
	/// (shared with its accelerator key handler, which leaves them to the
	/// page).
	playing:    Rc<Cell<u32>>,
	/// Its page leaves a plain Escape to the app ([`WebViewLook::escapes`];
	/// shared with its accelerator key handler).
	escapes:    Rc<Cell<bool>>,
	/// Its page may open popups ([`WebViews::set_popups`]; shared with its
	/// new-window handler).
	popups:     Rc<Cell<bool>>,
	/// What drives its page, from its first call on.
	#[cfg(feature = "webview-drive")]
	driver:     Option<Driver>,
}

/// A removed web view waiting to be closed ([`WebViews::reap`]).
struct Retired {
	/// Its controller, if it had one.
	controller: Option<ICoreWebView2Controller>,
	/// Its container window, if it still exists.
	frame:      Option<windows_sys::Win32::Foundation::HWND>,
}

/// A window's web views.
pub struct WebViews {
	/// The environment their controllers come from.
	env:     RefCell<Env>,
	/// Every web view, created or still waiting for its controller.
	views:   RefCell<Vec<Entry>>,
	/// Removed web views, hidden and not yet closed.
	retired: RefCell<Vec<Retired>>,
	/// Stills decoded off the window's thread.
	stills:  Stills,
}

impl WebViews {
	/// None yet.
	pub fn new() -> Self {
		Self {
			env:     RefCell::new(Env::Idle),
			views:   RefCell::new(Vec::new()),
			retired: RefCell::new(Vec::new()),
			stills:  Stills::default(),
		}
	}

	/// Whether removed web views wait to be closed.
	pub fn has_retired(&self) -> bool {
		!self.retired.borrow().is_empty()
	}

	/// Adds web view `id` loading `url` at `rect` to `shared`'s window.
	pub fn create(&self, id: WebViewId, shared: &Rc<Shared>, url: &str, rect: DRect) {
		let frame = frame_window(shared.hwnd());
		self.views.borrow_mut().push(Entry {
			id,
			frame,
			look: Rc::default(),
			pending: (!url.is_empty()).then(|| url.to_owned()),
			scripted: false,
			rect,
			visible: true,
			focus: false,
			shaped: false,
			controller: None,
			web: None,
			file: Rc::default(),
			playing: Rc::default(),
			escapes: Rc::default(),
			popups: Rc::default(),
			#[cfg(feature = "webview-drive")]
			driver: None,
		});
		tracing::debug!(id = id.0, count = self.views.borrow().len(), "web view created");
		let env = std::mem::replace(&mut *self.env.borrow_mut(), Env::Creating);
		match env {
			Env::Idle => start_environment(shared),
			Env::Creating => {},
			Env::Ready(env) => {
				create_controller(shared, &env, id);
				*self.env.borrow_mut() = Env::Ready(env);
			},
			Env::Failed(error) => {
				*self.env.borrow_mut() = Env::Failed(error.clone());
				report(&Rc::downgrade(shared), id, WebViewEvent::Failed(error));
			},
		}
	}

	/// Places every web view again for a new DPI.
	pub fn rescale(&self, scale: f64) {
		let placements: Vec<_> = self
			.views
			.borrow_mut()
			.iter_mut()
			.map(|e| placement(e, scale))
			.collect();
		for (bounds, controller) in placements {
			place(&bounds, controller.as_ref());
		}
	}

	/// Shows or hides web view `id`; hiding it gives the window the focus
	/// the page held (a window that loses it by being hidden leaves the
	/// thread without a focus window).
	pub fn set_visible(&self, shared: &Shared, id: WebViewId, visible: bool) {
		let held = {
			let views = self.views.borrow();
			let Some(entry) = views.iter().find(|e| e.id == id) else {
				return;
			};
			!visible && holds_focus(entry.frame)
		};
		if held {
			shared.take_focus_back();
		}
		let (frame, visible, controller) = {
			let mut views = self.views.borrow_mut();
			let Some(entry) = views.iter_mut().find(|e| e.id == id) else {
				return;
			};
			entry.visible = visible;
			(entry.frame, shown(entry), entry.controller.clone())
		};
		show(frame, visible, controller.as_ref());
		self.settle_focus(id);
	}

	/// Moves web view `id` to `rect` (points) and, with `look`, gives it its
	/// container's region (corners, clip, holes) and input, placing it once
	/// for both; a transformed or translucent page hides. `look.scrollbars`
	/// is not applied: hiding them needs a per-document script whose
	/// `WebView2` registration id arrives asynchronously, and Windows 11's
	/// `WebView2` already draws overlay scrollbars. A page the new look hides
	/// or stops taking input gives the window the focus it held.
	pub fn update(
		&self,
		shared: &Shared,
		id: WebViewId,
		rect: DRect,
		look: Option<Rc<WebViewLook>>,
	) {
		let changed = look.is_some();
		let (bounds, controller, visible, released) = {
			let mut views = self.views.borrow_mut();
			let Some(entry) = views.iter_mut().find(|e| e.id == id) else {
				return;
			};
			let held = holds_focus(entry.frame);
			entry.rect = rect;
			if let Some(look) = look {
				entry.escapes.set(look.escapes);
				entry.look = look;
			}
			let visible = shown(entry);
			let released = held && !(visible && entry.look.interactive);
			let (bounds, controller) = placement(entry, shared.scale.get());
			(bounds, controller, visible, released)
		};
		place(&bounds, controller.as_ref());
		if changed {
			show(bounds.frame, visible, controller.as_ref());
			// SAFETY: this thread's own child window.
			unsafe { EnableWindow(bounds.frame, i32::from(bounds.look.interactive)) };
		}
		if released {
			shared.take_focus_back();
		}
		self.settle_focus(id);
	}

	/// Stacks the containers in `order`, back to front, above the ones it
	/// leaves out.
	pub fn order(&self, order: &[WebViewId]) {
		for id in order {
			let frame = self
				.views
				.borrow()
				.iter()
				.find(|e| e.id == *id)
				.map(|e| e.frame);
			if let Some(frame) = frame {
				// SAFETY: this thread's own child window; only its z-order
				// changes.
				unsafe {
					SetWindowPos(frame, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
				}
			}
		}
	}

	/// Stacks web view `id`'s container right below `above` (null: on top):
	/// where a view the WPE engine drew stood
	/// ([`wpe::Views::recover`](super::wpe::Views::recover)).
	pub fn restack(&self, id: WebViewId, above: windows_sys::Win32::Foundation::HWND) {
		let frame = self
			.views
			.borrow()
			.iter()
			.find(|e| e.id == id)
			.map(|e| e.frame);
		let Some(frame) = frame else { return };
		let after = if above.is_null() { HWND_TOP } else { above };
		// SAFETY: this thread's own child window; only its z-order changes.
		unsafe {
			SetWindowPos(frame, after, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
		}
	}

	/// Takes a still of web view `id`'s page (`CapturePreview` as PNG, decoded
	/// on the user pool, delivered through [`WM_WEBVIEW`]). Nothing while
	/// its controller is still being created.
	pub fn snapshot(&self, shared: &Shared, id: WebViewId) {
		let views = self.views.borrow();
		let Some(web) = views
			.iter()
			.find(|e| e.id == id)
			.and_then(|e| e.web.clone())
		else {
			return;
		};
		drop(views);
		let _span = tracing::debug_span!("webview_snapshot", id = id.0).entered();
		// SAFETY: a stream over memory it owns and frees on release.
		let stream = match unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) } {
			Ok(stream) => stream,
			Err(e) => {
				tracing::warn!(code = e.code().0, error = %e, "cannot create the capture stream");
				return;
			},
		};
		let stills = Arc::clone(&self.stills);
		let hwnd = shared.hwnd() as isize;
		let kept = stream.clone();
		let handler = CapturePreviewCompletedHandler::create(Box::new(move |result| {
			if let Err(e) = result {
				tracing::debug!(id = id.0, error = %e, "web view capture failed");
				return Ok(());
			}
			let Some(png) = stream_bytes(&kept) else {
				tracing::warn!(id = id.0, "cannot read the web view capture");
				return Ok(());
			};
			decode_later(Arc::clone(&stills), hwnd, id, png);
			Ok(())
		}));
		// SAFETY: a live web view on its own thread; the handler runs later
		// on this thread.
		let started = unsafe {
			web.CapturePreview(COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, &stream, &handler)
		};
		if let Err(e) = started {
			tracing::debug!(id = id.0, error = %e, "cannot start the web view capture");
		}
	}

	/// Delivers `png`, a still of web view `id`'s page taken by another
	/// engine (an ABKit host's capture), as this one's own: decoded on the
	/// user pool, then from [`WM_WEBVIEW`].
	pub fn deliver_png(&self, shared: &Shared, id: WebViewId, png: Vec<u8>) {
		decode_later(Arc::clone(&self.stills), shared.hwnd() as isize, id, png);
	}

	/// Delivers the stills decoded meanwhile (`WM_WEBVIEW`).
	pub fn deliver_stills(&self, shared: &Shared) {
		let stills = std::mem::take(&mut *self.stills.lock());
		for (id, still) in stills {
			shared.dispatch(Event::WebView { id, event: WebViewEvent::Snapshot(still) });
		}
	}

	/// Whether web view `id`'s page may open the popups the user asks it for
	/// ([`is_popup`]) in windows of `WebView2`'s own; else they are reported,
	/// as every other new window is ([`WebViewEvent::NewWindow`]).
	pub fn set_popups(&self, id: WebViewId, on: bool) {
		if let Some(entry) = self.views.borrow().iter().find(|e| e.id == id) {
			entry.popups.set(on);
		}
	}

	/// Loads `url` in web view `id`.
	pub fn navigate(&self, id: WebViewId, url: &str) {
		let mut views = self.views.borrow_mut();
		let Some(entry) = views.iter_mut().find(|e| e.id == id) else {
			return;
		};
		match &entry.web {
			Some(web) if entry.scripted => load(web, id, &entry.file, url),
			_ => entry.pending = Some(url.to_owned()),
		}
	}

	/// Moves web view `id` through its history, reloads or stops it.
	pub fn go(&self, id: WebViewId, nav: WebNav) {
		let views = self.views.borrow();
		let Some(web) = views
			.iter()
			.find(|e| e.id == id)
			.and_then(|e| e.web.as_ref())
		else {
			return;
		};
		// SAFETY: a live web view on its own thread.
		let result = unsafe {
			match nav {
				WebNav::Back => web.GoBack(),
				WebNav::Forward => web.GoForward(),
				WebNav::Reload => web.Reload(),
				WebNav::Stop => web.Stop(),
			}
		};
		if let Err(e) = result {
			tracing::debug!(id = id.0, nav = ?nav, error = %e, "web view navigation command failed");
		}
	}

	/// Opens web view `id`'s `DevTools` in a window of their own
	/// (`OpenDevToolsWindow`); a page whose controller is not made yet
	/// cannot have them.
	pub fn inspect(&self, id: WebViewId) -> Option<WebInspector> {
		// Cloned out of the borrow: the window may activate as it opens.
		let web = {
			let views = self.views.borrow();
			let entry = views.iter().find(|e| e.id == id)?;
			entry.web.clone()
		};
		let Some(web) = web else {
			return Some(WebInspector::Unavailable(
				stencil_i18n::tr!("webview.inspector.windows_opening").into_owned(),
			));
		};
		tracing::debug!(id = id.0, "web view DevTools opening");
		// SAFETY: a live web view on its own thread.
		if let Err(e) = unsafe { web.OpenDevToolsWindow() } {
			tracing::warn!(id = id.0, error = %e, "web view DevTools did not open");
			return Some(WebInspector::Unavailable(stencil_i18n::tr!(
				"webview.inspector.windows_failed",
				reason = e.to_string(),
			)));
		}
		None
	}

	/// Runs `op` on web view `id`'s page, driving it from now on; `None`
	/// when the answer follows as [`WebViewEvent::Answer`]. Calls made before
	/// its controller exists wait for it.
	#[cfg(feature = "webview-drive")]
	pub fn call(
		&self,
		shared: &Rc<Shared>,
		id: WebViewId,
		call: u64,
		op: WebCall,
	) -> Option<Result<WebAnswer, String>> {
		if let Env::Failed(why) = &*self.env.borrow() {
			return Some(Err(why.clone()));
		}
		let (driver, web) = {
			let mut views = self.views.borrow_mut();
			let Some(entry) = views.iter_mut().find(|e| e.id == id) else {
				tracing::debug!(id = id.0, call, "web call refused: no such web view");
				return Some(Err(format!("no web view {}", id.0)));
			};
			if let Some(driver) = &entry.driver {
				(driver.clone(), None)
			} else {
				let driver = Driver::new(
					id,
					Rc::downgrade(shared),
					Rc::clone(&entry.file),
					Rc::clone(&entry.playing),
				);
				entry.driver = Some(driver.clone());
				(driver, entry.web.clone())
			}
		};
		// A page driven after its controller arrived starts at once; else
		// `attach` starts it.
		if let Some(web) = web {
			driver.attach(&web);
		}
		driver.call(call, op)
	}

	/// Fails the calls waiting for web view `id`'s controller, which will
	/// not come (`why`).
	#[cfg(feature = "webview-drive")]
	fn fail_calls(&self, id: WebViewId, why: &str) {
		let driver = self
			.views
			.borrow()
			.iter()
			.find(|e| e.id == id)
			.and_then(|e| e.driver.clone());
		if let Some(driver) = driver {
			driver.fail(why);
		}
	}

	/// Gives web view `id` keyboard focus, or hands it back to the window.
	/// A request the page cannot take yet (no controller, not shown) waits
	/// ([`Self::settle_focus`]).
	pub fn focus(&self, shared: &Shared, id: WebViewId, on: bool) {
		let held = {
			let mut views = self.views.borrow_mut();
			let Some(entry) = views.iter_mut().find(|e| e.id == id) else {
				return;
			};
			entry.focus = on;
			!on && holds_focus(entry.frame)
		};
		if held {
			shared.take_focus_back();
		}
		if on {
			self.settle_focus(id);
		}
	}

	/// Moves keyboard focus into web view `id` when the app asked for it and
	/// its page can take it: `MoveFocus` fails on a hidden page, so a
	/// request made then waits for the page to show.
	fn settle_focus(&self, id: WebViewId) {
		let controller = {
			let mut views = self.views.borrow_mut();
			let Some(entry) = views.iter_mut().find(|e| e.id == id) else {
				return;
			};
			if !entry.focus || !shown(entry) || !entry.look.interactive {
				return;
			}
			let Some(controller) = entry.controller.clone() else {
				return;
			};
			entry.focus = false;
			controller
		};
		// SAFETY: a live controller on its own thread, called with no borrow
		// held: its focus event reaches the app from here.
		let moved = unsafe { controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
		if let Err(e) = moved {
			tracing::debug!(id = id.0, error = %e, "cannot move focus into the web view");
		}
	}

	/// Removes web view `id`: hidden at once (giving the window the focus it
	/// held, since destroying a window that has it leaves the thread without
	/// a focus window), closed by [`Self::reap`] once the callbacks on the
	/// stack have returned.
	pub fn destroy(&self, shared: &Shared, id: WebViewId) {
		let entry = {
			let mut views = self.views.borrow_mut();
			let Some(at) = views.iter().position(|e| e.id == id) else {
				return;
			};
			views.swap_remove(at)
		};
		tracing::debug!(id = id.0, "web view destroyed");
		if holds_focus(entry.frame) {
			shared.take_focus_back();
		}
		let Some(controller) = entry.controller else {
			// SAFETY: this thread's own child window, destroyed once.
			unsafe { DestroyWindow(entry.frame) };
			return;
		};
		// SAFETY: this thread's own child window and live controller.
		unsafe {
			ShowWindow(entry.frame, SW_HIDE);
			let _ = controller.SetIsVisible(false);
		}
		self.retire(shared, Retired { controller: Some(controller), frame: Some(entry.frame) });
	}

	/// Queues `retired` to be closed from the window's message loop.
	fn retire(&self, shared: &Shared, retired: Retired) {
		self.retired.borrow_mut().push(retired);
		shared.post_webview();
	}

	/// Closes the removed web views (`WM_WEBVIEW`): `Close` is synchronous
	/// and pumps messages, so never inside a `WebView2` callback (an
	/// accelerator key that closes its own block) or an app callback.
	pub fn reap(&self) {
		let retired = std::mem::take(&mut *self.retired.borrow_mut());
		let _span = tracing::debug_span!("webview_reap", count = retired.len()).entered();
		for retired in &retired {
			close(retired.controller.as_ref(), retired.frame);
		}
	}

	/// Removes every web view (the window is going).
	pub fn close_all(&self) {
		let views = std::mem::take(&mut *self.views.borrow_mut());
		let _span = tracing::debug_span!("webview_close_all", count = views.len()).entered();
		for entry in &views {
			close(entry.controller.as_ref(), Some(entry.frame));
		}
		self.reap();
	}
}

/// Loads `url` in `web` (view `id`): a `file:` URL through the view's
/// private origin, with read access to that file only ([`Scope`]); the
/// media page for video and audio.
fn load(web: &ICoreWebView2, id: WebViewId, file: &RefCell<Option<Scope>>, url: &str) {
	let scope = Scope::of(id, url);
	let target = scope
		.as_ref()
		.map_or_else(|| HSTRING::from(url), Scope::start);
	tracing::debug!(id = id.0, local_file = scope.is_some(), "web view load");
	*file.borrow_mut() = scope;
	// SAFETY: a live web view on its own thread.
	if let Err(e) = unsafe { web.Navigate(&target) } {
		tracing::debug!(id = id.0, code = e.code().0, error = %e, "web view navigation failed");
	}
}

/// Closes a web view's `controller`, if it has one, and destroys its
/// container `frame`, if it still exists.
fn close(
	controller: Option<&ICoreWebView2Controller>,
	frame: Option<windows_sys::Win32::Foundation::HWND>,
) {
	if let Some(controller) = controller {
		// SAFETY: a live controller on its own thread; closing ends it.
		if let Err(e) = unsafe { controller.Close() } {
			tracing::debug!(error = %e, "cannot close the web view controller");
		}
	}
	if let Some(frame) = frame {
		// SAFETY: this thread's own child window, destroyed once.
		unsafe { DestroyWindow(frame) };
	}
}

/// Whether the keyboard focus is in `frame` (its page).
pub(super) fn holds_focus(frame: windows_sys::Win32::Foundation::HWND) -> bool {
	// SAFETY: plain queries of this thread's focus and a child window.
	unsafe {
		let focus = GetFocus();
		!focus.is_null() && (focus == frame || IsChild(frame, focus) != 0)
	}
}

/// A hidden container child window of `parent` for one web view's page.
pub(super) fn frame_window(
	parent: windows_sys::Win32::Foundation::HWND,
) -> windows_sys::Win32::Foundation::HWND {
	thread_local! {
		/// The container class is registered on this thread.
		static REGISTERED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
	}
	// SAFETY: registering a plain class (default window procedure) once per
	// thread, then creating a child of this thread's window.
	unsafe {
		let instance = GetModuleHandleW(std::ptr::null());
		if !REGISTERED.get() {
			let class = WNDCLASSW {
				lpfnWndProc: Some(DefWindowProcW),
				hInstance: instance,
				lpszClassName: FRAME_CLASS.0,
				..std::mem::zeroed()
			};
			RegisterClassW(&raw const class);
			REGISTERED.set(true);
		}
		let frame = CreateWindowExW(
			0,
			FRAME_CLASS.0,
			std::ptr::null(),
			WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
			0,
			0,
			0,
			0,
			parent,
			std::ptr::null_mut(),
			instance,
			std::ptr::null(),
		);
		if frame.is_null() {
			tracing::warn!(
				error = %std::io::Error::last_os_error(),
				"cannot create the web view container window"
			);
		}
		frame
	}
}

/// Whether `entry` shows: the app shows it and its look is one an HWND can
/// take (untransformed, opaque).
fn shown(entry: &Entry) -> bool {
	entry.visible && entry.look.transform.is_none() && entry.look.alpha >= 1.0
}

/// Shows `entry`'s container while [`shown`].
fn show(
	frame: windows_sys::Win32::Foundation::HWND,
	shown: bool,
	controller: Option<&ICoreWebView2Controller>,
) {
	// SAFETY: this thread's own child window.
	unsafe { ShowWindow(frame, if shown { SW_SHOWNA } else { SW_HIDE }) };
	if let Some(controller) = controller {
		// SAFETY: a live controller on its own thread.
		let _ = unsafe { controller.SetIsVisible(shown) };
	}
}

/// Places `entry`'s container at the part of its page its clip leaves (the
/// window's pixels), the page inside it, and shapes the container to the
/// page's corners minus its holes.
fn placement(entry: &mut Entry, scale: f64) -> (Placement, Option<ICoreWebView2Controller>) {
	(
		Placement::new(entry.frame, entry.rect, &entry.look, &mut entry.shaped, scale),
		entry.controller.clone(),
	)
}

fn place(bounds: &Placement, controller: Option<&ICoreWebView2Controller>) {
	let page = bounds.apply();
	if let Some(controller) = controller {
		// A uniformly scaled page is a page zoom: WebView2 keeps the layout
		// viewport at the bounds over the zoom and maps input itself, so the
		// scale and the page's own zoom multiply. Set only when it changes
		// (each change re-renders the page).
		let want = bounds.look.zoom * bounds.look.page_zoom;
		let mut current = 1.0;
		// SAFETY: a live controller on its own thread.
		unsafe {
			let _ = controller.SetBounds(page);
			let _ = controller.ZoomFactor(&mut current);
			if (current - want).abs() > 1e-6 {
				let _ = controller.SetZoomFactor(want);
			}
		}
	}
}

/// Native placement detached from the view table before SetWindowPos
/// synchronously dispatches window messages.
pub(super) struct Placement {
	pub(super) frame: windows_sys::Win32::Foundation::HWND,
	rect:             DRect,
	pub(super) look:  Rc<WebViewLook>,
	region:           Region,
	scale:            f64,
}

#[derive(Clone, Copy)]
enum Region {
	Keep,
	Clear,
	Set,
}

impl Placement {
	pub(super) fn new(
		frame: windows_sys::Win32::Foundation::HWND,
		rect: DRect,
		look: &Rc<WebViewLook>,
		shaped: &mut bool,
		scale: f64,
	) -> Self {
		let shape = look.radius.to_array().iter().any(|r| *r > 0.0) || !look.holes.is_empty();
		let region = match (std::mem::replace(shaped, shape), shape) {
			(_, true) => Region::Set,
			(true, false) => Region::Clear,
			(false, false) => Region::Keep,
		};
		Self { frame, rect, look: Rc::clone(look), region, scale }
	}

	pub(super) fn apply(&self) -> RECT {
		arrange(self.frame, self.rect, &self.look, self.region, self.scale)
	}
}

/// Places a web view's container `frame` at the part of its page (`rect`,
/// points) that `look`'s clip leaves (the window's pixels at `scale`), and
/// shapes it to the page's corners minus its holes (`shaped`: it has a
/// region). Returns the page's box inside the container, in pixels.
fn arrange(
	frame: windows_sys::Win32::Foundation::HWND,
	rect: DRect,
	look: &WebViewLook,
	region: Region,
	scale: f64,
) -> RECT {
	let px = |v: f64| (v * scale).round() as i32;
	let r = rect;
	let shown = look.clip.map(Rect::as_drect).map_or(r, |c| r.intersect(&c));
	let (left, top) = (px(shown.x), px(shown.y));
	// SAFETY: this thread's own child window.
	unsafe {
		SetWindowPos(
			frame,
			std::ptr::null_mut(),
			left,
			top,
			px(shown.x + shown.w) - left,
			px(shown.y + shown.h) - top,
			SWP_NOZORDER | SWP_NOACTIVATE,
		);
	}
	let page = RECT {
		left:   px(r.x) - left,
		top:    px(r.y) - top,
		right:  px(r.x + r.w.max(0.0)) - left,
		bottom: px(r.y + r.h.max(0.0)) - top,
	};
	// SAFETY: regions created here are handed to the window (which owns
	// them from `SetWindowRgn`) or deleted.
	unsafe {
		match region {
			Region::Keep => return page,
			Region::Clear => {
				SetWindowRgn(frame, std::ptr::null_mut(), 1);
				return page;
			},
			Region::Set => {},
		}
		let scaled = look.radius * look.zoom;
		let radius = scaled.to_array().map(px);
		let region = rounded_region(page, radius);
		for hole in &look.holes {
			let h = hole.rect.as_drect();
			let cut = rounded_region(
				RECT {
					left:   px(h.x) - left,
					top:    px(h.y) - top,
					right:  px(h.x + h.w) - left,
					bottom: px(h.y + h.h) - top,
				},
				{
					let radius = hole.radius;
					radius.to_array().map(px)
				},
			);
			CombineRgn(region, region, cut, RGN_DIFF);
			DeleteObject(cut);
		}
		SetWindowRgn(frame, region, 1);
	}
	page
}

/// A GDI region of `r` with corner radii `radius` (top-left, top-right,
/// bottom-right, bottom-left, pixels): the rounded rectangle of the largest
/// radius, with the square corners added back.
///
/// # Safety
/// The caller owns the returned region.
unsafe fn rounded_region(r: RECT, radius: [i32; 4]) -> HRGN {
	let max = radius.iter().copied().max().unwrap_or(0);
	// SAFETY: plain GDI region calls; temporaries are deleted.
	unsafe {
		if max <= 0 {
			return CreateRectRgn(r.left, r.top, r.right, r.bottom);
		}
		let d = max * 2;
		let region = CreateRoundRectRgn(r.left, r.top, r.right + 1, r.bottom + 1, d, d);
		let corners = [
			(r.left, r.top, r.left + max, r.top + max),
			(r.right - max, r.top, r.right, r.top + max),
			(r.right - max, r.bottom - max, r.right, r.bottom),
			(r.left, r.bottom - max, r.left + max, r.bottom),
		];
		for (square, (l, t, rr, b)) in radius.iter().map(|v| *v <= 0).zip(corners) {
			if square {
				let fill = CreateRectRgn(l, t, rr, b);
				CombineRgn(region, region, fill, RGN_OR);
				DeleteObject(fill);
			}
		}
		let bounds = CreateRectRgn(r.left, r.top, r.right, r.bottom);
		CombineRgn(region, region, bounds, RGN_AND);
		DeleteObject(bounds);
		region
	}
}

/// The bytes `stream` (over an `HGLOBAL`) holds.
fn stream_bytes(stream: &windows::Win32::System::Com::IStream) -> Option<Vec<u8>> {
	// SAFETY: the stream is over memory `CreateStreamOnHGlobal` allocated;
	// it stays alive (the stream holds it) while locked and copied.
	unsafe {
		let global = GetHGlobalFromStream(stream).ok()?;
		let size = GlobalSize(global.0);
		let data = GlobalLock(global.0);
		if data.is_null() {
			return None;
		}
		let bytes = std::slice::from_raw_parts(data.cast::<u8>(), size).to_vec();
		GlobalUnlock(global.0);
		Some(bytes)
	}
}

/// Decodes `png`, a still of web view `id`'s page, on the user pool into
/// `stills`, and posts [`WM_WEBVIEW`] to window `hwnd` to deliver it.
fn decode_later(stills: Stills, hwnd: isize, id: WebViewId, png: Vec<u8>) {
	pool(Qos::User).spawn(move || {
		let _span =
			tracing::debug_span!("webview_still_decode", id = id.0, bytes = png.len()).entered();
		let Some(still) = decode(&png) else {
			return;
		};
		stills.lock().push((id, still));
		// SAFETY: posting to the app's window, which drains the queue.
		unsafe { PostMessageW(hwnd as _, WM_WEBVIEW, 0, 0) };
	});
}

/// A PNG still as premultiplied RGBA.
fn decode(png: &[u8]) -> Option<WebViewSnapshot> {
	let image = stencil_image::decode(stencil_image::Format::Png, png, stencil_image::Limits::NONE)
		.inspect_err(|e| tracing::warn!(error = %e, "cannot decode the web view capture"))
		.ok()?;
	let mut rgba = Vec::with_capacity(image.pixels.len() * 4);
	for p in &image.pixels {
		rgba.extend_from_slice(&p.premultiply().0);
	}
	Some(WebViewSnapshot { width: image.width, height: image.height, rgba })
}

/// Delivers `event` about web view `id` to the window's app, if it is open
/// (queued while an app callback runs).
pub(super) fn report(shared: &Weak<Shared>, id: WebViewId, event: WebViewEvent) {
	if let Some(shared) = shared.upgrade() {
		let _callback = web_callback();
		shared.dispatch(Event::WebView { id, event });
	}
}

/// Whether the `WebView2` runtime is installed (an evergreen one, as
/// [`start_environment`] uses), asked once per process.
pub fn installed() -> bool {
	static INSTALLED: LazyLock<bool> = LazyLock::new(|| {
		let mut version = PWSTR::null();
		// SAFETY: a query writing a string it allocates (or null, with no
		// runtime) to `version`, which `take_pwstr` frees.
		let asked =
			unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &raw mut version) };
		let version = take_pwstr(version);
		match asked {
			Ok(()) if !version.is_empty() => {
				tracing::debug!(version = %version, "WebView2 is installed");
				true
			},
			Ok(()) => {
				tracing::debug!("WebView2 is not installed");
				false
			},
			Err(error) => {
				tracing::debug!(error = %error, "WebView2 is not installed");
				false
			},
		}
	});
	*INSTALLED
}

/// Starts creating the window's environment; every web view waiting then
/// gets its controller (or the failure).
fn start_environment(shared: &Rc<Shared>) {
	tracing::debug!("starting the web view environment");
	let weak = Rc::downgrade(shared);
	let data = stencil_os::user::Env::current()
		.state_dir(&crate::app_identity().id)
		.map(|dir| HSTRING::from(dir.join("WebView2").as_os_str()));
	let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
		move |result, env: Option<ICoreWebView2Environment>| {
			let Some(shared) = weak.upgrade() else {
				return Ok(());
			};
			let env = result.and_then(|()| env.ok_or_else(windows::core::Error::empty));
			environment_ready(&shared, env);
			Ok(())
		},
	));
	let folder = data.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr()));
	// SAFETY: `folder` outlives the call (WebView2 copies it); the handler
	// runs later on this thread.
	let started = unsafe {
		CreateCoreWebView2EnvironmentWithOptions(
			PCWSTR::null(),
			folder,
			None::<&ICoreWebView2EnvironmentOptions>,
			&handler,
		)
	};
	if let Err(error) = started {
		environment_ready(shared, Err(error));
	}
}

/// The environment is ready (or failed): every web view waiting gets its
/// controller (or the failure).
fn environment_ready(shared: &Rc<Shared>, env: windows::core::Result<ICoreWebView2Environment>) {
	let waiting: Vec<WebViewId> = shared
		.webviews
		.views
		.borrow()
		.iter()
		.filter(|e| e.controller.is_none())
		.map(|e| e.id)
		.collect();
	match env {
		Ok(env) => {
			tracing::debug!(waiting = waiting.len(), "web view environment ready");
			for &id in &waiting {
				create_controller(shared, &env, id);
			}
			*shared.webviews.env.borrow_mut() = Env::Ready(env);
		},
		Err(error) => {
			tracing::error!(
				code = error.code().0,
				error = %error,
				waiting = waiting.len(),
				"cannot create the web view environment"
			);
			let message = format!("WebView2 is unavailable: {}", error.message());
			*shared.webviews.env.borrow_mut() = Env::Failed(message.clone());
			let weak = Rc::downgrade(shared);
			for id in waiting {
				#[cfg(feature = "webview-drive")]
				shared.webviews.fail_calls(id, &message);
				report(&weak, id, WebViewEvent::Failed(message.clone()));
			}
		},
	}
}

/// Asks `env` for web view `id`'s controller, attached once it arrives.
fn create_controller(shared: &Rc<Shared>, env: &ICoreWebView2Environment, id: WebViewId) {
	let weak = Rc::downgrade(shared);
	let later = weak.clone();
	let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
		move |result, controller: Option<ICoreWebView2Controller>| {
			let weak = &later;
			let controller = result.and_then(|()| controller.ok_or_else(windows::core::Error::empty));
			match controller {
				Ok(controller) => attach(weak, id, controller),
				Err(error) => {
					tracing::error!(
						id = id.0,
						code = error.code().0,
						error = %error,
						"cannot create the web view controller"
					);
					#[cfg(feature = "webview-drive")]
					if let Some(shared) = weak.upgrade() {
						shared.webviews.fail_calls(id, &error.message());
					}
					report(weak, id, WebViewEvent::Failed(error.message()));
				},
			}
			Ok(())
		},
	));
	let Some(parent) = shared
		.webviews
		.views
		.borrow()
		.iter()
		.find(|e| e.id == id)
		.map(|e| e.frame)
	else {
		return;
	};
	// SAFETY: this thread's container window; the handler runs later on
	// this thread.
	let started = unsafe { env.CreateCoreWebView2Controller(HWND(parent), &handler) };
	if let Err(error) = started {
		tracing::error!(
			id = id.0,
			code = error.code().0,
			error = %error,
			"cannot start creating the web view controller"
		);
		#[cfg(feature = "webview-drive")]
		shared.webviews.fail_calls(id, &error.message());
		report(&weak, id, WebViewEvent::Failed(error.message()));
	}
}

/// Web view `id`'s controller arrived: subscribes to what it reports, then
/// applies what the app asked for meanwhile. A web view destroyed meanwhile
/// has its controller closed once this callback has returned.
fn attach(weak: &Weak<Shared>, id: WebViewId, controller: ICoreWebView2Controller) {
	let Some(shared) = weak.upgrade() else {
		// The window is gone: its message loop has ended, so this is the
		// last chance to close it.
		// SAFETY: a live controller on its own thread.
		let _ = unsafe { controller.Close() };
		return;
	};
	let orphan = |controller: ICoreWebView2Controller| {
		shared
			.webviews
			.retire(&shared, Retired { controller: Some(controller), frame: None });
	};
	// SAFETY: a live controller on its own thread.
	let web = match unsafe { controller.CoreWebView2() } {
		Ok(web) => web,
		Err(e) => {
			tracing::error!(
				id = id.0,
				code = e.code().0,
				error = %e,
				"the controller has no web view"
			);
			#[cfg(feature = "webview-drive")]
			shared.webviews.fail_calls(id, "the page did not open");
			return;
		},
	};
	let (file, popups, keys) = {
		let views = shared.webviews.views.borrow();
		let Some(entry) = views.iter().find(|e| e.id == id) else {
			drop(views);
			tracing::debug!(id = id.0, "web view destroyed before its controller arrived");
			orphan(controller);
			return;
		};
		(Rc::clone(&entry.file), Rc::clone(&entry.popups), PageKeys {
			frame:   entry.frame,
			playing: Rc::clone(&entry.playing),
			escapes: Rc::clone(&entry.escapes),
		})
	};
	let subscribed = subscribe(weak, id, &controller, &web, file, popups, keys);
	if let Err(e) = &subscribed {
		tracing::warn!(id = id.0, code = e.code().0, error = %e, "WebView2 refused its handlers");
		report(
			weak,
			id,
			WebViewEvent::Failed(stencil_i18n::tr!("webview.windows_handlers").into_owned()),
		);
	}
	#[cfg(feature = "webview-drive")]
	let driver;
	let (pending, file, bounds, controller, visible) = {
		let mut views = shared.webviews.views.borrow_mut();
		let Some(entry) = views.iter_mut().find(|e| e.id == id) else {
			drop(views);
			tracing::debug!(id = id.0, "web view destroyed while attaching");
			orphan(controller);
			return;
		};
		tracing::debug!(id = id.0, "web view controller attached");
		entry.controller = Some(controller);
		entry.web = Some(web.clone());
		// Without its handlers no registration completes: nothing to wait for.
		entry.scripted |= subscribed.is_err();
		let (bounds, controller) = placement(entry, shared.scale.get());
		let visible = shown(entry);
		#[cfg(feature = "webview-drive")]
		{
			driver = entry.driver.clone();
		}
		// Until the scroll script is registered the address waits
		// ([`script_registered`] loads it).
		let pending = if entry.scripted {
			entry.pending.take()
		} else {
			None
		};
		(pending, Rc::clone(&entry.file), bounds, controller, visible)
	};
	place(&bounds, controller.as_ref());
	show(bounds.frame, visible, controller.as_ref());
	// A page driven before its controller arrived gets its driver's scripts
	// before its first load.
	#[cfg(feature = "webview-drive")]
	if let Some(driver) = driver {
		driver.attach(&web);
	}
	if let Some(url) = pending {
		load(&web, id, &file, &url);
	}
	shared.webviews.settle_focus(id);
}

/// What a web view's focus and accelerator key handlers read of its [`Entry`].
struct PageKeys {
	/// [`Entry::frame`].
	frame:   windows_sys::Win32::Foundation::HWND,
	/// [`Entry::playing`].
	playing: Rc<Cell<u32>>,
	/// [`Entry::escapes`].
	escapes: Rc<Cell<bool>>,
}

/// `GotFocus` carries no cause. Check the button state and hit window of
/// the message being handled, not where the cursor has moved since.
fn pressed_in(frame: windows_sys::Win32::Foundation::HWND) -> bool {
	// SAFETY: queries of the current thread's input queue and window tree.
	unsafe {
		if ![VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]
			.into_iter()
			.any(|key| GetKeyState(i32::from(key)) < 0)
		{
			return false;
		}
		let (x, y) = input::lparam_point(GetMessagePos() as isize);
		let hit = WindowFromPoint(POINT { x, y });
		hit == frame || IsChild(frame, hit) != 0
	}
}

/// Whether accelerator key `vk` of a page that leaves Escape to the app
/// ([`WebViewLook::escapes`]) is the app's before it is the page's: a ⌃ or ⌥
/// chord, a function key or a plain Escape, as on Linux.
fn app_first(vk: u32) -> bool {
	let held = input::held();
	held.ctrl
		|| held.alt
		|| (u32::from(VK_F1)..=u32::from(VK_F24)).contains(&vk)
		|| (vk == u32::from(VK_ESCAPE) && !held.shift)
}

/// Reports `web`'s title, address, loading, failures, history, focus and
/// new-window requests as web view `id`'s events, routes its accelerator
/// keys through the window first, serves its private origin from `file`, and
/// leaves its popups to `WebView2` while `popups` ([`Entry::popups`]).
fn subscribe(
	weak: &Weak<Shared>,
	id: WebViewId,
	controller: &ICoreWebView2Controller,
	web: &ICoreWebView2,
	file: Rc<RefCell<Option<Scope>>>,
	popups: Rc<Cell<bool>>,
	keys: PageKeys,
) -> windows::core::Result<()> {
	let mut token = 0_i64;
	let w = weak.clone();
	let title = DocumentTitleChangedEventHandler::create(Box::new(move |web, _| {
		if let Some(web) = web {
			let mut text = PWSTR::null();
			// SAFETY: WebView2 allocates the string; `take_pwstr` frees it.
			unsafe { web.DocumentTitle(&mut text)? };
			report(&w, id, WebViewEvent::Title(take_pwstr(text)));
		}
		Ok(())
	}));
	let w = weak.clone();
	let scope = Rc::clone(&file);
	let source = SourceChangedEventHandler::create(Box::new(move |web, _| {
		if let Some(web) = web {
			let mut text = PWSTR::null();
			// SAFETY: as above.
			unsafe { web.Source(&mut text)? };
			let source = take_pwstr(text);
			let source = match scope.borrow().as_ref() {
				Some(scope) => scope.shown(source),
				None => source,
			};
			report(&w, id, WebViewEvent::Url(source));
		}
		Ok(())
	}));
	let resource = WebResourceRequestedEventHandler::create(Box::new(move |web, args| {
		let (Some(web), Some(args)) = (web, args) else {
			return Ok(());
		};
		let mut uri = PWSTR::null();
		let mut range = PWSTR::null();
		// SAFETY: plain reads of the event's request; a missing `Range`
		// header is an error, read as none.
		let (uri, range) = unsafe {
			let request = args.Request()?;
			request.Uri(&mut uri)?;
			let range = request
				.Headers()
				.and_then(|h| h.GetHeader(windows::core::w!("Range"), &mut range))
				.ok()
				.map(|()| take_pwstr(range));
			(take_pwstr(uri), range)
		};
		// A driven page's `*` filter routes every request here too: only
		// the private origin's, and local pages' documents, are this
		// handler's to answer.
		let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
		// SAFETY: a plain read of the event's arguments.
		unsafe { args.ResourceContext(&mut context)? };
		let answer = if Scope::owns(id, &uri) {
			match file.borrow().as_ref() {
				Some(scope) => scope.answer(&uri, range.as_deref()),
				None => super::webfile::Answer::Refused,
			}
		} else if context == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT
			&& let Some(answer) = super::webfile::unnamed_utf8(&uri)
		{
			answer
		} else {
			return Ok(());
		};
		let (status, reason, headers, body) = answer.parts();
		// SAFETY: builds the response on the web view's own environment
		// and hands it to the event, on the web view's thread.
		unsafe {
			let env = web.cast::<ICoreWebView2_2>()?.Environment()?;
			let response = env.CreateWebResourceResponse(
				body.as_ref(),
				status,
				&HSTRING::from(reason),
				&HSTRING::from(headers),
			)?;
			args.SetResponse(&response)?;
		}
		Ok(())
	}));
	let w = weak.clone();
	let failed = ProcessFailedEventHandler::create(Box::new(move |_, args| {
		if let Some(args) = args {
			let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
			let mut exit_code = 0_i32;
			// SAFETY: plain reads of the event's arguments; the exit code is
			// on a second interface, which older runtimes lack.
			unsafe {
				args.ProcessFailedKind(&mut kind)?;
				if let Ok(args) = args.cast::<ICoreWebView2ProcessFailedEventArgs2>() {
					let _ = args.ExitCode(&mut exit_code);
				}
			}
			tracing::warn!(id = id.0, kind = kind.0, exit_code, "web view process failed");
			// The page's renderer or the whole browser is gone (or hung):
			// the view shows nothing more until a reload, as when WebKit's
			// web process ends. A GPU or utility process WebView2 restarts
			// itself, and a subframe's renderer, leave the page standing.
			let message = match kind {
				COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
				| COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => {
					Some(stencil_i18n::tr!("webview.crashed"))
				},
				COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE => {
					Some(stencil_i18n::tr!("webview.stalled"))
				},
				_ => None,
			};
			if let Some(message) = message {
				report(&w, id, WebViewEvent::Gone(message.into_owned()));
			}
		}
		Ok(())
	}));
	let w = weak.clone();
	let starting = NavigationStartingEventHandler::create(Box::new(move |_, _| {
		report(&w, id, WebViewEvent::Progress(0.1));
		Ok(())
	}));
	let w = weak.clone();
	let loading = ContentLoadingEventHandler::create(Box::new(move |_, _| {
		report(&w, id, WebViewEvent::Progress(0.5));
		Ok(())
	}));
	let w = weak.clone();
	let completed = NavigationCompletedEventHandler::create(Box::new(move |web, args| {
		let mut failed = false;
		if let Some(args) = args {
			let mut success = BOOL::default();
			let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
			// SAFETY: plain reads of the event's arguments.
			unsafe {
				args.IsSuccess(&mut success)?;
				args.WebErrorStatus(&mut status)?;
			}
			// A server's error page (HTTP 4xx, 5xx) still loads and shows,
			// though WebView2 calls it unsuccessful; WebKit fails no load on
			// its status either.
			let mut http = 0_i32;
			if status == COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN
				&& let Ok(args) = args.cast::<ICoreWebView2NavigationCompletedEventArgs2>()
			{
				// SAFETY: a plain read on a newer runtime's interface.
				let _ = unsafe { args.HttpStatusCode(&mut http) };
			}
			// Cancelled: another navigation replaced it. Aborted: the
			// response became a download, and the page it would have
			// replaced stays.
			let quiet = status == COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED
				|| status == COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED
				|| http >= 400;
			if !success.as_bool() && !quiet {
				failed = true;
				tracing::debug!(id = id.0, status = status.0, "web view navigation failed to load");
				report(
					&w,
					id,
					WebViewEvent::Failed(stencil_i18n::tr!(
						"webview.windows_load_failed",
						status = status.0,
					)),
				);
			}
		}
		// WebView2 says nothing of a navigation's first paint: its load
		// finishing stands in.
		if !failed {
			report(&w, id, WebViewEvent::Painted);
		}
		report(&w, id, WebViewEvent::Progress(1.0));
		if let Some(web) = web {
			report(&w, id, history(&web)?);
		}
		Ok(())
	}));
	let w = weak.clone();
	let changed = HistoryChangedEventHandler::create(Box::new(move |web, _| {
		if let Some(web) = web {
			report(&w, id, history(&web)?);
		}
		Ok(())
	}));
	let w = weak.clone();
	let favicon = FaviconChangedEventHandler::create(Box::new(move |web, _| {
		if let Some(web) = web {
			let mut uri = PWSTR::null();
			// SAFETY: a plain read on the live web view that raised the event;
			// `take_pwstr` frees the string.
			unsafe { web.cast::<ICoreWebView2_15>()?.FaviconUri(&mut uri)? };
			report(&w, id, WebViewEvent::Icon(take_pwstr(uri)));
		}
		Ok(())
	}));
	let w = weak.clone();
	let new_window = NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
		if let Some(args) = args {
			let popup = popups.get()
				&& is_popup(&args).unwrap_or_else(|e| {
					tracing::debug!(id = id.0, error = %e, "cannot read the new-window request");
					false
				});
			if popup {
				// Left unhandled, WebView2 opens the window itself and gives
				// the page its `WindowProxy`: a page in a web view of the
				// app's would have no `window.opener`, which sign-in popups
				// answer through.
				tracing::debug!(id = id.0, "web view popup left to WebView2");
				return Ok(());
			}
			let mut uri = PWSTR::null();
			// SAFETY: as above; handled, so WebView2 opens no window.
			unsafe {
				args.Uri(&mut uri)?;
				args.SetHandled(true)?;
			}
			tracing::debug!(id = id.0, "web view new window requested");
			report(&w, id, WebViewEvent::NewWindow(take_pwstr(uri)));
		}
		Ok(())
	}));
	let w = weak.clone();
	let PageKeys { frame, playing, escapes } = keys;
	let got = FocusChangedEventHandler::create(Box::new(move |_, _| {
		let event = if pressed_in(frame) {
			WebViewEvent::PointerFocus
		} else {
			WebViewEvent::Focus(true)
		};
		report(&w, id, event);
		Ok(())
	}));
	let w = weak.clone();
	let lost = FocusChangedEventHandler::create(Box::new(move |_, _| {
		report(&w, id, WebViewEvent::Focus(false));
		Ok(())
	}));
	let w = weak.clone();
	let keys = AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
		let (Some(args), Some(shared)) = (args, w.upgrade()) else {
			return Ok(());
		};
		if playing.get() > 0 {
			// The driver plays this key into the page (an editing chord):
			// the app's shortcuts are not the page's.
			return Ok(());
		}
		let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
		let mut vk = 0_u32;
		let mut lparam = 0_i32;
		// SAFETY: plain reads of the event's arguments.
		unsafe {
			args.KeyEventKind(&mut kind)?;
			args.VirtualKey(&mut vk)?;
			args.KeyEventLParam(&mut lparam)?;
		}
		let message = match kind {
			COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN => WM_KEYDOWN,
			COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN => WM_SYSKEYDOWN,
			_ => return Ok(()),
		};
		if escapes.get() && !app_first(vk) {
			// The page's own key (an arrow, Delete, Home): the app would
			// use it up.
			return Ok(());
		}
		let msg = MSG {
			hwnd: shared.hwnd(),
			message,
			wParam: vk as usize,
			lParam: lparam as isize,
			time: 0,
			pt: POINT { x: 0, y: 0 },
		};
		// The app handles the key right here, and may close this very web
		// view or open a dialog: both wait for this handler to return.
		let _callback = web_callback();
		if shared.key_down(&msg) {
			// SAFETY: as above.
			unsafe { args.SetHandled(true)? };
		}
		Ok(())
	}));
	let w = weak.clone();
	let last = Cell::new(0.0);
	let message = WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
		let Some(args) = args else {
			return Ok(());
		};
		let mut json = PWSTR::null();
		// SAFETY: WebView2 allocates the string; `take_pwstr` frees it.
		unsafe { args.WebMessageAsJson(&mut json)? };
		if let Some(y) = scroll_offset(&take_pwstr(json))
			&& let Some(event) = crate::webview::scrolled(&last, y)
		{
			report(&w, id, event);
		}
		Ok(())
	}));
	let w = weak.clone();
	let scroll_script =
		AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |result, _| {
			if let Err(e) = result {
				tracing::debug!(error = %e, "WebView2 refused the scroll script");
			}
			script_registered(&w, id);
			Ok(())
		}));
	// SAFETY: subscribing on a live controller and web view on their own
	// thread; closing the controller drops the handlers.
	unsafe {
		web.add_DocumentTitleChanged(&title, &mut token)?;
		web.add_SourceChanged(&source, &mut token)?;
		web.add_NavigationStarting(&starting, &mut token)?;
		web.add_ContentLoading(&loading, &mut token)?;
		web.add_NavigationCompleted(&completed, &mut token)?;
		web.add_HistoryChanged(&changed, &mut token)?;
		// A `WebView2` before its favicon API reports no icon.
		if let Ok(web) = web.cast::<ICoreWebView2_15>() {
			web.add_FaviconChanged(&favicon, &mut token)?;
		}
		web.add_NewWindowRequested(&new_window, &mut token)?;
		web.add_ProcessFailed(&failed, &mut token)?;
		web.AddWebResourceRequestedFilter(&Scope::filter(id), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
		web.AddWebResourceRequestedFilter(
			windows::core::w!("file:*"),
			COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
		)?;
		web.add_WebResourceRequested(&resource, &mut token)?;
		controller.add_GotFocus(&got, &mut token)?;
		controller.add_LostFocus(&lost, &mut token)?;
		controller.add_AcceleratorKeyPressed(&keys, &mut token)?;
		web.add_WebMessageReceived(&message, &mut token)?;
		web.AddScriptToExecuteOnDocumentCreated(
			&HSTRING::from(crate::webview::SCROLL_SCRIPT),
			&scroll_script,
		)?;
	}
	Ok(())
}

/// `WebView2` finished registering web view `id`'s scroll script (or
/// refused it): the address that waited for it loads, so the first page
/// runs the script too ([`Entry::scripted`]).
fn script_registered(weak: &Weak<Shared>, id: WebViewId) {
	let Some(shared) = weak.upgrade() else {
		return;
	};
	let (web, url, file) = {
		let mut views = shared.webviews.views.borrow_mut();
		let Some(entry) = views.iter_mut().find(|e| e.id == id) else {
			return;
		};
		entry.scripted = true;
		// No web view yet: `attach` loads the address once it sets it.
		let (Some(web), Some(url)) = (entry.web.clone(), entry.pending.take()) else {
			return;
		};
		(web, url, Rc::clone(&entry.file))
	};
	load(&web, id, &file, &url);
}

/// The scroll offset a page's [`crate::webview::SCROLL_SCRIPT`] posted
/// (`{"stencilScroll":Y}`, as `WebMessageAsJson` gives it); `None` for any
/// other message.
fn scroll_offset(json: &str) -> Option<f64> {
	let rest = json.trim().strip_prefix('{')?.strip_suffix('}')?.trim();
	let (key, value) = rest.split_once(':')?;
	(key.trim().trim_matches('"') == crate::webview::SCROLL_HANDLER)
		.then(|| value.trim().parse::<f64>().ok())
		.flatten()
}

/// Whether a page's new-window request `args` is for a popup the user asked
/// for: a window whose size or position it gave (`window.open(url, name,
/// "width=…,height=…")`) from a click or key press. `WebView2` blocks no
/// popups, so one a page opens by itself is not taken for the user's.
fn is_popup(args: &ICoreWebView2NewWindowRequestedEventArgs) -> windows::core::Result<bool> {
	let (mut user, mut size, mut position) = (BOOL::default(), BOOL::default(), BOOL::default());
	// SAFETY: plain reads of the event's arguments.
	unsafe {
		args.IsUserInitiated(&mut user)?;
		let features = args.WindowFeatures()?;
		features.HasSize(&mut size)?;
		features.HasPosition(&mut position)?;
	}
	Ok(user.as_bool() && (size.as_bool() || position.as_bool()))
}

/// `web`'s history state.
fn history(web: &ICoreWebView2) -> windows::core::Result<WebViewEvent> {
	let (mut back, mut forward) = (BOOL::default(), BOOL::default());
	// SAFETY: plain reads on a live web view.
	unsafe {
		web.CanGoBack(&mut back)?;
		web.CanGoForward(&mut forward)?;
	}
	Ok(WebViewEvent::History { back: back.as_bool(), forward: forward.as_bool() })
}

impl Shared {
	/// Gives keyboard focus back to the window itself (from a web view).
	pub fn take_focus_back(&self) {
		// SAFETY: this thread's own window.
		unsafe { SetFocus(self.hwnd()) };
	}

	/// Posts [`WM_WEBVIEW`]: stills to deliver, host actions that waited for
	/// a `WebView2` callback to return, removed web views to close.
	pub fn post_webview(&self) {
		// SAFETY: posting to this thread's own window; after it is gone the
		// call fails harmlessly.
		unsafe { PostMessageW(self.hwnd(), WM_WEBVIEW, 0, 0) };
	}
}
