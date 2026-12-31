//! Web views ([`crate::WebViewId`]): `WKWebView`s added as subviews of the
//! window's `StencilView`, so they draw above its `CAMetalLayer` at the
//! rectangles the app gives (view points; the view is flipped, so frames are
//! top-left based like the app's own coordinates). The shape follows
//! wry's child-surface model.
//!
//! Each web view has a [`Watcher`]: its navigation and UI delegate (`WebKit`
//! holds both weakly) and the key-value observer of its `title`, `URL`,
//! `estimatedProgress`, `canGoBack` and `canGoForward`, unregistered before
//! either goes. The web view itself ([`WebView`], a `WKWebView` subclass)
//! reports becoming and resigning first responder. Everything reaches the
//! view's app as [`Event::WebView`]. A page asking for a new window opens
//! nothing here: the request is reported ([`WebViewEvent::NewWindow`]). A
//! page's file chooser shows as an open panel sheet on the window. `WebKit`
//! refuses security key and passkey requests (WebAuthn) from apps without
//! Apple's browser public-key-credential entitlement, which Stencil's apps
//! lack: [`SECURITY_KEY_SCRIPT`] reports each refusal
//! ([`WebViewEvent::SecurityKey`]), so the app can offer another browser.
//! `WKWebView` has no scroll view of its own on macOS: a script of the
//! app's ([`crate::webview::SCROLL_SCRIPT`]) posts the page's scroll offset,
//! reported as [`WebViewEvent::Scrolled`], and another
//! ([`crate::webview::ICON_SCRIPT`]) its icon's address, reported as
//! [`WebViewEvent::Icon`].
//!
//! Focus: a click into the view (`AppKit` routes it) or the app
//! ([`crate::Host::focus_webview`]) makes it first responder. A page focusing
//! an element (a script, `autofocus`, a driver's played click) asks `WebKit`
//! for first responder too, which takes the keyboard from whatever the app
//! has focused; unless the app's [`crate::WebViewPolicy::page_takes_focus`]
//! allows it, those requests are suppressed, and the element still gets the
//! page's focus.
//!
//! Keys: while a web view is first responder, plain keys go to the page;
//! ⌘, ⌃ and function-key chords still pass through the `StencilView`'s
//! `performKeyEquivalent:` first (the app's shortcuts), and the ones the app
//! leaves reach the page and the menu bar as usual. What the page sends up
//! the responder chain passes the app's view untouched: the key-binding
//! commands it left (`noop:` for an unbound ⌘ key, which tells `WebKit` to
//! re-send the key to the menu bar: ⌘C, ⌘V), the Edit actions it lacks
//! (`undo:` reaches the window's undo manager, where `WebKit` keeps the
//! page's edits) and the keys it left unhandled, which reach the app but
//! never its text input. A view whose look says so
//! ([`WebViewLook::escapes`]) hands a plain Escape to the app before its
//! page, which gets the ones the app leaves: how an app takes the keyboard
//! back from a page it gave it to.
//!
//! A page becomes driven with its first [`WebCall`](crate::WebCall): a
//! [`Driver`] takes over as its navigation and UI delegate
//! ([`super::webcall`]). Pages nobody drives keep the [`Watcher`], whose
//! delegate methods are the few `WebKit` has no default for, so they behave
//! exactly as the engine shows them. Each view keeps its cookies and storage
//! in the website data store it was made in ([`super::webstore`]); erasing a
//! store's data reloads this window's views keeping theirs there
//! ([`WebViews::clear`]).
//!
//! Under an [inspectable](crate::WebViewPolicy::inspectable) policy every
//! view is inspectable from Safari's Develop menu and has developer extras on
//! (the context menu's Inspect Element), and
//! [`crate::Host::inspect_webview`] opens its Web Inspector in a window of
//! its own ([`WebViews::inspect`]).

use std::{
	cell::{Cell, RefCell},
	ffi::c_void,
	ptr::NonNull,
	rc::Rc,
	sync::LazyLock,
};

use block2::{DynBlock, RcBlock};
use dispatch2::{DispatchQoS, DispatchQueue, GlobalQueueIdentifier, MainThreadBound};
use objc2::{
	DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
	rc::{Retained, Weak},
	runtime::{AnyObject, NSObject, ProtocolObject},
	sel,
};
use objc2_app_kit::{
	NSApplication, NSDragOperation, NSDraggingInfo, NSEvent, NSEventModifierFlags, NSEventType,
	NSImage, NSModalResponse, NSModalResponseOK, NSResponder, NSView,
};
use objc2_core_foundation::CGPoint;
use objc2_foundation::{
	NSArray, NSBundle, NSComparisonResult, NSError, NSKeyValueObservingOptions, NSNumber,
	NSObjectNSKeyValueObserverRegistration, NSObjectProtocol, NSPoint, NSProcessInfo, NSRect,
	NSSize, NSString, NSURL, NSURLRequest,
};
use objc2_quartz_core::{CACornerMask, CAShapeLayer, CATransaction, CATransform3DIdentity};
use objc2_web_kit::{
	WKContentWorld, WKFrameInfo, WKNavigation, WKNavigationAction, WKNavigationDelegate,
	WKOpenPanelParameters, WKScriptMessage, WKScriptMessageHandler, WKSnapshotConfiguration,
	WKUIDelegate, WKUserContentController, WKUserScript, WKUserScriptInjectionTime, WKWebView,
	WKWebViewConfiguration, WKWindowFeatures,
};

#[cfg(feature = "webview-drive")]
use super::webcall::Driver;
use super::{Post as _, view::StencilView, webinput, webstore};
use crate::{
	DRect, Event, WebInspector, WebNav, WebProxy, WebStore, WebViewEvent, WebViewId, WebViewLook,
	keycodes::vk,
	layers::{
		even_corners, holes_mask, in_hole, intersect, layer_transform, pixels, rounded, set_mask,
		set_raster,
	},
};

/// The web view properties each [`Watcher`] observes.
const OBSERVED: [&str; 5] = ["title", "URL", "estimatedProgress", "canGoBack", "canGoForward"];

/// The message handler [`SECURITY_KEY_SCRIPT`] posts to, in the page's world.
const SECURITY_KEY: &str = "stencilSecurityKey";

/// Run in the page's world at the start of every document, in every frame:
/// wraps `navigator.credentials.get` and `create` so a security key or
/// passkey request (`publicKey`, not the silent `conditional` autofill one)
/// the engine refuses posts to [`SECURITY_KEY`]. The page still gets the
/// refusal; an abort (the page's own) is no refusal.
const SECURITY_KEY_SCRIPT: &str = r"(() => {
const handlers = globalThis.webkit && webkit.messageHandlers;
const handler = handlers && handlers.stencilSecurityKey;
const credentials = globalThis.navigator && navigator.credentials;
if (!handler || !credentials) return;
const post = handler.postMessage.bind(handler);
const refused = ['NotAllowedError', 'NotSupportedError', 'SecurityError'];
for (const name of ['get', 'create']) {
	const original = credentials[name];
	if (typeof original !== 'function') continue;
	credentials[name] = function (options) {
		const asked = original.apply(this, arguments);
		if (!options || !options.publicKey || options.mediation === 'conditional') return asked;
		return Promise.resolve(asked).catch((error) => {
			if (error && refused.includes(error.name)) {
				try { post(''); } catch (_) {}
			}
			throw error;
		});
	};
}
})();";

/// `NSURLErrorCancelled`: a navigation another one replaced, not a failure.
const CANCELED: isize = -999;

/// `WebKitErrorPlugInWillHandleLoad`: a media document (video, audio) was
/// handed to `WebKit`'s player, which plays it; not a failure.
const PLUGIN_HANDLES: isize = 204;

/// `WebKitErrorFrameLoadInterruptedByPolicyChange`: the response is nothing
/// the view shows (a download, a file it cannot display), so the navigation
/// was dropped and the page stays: the app shows the reason without losing
/// the page it shows.
const INTERRUPTED: isize = 102;

