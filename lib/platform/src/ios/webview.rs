//! Web views ([`crate::WebViewId`]): `WKWebView`s added as subviews of the
//! app's `StencilView`, drawn above its `CAMetalLayer` at the rectangles the
//! app gives (view points, top-left origin like UIKit's). As on macOS, each
//! has a [`Watcher`] (navigation and UI delegate, and the key-value observer
//! of `title`, `URL`, `estimatedProgress`, `canGoBack`, `canGoForward` and
//! its scroll view's `contentOffset`, [`WebViewEvent::Scrolled`]),
//! and the web view reports becoming and resigning first responder; all of
//! it reaches the app as [`Event::WebView`]. A page asking for a new window
//! opens nothing: the request is reported ([`WebViewEvent::NewWindow`]).
//! Every view is inspectable: Safari's Web Inspector on a Mac attaches to it
//! ([`WebViews::inspect`]).

use std::{
	cell::{Cell, RefCell},
	ffi::c_void,
	ptr::NonNull,
};

use block2::RcBlock;
use dispatch2::{DispatchQoS, DispatchQueue, GlobalQueueIdentifier, MainThreadBound};
use objc2::{
	DefinedClass, MainThreadMarker, MainThreadOnly, define_class, extern_class, extern_protocol,
	msg_send,
	rc::{Allocated, Retained, Weak},
	runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol},
	sel,
};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGImage;
use objc2_foundation::{NSArray, NSError, NSString, NSURL};
use objc2_quartz_core::{
	CACornerMask, CALayer, CAShapeLayer, CATransaction, CATransform3D, CATransform3DIdentity,
};

use super::{
	uikit::{self, UIResponder, UIView},
	view::StencilView,
};
use crate::{
	DRect, Event, WebInspector, WebNav, WebViewEvent, WebViewId, WebViewLook,
	layers::{
		even_corners, holes_mask, in_hole, intersect, layer_transform, pixels, rounded, set_mask,
		set_raster,
	},
};

#[link(name = "WebKit", kind = "framework")]
unsafe extern "C" {}

/// The web view properties each [`Watcher`] observes.
const OBSERVED: [&str; 6] =
	["title", "URL", "estimatedProgress", "canGoBack", "canGoForward", "scrollView.contentOffset"];

/// `NSURLErrorCancelled`: a navigation another one replaced, not a failure.
const CANCELED: isize = -999;

/// `WebKitErrorPlugInWillHandleLoad`: a media document (video, audio) was
/// handed to WebKit's player, which plays it; not a failure.
const PLUGIN_HANDLES: isize = 204;

/// `WebKitErrorFrameLoadInterruptedByPolicyChange`: the response is nothing
/// the view shows (a download, a file it cannot display), so the navigation
/// was dropped and the page stays: the app shows the reason without losing
/// the page it shows.
const INTERRUPTED: isize = 102;

/// `NSKeyValueObservingOptionNew`.
const OBSERVE_NEW: usize = 1;

extern_class!(
	/// `WKWebView`.
	#[unsafe(super(UIView, UIResponder, NSObject))]
	#[thread_kind = MainThreadOnly]
	#[derive(Debug, PartialEq, Eq, Hash)]
	pub struct WKWebView;
);

extern_protocol!(
	/// `WKNavigationDelegate`.
	pub unsafe trait WKNavigationDelegate: NSObjectProtocol {}
);

extern_protocol!(
	/// `WKUIDelegate`.
	pub unsafe trait WKUIDelegate: NSObjectProtocol {}
);

/// Where a web view reports to.
pub struct Target {
	/// The id the app knows it by.
	id:    WebViewId,
	/// The app's view (its superview).
	view:  Weak<StencilView>,
	/// The app is asking for focus right now: any other focus is a press's.
	asked: Cell<bool>,
}

impl Target {
	/// Delivers `event` to the app, if its view is still there.
	fn report(&self, event: WebViewEvent) {
		if let Some(view) = self.view.load() {
			view.dispatch(Event::WebView { id: self.id, event });
		}
	}
}

