//! [`Host`]: the app's handle to the canvas and host services in the browser.

use std::rc::{Rc, Weak};

use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::HtmlCanvasElement;

#[cfg(feature = "share")]
use super::share;
#[cfg(feature = "webview")]
use super::webview;
use super::{drag, shared::Shared};
#[cfg(any(feature = "share", feature = "webview"))]
use crate::Rect;
#[cfg(feature = "tray")]
use crate::Tray;
use crate::{
	Backdrop, Cursor, DragData, DragOps, DropOp, Image, Menu, Size, TextFieldFrame, TextInput, Vec2,
};
#[cfg(feature = "share")]
use crate::{HostError, ShareData};
#[cfg(feature = "webview")]
use crate::{WebNav, WebViewId, WebViewLook};

/// Handle passed to every [`App`](crate::App) callback: the canvas and host
/// services.
///
/// Frame scheduling, cursor, text input, clipboard, context menus,
/// accessibility, drag and drop and system settings work as on macOS (drags
/// out of the canvas within the browser's limits: see
/// [`Self::start_drag`]); window-chrome services (and the Dock menu and tray)
/// have no web meaning and are documented no-ops. Dialogs, notifications,
/// URLs and the clipboard go through the browser's APIs within its limits
/// (no file paths; see each method); file-system shell services are
/// [`HostError::Unsupported`](crate::HostError::Unsupported).
pub struct Host {
	/// State shared with the DOM listeners.
	pub(super) shared: Rc<Shared>,
}

impl Host {
	/// Wraps the mounted canvas's state.
	pub(super) const fn new(shared: Rc<Shared>) -> Self {
		Self { shared }
	}

	/// The canvas the app renders into, for `Surface::from_canvas`.
	pub fn canvas(&self) -> HtmlCanvasElement {
		self.shared.canvas.clone()
	}

	/// Current canvas size in points (CSS px).
	pub fn size(&self) -> Size {
		self.shared.size().as_size()
	}

	/// Device pixels per point (`devicePixelRatio`).
	pub fn scale(&self) -> f64 {
		self.shared.scale()
	}

	/// Current time in seconds on the `performance.now()` clock.
	pub fn now(&self) -> f64 {
		self.shared.now()
	}

	/// Requests a [`frame`](crate::App::frame) on the next animation frame.
	pub fn request_frame(&mut self) {
		self.shared.request_frame();
	}

	/// Runs requested frames on every n-th display refresh at most; `None`:
	/// every refresh. Synchronous resize frames and frames for a returned
	/// drawable are exempt.
	pub fn set_frame_limit(&mut self, hz: Option<f64>) {
		self.shared.set_frame_limit(hz);
	}

	/// Requests a frame after `seconds` (an earlier pending request wins).
	pub fn request_frame_after(&mut self, seconds: f64) {
		self.shared.request_frame_after(seconds);
	}

	/// A handle that wakes the app ([`App::wake`](crate::App::wake)) from a
	/// later task, e.g. when a future completes.
	pub fn proxy(&self) -> Proxy {
		Proxy { shared: Rc::downgrade(&self.shared) }
	}

	/// No-op: the page lays out the canvas; size changes arrive through
	/// [`App::resized`](crate::App::resized).
	pub const fn set_content_size(&mut self, _size: Size) {}

	/// Always `false`: the browser has no live-resize mode.
	pub const fn live_resizing(&self) -> bool {
		false
	}

	/// Whether the canvas is the page's fullscreen element.
	pub fn is_fullscreen(&self) -> bool {
		self.shared.fullscreen.get()
	}

	/// Always 0: the page has no traffic lights.
	pub const fn traffic_lights_inset(&self) -> f64 {
		0.0
	}

	/// No-op: the page has no traffic lights.
	pub const fn set_titlebar_height(&mut self, _height: f64) {}

	/// No-op: the page cannot see or blur what is behind the browser.
	pub const fn set_backdrop(&mut self, _backdrop: Backdrop) {}