/// Where a web view reports to.
#[derive(Clone)]
pub struct Target {
	/// The id the app knows it by.
	id:      WebViewId,
	/// The app's view (its superview).
	view:    Weak<StencilView>,
	/// The app gets a plain Escape before the page
	/// ([`WebViewLook::escapes`]), shared by the target's clones: the web
	/// view's entry sets it, the view taking its keys reads it.
	escapes: Rc<Cell<bool>>,
}

impl Target {
	/// The target of web view `id` in `view`.
	pub(super) fn new(id: WebViewId, view: &StencilView) -> Self {
		Self { id, view: Weak::from(view), escapes: Rc::default() }
	}

	/// A target in no app view, which hears nothing: web view `id`'s Web
	/// Inspector, in a window of its own.
	pub(super) fn detached(id: WebViewId) -> Self {
		Self { id, view: Weak::default(), escapes: Rc::default() }
	}

	/// Sets whether the app gets a plain Escape before the page
	/// ([`WebViewLook::escapes`]).
	pub(super) fn set_escapes(&self, escapes: bool) {
		self.escapes.set(escapes);
	}

	/// Hands key press `event` to the app first when it is a plain Escape
	/// the app asked to get before the page ([`WebViewLook::escapes`]) or
	/// an ⌥ chord (⌘ and ⌃ chords already pass `performKeyEquivalent:`
	/// first), as on Linux and Windows: the app's ⌥ shortcuts work with a
	/// page focused. Whether the app consumed it; the keys it left, and
	/// every other key, are the page's.
	pub(super) fn escaped(&self, event: &NSEvent) -> bool {
		let flags = event.modifierFlags();
		let held = NSEventModifierFlags::Command
			| NSEventModifierFlags::Control
			| NSEventModifierFlags::Option
			| NSEventModifierFlags::Shift;
		let escape = self.escapes.get() && event.keyCode() == vk::ESCAPE && !flags.intersects(held);
		let option = flags.contains(NSEventModifierFlags::Option)
			&& !flags.intersects(NSEventModifierFlags::Command | NSEventModifierFlags::Control);
		(escape || option) && self.view.load().is_some_and(|view| view.page_escape(event))
	}

	/// The app's view, while it is open.
	pub(super) fn view(&self) -> Option<Retained<StencilView>> {
		self.view.load()
	}

	/// The web view's id, as a number for logs.
	#[cfg(feature = "webview-drive")]
	pub(super) const fn id(&self) -> u64 {
		self.id.0
	}

	/// Delivers `event` to the app, if its view is still open.
	pub(super) fn report(&self, event: WebViewEvent) {
		if let Some(view) = self.view.load() {
			view.dispatch(Event::WebView { id: self.id, event });
		}
	}

	/// AppKit can make the page first responder before delivering mouseDown.
	/// Only a press over this view distinguishes a click from a focus request.
	pub(super) fn focused(&self, page: &NSView, focused: bool) {
		let pressed = focused
			&& NSEvent::pressedMouseButtons() != 0
			&& NSApplication::sharedApplication(page.mtm())
				.currentEvent()
				.is_some_and(|e| {
					matches!(
						e.r#type(),
						NSEventType::LeftMouseDown
							| NSEventType::RightMouseDown
							| NSEventType::OtherMouseDown
					) && page
						.window()
						.is_some_and(|w| w.windowNumber() == e.windowNumber())
						&& page.mouse_inRect(
							page.convertPoint_fromView(e.locationInWindow(), None),
							page.bounds(),
						)
				});
		self.report(if pressed {
			WebViewEvent::PointerFocus
		} else {
			WebViewEvent::Focus(focused)
		});
	}

	/// Reports a failed navigation (not one another replaced).
	fn failed(&self, error: &NSError) {
		let dropped =
			error.code() == INTERRUPTED && error.domain().to_string() == "WebKitErrorDomain";
		if dropped {
			self.report(WebViewEvent::Failed(stencil_i18n::tr!("webview.unshown").into_owned()));
		} else if error.code() != CANCELED {
			tracing::debug!(
				id = self.id.0,
				code = error.code(),
				domain = %error.domain(),
				"web view navigation failed"
			);
			self.report(WebViewEvent::Failed(error.localizedDescription().to_string()));
		}
	}

	/// Reports a failed navigation of a page view, except a media file
	/// `WebKit`'s player took over, which gets our fitting player page.
	pub(super) fn page_failed(&self, web: &WKWebView, error: &NSError) {
		let plugin =
			error.code() == PLUGIN_HANDLES && error.domain().to_string() == "WebKitErrorDomain";
		if plugin {
			tracing::debug!(id = self.id.0, "a media document went to the system player");
			// A local video or audio file went to WebKit's player, which
			// sizes itself once: our page's player fits the view instead.
			// The file's load already gave the page's process read access
			// to it; the page names the file as its base URL.
			// SAFETY: plain property reads and an HTML load with a file base
			// URL; the navigation token is unused.
			unsafe {
				if let Some(url) = web.URL().filter(|u| u.isFileURL())
					&& let Some(page) = url
						.absoluteString()
						.and_then(|s| crate::webview::media_page(&s.to_string()))
				{
					let _ = web.loadHTMLString_baseURL(&NSString::from_str(&page), Some(&url));
				}
			}
		}
		if !plugin {
			self.failed(error);
		}
	}

	/// Reports a page's request for a new window (none opens).
	pub(super) fn new_window(&self, action: &WKNavigationAction) {
		// SAFETY: WebKit hands a valid navigation action.
		let request = unsafe { action.request() };
		if let Some(url) = request.URL().and_then(|url| url.absoluteString()) {
			self.report(WebViewEvent::NewWindow(url.to_string()));
		}
	}
}

define_class!(
	// SAFETY:
	// - WKWebView may be subclassed; it is main-thread-only, declared below.
	// - `WebView` does not implement `Drop`.
	#[unsafe(super(WKWebView, NSView, NSResponder, NSObject))]
	#[thread_kind = MainThreadOnly]
	#[ivars = Target]
	pub struct WebView;

	// SAFETY: the signatures match WKWebView's drag policy hook,
	// `NSDraggingDestination` and `NSResponder`.
	impl WebView {
		// WebKit's hover reply describes an earlier pointer position. Enable
		// its own load action instead of taking the drop out from under it:
		// WebKit tries page handlers and editing before loading a web URL.
		#[unsafe(method(_web_dragDestinationActionForDraggingInfo:))]
		fn drag_actions(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> usize {
			// WKDragDestinationActionLoad from WKDragDestinationAction.h.
			const LOAD: usize = 1 << 2;
			// SAFETY: WebKit calls this selector to get its NSUInteger action mask.
			let actions: usize = unsafe { msg_send![super(self), _web_dragDestinationActionForDraggingInfo: info] };
			if self.ivars().view().is_some_and(|view| {
				view.drag_updated(info, true).intersects(NSDragOperation::Copy | NSDragOperation::Link)
			}) {
				actions | LOAD
			} else {
				actions
			}
		}

		#[unsafe(method(draggingExited:))]
		fn dragging_exited(&self, info: Option<&ProtocolObject<dyn NSDraggingInfo>>) {
			if let Some(view) = self.ivars().view() {
				view.drag_left();
			}
			// SAFETY: forwarding the same selector to WKWebView.
			let () = unsafe { msg_send![super(self), draggingExited: info] };
		}

		#[unsafe(method(performDragOperation:))]
		fn perform_drag_operation(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
			if let Some(view) = self.ivars().view() {
				view.drag_left();
			}
			// SAFETY: forwarding the same selector to WKWebView.
			unsafe { msg_send![super(self), performDragOperation: info] }
		}

		#[unsafe(method(becomeFirstResponder))]
		fn become_first_responder(&self) -> bool {
			// SAFETY: forwarding the same selector to WKWebView.
			let became: bool = unsafe { msg_send![super(self), becomeFirstResponder] };
			if became {
				super::webext::activated(self.ivars().id);
				self.ivars().focused(self, true);
			}
			became
		}

		#[unsafe(method(resignFirstResponder))]
		fn resign_first_responder(&self) -> bool {
			// SAFETY: forwarding the same selector to WKWebView.
			let resigned: bool = unsafe { msg_send![super(self), resignFirstResponder] };
			if resigned {
				self.ivars().focused(self, false);
			}
			resigned
		}

		// Key events the page left unhandled come back through the app
		// (`WebKit` re-sends them with `-[NSApplication sendEvent:]`); the
		// ones a driver played end here instead of reaching whatever the
		// app has focused.
		#[unsafe(method(keyDown:))]
		fn key_down(&self, event: &NSEvent) {
			if webinput::stray(event) {
				return;
			}
			// The app's first for ⌥ chords and where it asked
			// ([`WebViewLook::escapes`]), unless a driver plays the key into
			// the page or it ends an input method's composition there.
			if !webinput::playing() && !self.composing() && self.ivars().escaped(event) {
				return;
			}
			// SAFETY: forwarding the same selector to WKWebView.
			let () = unsafe { msg_send![super(self), keyDown: event] };
		}

		#[unsafe(method(keyUp:))]
		fn key_up(&self, event: &NSEvent) {
			if !webinput::stray(event) {
				// SAFETY: forwarding the same selector to WKWebView.
				let () = unsafe { msg_send![super(self), keyUp: event] };
			}
		}

		#[unsafe(method(flagsChanged:))]
		fn flags_changed(&self, event: &NSEvent) {
			if !webinput::stray(event) {
				// SAFETY: forwarding the same selector to WKWebView.
				let () = unsafe { msg_send![super(self), flagsChanged: event] };
			}
		}

		#[unsafe(method(performKeyEquivalent:))]
		fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
			// A stray is claimed, so no menu item or other view acts on it.
			// SAFETY: forwarding the same selector to WKWebView.
			webinput::stray(event) || unsafe { msg_send![super(self), performKeyEquivalent: event] }
		}
	}
);