define_class!(
	// SAFETY:
	// - WKWebView may be subclassed; it is main-thread-only, declared below.
	// - `WebView` does not implement `Drop`.
	#[unsafe(super(WKWebView, UIView, UIResponder, NSObject))]
	#[thread_kind = MainThreadOnly]
	#[ivars = Target]
	pub struct WebView;

	// SAFETY: the method signatures match `UIResponder`'s.
	impl WebView {
		#[unsafe(method(becomeFirstResponder))]
		fn become_first_responder(&self) -> bool {
			// SAFETY: forwarding the same selector to WKWebView.
			let became: bool = unsafe { msg_send![super(self), becomeFirstResponder] };
			if became {
				let target = self.ivars();
				target.report(if target.asked.get() {
					WebViewEvent::Focus(true)
				} else {
					WebViewEvent::PointerFocus
				});
			}
			became
		}

		#[unsafe(method(resignFirstResponder))]
		fn resign_first_responder(&self) -> bool {
			// SAFETY: forwarding the same selector to WKWebView.
			let resigned: bool = unsafe { msg_send![super(self), resignFirstResponder] };
			if resigned {
				self.ivars().report(WebViewEvent::Focus(false));
			}
			resigned
		}
	}
);

/// Instance variables of [`WebFrame`].
pub struct FrameIvars {
	/// Its layer mask while holes cut it.
	holes: RefCell<Option<Retained<CAShapeLayer>>>,
}

define_class!(
	// SAFETY:
	// - UIView may be subclassed; it is main-thread-only, declared below.
	// - `WebFrame` does not implement `Drop`.
	#[unsafe(super(UIView, UIResponder, NSObject))]
	#[thread_kind = MainThreadOnly]
	#[ivars = FrameIvars]
	pub struct WebFrame;

	// SAFETY: the method signature matches `UIView`'s.
	impl WebFrame {
		/// Not in a hole: the layer mask does not stop `UIKit`'s hit-testing,
		/// and touches there are the app's view's, under it.
		#[unsafe(method(pointInside:withEvent:))]
		fn point_inside(&self, point: CGPoint, event: Option<&AnyObject>) -> bool {
			// `define_class!` converts the body's value: no early `return`.
			!in_hole(&self.ivars().holes, point)
				// SAFETY: forwarding the same selector and arguments to UIView.
				&& unsafe { msg_send![super(self), pointInside: point, withEvent: event] }
		}
	}
);

impl WebFrame {
	/// A container at `rect`, clipping what it holds.
	fn open(mtm: MainThreadMarker, rect: CGRect) -> Retained<Self> {
		let this = Self::alloc(mtm).set_ivars(FrameIvars { holes: RefCell::new(None) });
		// SAFETY: `initWithFrame:` is UIView's designated initializer;
		// `setClipsToBounds:` takes a BOOL.
		unsafe {
			let this: Retained<Self> = msg_send![super(this), initWithFrame: rect];
			let _: () = msg_send![&*this, setClipsToBounds: true];
			this
		}
	}
}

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
		fn did_fail_provisional(&self, web: &AnyObject, _navigation: Option<&AnyObject>, error: &NSError) {
			self.failed(web, error);
		}

		#[unsafe(method(webView:didFailNavigation:withError:))]
		fn did_fail(&self, web: &AnyObject, _navigation: Option<&AnyObject>, error: &NSError) {
			self.failed(web, error);
		}

		#[unsafe(method(webView:didCommitNavigation:))]
		fn did_commit(&self, web: &AnyObject, _navigation: Option<&AnyObject>) {
			// The reloads and links that follow read like this page.
			// SAFETY: `URL` is a WKWebView's optional address.
			let url: Option<Retained<NSURL>> = unsafe { msg_send![web, URL] };
			crate::webkit_encoding::read_unnamed_as_utf8(web, url.is_some_and(|url| url.isFileURL()));
		}
	}

	// SAFETY: the method signatures match `WKUIDelegate`.
	unsafe impl WKUIDelegate for Watcher {
		#[unsafe(method_id(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
		fn create_web_view(
			&self,
			_web: &AnyObject,
			_configuration: &AnyObject,
			action: &AnyObject,
			_features: &AnyObject,
		) -> Option<Retained<AnyObject>> {
			// SAFETY: WebKit hands a navigation action whose `request` has an
			// optional `URL`.
			let url: Option<Retained<NSURL>> = unsafe {
				let request: Retained<AnyObject> = msg_send![action, request];
				msg_send![&*request, URL]
			};
			if let Some(url) = url.and_then(|url| url.absoluteString()) {
				self.ivars().target.report(WebViewEvent::NewWindow(url.to_string()));
			}
			None
		}
	}
);