	/// Sets the mouse cursor shown over the canvas (its CSS `cursor`).
	pub fn set_cursor(&mut self, cursor: Cursor) {
		self.shared.set_cursor(cursor);
	}

	/// Hides the pointer over the canvas while the user types, until the
	/// mouse moves.
	pub fn hide_pointer(&mut self) {
		self.shared.hide_pointer();
	}

	/// No-op: the page cannot move the browser window.
	pub const fn begin_window_drag(&mut self) {}

	/// No-op: the page has no titlebar.
	pub const fn titlebar_double_click(&mut self) {}

	/// Focuses (`Some`) or blurs (`None`) text input. While focused, a hidden
	/// `<textarea>` over the caret holds keyboard focus; unconsumed key-downs
	/// arrive as [`Event::Text`](crate::Event::Text),
	/// [`Event::Preedit`](crate::Event::Preedit) and
	/// [`Event::Command`](crate::Event::Command), and the caret places the
	/// IME candidate window.
	pub fn set_text_input(&mut self, input: Option<&TextInput>) {
		self
			.shared
			.set_text_input(input.map(|input| input.caret.as_drect()));
	}

	/// A finger or pen tapped (a press that clicked, reported after the text
	/// input it focused): a finger's lift then focuses the hidden
	/// `<textarea>`, which raises a phone browser's software keyboard; a pan,
	/// a scrollbar drag or a long press reports none, so it raises none.
	pub fn tapped(&mut self, kind: crate::PointerType) {
		if kind == crate::PointerType::Touch {
			self.shared.touch_tapped.set(true);
		}
	}

	/// Whether the page has a software keyboard up, as far as a browser says:
	/// the hidden `<textarea>` that raises it has the focus on a touch-first
	/// device. Android's Back can put the keyboard away and leave the focus.
	pub fn keyboard_up(&self) -> bool {
		super::shared::touch_first() && self.shared.is_active(&self.shared.textarea)
	}

	/// Always `false`: the hidden `<textarea>` mirrors no field
	/// ([`TextInput::field`] stays `None`).
	pub const fn reads_text_fields(&self) -> bool {
		false
	}

	/// No-op: nothing asks for handwriting targets
	/// ([`Event::FindTextFields`](crate::Event::FindTextFields)).
	pub const fn set_text_fields(&mut self, _fields: &[TextFieldFrame]) {}

	/// Ignored: browsers give pages no way to turn the system's input
	/// method off.
	pub const fn set_ime(&mut self, _on: bool) {}

	/// Drops the composition the browser's input method holds, committing
	/// nothing: the app committed it itself.
	pub fn end_composition(&mut self) {
		self.shared.discard_composition();
	}

	/// The `prefers-reduced-motion: reduce` media query.
	pub fn reduce_motion(&self) -> bool {
		self.shared.reduce_motion.get()
	}

	/// `prefers-reduced-transparency: reduce`; false if unsupported by the
	/// browser. Requires `reduce-transparency`.
	#[cfg(feature = "reduce-transparency")]
	pub fn reduce_transparency(&self) -> bool {
		self.shared.reduce_transparency.get()
	}

	/// `prefers-contrast: more`; false if unsupported by the browser.
	pub fn increase_contrast(&self) -> bool {
		self.shared.increase_contrast.get()
	}

	/// No standardized browser media query exposes Differentiate Without Color.
	pub const fn differentiate_without_color(&self) -> bool {
		false
	}

	/// The `prefers-color-scheme: dark` media query.
	pub fn dark_appearance(&self) -> bool {
		self.shared.dark.get()
	}

	/// This canvas's menu. The page shows no menu bar: only the accelerators
	/// of `menu`'s enabled items apply (`None` removes them). A key-down the
	/// app does not consume and that matches one performs the item (its
	/// [`Event::Menu`](crate::Event::Menu), an Edit role's
	/// [`Event::Command`](crate::Event::Command), Toggle Full Screen) and is
	/// kept from the browser, before the Edit-menu key equivalents; Copy and
	/// Cut on ⌘C/⌘X (Ctrl+C/X) arrive through the browser's clipboard event
	/// instead, which can write the clipboard. The app name in role labels is
	/// `document.title`.
	pub fn set_menu(&mut self, menu: Option<&Menu>) {
		self.shared.set_menu(menu);
	}