/// Instance variables of [`Watcher`].
pub struct WatcherIvars {
	/// Where it reports.
	target: Target,
	/// The observed web view, retained so the observations can always be
	/// undone.
	web:    Retained<WebView>,
	/// The page's last reported scroll offset
	/// ([`WebViewEvent::Scrolled`]).
	scroll: Cell<f64>,
}

define_class!(
	// SAFETY:
	// - NSObject has no subclassing requirements.
	// - `Watcher` does not implement `Drop`; `close` unregisters it.
	#[unsafe(super(NSObject))]
	#[thread_kind = MainThreadOnly]
	#[ivars = WatcherIvars]
	struct Watcher;

	// SAFETY: the method signature matches `NSKeyValueObserving`.
	impl Watcher {
		#[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
		fn observe_value(
			&self,
			key_path: Option<&NSString>,
			_object: Option<&AnyObject>,
			_change: Option<&AnyObject>,
			_context: *mut c_void,
		) {
			if let Some(event) = key_path.and_then(|path| self.observed(&path.to_string())) {
				self.ivars().target.report(event);
			}
		}
	}

	// SAFETY: `NSObjectProtocol` has no safety requirements.
	unsafe impl NSObjectProtocol for Watcher {}

	// SAFETY: the method signatures match `WKNavigationDelegate`.
	unsafe impl WKNavigationDelegate for Watcher {
		#[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
		fn did_fail_provisional(
			&self,
			web: &WKWebView,
			_navigation: Option<&WKNavigation>,
			error: &NSError,
		) {
			self.ivars().target.page_failed(web, error);
		}

		#[unsafe(method(webView:didFailNavigation:withError:))]
		fn did_fail(&self, web: &WKWebView, _navigation: Option<&WKNavigation>, error: &NSError) {
			self.ivars().target.page_failed(web, error);
		}

		#[unsafe(method(webView:didCommitNavigation:))]
		fn did_commit(&self, web: &WKWebView, _navigation: Option<&WKNavigation>) {
			// The reloads and links that follow read like this page.
			// SAFETY: a plain property read of a live view.
			let local = unsafe { web.URL() }.is_some_and(|url| url.isFileURL());
			crate::webkit_encoding::read_unnamed_as_utf8(web, local);
		}

		#[unsafe(method(webView:didFinishNavigation:))]
		fn did_finish(&self, _web: &WKWebView, _navigation: Option<&WKNavigation>) {
			// WebKit says nothing public of a navigation's first paint: its
			// load finishing stands in.
			self.ivars().target.report(WebViewEvent::Painted);
		}
	}

	// SAFETY: the method signatures match `WKUIDelegate`.
	unsafe impl WKUIDelegate for Watcher {
		#[unsafe(method_id(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
		fn create_web_view(
			&self,
			_web: &WKWebView,
			_configuration: &WKWebViewConfiguration,
			action: &WKNavigationAction,
			_features: &WKWindowFeatures,
		) -> Option<Retained<WKWebView>> {
			self.ivars().target.new_window(action);
			None
		}

		#[unsafe(method(webView:runOpenPanelWithParameters:initiatedByFrame:completionHandler:))]
		fn open_panel(
			&self,
			web: &WKWebView,
			parameters: &WKOpenPanelParameters,
			_frame: &WKFrameInfo,
			done: &DynBlock<dyn Fn(*mut NSArray<NSURL>)>,
		) {
			choose_files(web, parameters, done);
		}
	}

	// SAFETY: the method signature matches `WKScriptMessageHandler`.
	unsafe impl WKScriptMessageHandler for Watcher {
		#[unsafe(method(userContentController:didReceiveScriptMessage:))]
		fn received(&self, _content: &WKUserContentController, message: &WKScriptMessage) {
			// SAFETY: plain property reads of the message WebKit hands.
			let (name, body) = unsafe { (message.name(), message.body()) };
			let name = name.to_string();
			if name == crate::webview::ICON_HANDLER {
				if let Ok(icon) = body.downcast::<NSString>() {
					self.ivars().target.report(WebViewEvent::Icon(icon.to_string()));
				}
				return;
			}
			if name != crate::webview::SCROLL_HANDLER {
				// The other handler registered with the watcher.
				self.ivars().target.report(WebViewEvent::SecurityKey);
				return;
			}
			let Ok(y) = body.downcast::<NSNumber>() else {
				return;
			};
			if let Some(event) = crate::webview::scrolled(&self.ivars().scroll, y.doubleValue()) {
				self.ivars().target.report(event);
			}
		}
	}
);

/// Shows a page's file chooser (`<input type="file">`, which `WebKit` leaves
/// to its UI delegate) as an open panel sheet on `web`'s window; `done` gets
/// the chosen files, or none when it is cancelled.
fn choose_files(
	web: &WKWebView,
	parameters: &WKOpenPanelParameters,
	done: &DynBlock<dyn Fn(*mut NSArray<NSURL>)>,
) {
	let Some(window) = web.window() else {
		tracing::debug!("file chooser without a window");
		done.call((std::ptr::null_mut(),));
		return;
	};
	let Some(panel) = super::dialog::open_panel(web.mtm()) else {
		tracing::warn!("macOS gave no open panel; the file chooser answers as canceled");
		done.call((std::ptr::null_mut(),));
		return;
	};
	// SAFETY: plain property reads.
	let (multiple, directories) =
		unsafe { (parameters.allowsMultipleSelection(), parameters.allowsDirectories()) };
	panel.setCanChooseFiles(true);
	panel.setCanChooseDirectories(directories);
	panel.setAllowsMultipleSelection(multiple);
	let done = done.copy();
	// Taken by the handler: breaks the panel → handler → panel cycle.
	let held = Cell::new(Some(panel.clone()));
	let handler = RcBlock::new(move |response: NSModalResponse| {
		let Some(panel) = held.take() else { return };
		if response == NSModalResponseOK {
			let urls = panel.URLs();
			done.call((Retained::as_ptr(&urls).cast_mut(),));
		} else {
			done.call((std::ptr::null_mut(),));
		}
	});
	panel.beginSheetModalForWindow_completionHandler(&window, &handler);
}