impl Watcher {
	/// A watcher reporting `web`'s changes to `target`, installed as its
	/// delegates and observer.
	fn install(mtm: MainThreadMarker, web: &Retained<WebView>, target: Target) -> Retained<Self> {
		let this = Self::alloc(mtm).set_ivars(WatcherIvars {
			target,
			web: web.clone(),
			scroll: Cell::new(0.0),
		});
		// SAFETY: plain NSObject `init` on a freshly allocated instance.
		let this: Retained<Self> = unsafe { msg_send![super(this), init] };
		// SAFETY: WebKit holds its delegates weakly; the entry keeps the
		// watcher, and `close` clears them before it goes. KVO on the retained
		// web view with a null context; `close` undoes it.
		unsafe {
			let _: () = msg_send![&**web, setNavigationDelegate: &*this];
			let _: () = msg_send![&**web, setUIDelegate: &*this];
			for path in OBSERVED {
				let _: () = msg_send![
					&**web,
					addObserver: &*this,
					forKeyPath: &*NSString::from_str(path),
					options: OBSERVE_NEW,
					context: std::ptr::null_mut::<c_void>()
				];
			}
		}
		this
	}

	/// The event reporting property `path`'s new value, if it is observed.
	fn observed(&self, path: &str) -> Option<WebViewEvent> {
		let web: &AnyObject = &self.ivars().web;
		// SAFETY: plain property reads with their documented types.
		unsafe {
			Some(match path {
				"title" => {
					let title: Option<Retained<NSString>> = msg_send![web, title];
					WebViewEvent::Title(title.map_or_default(|t| t.to_string()))
				},
				"URL" => {
					let url: Option<Retained<NSURL>> = msg_send![web, URL];
					WebViewEvent::Url(
						url.and_then(|url| url.absoluteString())
							.map_or_default(|url| url.to_string()),
					)
				},
				"estimatedProgress" => WebViewEvent::Progress(msg_send![web, estimatedProgress]),
				"scrollView.contentOffset" => {
					let scroll: Retained<AnyObject> = msg_send![web, scrollView];
					let offset: CGPoint = msg_send![&*scroll, contentOffset];
					return crate::webview::scrolled(&self.ivars().scroll, offset.y);
				},
				"canGoBack" | "canGoForward" => WebViewEvent::History {
					back:    msg_send![web, canGoBack],
					forward: msg_send![web, canGoForward],
				},
				_ => return None,
			})
		}
	}

	/// Reports a failed navigation (not one another replaced).
	fn failed(&self, web: &AnyObject, error: &NSError) {
		let plugin =
			error.code() == PLUGIN_HANDLES && error.domain().to_string() == "WebKitErrorDomain";
		if plugin {
			// A local video or audio file went to WebKit's player, which
			// sizes itself once: our page's player fits the view instead.
			// The file's load already gave the page's process read access
			// to it; the page names the file as its base URL.
			// SAFETY: `URL`, `isFileURL` and `absoluteString` take nothing;
			// `loadHTMLString:baseURL:` a string and a URL, returning a
			// navigation token, unused.
			unsafe {
				let url: Option<Retained<NSURL>> = msg_send![web, URL];
				if let Some(url) = url.filter(|u| u.isFileURL())
					&& let Some(page) = url
						.absoluteString()
						.and_then(|s| crate::webview::media_page(&s.to_string()))
				{
					let page = NSString::from_str(&page);
					let _: Option<Retained<AnyObject>> =
						msg_send![web, loadHTMLString: &*page, baseURL: &*url];
				}
			}
		}
		let dropped =
			error.code() == INTERRUPTED && error.domain().to_string() == "WebKitErrorDomain";
		if dropped {
			self
				.ivars()
				.target
				.report(WebViewEvent::Failed(stencil_i18n::tr!("webview.unshown").into_owned()));
		} else if error.code() != CANCELED && !plugin {
			tracing::debug!(code = error.code(), "web view navigation failed");
			let message = error.localizedDescription().to_string();
			self.ivars().target.report(WebViewEvent::Failed(message));
		}
	}