	/// Shows `menu` as a context menu with its top-left at `at` (view
	/// points), flipped and clamped to stay in the viewport, after the
	/// current callback returns; replaces an open one (whose
	/// [`Event::MenuClosed`](crate::Event::MenuClosed) comes first). The page
	/// draws it as an HTML overlay with the pointer and keyboard (arrows,
	/// Home/End, Enter/Space, Escape, type-ahead); a press outside it, the
	/// page losing focus, a resize or a scroll dismisses it. Choosing an item
	/// delivers [`Event::Menu`](crate::Event::Menu) (roles are performed),
	/// then [`Event::MenuClosed`](crate::Event::MenuClosed); keyboard focus
	/// returns to the canvas (or the text-input element).
	pub fn popup_menu(&mut self, menu: &Menu, at: Vec2) {
		self.shared.request_popup(menu, at.as_dvec2());
	}

	/// Closes the open context menu (Electron `closePopup`);
	/// [`Event::MenuClosed`](crate::Event::MenuClosed) follows. No-op without
	/// one.
	pub fn close_popup_menu(&mut self) {
		self.shared.close_popup();
	}

	/// No-op: the page has no Dock icon.
	#[cfg(feature = "tray")]
	pub const fn set_dock_menu(&mut self, _menu: Option<&Menu>) {}

	/// No-op: the canvas always takes the pointer (macOS lets it pass
	/// through to the windows below).
	pub const fn set_click_through(&mut self, _on: bool) {}

	/// No-op: the page has no tray.
	#[cfg(feature = "tray")]
	pub const fn set_tray(&mut self, _tray: Option<&Tray>) {}

	/// Always true on the web: browsers don't reveal screen readers, so the
	/// mirror is kept current.
	pub const fn accessibility_active(&self) -> bool {
		true
	}

	/// Applies an AccessKit update (node bounds in view points = canvas CSS
	/// px, top-left origin; root = the window node) to the page's
	/// accessibility mirror.
	///
	/// The mirror is a transparent, pointer-inert DOM subtree over the canvas
	/// with one ARIA element per node at the node's bounds, which the browser
	/// exposes to screen readers. A screen reader activating an element
	/// delivers [`Event::AccessibilityAction`](crate::Event::AccessibilityAction)
	/// with [`Action::Click`](accesskit::Action::Click) for its nearest
	/// clickable node; moving DOM focus onto one delivers
	/// [`Action::ScrollIntoView`](accesskit::Action::ScrollIntoView) (when
	/// outside the canvas) and [`Action::Focus`](accesskit::Action::Focus).
	/// The focused node is announced through `aria-activedescendant` on the
	/// canvas and the text-input element, so the app moving focus never takes
	/// keyboard focus (or an IME composition) away from them; DOM focus
	/// follows the app's focus only while a screen reader holds it in the
	/// mirror. [`Event::AccessibilityActive`](crate::Event::AccessibilityActive)
	/// `(true)` arrives once after [`App::attached`](crate::App::attached)
	/// and the first frame, asking for the complete tree.
	pub fn update_accessibility(&mut self, update: accesskit::TreeUpdate) {
		self.shared.update_accessibility(update);
	}

	/// Answers the [`Event::DragEnter`](crate::Event::DragEnter) /
	/// [`Event::DragOver`](crate::Event::DragOver) being handled: the
	/// operation a drop here would perform, or `None` to reject (the answer
	/// for any event the app leaves unanswered). An operation outside the
	/// event's `allowed` set rejects. No-op outside those events.
	///
	/// The answer becomes the browser event's `dropEffect` (`none` rejects;
	/// the event is canceled either way, so a file dropped on the canvas
	/// never replaces the page). Browsers repeat `dragover` while the pointer
	/// rests; those repeats reuse the last answer without an event, as does
	/// one that arrives while the app is mid-callback (queued; delivered
	/// afterwards, it answers the next one), and a queued `DragEnter` rejects
	/// until then.
	pub fn set_drop_operation(&mut self, op: Option<DropOp>) {
		self.shared.drag.set_answer(op);
	}