impl Watcher {
	/// A watcher reporting `web`'s changes to `target`, installed as its
	/// delegates and observer.
	fn install(web: &Retained<WebView>, target: Target) -> Retained<Self> {
		let this = web.mtm().alloc::<Self>().set_ivars(WatcherIvars {
			target,
			web: web.clone(),
			scroll: Cell::new(0.0),
		});
		// SAFETY: plain NSObject `init` on a freshly allocated instance.
		let this: Retained<Self> = unsafe { msg_send![super(this), init] };
		// SAFETY: WebKit holds its delegates weakly; the entry keeps the
		// watcher, and `close` clears them before it goes.
		unsafe {
			web.setNavigationDelegate(Some(ProtocolObject::from_ref(&*this)));
			web.setUIDelegate(Some(ProtocolObject::from_ref(&*this)));
		}
		// SAFETY: the content controller holds its handlers strongly; `close`
		// removes this one. A main-thread call with valid arguments.
		unsafe {
			web.configuration()
				.userContentController()
				.addScriptMessageHandler_contentWorld_name(
					ProtocolObject::from_ref(&*this),
					&WKContentWorld::pageWorld(web.mtm()),
					&NSString::from_str(SECURITY_KEY),
				);
			web.configuration()
				.userContentController()
				.addScriptMessageHandler_contentWorld_name(
					ProtocolObject::from_ref(&*this),
					&isolated_world(web.mtm()),
					&NSString::from_str(crate::webview::SCROLL_HANDLER),
				);
			web.configuration()
				.userContentController()
				.addScriptMessageHandler_contentWorld_name(
					ProtocolObject::from_ref(&*this),
					&isolated_world(web.mtm()),
					&NSString::from_str(crate::webview::ICON_HANDLER),
				);
		}
		for path in OBSERVED {
			// SAFETY: KVO on the retained web view with a null context; `close`
			// undoes it before either side deallocates.
			unsafe {
				web.addObserver_forKeyPath_options_context(
					&this,
					&NSString::from_str(path),
					NSKeyValueObservingOptions::New,
					std::ptr::null_mut(),
				);
			}
		}
		this
	}

	/// The event reporting property `path`'s new value, if it is observed.
	fn observed(&self, path: &str) -> Option<WebViewEvent> {
		let web = &self.ivars().web;
		// SAFETY: plain property reads on the main thread.
		unsafe {
			Some(match path {
				"title" => WebViewEvent::Title(web.title().map_or_default(|t| t.to_string())),
				"URL" => WebViewEvent::Url(
					web.URL()
						.and_then(|url| url.absoluteString())
						.map_or_default(|url| url.to_string()),
				),
				"estimatedProgress" => WebViewEvent::Progress(web.estimatedProgress()),
				"canGoBack" | "canGoForward" => {
					WebViewEvent::History { back: web.canGoBack(), forward: web.canGoForward() }
				},
				_ => return None,
			})
		}
	}

	/// Unregisters the observations and delegates.
	fn close(&self) {
		let web = &self.ivars().web;
		for path in OBSERVED {
			// SAFETY: registered in `install` with this observer and path;
			// both are alive here.
			unsafe { web.removeObserver_forKeyPath(self, &NSString::from_str(path)) };
		}
		// SAFETY: removing the handler `install` added, on the main thread.
		unsafe {
			web.configuration()
				.userContentController()
				.removeScriptMessageHandlerForName_contentWorld(
					&NSString::from_str(SECURITY_KEY),
					&WKContentWorld::pageWorld(web.mtm()),
				);
			web.configuration()
				.userContentController()
				.removeScriptMessageHandlerForName_contentWorld(
					&NSString::from_str(crate::webview::SCROLL_HANDLER),
					&isolated_world(web.mtm()),
				);
			web.configuration()
				.userContentController()
				.removeScriptMessageHandlerForName_contentWorld(
					&NSString::from_str(crate::webview::ICON_HANDLER),
					&isolated_world(web.mtm()),
				);
		}
		// SAFETY: clearing delegates on the main thread.
		unsafe {
			web.setNavigationDelegate(None);
			web.setUIDelegate(None);
		}
	}
}

/// What views append to WebKit's user agent under
/// [`UserAgent::SafariCompatible`](crate::UserAgent::SafariCompatible):
/// Safari's own tokens, `Version/<installed Safari> Safari/605.1.15`.
/// WebKit's bare agent ends at `(KHTML, like Gecko)`, which some browser
/// checks read as an unknown, unsupported browser. With no custom agent set
/// (`WebCall::Agent(None)`) WebKit builds the agent from this. Read once.
static SAFARI_NAME: LazyLock<String> =
	LazyLock::new(|| format!("Version/{} Safari/605.1.15", safari_version()));

/// The installed Safari's `major.minor`, which tracks the system's WebKit;
/// derived from the macOS release when Safari's bundle can't be read.
fn safari_version() -> String {
	let key = NSString::from_str("CFBundleShortVersionString");
	let installed = NSBundle::bundleWithPath(&NSString::from_str("/Applications/Safari.app"))
		.and_then(|safari| safari.objectForInfoDictionaryKey(&key))
		.and_then(|version| version.downcast::<NSString>().ok())
		.map(|version| version.to_string());
	if let Some(version) = installed {
		let mut parts = version.split('.');
		let major = parts.next().unwrap_or_default();
		let minor = parts.next().unwrap_or("0");
		return format!("{major}.{minor}");
	}
	let os = NSProcessInfo::processInfo().operatingSystemVersion();
	// macOS 11–15 shipped Safari 14–18; from 26 on Safari shares the number.
	let major = if os.majorVersion < 26 {
		os.majorVersion + 3
	} else {
		os.majorVersion
	};
	format!("{major}.{}", os.minorVersion)
}

impl WebView {
	/// A web view in `view` at `rect` reporting as `id`, with its watcher,
	/// keeping its data in `store` and loading through `proxy` when given;
	/// loads `url` (nothing while empty).
	fn open(
		view: &StencilView,
		id: WebViewId,
		url: &str,
		rect: DRect,
		store: WebStore<'_>,
		proxy: Option<WebProxy<'_>>,
	) -> (Retained<Self>, Retained<Watcher>) {
		let mtm = view.mtm();
		let policy = crate::webview_policy();
		// SAFETY: a fresh configuration on the main thread.
		let configuration = unsafe { WKWebViewConfiguration::new(mtm) };
		if policy.user_agent == crate::UserAgent::SafariCompatible {
			// SAFETY: a plain property write on a configuration no view uses
			// yet.
			unsafe {
				configuration.setApplicationNameForUserAgent(Some(&NSString::from_str(&SAFARI_NAME)));
			};
		}
		// SAFETY: setting the store of a configuration no view uses yet.
		unsafe { configuration.setWebsiteDataStore(&webstore::for_view(store, proxy, mtm)) };
		super::webext::configure(&configuration, store);
		// The Web Inspector ([`WebViews::inspect`]) and the context menu's
		// Inspect Element.
		// SAFETY: a plain property read on the main thread.
		let preferences = unsafe { configuration.preferences() };
		if policy.inspectable && preferences.respondsToSelector(sel!(_setDeveloperExtrasEnabled:)) {
			// SAFETY: selector presence checked on the line above; it takes a
			// BOOL, on preferences no view uses yet.
			let () = unsafe { msg_send![&preferences, _setDeveloperExtrasEnabled: true] };
		}
		let this = mtm.alloc::<Self>().set_ivars(Target::new(id, view));
		// SAFETY: `initWithFrame:configuration:` is WKWebView's designated
		// initializer.
		let web: Retained<Self> = unsafe {
			msg_send![super(this), initWithFrame: frame(rect), configuration: &*configuration]
		};
		// Safari's Web Inspector (macOS 13.3+).
		if policy.inspectable && web.respondsToSelector(sel!(setInspectable:)) {
			// SAFETY: selector presence checked on the line above.
			unsafe { web.setInspectable(true) };
		}
		// The page takes the keyboard only as the policy allows (module docs,
		// "Focus").
		if !policy.page_takes_focus {
			if web.respondsToSelector(sel!(_setShouldSuppressFirstResponderChanges:)) {
				// SAFETY: selector presence checked on the line above; it takes
				// a BOOL.
				let () = unsafe { msg_send![&web, _setShouldSuppressFirstResponderChanges: true] };
			} else {
				/// The missing switch is reported once.
				static MISSING: std::sync::Once = std::sync::Once::new();
				MISSING.call_once(|| {
					tracing::warn!(
						"WebKit cannot suppress first responder changes: pages may take focus"
					);
				});
			}
		}
		let watcher = Watcher::install(&web, Target::new(id, view));
		web.load(url);
		(web, watcher)
	}