	/// Unregisters the observations and delegates.
	fn close(&self) {
		let web: &AnyObject = &self.ivars().web;
		// SAFETY: registered in `install` with this observer and these paths;
		// both are alive here. Clearing delegates on the main thread.
		unsafe {
			for path in OBSERVED {
				let _: () =
					msg_send![web, removeObserver: self, forKeyPath: &*NSString::from_str(path)];
			}
			let _: () = msg_send![web, setNavigationDelegate: std::ptr::null::<AnyObject>()];
			let _: () = msg_send![web, setUIDelegate: std::ptr::null::<AnyObject>()];
		}
	}
}

impl WebView {
	/// A web view in `view` at `rect` reporting as `id`, with its watcher;
	/// loads `url` (nothing while empty).
	fn open(
		view: &StencilView,
		id: WebViewId,
		url: &str,
		rect: DRect,
	) -> (Retained<Self>, Retained<Watcher>) {
		let mtm = view.mtm();
		let class = AnyClass::get(c"WKWebViewConfiguration").expect("WebKit defines configurations");
		// SAFETY: `new` makes a default configuration;
		// `initWithFrame:configuration:` is WKWebView's designated initializer.
		let web: Retained<Self> = unsafe {
			let configuration: Retained<AnyObject> = msg_send![class, new];
			let this = Self::alloc(mtm).set_ivars(Target {
				id,
				view: Weak::from(view),
				asked: Cell::new(false),
			});
			msg_send![super(this), initWithFrame: frame(rect), configuration: &*configuration]
		};
		// Safari's Web Inspector on a Mac (iOS 16.4+, [`WebViews::inspect`]).
		if crate::webview_policy().inspectable && web.class().responds_to(sel!(setInspectable:)) {
			// SAFETY: selector presence checked on the line above; it takes a
			// BOOL.
			let _: () = unsafe { msg_send![&*web, setInspectable: true] };
		}
		let watcher = Watcher::install(mtm, &web, Target {
			id,
			view: Weak::from(view),
			asked: Cell::new(false),
		});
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
			self
				.ivars()
				.report(WebViewEvent::Failed(stencil_i18n::tr!("webview.invalid_address", url = url)));
			return;
		};
		crate::webkit_encoding::read_unnamed_as_utf8(self, address.isFileURL());
		if address.isFileURL() {
			// WebKit loads local files only through `loadFileURL:`, with
			// read access granted to that one file. Video and audio then
			// move to a page of ours (`Watcher::failed`).
			// SAFETY: `loadFileURL:allowingReadAccessToURL:` takes two file
			// URLs and returns a navigation token, unused.
			unsafe {
				let _: Option<Retained<AnyObject>> =
					msg_send![self, loadFileURL: &*address, allowingReadAccessToURL: &*address];
			}
			return;
		}
		let class = AnyClass::get(c"NSURLRequest").expect("Foundation defines NSURLRequest");
		// SAFETY: `requestWithURL:` takes a URL; `loadRequest:` a request and
		// returns a navigation token, unused.
		unsafe {
			let request: Retained<AnyObject> = msg_send![class, requestWithURL: &*address];
			let _: Option<Retained<AnyObject>> = msg_send![self, loadRequest: &*request];
		}
	}

	/// Shows or hides the page's scrollbars, keeping its layout: the script
	/// runs now in an isolated world and, while hidden, again at the start
	/// of every document it loads.
	fn show_scrollbars(&self, shown: bool) {
		let source = NSString::from_str(crate::webview::scrollbars_script(shown));
		let name = NSString::from_str(crate::webview::SCRIPT_WORLD);
		let (Some(worlds), Some(scripts)) =
			(AnyClass::get(c"WKContentWorld"), AnyClass::get(c"WKUserScript"))
		else {
			tracing::warn!("WebKit script classes are missing; scrollbars are unchanged");
			return;
		};
		let no_handler: Option<&block2::DynBlock<dyn Fn(*mut AnyObject, *mut NSError)>> = None;
		let no_frame: Option<&AnyObject> = None;
		// SAFETY: WebKit's documented selectors with their argument types
		// (`WKUserScriptInjectionTimeAtDocumentStart` is 0); the user content
		// controller only holds this script of ours.
		unsafe {
			let world: Retained<AnyObject> = msg_send![worlds, worldWithName: &*name];
			let configuration: Retained<AnyObject> = msg_send![self, configuration];
			let content: Retained<AnyObject> = msg_send![&*configuration, userContentController];
			let _: () = msg_send![&*content, removeAllUserScripts];
			if !shown {
				let alloc: Allocated<AnyObject> = msg_send![scripts, alloc];
				let script: Retained<AnyObject> = msg_send![
					alloc,
					initWithSource: &*source,
					injectionTime: 0_isize,
					forMainFrameOnly: true,
					inContentWorld: &*world
				];
				let _: () = msg_send![&*content, addUserScript: &*script];
			}
			let _: () = msg_send![
				self,
				evaluateJavaScript: &*source,
				inFrame: no_frame,
				inContentWorld: &*world,
				completionHandler: no_handler
			];
		}
	}

	/// Zooms the page by `zoom` (positive; 1: none): its viewport is the
	/// view's size over it, drawn `zoom` times as large.
	///
	/// iOS lays a page out at the viewport its `<meta name="viewport">` asks
	/// for. `pageZoom` scales the content but not that viewport, so a
	/// `width=device-width` page ends short of the view's edge below 1 and
	/// past it above. The view scale divides the viewport too. A `WebKit`
	/// without that private property shows the page unzoomed.
	/// Any `zoom` that is not positive and finite counts as 1: `WebKit` raises
	/// an exception for it.
	fn zoom_page(&self, zoom: f64) {
		let zoom = if zoom > 0.0 && zoom.is_finite() {
			zoom
		} else {
			1.0
		};
		if self.class().responds_to(sel!(_setViewScale:)) {
			// SAFETY: selector presence checked on the line above; it takes a
			// positive CGFloat (does nothing when unchanged), on the main
			// thread.
			let _: () = unsafe { msg_send![self, _setViewScale: zoom] };
		}
	}

	/// Gives it keyboard focus, or hands focus back to the app's view while
	/// the page holds it (its content view, a subview, is first responder:
	/// the web view itself never is).
	fn focus(&self, on: bool) {
		if on {
			self.ivars().asked.set(true);
			// SAFETY: `becomeFirstResponder` takes nothing and returns a BOOL.
			let _: bool = unsafe { msg_send![self, becomeFirstResponder] };
			self.ivars().asked.set(false);
		} else if holds_first_responder(self)
			&& let Some(view) = self.ivars().view.load()
		{
			// SAFETY: as above.
			let _: bool = unsafe { msg_send![&*view, becomeFirstResponder] };
		}
	}
}