	/// Drags `data` out of the window, starting from the pointer press or
	/// drag being handled (no-op otherwise): `image` follows the pointer,
	/// held at its point (image points from its top-left; a small default
	/// image when `None`); `allowed` is what targets may do. Runs after the
	/// callback returns; ends with
	/// [`Event::DragEnded`](crate::Event::DragEnded).
	///
	/// Browsers start drags themselves, from a press on a `draggable`
	/// element that moves past their threshold, and decide at the press, so
	/// on the web this works only while handling the primary button's
	/// [`Event::PointerDown`](crate::Event::PointerDown): the canvas becomes
	/// `draggable` for that press (which keeps its default action and gives
	/// up pointer capture), and once the pointer moves the browser takes over
	/// the gesture: no further pointer events or `PointerUp` for it, only the
	/// drag, then `DragEnded` with the operation the target reported (browsers
	/// may report none for drops into other apps). Released first, the press
	/// delivers `DragEnded(None)` before its
	/// [`Event::PointerUp`](crate::Event::PointerUp). Called anywhere else
	/// (including a pointer move after the press), or with an empty `allowed`
	/// set, it delivers `DragEnded(None)` after the callback.
	///
	/// The drag carries `data.text` as `text/plain` and `data.urls` as
	/// `text/uri-list`; pages cannot hand files to other apps, so
	/// `data.files` and `data.blobs` only reach this page's canvases, where a
	/// drop delivers `data` unchanged. The image is placed out of view in the
	/// page for the browser to render (Safari may show its default image
	/// instead).
	pub fn start_drag(&mut self, data: &DragData, image: Option<(&Image, Vec2)>, allowed: DragOps) {
		let image = image.map(|(image, at)| (image, at.as_dvec2()));
		drag::start(&self.shared, data, image, allowed);
	}

	/// Whether [`start_drag`](Self::start_drag) can start a browser drag
	/// now: only while the primary press of a mouse or pen is delivered. A
	/// drag asked for at any other time (a move past the app's threshold, a
	/// finger's press) is the window's to carry inside the page.
	pub fn drags_out(&self) -> bool {
		self.shared.drag.delivering_press()
	}

	/// Shares `data` through `navigator.share` (the Web Share API), called
	/// right away so it runs inside the user gesture being handled (browsers
	/// refuse it otherwise); the browser places its sheet itself, so `anchor`
	/// is unused. The first URL is shared as the link, further ones are
	/// appended to the text.
	/// [`Event::ShareFinished`](crate::Event::ShareFinished) follows: `Some("
	/// share")` once shared, `None` when canceled.
	///
	/// # Errors
	///
	/// [`HostError::Unsupported`] without the API or with files (pages have
	/// no file paths); [`HostError::Failed`] when the browser throws (e.g.
	/// outside a user gesture). No event follows an error.
	#[cfg(feature = "share")]
	pub fn share(&mut self, data: &ShareData, _anchor: Rect) -> Result<(), HostError> {
		share::share(&self.shared, data)
	}

	/// Unmounts (like [`Mount::unmount`](crate::Mount::unmount)) after the
	/// current callback returns.
	pub fn quit(&mut self) {
		self.shared.request_quit();
	}

	/// No-op: a page cannot bring its tab to the front.
	pub const fn activate_app(&mut self) {}

	/// No-op: a page cannot hide its tab.
	pub const fn hide_app(&mut self) {}