	/// Loads `url` (nothing while empty); an address `NSURL` refuses is
	/// reported as a failure.
	fn load(&self, url: &str) {
		if url.is_empty() {
			return;
		}
		let Some(address) = NSURL::URLWithString(&NSString::from_str(url)) else {
			tracing::debug!(id = self.ivars().id.0, "web view address is not a web address");
			self
				.ivars()
				.report(WebViewEvent::Failed(stencil_i18n::tr!("webview.invalid_address", url = url)));
			return;
		};
		crate::webkit_encoding::read_unnamed_as_utf8(self, address.isFileURL());
		if address.isFileURL() {
			// WebKit loads local files only through `loadFileURL:`. Read
			// access spans the whole file system so a local HTML page finds
			// its stylesheets, scripts, images and fetches like a browser
			// opening `file://` does. Video and audio then move to a page of
			// ours (`Watcher::failed`).
			let root = NSURL::URLWithString(&NSString::from_str("file:///"))
				.unwrap_or_else(|| address.clone());
			// SAFETY: two file URLs; the navigation token is unused.
			let _ = unsafe { self.loadFileURL_allowingReadAccessToURL(&address, &root) };
			return;
		}
		let request = NSURLRequest::requestWithURL(&address);
		// SAFETY: starting a load with a valid request; the navigation token
		// is unused.
		let _ = unsafe { self.loadRequest(&request) };
	}

	/// Shows or hides the page's scrollbars in the document it shows now,
	/// keeping its layout (the script runs in the isolated world; while
	/// hidden, [`Entry::install_scripts`] runs it again at the start of
	/// every document).
	fn show_scrollbars(&self, shown: bool) {
		let source = NSString::from_str(crate::webview::scrollbars_script(shown));
		// SAFETY: WebKit calls on the main thread with valid arguments.
		unsafe {
			self.evaluateJavaScript_inFrame_inContentWorld_completionHandler(
				&source,
				None,
				&isolated_world(self.mtm()),
				None,
			);
		}
	}

	/// Whether an input method composes text in the page (marked text
	/// shows), whose Escape cancels the composition.
	fn composing(&self) -> bool {
		// SAFETY: selector presence checked first; `NSTextInputClient`'s
		// `hasMarkedText` takes nothing and returns a BOOL.
		self.respondsToSelector(sel!(hasMarkedText)) && unsafe { msg_send![self, hasMarkedText] }
	}

	/// Whether it is its window's first responder.
	fn is_first_responder(&self) -> bool {
		self
			.window()
			.and_then(|window| window.firstResponder())
			.is_some_and(|responder| {
				std::ptr::eq(
					Retained::as_ptr(&responder).cast::<c_void>(),
					std::ptr::from_ref(self).cast(),
				)
			})
	}

	/// Gives it keyboard focus, or hands focus back to the app's view.
	fn focus(&self, on: bool) {
		let Some(window) = self.window() else {
			return;
		};
		if on {
			let responder: &NSResponder = self;
			window.makeFirstResponder(Some(responder));
		} else if self.is_first_responder()
			&& let Some(view) = self.ivars().view.load()
		{
			let responder: &NSResponder = &view;
			window.makeFirstResponder(Some(responder));
		}
	}
}

/// The host's isolated world ([`crate::webview::SCRIPT_WORLD`]).
pub(super) fn isolated_world(mtm: MainThreadMarker) -> Retained<WKContentWorld> {
	// SAFETY: a named world on the main thread.
	unsafe { WKContentWorld::worldWithName(&NSString::from_str(crate::webview::SCRIPT_WORLD), mtm) }
}

/// `rect` as an `NSRect` in the (flipped) view's coordinates.
pub(super) const fn frame(rect: DRect) -> NSRect {
	NSRect::new(NSPoint::new(rect.x, rect.y), NSSize::new(rect.w.max(0.0), rect.h.max(0.0)))
}

/// Instance variables of [`WebFrame`].
pub struct FrameIvars {
	/// The page takes clicks and pointer moves.
	interactive:     Cell<bool>,
	/// The page takes the wheel.
	wheel:           Cell<bool>,
	/// Its place in the stacking order (higher: in front).
	pub(super) rank: Cell<usize>,
	/// Its layer mask while holes cut it.
	holes:           RefCell<Option<Retained<CAShapeLayer>>>,
}