/// Whether `view` or a view inside it is first responder.
pub(super) fn holds_first_responder(view: &UIView) -> bool {
	// SAFETY: `isFirstResponder` takes nothing and returns a BOOL;
	// `subviews` returns the view's subviews.
	let (first, subviews) = unsafe {
		let first: bool = msg_send![view, isFirstResponder];
		let subviews: Retained<NSArray<UIView>> = msg_send![view, subviews];
		(first, subviews)
	};
	first || subviews.iter().any(|sub| holds_first_responder(&sub))
}

/// `rect` in the view's coordinates.
fn frame(rect: DRect) -> CGRect {
	uikit::rect(rect.x, rect.y, rect.w.max(0.0), rect.h.max(0.0))
}

/// A plain `UIView` at `rect`.
fn plain_view(mtm: MainThreadMarker, rect: CGRect) -> Retained<UIView> {
	// SAFETY: `initWithFrame:` is UIView's designated initializer.
	unsafe { msg_send![UIView::alloc(mtm), initWithFrame: rect] }
}

/// `view`'s backing layer.
fn layer_of(view: &UIView) -> Retained<CALayer> {
	// SAFETY: every UIView has a layer.
	unsafe { msg_send![view, layer] }
}

/// One embedded web view.
struct Entry {
	/// The container: shows the part of the page its clip leaves (view
	/// axes), with its opacity and holes; takes no touches while the page
	/// takes none, nor in its holes (they reach the app's view under it).
	frame:   Retained<WebFrame>,
	/// The page's box in `frame`, anchored at its top-left: offset for a
	/// plain page, carrying the layer transform of a transformed one.
	tilt:    Retained<UIView>,
	/// The web view, filling `tilt`.
	web:     Retained<WebView>,
	/// Its delegates and observer.
	watcher: Retained<Watcher>,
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
}