	/// Embeds a web view loading `url` (nothing while empty) at `rect` (CSS
	/// px) over the canvas; what it does arrives as
	/// [`Event::WebView`](crate::Event::WebView) under the returned id.
	///
	/// Web: an `<iframe>`; a cross-origin page reports only loading, focus
	/// and the address asked for, and sites refusing to be framed show the
	/// browser's refusal. Every frame keeps its data in the browser's store
	/// for its site (`store` is not honored) and loads through the
	/// browser's network (nor is `proxy`); the browser serves every page
	/// (`needs` changes nothing).
	#[cfg(feature = "webview")]
	pub fn create_webview(
		&mut self,
		url: &str,
		rect: Rect,
		_store: crate::WebStore<'_>,
		_proxy: Option<crate::WebProxy<'_>>,
		_needs: crate::WebNeeds,
	) -> WebViewId {
		webview::create(&self.shared, url, rect.as_drect())
	}

	/// Nothing: browsers keep a frame's connections apart from its
	/// embedder's (partitioned by site), so the app's document cannot
	/// connect ahead for a page it frames.
	#[cfg(feature = "webview")]
	pub const fn warm_web(&mut self, _store: crate::WebStore<'_>, _url: &str) {}

	/// No-op: a page cannot erase other sites' data in the browser's store
	/// ([`Self::create_webview`]), and apps offer no erasing of it there.
	#[cfg(feature = "webview")]
	pub const fn clear_web_data(&mut self, _store: crate::WebStore<'_>) {}

	/// Answers at once that a frame cannot be driven
	/// ([`WebCall`](crate::WebCall)): cross-origin frames keep their pages
	/// to themselves.
	#[cfg(feature = "webview-drive")]
	pub fn webview_call(
		&mut self,
		_id: WebViewId,
		_call: u64,
		_op: crate::WebCall,
	) -> Option<Result<crate::WebAnswer, String>> {
		Some(crate::webcall::unsupported())
	}

	/// Shows or hides web view `id`; hiding it gives focus back to the
	/// canvas.
	#[cfg(feature = "webview")]
	pub fn set_webview_visible(&mut self, id: WebViewId, visible: bool) {
		webview::set_visible(&self.shared, id, visible);
	}

	/// Does nothing: this engine opens no popups of its own, every new window
	/// is the app's ([`WebViewEvent::NewWindow`](crate::WebViewEvent::NewWindow)).
	#[cfg(feature = "webview")]
	pub const fn set_webview_popups(&mut self, _id: WebViewId, _on: bool) {}

	/// Loads `url` in web view `id`.
	#[cfg(feature = "webview")]
	pub fn webview_navigate(&mut self, id: WebViewId, url: &str) {
		webview::navigate(&self.shared, id, url);
	}

	/// Moves web view `id` through its history (same-origin frames only),
	/// reloads or stops it.
	#[cfg(feature = "webview")]
	pub fn webview_go(&mut self, id: WebViewId, nav: WebNav) {
		webview::go(&self.shared, id, nav);
	}

	/// Gives web view `id` keyboard focus (`true`), or hands it back to the
	/// canvas.
	#[cfg(feature = "webview")]
	pub fn focus_webview(&mut self, id: WebViewId, focus: bool) {
		webview::focus(&self.shared, id, focus);
	}

	/// Removes web view `id`.
	#[cfg(feature = "webview")]
	pub fn destroy_webview(&mut self, id: WebViewId) {
		webview::destroy(&self.shared, id);
	}

	/// Moves web view `id` to `rect` (CSS px) and, with `look`, restyles it
	/// in the same placement, as CSS on its `<iframe>`: `border-radius`,
	/// `matrix3d` transform, `opacity`, `pointer-events` (the wheel follows
	/// clicks: a frame cannot take one without the other) and a mask for
	/// the clip and holes (none on a transformed frame).
	#[cfg(feature = "webview")]
	pub fn place_webview(&mut self, id: WebViewId, rect: Rect, look: Option<&WebViewLook>) {
		webview::update(&self.shared, id, rect.as_drect(), look);
	}

	/// Stacks the web views in `order`, back to front (`z-index`); views it
	/// leaves out go behind.
	#[cfg(feature = "webview")]
	pub fn order_webviews(&mut self, order: &[WebViewId]) {
		webview::order(&self.shared, order);
	}

	/// Asks web view `id` for a still of its page: a cross-origin frame
	/// cannot be captured, so none comes (the app keeps what it draws
	/// meanwhile).
	#[cfg(feature = "webview")]
	pub const fn webview_snapshot(&mut self, _id: WebViewId) {}

	/// Opens web view `id`'s Web Inspector in a window of its own (`None`),
	/// or says where it is instead.
	///
	/// Web: never in the app; the frame is part of the browser tab, which
	/// its developer tools inspect.
	#[cfg(feature = "webview")]
	pub fn inspect_webview(&mut self, _id: WebViewId) -> Option<crate::WebInspector> {
		Some(crate::WebInspector::Unavailable(
			stencil_i18n::tr!("webview.inspector.web").into_owned(),
		))
	}

	/// Whether web views move in the same displayed frame as the canvas:
	/// yes, their CSS changes render with the page's frame.
	#[cfg(feature = "webview")]
	pub const fn webviews_in_step(&self) -> bool {
		true
	}

	/// Always `true`: a web view is made at once.
	#[cfg(feature = "webview")]
	pub const fn webviews_ready(&self) -> bool {
		true
	}

	/// Whether a web view can show transformed: yes (`matrix3d`).
	#[cfg(feature = "webview")]
	pub const fn webview_transforms(&self) -> bool {
		true
	}

	/// Whether a web view can show translucent: yes (`opacity`).
	#[cfg(feature = "webview")]
	pub const fn webview_alpha(&self) -> bool {
		true
	}

	/// Whether a web view takes stills of its page: no (a frame's pixels
	/// are not the page's to read).
	#[cfg(feature = "webview")]
	pub const fn webview_stills(&self) -> bool {
		false
	}

	/// Whether web view `id`'s page shows in the app's own scene (its frames
	/// come as [`WebViewEvent::Frame`](crate::WebViewEvent::Frame), its view
	/// only takes input): no, every page here shows in a view of its own
	/// above the app's.
	#[cfg(feature = "webview")]
	pub const fn webview_in_scene(&self, _id: crate::WebViewId) -> bool {
		false
	}

	/// Whether web view `id`'s page stops being presented while it is kept
	/// live out of sight ([`WebViewLook::offstage`](crate::WebViewLook::offstage)),
	/// so that it must leave that state as soon as nothing keeps it live:
	/// no, a page here draws on, muted until it shows.
	#[cfg(feature = "webview")]
	pub const fn webview_suspends(&self, _id: crate::WebViewId) -> bool {
		false
	}

	/// The `timeStamp` of the DOM event being handled (seconds on
	/// [`now`](Self::now)'s clock), `None` outside one.
	pub fn event_time(&self) -> Option<f64> {
		self.shared.event_time.get()
	}

	/// Predicted positions of the pointer move being delivered (DOM
	/// `getPredictedEvents()`): none, the host forwards no predicted events.
	pub const fn predicted(&self) -> Vec<crate::PointerSample> {
		Vec::new()
	}
}

/// Wakes the app from a later task: each [`wake`](Self::wake) schedules one
/// [`App::wake`](crate::App::wake) as a microtask. Unlike the macOS proxy it
/// is not `Send`: the page has one thread.
#[derive(Clone)]
pub struct Proxy {
	/// The mounted canvas's state; gone after unmount.
	shared: Weak<Shared>,
}

impl Proxy {
	/// Schedules [`App::wake`](crate::App::wake).
	pub fn wake(&self) {
		let Some(window) = web_sys::window() else {
			return;
		};
		let shared = Weak::clone(&self.shared);
		let task = Closure::once_into_js(move || {
			if let Some(shared) = shared.upgrade() {
				shared.wake();
			}
		});
		window.queue_microtask(task.unchecked_ref());
	}
}

impl std::fmt::Debug for Proxy {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Proxy")
	}
}