define_class!(
	// SAFETY:
	// - NSView may be subclassed; it is main-thread-only, declared below.
	// - `WebFrame` does not implement `Drop`.
	#[unsafe(super(NSView, NSResponder, NSObject))]
	#[thread_kind = MainThreadOnly]
	#[ivars = FrameIvars]
	pub struct WebFrame;

	// SAFETY: the method signatures match `NSView`'s.
	impl WebFrame {
		#[unsafe(method(isFlipped))]
		fn is_flipped(&self) -> bool {
			true
		}

		/// The page is hit only while it takes pointer input, or for the
		/// wheel while it takes that, and never in a hole (the layer mask
		/// does not stop `AppKit`'s hit-testing): otherwise the event goes on
		/// to the app's view under it, which hit-tests its own document
		/// there. The mouse's side buttons always go on: the app moves pages
		/// through their history with them, as browsers do (`WebKit` does
		/// not).
		#[unsafe(method(hitTest:))]
		fn hit_test(&self, point: NSPoint) -> *mut NSView {
			let iv = self.ivars();
			let event = NSApplication::sharedApplication(self.mtm()).currentEvent();
			let kind = event.as_ref().map(|event| event.r#type());
			let side = kind.is_some_and(|kind| {
				matches!(
					kind,
					NSEventType::OtherMouseDown
						| NSEventType::OtherMouseUp
						| NSEventType::OtherMouseDragged
				)
			}) && event.as_deref().and_then(super::input::other_button).is_some_and(|button| {
				matches!(button, crate::PointerButton::Back | crate::PointerButton::Forward)
			});
			let takes = !side
				&& (iv.interactive.get()
					|| (iv.wheel.get() && kind == Some(NSEventType::ScrollWheel)));
			// `point` is in the app's view; both views are flipped and the
			// frame's bounds start at its origin.
			let at = self.frame().origin;
			let local = NSPoint::new(point.x - at.x, point.y - at.y);
			if !takes || in_hole(&iv.holes, local) {
				return std::ptr::null_mut();
			}
			// SAFETY: forwarding the same selector to NSView.
			unsafe { msg_send![super(self), hitTest: point] }
		}
	}
);

impl WebFrame {
	/// A clipping container for a web view, in `view`.
	pub(super) fn open(view: &StencilView) -> Retained<Self> {
		let mtm = view.mtm();
		let this = mtm.alloc::<Self>().set_ivars(FrameIvars {
			interactive: Cell::new(true),
			wheel:       Cell::new(true),
			rank:        Cell::new(0),
			holes:       RefCell::new(None),
		});
		// SAFETY: `initWithFrame:` is NSView's designated initializer.
		let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
		this.setWantsLayer(true);
		if let Some(layer) = this.layer() {
			layer.setMasksToBounds(true);
		}
		view.addSubview(&this);
		this
	}
}

/// Orders two subviews of the app's view by their frames' ranks (other
/// views first).
pub(super) unsafe extern "C-unwind" fn by_rank(
	a: NonNull<NSView>,
	b: NonNull<NSView>,
	_context: *mut c_void,
) -> NSComparisonResult {
	let rank = |view: NonNull<NSView>| {
		// SAFETY: AppKit passes live subviews for the sort's duration.
		let view = unsafe { view.as_ref() };
		view
			.downcast_ref::<WebFrame>()
			.map_or_default(|frame| frame.ivars().rank.get() + 1)
	};
	rank(a).cmp(&rank(b)).into()
}

/// One embedded web view.
struct Entry {
	/// The container: shows the part of the page its clip leaves (view
	/// axes), with its opacity and holes, and passes pointer input on when
	/// the page takes none or it lands in a hole.
	frame:   Retained<WebFrame>,
	/// The page's box in `frame`: offset by plain frames, or carrying the
	/// layer transform of a transformed page (anchored at its top-left).
	tilt:    Retained<NSView>,
	/// The web view, filling `tilt`.
	web:     Retained<WebView>,
	/// Its delegates and observer.
	watcher: Retained<Watcher>,
	/// Where its Web Inspector would dock (`_setInspectorAttachmentView:`,
	/// held weakly by `WebKit`): zero-sized, so `WebKit` never docks it
	/// into the page's box, whose geometry and focus are the app's, and it
	/// opens in a window of its own.
	#[expect(dead_code, reason = "only held: WebKit keeps it weakly")]
	dock:    Retained<NSView>,
	/// Where the page shows (view points; the bounding box of a
	/// transformed page).
	rect:    Cell<DRect>,
	/// How it shows.
	look:    RefCell<WebViewLook>,
	/// `tilt`'s layer mask while its corners are uneven.
	corners: RefCell<Option<Retained<CAShapeLayer>>>,
	/// The page shows its scrollbars (as last applied).
	bars:    Cell<bool>,
	/// The scale its page is rasterized at while shrunk or transformed (as
	/// last applied; `None`: live tiles).
	raster:  Cell<Option<f64>>,
	/// `tilt`'s layer carries a transform of the page's own (as last
	/// applied), not AppKit's scale.
	tilted:  Cell<bool>,
	/// Its driver, from the first call on.
	#[cfg(feature = "webview-drive")]
	driver:  std::cell::OnceCell<Retained<Driver>>,
}

impl Entry {
	/// How the page's views are placed and styled ([`Placement`]).
	fn placement(&self) -> Placement<'_> {
		Placement {
			frame:   &self.frame,
			tilt:    &self.tilt,
			content: &self.web,
			rect:    self.rect.get(),
			look:    &self.look,
			corners: &self.corners,
			tilted:  &self.tilted,
		}
	}

	/// Places the container, the page's box and the web view
	/// ([`Placement::arrange`]), a transformed page rasterized.
	fn arrange(&self) {
		self.placement().arrange(|tilted| self.rasterize(tilted));
	}

	/// Flatten a tilted page's tiles at its compositor density. A flat page
	/// keeps WebKit's live tiles.
	fn rasterize(&self, tilted: bool) {
		let Some(layer) = self.web.layer() else {
			return;
		};
		let raster = tilted.then(|| {
			self
				.look
				.borrow()
				.density
				.unwrap_or_else(|| layer.contentsScale())
		});
		if self.raster.replace(raster) != raster {
			set_raster(&layer, raster);
		}
	}

	/// Applies the look ([`Placement::restyle`]), then what only `WebKit`'s
	/// view has: its scrollbars and page zoom.
	fn restyle(&self) {
		self.placement().restyle();
		let look = self.look.borrow();
		self.web.ivars().set_escapes(look.escapes);
		if look.scrollbars != self.bars.get() {
			self.bars.set(look.scrollbars);
			self.install_scripts();
			self.web.show_scrollbars(look.scrollbars);
		}
		// SAFETY: plain property accesses on the main thread.
		unsafe {
			if (self.web.pageZoom() - look.page_zoom).abs() > 1e-6 {
				self.web.setPageZoom(look.page_zoom);
			}
		}
	}
}

/// Where a page shows in the app's view, whatever draws it (a `WKWebView`,
/// or the frames of a WPE WebKit page, [`super::wpe`]): its clipping
/// container, the page's box inside it and the view drawing the page,
/// placed and styled from its rectangle and look.
pub(super) struct Placement<'a> {
	/// The container: shows the part of the page its clip leaves.
	pub frame:   &'a WebFrame,
	/// The page's box in `frame`.
	pub tilt:    &'a NSView,
	/// The view drawing the page, filling `tilt`.
	pub content: &'a NSView,
	/// Where the page shows (view points).
	pub rect:    DRect,
	/// How it shows.
	pub look:    &'a RefCell<WebViewLook>,
	/// `tilt`'s layer mask while its corners are uneven.
	pub corners: &'a RefCell<Option<Retained<CAShapeLayer>>>,
	/// `tilt`'s layer carries a transform of the page's own (as last
	/// applied), not AppKit's scale.
	pub tilted:  &'a Cell<bool>,
}

impl Placement<'_> {
	/// Places the container at the part of the page that shows and the page
	/// inside it. Moving an unclipped, untransformed page moves the
	/// container only: the page keeps its size, so `WebKit` lays nothing out
	/// again.
	///
	/// A scaled page keeps its layout size: `tilt`'s bounds are the page's
	/// own box over a frame the size it shows at, so AppKit draws it scaled
	/// and maps clicks and the wheel into it (a page zoom would clamp text
	/// to `WebKit`'s minimum logical font size and reflow it; a
	/// magnification lays it out at the smaller size). A transformed page
	/// keeps its box too, under the layer transform; `rasterize` gets whether
	/// the page needs flattening once its box is placed.
	pub fn arrange(&self, rasterize: impl FnOnce(bool)) {
		let rect = self.rect;
		let shown = self.shown();
		self.frame.setFrame(frame(shown));
		let look = self.look.borrow();
		let zoomed = (look.zoom - 1.0).abs() > 1e-6;
		let size = look.size.as_dsize();
		let size = DRect { x: 0.0, y: 0.0, w: size.w, h: size.h };
		let (inner, bounds, transform) = match &look.transform {
			None => {
				let inner = rect - shown.origin();
				let bounds = if zoomed {
					size
				} else {
					DRect { x: 0.0, y: 0.0, ..rect }
				};
				(inner, bounds, None)
			},
			Some(m) => (size, size, Some(layer_transform(m, shown))),
		};
		let tilted = transform.is_some();
		drop(look);
		// A scaled page's scale is AppKit's own, on `tilt`'s layer (its
		// bounds over its frame): a layer transform left from a tilt goes
		// before the frame changes below, which make AppKit set it, and the
		// layer is never touched otherwise.
		if transform.is_none()
			&& self.tilted.replace(false)
			&& let Some(layer) = self.tilt.layer()
		{
			// SAFETY: an immutable Core Animation constant.
			layer.setTransform(unsafe { CATransform3DIdentity });
		}
		if self.tilt.frame() != frame(inner) {
			self.tilt.setFrame(frame(inner));
		}
		if self.tilt.bounds() != frame(bounds) {
			self.tilt.setBounds(frame(bounds));
		}
		let page = frame(bounds);
		if self.content.frame() != page {
			self.content.setFrame(page);
		}
		rasterize(tilted);
		if let Some(transform) = transform
			&& let Some(layer) = self.tilt.layer()
		{
			// AppKit keeps a layer-backed view's anchor at its top-left and
			// leaves a transform it didn't set alone (spike S5): set here, it
			// maps the page's box exactly where the document draws the element.
			if !layer.transform().equal_to_transform(transform) {
				layer.setAnchorPoint(CGPoint::new(0.0, 0.0));
				layer.setTransform(transform);
			}
			self.tilted.set(true);
		}
		self.cut_holes();
	}

	/// The part of the page's rectangle its clip leaves.
	pub fn shown(&self) -> DRect {
		let rect = self.rect;
		self
			.look
			.borrow()
			.clip
			.map_or(rect, |clip| intersect(rect, clip.as_drect()))
	}

	/// Applies the look: opacity, pointer input, corners and holes.
	pub fn restyle(&self) {
		let look = self.look.borrow();
		self.frame.setAlphaValue(look.alpha.clamp(0.0, 1.0));
		let iv = self.frame.ivars();
		// A transformed page's views keep their untransformed frames, which
		// AppKit hit-tests: clicks go to the document, which hit-tests the
		// element as drawn.
		iv.interactive
			.set(look.interactive && look.transform.is_none());
		iv.wheel.set(look.wheel);
		// The corners are in the page's own box, the web view's.
		let radius = look.radius;
		let even = even_corners(radius);
		if let Some(layer) = self.content.layer() {
			// One radius on the masked corners is all a layer's corners take;
			// uneven radii mask the page's box instead.
			let (radius, corners) = even.unwrap_or((0.0, 0));
			layer.setCornerRadius(radius);
			layer.setMaskedCorners(CACornerMask(corners));
			layer.setMasksToBounds(radius > 0.0);
		}
		let uneven = even.is_none().then_some(radius);
		let size = self.content.frame().size;
		drop(look);
		if let Some(layer) = self.tilt.layer() {
			let path = uneven
				.map(|radius| rounded(DRect { x: 0.0, y: 0.0, w: size.width, h: size.height }, radius));
			set_mask(&layer, self.corners, path.as_deref().map(|p| &**p));
		}
		self.cut_holes();
	}

	/// Masks the container so the holes show what the app draws there, or
	/// removes the mask without holes (the common case: no offscreen pass).
	fn cut_holes(&self) {
		let Some(layer) = self.frame.layer() else {
			return;
		};
		let look = self.look.borrow();
		let slot = &self.frame.ivars().holes;
		if look.holes.is_empty() {
			set_mask(&layer, slot, None);
			return;
		}
		let path = holes_mask(self.shown(), &look.holes);
		set_mask(&layer, slot, Some(&path));
	}
}