impl Entry {
	/// Places the container at the part of the page that shows and the page
	/// inside it (moving an unclipped plain page moves the container only).
	///
	/// A page keeps its layout size: a scaled one is its own box under a
	/// scale (UIKit maps touches through it), a transformed one under the
	/// layer transform. A page zoom would clamp text to `WebKit`'s minimum
	/// logical font size and reflow it.
	fn arrange(&self) {
		let rect = self.rect.get();
		let shown = self.shown();
		uikit::set_frame(&self.frame, frame(shown));
		let look = self.look.borrow();
		let zoomed = (look.zoom - 1.0).abs() > 1e-6;
		let page = (f64::from(look.size.w), f64::from(look.size.h));
		let (size, at, transform) = match &look.transform {
			None => {
				let at = CGPoint::new(rect.x - shown.x, rect.y - shown.y);
				if zoomed {
					(page, at, Some(CATransform3D::new_scale(look.zoom, look.zoom, 1.0)))
				} else {
					((rect.w, rect.h), at, None)
				}
			},
			Some(m) => (page, CGPoint::new(0.0, 0.0), Some(layer_transform(m, shown))),
		};
		// Flatten tilted tiles at the compositor's density, not the ratio
		// of the rotated bounding rectangle to the layout box.
		let web = layer_of(&self.web);
		let raster = look
			.transform
			.is_some()
			.then(|| look.density.unwrap_or_else(|| web.contentsScale()));
		drop(look);
		if self.raster.replace(raster) != raster {
			set_raster(&web, raster);
		}
		let layer = layer_of(&self.tilt);
		// SAFETY: an immutable Core Animation constant.
		let transform = transform.unwrap_or(unsafe { CATransform3DIdentity });
		layer.setAnchorPoint(CGPoint::new(0.0, 0.0));
		layer.setTransform(transform);
		layer.setBounds(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(size.0, size.1)));
		layer.setPosition(at);
		let page = uikit::rect(0.0, 0.0, size.0.max(0.0), size.1.max(0.0));
		uikit::set_frame(&self.web, page);
		self.cut_holes();
	}

	/// The part of the page's rectangle its clip leaves.
	fn shown(&self) -> DRect {
		let rect = self.rect.get();
		self
			.look
			.borrow()
			.clip
			.map_or(rect, |clip| intersect(rect, clip.as_drect()))
	}

	/// Applies the look: opacity, touch input, corners and holes.
	fn restyle(&self) {
		let look = self.look.borrow();
		// A transformed page's views keep their untransformed frames, which
		// UIKit hit-tests: touches go to the document, which hit-tests the
		// element as drawn.
		let touches = look.interactive && look.transform.is_none();
		// SAFETY: `setAlpha:` takes a CGFloat, `setUserInteractionEnabled:`
		// a BOOL.
		unsafe {
			let _: () = msg_send![&*self.frame, setAlpha: look.alpha.clamp(0.0, 1.0)];
			let _: () = msg_send![&*self.frame, setUserInteractionEnabled: touches];
		}
		// The corners are in the page's own box, the web view's.
		let radius = look.radius;
		let even = even_corners(radius);
		let web = layer_of(&self.web);
		let (corner, corners) = even.unwrap_or((0.0, 0));
		web.setCornerRadius(corner);
		web.setMaskedCorners(CACornerMask(corners));
		web.setMasksToBounds(corner > 0.0);
		if look.scrollbars != self.bars.get() {
			self.bars.set(look.scrollbars);
			self.web.show_scrollbars(look.scrollbars);
		}
		self.web.zoom_page(look.page_zoom);
		let uneven = even.is_none().then_some(radius);
		drop(look);
		let tilt = layer_of(&self.tilt);
		let size = tilt.bounds().size;
		let path = uneven
			.map(|radius| rounded(DRect { x: 0.0, y: 0.0, w: size.width, h: size.height }, radius));
		set_mask(&tilt, &self.corners, path.as_deref().map(|p| &**p));
		self.cut_holes();
	}

	/// Masks the container so the holes show what the app draws there, or
	/// removes the mask without holes.
	fn cut_holes(&self) {
		let layer = layer_of(&self.frame);
		let look = self.look.borrow();
		let slot = &self.frame.ivars().holes;
		if look.holes.is_empty() {
			set_mask(&layer, slot, None);
		} else {
			set_mask(&layer, slot, Some(&holes_mask(self.shown(), &look.holes)));
		}
	}

	/// Hands focus back, stops observing and loading, and leaves the view.
	fn close(&self) {
		self.web.focus(false);
		self.watcher.close();
		// SAFETY: `stopLoading` and `removeFromSuperview` take nothing.
		unsafe {
			let _: () = msg_send![&*self.web, stopLoading];
			let _: () = msg_send![&*self.frame, removeFromSuperview];
		}
	}
}