impl Entry {
	/// Puts the scripts every document of the page runs at its start in
	/// place: [`SECURITY_KEY_SCRIPT`], the one hiding scrollbars while they
	/// are hidden, then the driver's
	/// ([`WebCall::Scripts`](crate::WebCall::Scripts)).
	fn install_scripts(&self) {
		let mtm = self.web.mtm();
		// SAFETY: WebKit calls on the main thread with valid arguments; the
		// user content controller only holds these scripts of ours.
		unsafe {
			let content = self.web.configuration().userContentController();
			content.removeAllUserScripts();
			let keys = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
				mtm.alloc(),
				&NSString::from_str(SECURITY_KEY_SCRIPT),
				WKUserScriptInjectionTime::AtDocumentStart,
				false,
				&WKContentWorld::pageWorld(mtm),
			);
			content.addUserScript(&keys);
			let scroll = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
				mtm.alloc(),
				&NSString::from_str(crate::webview::SCROLL_SCRIPT),
				WKUserScriptInjectionTime::AtDocumentStart,
				true,
				&isolated_world(mtm),
			);
			content.addUserScript(&scroll);
			let icon = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
				mtm.alloc(),
				&NSString::from_str(crate::webview::ICON_SCRIPT),
				WKUserScriptInjectionTime::AtDocumentStart,
				true,
				&isolated_world(mtm),
			);
			content.addUserScript(&icon);
			if !self.bars.get() {
				let source = NSString::from_str(crate::webview::scrollbars_script(false));
				let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
					mtm.alloc(),
					&source,
					WKUserScriptInjectionTime::AtDocumentStart,
					true,
					&isolated_world(mtm),
				);
				content.addUserScript(&script);
			}
			#[cfg(feature = "webview-drive")]
			if let Some(driver) = self.driver.get() {
				for script in driver.scripts().iter() {
					content.addUserScript(script);
				}
			}
		}
	}

	/// Runs `op` on the page, driving it from now on; `None` when the answer
	/// follows as [`WebViewEvent::Answer`].
	#[cfg(feature = "webview-drive")]
	fn call(&self, call: u64, op: crate::WebCall) -> Option<Result<crate::WebAnswer, String>> {
		let driver = self
			.driver
			.get_or_init(|| Driver::drive(&self.web, self.web.ivars().clone()));
		match op {
			crate::WebCall::Scripts(scripts) => {
				driver.set_scripts(&scripts);
				self.install_scripts();
				Some(Ok(crate::WebAnswer::Done))
			},
			op => driver.call(call, op),
		}
	}

	/// Hands focus back, stops observing and loading, and leaves the view.
	fn close(&self) {
		super::webext::closed(self.web.ivars().id);
		self.web.focus(false);
		#[cfg(feature = "webview-drive")]
		if let Some(driver) = self.driver.get() {
			driver.close();
		}
		self.watcher.close();
		// SAFETY: stopping a load on the main thread.
		unsafe { self.web.stopLoading() };
		self.frame.removeFromSuperview();
	}
}

/// A window's web views.
pub struct WebViews(Vec<Entry>);

impl WebViews {
	/// None yet.
	pub const fn new() -> Self {
		Self(Vec::new())
	}

	/// Web view `id`'s entry, while it exists.
	fn entry(&self, id: WebViewId) -> Option<&Entry> {
		self.0.iter().find(|e| e.web.ivars().id == id)
	}

	/// Web view `id`, while it exists.
	fn get(&self, id: WebViewId) -> Option<&WebView> {
		self.entry(id).map(|e| &*e.web)
	}

	/// Embeds web view `id` loading `url` at `rect` in `view`, in front of
	/// the others, its data kept in `store`, loading through `proxy` when
	/// given ([`webstore::for_view`]).
	pub fn create(
		&mut self,
		id: WebViewId,
		view: &StencilView,
		url: &str,
		rect: DRect,
		store: WebStore<'_>,
		proxy: Option<WebProxy<'_>>,
	) {
		let frame = WebFrame::open(view);
		let tilt = NSView::initWithFrame(view.mtm().alloc(), NSRect::ZERO);
		tilt.setWantsLayer(true);
		frame.addSubview(&tilt);
		let (web, watcher) = WebView::open(view, id, url, rect, store, proxy);
		tilt.addSubview(&web);
		super::webext::opened(id, &web, view);
		let dock = NSView::initWithFrame(view.mtm().alloc(), NSRect::ZERO);
		if web.respondsToSelector(sel!(_setInspectorAttachmentView:)) {
			// SAFETY: selector presence checked on the line above; it takes a
			// view, which the entry keeps alive.
			let () = unsafe { msg_send![&*web, _setInspectorAttachmentView: &*dock] };
		}
		let rank = self
			.0
			.iter()
			.map(|e| e.frame.ivars().rank.get() + 1)
			.max()
			.unwrap_or(0);
		frame.ivars().rank.set(rank);
		let entry = Entry {
			frame,
			tilt,
			web,
			watcher,
			dock,
			rect: Cell::new(rect),
			look: RefCell::new(WebViewLook::default()),
			corners: RefCell::new(None),
			bars: Cell::new(true),
			raster: Cell::new(None),
			tilted: Cell::new(false),
			#[cfg(feature = "webview-drive")]
			driver: std::cell::OnceCell::new(),
		};
		entry.install_scripts();
		entry.arrange();
		self.0.push(entry);
		tracing::debug!(
			id = id.0,
			count = self.0.len(),
			store = store.kind(),
			loading = !url.is_empty(),
			"web view created"
		);
	}

	/// Moves web view `id` to `rect` and, with `look`, restyles it. Both go
	/// into one arrangement: the page never lays out at the new rectangle
	/// under the look it is leaving (a pop's card rect at zoom 1).
	pub fn update(&self, id: WebViewId, rect: DRect, look: Option<&WebViewLook>) {
		let Some(entry) = self.entry(id) else {
			return;
		};
		let mut placed = entry.rect.replace(rect) != rect;
		if let Some(look) = look {
			let mut old = entry.look.borrow_mut();
			placed |= old.clip != look.clip
				|| old.size != look.size
				|| old.transform != look.transform
				|| old.zoom != look.zoom;
			old.clone_from(look);
		} else if !placed {
			return;
		}
		CATransaction::begin();
		CATransaction::setDisableActions(true);
		if placed {
			entry.arrange();
		}
		if look.is_some() {
			entry.restyle();
		}
		CATransaction::commit();
	}

	/// Stacks the web views in `order` (back to front); ones it leaves out
	/// go behind, in their current order. Subviews are sorted in place:
	/// none leaves the window (a page keeps its focus and never sees
	/// itself hidden).
	pub fn order(&self, view: &StencilView, order: &[WebViewId]) {
		for entry in &self.0 {
			let at = order.iter().position(|id| *id == entry.web.ivars().id);
			entry.frame.ivars().rank.set(at.map_or_default(|at| at + 1));
		}
		// SAFETY: the comparator only reads ranks of the view's own subviews.
		unsafe { view.sortSubviewsUsingFunction_context(by_rank, std::ptr::null_mut()) };
	}

	/// Stacks web view `id` at `rank` among `view`'s web views ([`order`]'s
	/// ranks): where a view the WPE engine drew stood
	/// ([`wpe::Views::recover`](super::wpe::Views::recover)).
	///
	/// [`order`]: Self::order
	pub fn restack(&self, view: &StencilView, id: WebViewId, rank: usize) {
		if let Some(entry) = self.entry(id) {
			entry.frame.ivars().rank.set(rank);
		}
		// SAFETY: the comparator only reads ranks of the view's own subviews.
		unsafe { view.sortSubviewsUsingFunction_context(by_rank, std::ptr::null_mut()) };
	}

	/// Shows or hides web view `id` (a hidden one gives up focus).
	pub fn set_visible(&self, id: WebViewId, visible: bool) {
		if let Some(entry) = self.entry(id) {
			if !visible {
				entry.web.focus(false);
			}
			entry.frame.setHidden(!visible);
		}
	}

	/// Takes a still of web view `id`'s page as it shows now: `WebKit` renders
	/// it on the main thread, a worker copies the pixels, and the view's
	/// app receives [`WebViewEvent::Snapshot`] on the main thread.
	pub fn snapshot(&self, id: WebViewId) {
		let Some(web) = self.get(id) else {
			return;
		};
		let _span = tracing::trace_span!("web_snapshot", id = id.0).entered();
		let mtm = web.mtm();
		// SAFETY: a fresh configuration on the main thread.
		let configuration = unsafe { WKSnapshotConfiguration::new(mtm) };
		// The page as it shows now, without waiting for a new paint.
		// SAFETY: plain property write.
		unsafe { configuration.setAfterScreenUpdates(false) };
		let target = MainThreadBound::new(web.ivars().view.clone(), mtm);
		let target = std::cell::Cell::new(Some(target));
		let done = RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
			let Some(target) = target.take() else {
				return;
			};
			// SAFETY: WebKit hands a valid image or null.
			let Some(image) = (unsafe { image.as_ref() }) else {
				// SAFETY: WebKit hands a valid error or null.
				let code = unsafe { error.as_ref() }.map(|error| error.code());
				tracing::debug!(id = id.0, code, "web view snapshot gave no image");
				return;
			};
			// SAFETY: a null proposed rect and no context or hints ask for
			// the image's own backing.
			let Some(cg) = (unsafe {
				image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None)
			}) else {
				tracing::warn!(id = id.0, "web view snapshot image has no backing");
				return;
			};
			DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
				DispatchQoS::UserInitiated,
			))
			.post(move || {
				let _span = tracing::trace_span!("snapshot_pixels", id = id.0).entered();
				let Some(still) = pixels(&cg) else {
					tracing::warn!(id = id.0, "cannot read the web view snapshot's pixels");
					return;
				};
				DispatchQueue::main().post(move || {
					// SAFETY: this closure runs on the main queue.
					let mtm = unsafe { MainThreadMarker::new_unchecked() };
					let view = target.into_inner(mtm);
					if let Some(view) = view.load() {
						view.dispatch(Event::WebView { id, event: WebViewEvent::Snapshot(still) });
					}
				});
			});
		});
		// SAFETY: the block outlives the call (WebKit copies it) and runs on
		// the main thread.
		unsafe { web.takeSnapshotWithConfiguration_completionHandler(Some(&configuration), &done) };
	}

	/// Loads `url` in web view `id`.
	pub fn navigate(&self, id: WebViewId, url: &str) {
		if let Some(web) = self.get(id) {
			web.load(url);
		}
	}

	/// Moves web view `id` through its history, reloads or stops it.
	pub fn go(&self, id: WebViewId, nav: WebNav) {
		let Some(web) = self.get(id) else {
			return;
		};
		// SAFETY: history and loading calls on the main thread; the
		// navigation tokens are unused.
		unsafe {
			match nav {
				WebNav::Back => drop(web.goBack()),
				WebNav::Forward => drop(web.goForward()),
				WebNav::Reload => drop(web.reload()),
				WebNav::Stop => web.stopLoading(),
			}
		}
	}

	/// Opens web view `id`'s Web Inspector in a window of its own
	/// (`_WKInspector`'s `show`, `WebKit`'s private API, as Safari's Develop
	/// menu does; it never docks: [`Entry::dock`]); where it lacks that,
	/// Safari's Develop menu inspects the page (the view is inspectable).
	pub fn inspect(&self, id: WebViewId) -> Option<WebInspector> {
		let web = self.get(id)?;
		if !web.respondsToSelector(sel!(_inspector)) {
			return Some(WebInspector::Unavailable(
				stencil_i18n::tr!("webview.inspector.mac").into_owned(),
			));
		}
		// SAFETY: selector presence checked above; it returns the view's
		// inspector (autoreleased, possibly nil) on the main thread.
		let inspector: Option<Retained<AnyObject>> = unsafe { msg_send![web, _inspector] };
		let inspector = inspector?;
		tracing::debug!(id = id.0, "web view inspector opening");
		// SAFETY: `_WKInspector`'s `show` takes nothing and returns nothing.
		let () = unsafe { msg_send![&inspector, show] };
		None
	}

	/// Gives web view `id` keyboard focus, or hands it back to the app.
	pub fn focus(&self, id: WebViewId, on: bool) {
		if let Some(web) = self.get(id) {
			web.focus(on);
		}
	}

	/// Runs `op` on web view `id`'s page; `None` when the answer follows as
	/// [`WebViewEvent::Answer`].
	#[cfg(feature = "webview-drive")]
	pub fn call(
		&self,
		id: WebViewId,
		call: u64,
		op: crate::WebCall,
	) -> Option<Result<crate::WebAnswer, String>> {
		match self.entry(id) {
			Some(entry) => entry.call(call, op),
			None => Some(Err(stencil_i18n::tr!("web_error.view_gone").into_owned())),
		}
	}

	/// Erases every cookie, storage and cache entry of `store` and of the
	/// stores its pages loading through proxies keep theirs in (nothing for
	/// a private one: its data goes with its view), then reloads the views
	/// of this window keeping their data there.
	pub fn clear(&self, store: WebStore<'_>, mtm: MainThreadMarker) {
		for data in webstore::family(store, mtm) {
			let pages: Vec<Weak<WebView>> = self
				.0
				.iter()
				// SAFETY: plain property reads on the main thread.
				.filter(|e| unsafe { std::ptr::eq(&*e.web.configuration().websiteDataStore(), &*data) })
				.map(|e| Weak::from(&*e.web))
				.collect();
			tracing::debug!(pages = pages.len(), "erasing website data");
			webstore::erase(&data, mtm, move || {
				for web in pages.iter().filter_map(Weak::load) {
					// SAFETY: a loading call on the main thread (the completion
					// runs there); the navigation token is unused.
					drop(unsafe { web.reload() });
				}
			});
		}
	}

	/// Removes web view `id`.
	pub fn destroy(&mut self, id: WebViewId) {
		if let Some(at) = self.0.iter().position(|e| e.web.ivars().id == id) {
			self.0.swap_remove(at).close();
			tracing::debug!(id = id.0, count = self.0.len(), "web view destroyed");
		}
	}
}

impl Drop for WebViews {
	fn drop(&mut self) {
		for entry in self.0.drain(..) {
			entry.close();
		}
	}
}