/// A view's web views.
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

	/// Embeds a web view loading `url` at `rect` in `view`, in front of the
	/// others.
	pub fn create(&mut self, view: &StencilView, url: &str, rect: DRect) -> WebViewId {
		let id = WebViewId::next();
		let mtm = view.mtm();
		let container = WebFrame::open(mtm, frame(rect));
		let tilt = plain_view(mtm, frame(rect));
		tracing::debug!(id = ?id, "web view created");
		let (web, watcher) = WebView::open(view, id, url, rect);
		// SAFETY: `addSubview:` takes a view.
		unsafe {
			let _: () = msg_send![&*tilt, addSubview: &*web];
			let _: () = msg_send![&*container, addSubview: &*tilt];
			let _: () = msg_send![view, addSubview: &*container];
		}
		let entry = Entry {
			frame: container,
			tilt,
			web,
			watcher,
			rect: Cell::new(rect),
			look: RefCell::new(WebViewLook::default()),
			corners: RefCell::new(None),
			bars: Cell::new(true),
			raster: Cell::new(None),
		};
		entry.arrange();
		self.0.push(entry);
		id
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

	/// Stacks the web views in `order` (back to front) in front of the ones
	/// it leaves out. `bringSubviewToFront:` keeps each in its window.
	pub fn order(&self, view: &StencilView, order: &[WebViewId]) {
		for id in order {
			if let Some(entry) = self.entry(*id) {
				// SAFETY: `bringSubviewToFront:` takes one of the view's subviews.
				let _: () = unsafe { msg_send![view, bringSubviewToFront: &*entry.frame] };
			}
		}
	}

	/// Shows or hides web view `id` (a hidden one gives up focus).
	pub fn set_visible(&self, id: WebViewId, visible: bool) {
		if let Some(entry) = self.entry(id) {
			if !visible {
				entry.web.focus(false);
			}
			// SAFETY: `setHidden:` takes a BOOL.
			let _: () = unsafe { msg_send![&*entry.frame, setHidden: !visible] };
		}
	}

	/// Takes a still of web view `id`'s page as it shows now
	/// (`takeSnapshotWithConfiguration:`); a worker copies the pixels and
	/// the app receives [`WebViewEvent::Snapshot`] on the main thread.
	pub fn snapshot(&self, id: WebViewId) {
		let Some(web) = self.get(id) else {
			return;
		};
		let mtm = web.mtm();
		let class = AnyClass::get(c"WKSnapshotConfiguration").expect("WebKit defines it");
		// SAFETY: `new` makes a default configuration; `setAfterScreenUpdates:`
		// takes a BOOL (the page as it shows, without waiting for a paint).
		let configuration: Retained<AnyObject> = unsafe {
			let configuration: Retained<AnyObject> = msg_send![class, new];
			let _: () = msg_send![&*configuration, setAfterScreenUpdates: false];
			configuration
		};
		let target = Cell::new(Some(MainThreadBound::new(web.ivars().view.clone(), mtm)));
		let done = RcBlock::new(move |image: *mut AnyObject, _error: *mut NSError| {
			let Some(target) = target.take() else {
				return;
			};
			if image.is_null() {
				tracing::debug!("web view snapshot failed");
				return;
			}
			// SAFETY: WebKit hands a live `UIImage`; `CGImage` returns its
			// backing image unretained, retained here.
			let cg: Option<CFRetained<CGImage>> = unsafe {
				let cg: *mut CGImage = msg_send![&*image, CGImage];
				NonNull::new(cg).map(|cg| CFRetained::retain(cg))
			};
			let Some(cg) = cg else {
				return;
			};
			DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
				DispatchQoS::UserInitiated,
			))
			.exec_async(move || {
				let Some(still) = pixels(&cg) else {
					return;
				};
				DispatchQueue::main().exec_async(move || {
					// SAFETY: this closure runs on the main queue.
					let mtm = unsafe { MainThreadMarker::new_unchecked() };
					if let Some(view) = target.into_inner(mtm).load() {
						view.dispatch(Event::WebView { id, event: WebViewEvent::Snapshot(still) });
					}
				});
			});
		});
		// SAFETY: the configuration is a `WKSnapshotConfiguration`; WebKit
		// copies the block and calls it on the main thread.
		let _: () = unsafe {
			msg_send![web, takeSnapshotWithConfiguration: &*configuration, completionHandler: &*done]
		};
	}

	/// Loads `url` in web view `id`.
	pub fn navigate(&self, id: WebViewId, url: &str) {
		if let Some(web) = self.get(id) {
			web.load(url);
		}
	}

	/// Finds text without raising the system's find interaction.
	#[cfg(feature = "webview-drive")]
	pub fn find_text(
		&self,
		id: WebViewId,
		call: u64,
		text: &str,
		backwards: Option<bool>,
	) -> Option<Result<crate::WebAnswer, String>> {
		let Some(web) = self.get(id) else {
			return Some(Err(stencil_i18n::tr!("web_error.page_gone").into_owned()));
		};
		let target = Target { id, view: web.ivars().view.clone(), asked: Cell::new(false) };
		crate::webcall::wk_find(web, text, backwards, move |answer| {
			target.report(WebViewEvent::Answer { call, result: Ok(answer) });
		});
		None
	}

	/// Moves web view `id` through its history, reloads or stops it.
	pub fn go(&self, id: WebViewId, nav: WebNav) {
		let Some(web) = self.get(id) else {
			return;
		};
		// SAFETY: history and loading calls taking nothing; the navigation
		// tokens are unused.
		unsafe {
			match nav {
				WebNav::Back => {
					let _: Option<Retained<AnyObject>> = msg_send![web, goBack];
				},
				WebNav::Forward => {
					let _: Option<Retained<AnyObject>> = msg_send![web, goForward];
				},
				WebNav::Reload => {
					let _: Option<Retained<AnyObject>> = msg_send![web, reload];
				},
				WebNav::Stop => {
					let _: () = msg_send![web, stopLoading];
				},
			}
		}
	}

	/// Where web view `id`'s Web Inspector is: iOS opens none in the app,
	/// but Safari on a Mac inspects the page (the view is inspectable).
	pub fn inspect(&self, id: WebViewId) -> Option<WebInspector> {
		self.get(id)?;
		Some(WebInspector::Unavailable(stencil_i18n::tr!("webview.inspector.ios").into_owned()))
	}

	/// Gives web view `id` keyboard focus, or hands it back to the app.
	pub fn focus(&self, id: WebViewId, on: bool) {
		if let Some(web) = self.get(id) {
			web.focus(on);
		}
	}

	/// Removes web view `id`.
	pub fn destroy(&mut self, id: WebViewId) {
		tracing::debug!(id = ?id, "web view destroyed");
		if let Some(at) = self.0.iter().position(|e| e.web.ivars().id == id) {
			self.0.swap_remove(at).close();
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
