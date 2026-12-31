//! System state in the browser (group B of the host services): the app badge
//! (Badging API), the page title, the accent color (CSS `AccentColor`), the
//! screen as the one [`Display`], and keeping the screen awake (Screen Wake
//! Lock API), with the listeners that report their changes.
//!
//! Newer APIs are reached through `js_sys::Reflect`, so a browser without one
//! (or an insecure context, where several are hidden) simply lacks the
//! feature instead of failing.

use std::cell::{Cell, RefCell};

use stencil_color::Rgba;
use wasm_bindgen::{JsCast, JsValue};

use super::{
	host::Host,
	shared::{DARK_QUERY, Shared},
};
use crate::{Accelerator, DRect, Display, Event, HostError, KeepAwake, Progress, Vec2};

/// Group B host services: dock-like state, documents, global shortcuts and
/// system state.
///
/// The page has no source for [`Event::OpenFiles`], [`Event::OpenUrl`],
/// [`Event::SecondInstance`], [`Event::GlobalShortcut`] or
/// [`Event::Power`] (hiding the page is not a lock or suspend), so they never
/// arrive on the web. [`Event::AccentColor`] arrives when the accent color
/// resolves differently after a `prefers-color-scheme` change, and
/// [`Event::DisplaysChanged`] on the `screen` `change` event (Window
/// Management API) or a resize that changes `devicePixelRatio`.
impl Host {
	/// Shows `text` as the installed app's badge (Badging API): a count when
	/// it parses as a whole number, a plain dot otherwise; `None` clears it.
	/// No-op where the browser lacks the API (e.g. an uninstalled page).
	pub fn set_badge(&mut self, text: Option<&str>) {
		set_badge(&self.shared, text);
	}

	/// Browser tabs do not support runtime app icon switching.
	pub const fn app_icon_supported(&self) -> bool {
		false
	}

	/// No-op: browser tabs use the page's favicon.
	pub const fn set_app_icon(&mut self, _choice: Option<&crate::AppIconChoice>) {}

	/// No-op: pages cannot ask for attention.
	pub const fn request_attention(&mut self, _critical: bool) {}

	/// No-op: the page has no Dock or taskbar icon.
	pub const fn set_progress(&mut self, _progress: Progress) {}

	/// Sets `document.title` (the tab's title).
	pub fn set_title(&mut self, title: &str) {
		self.shared.document.set_title(title);
	}

	/// No-op: pages have no paths or proxy icon.
	pub const fn set_represented_path(&mut self, _path: Option<&std::path::Path>) {}

	/// No-op: the page has no close button.
	pub const fn set_edited(&mut self, _edited: bool) {}

	/// No-op: the page has no recent-documents list.
	pub const fn add_recent_document(&mut self, _path: &std::path::Path) {}

	/// No-op: the page has no recent-documents list.
	pub const fn clear_recent_documents(&mut self) {}

	/// Always [`HostError::Unsupported`]: pages only see keys while focused.
	pub const fn register_global_shortcut(
		&mut self,
		_accelerator: Accelerator,
	) -> Result<(), HostError> {
		Err(HostError::Unsupported)
	}

	/// No-op: nothing is ever registered.
	pub const fn unregister_global_shortcut(&mut self, _accelerator: Accelerator) {}

	/// Always `None`: the Idle Detection API needs a permission prompt and is
	/// missing from most browsers.
	pub const fn idle_seconds(&self) -> Option<f64> {
		None
	}

	/// The CSS `AccentColor` system color (sRGB), or `None` where the browser
	/// lacks the keyword. Browsers may report a fixed color rather than the
	/// system's (fingerprinting protection).
	pub fn accent_color(&self) -> Option<Rgba> {
		accent_color(&self.shared)
	}

	/// The screen the page is on, as the one primary display: its frame at
	/// the origin (pages cannot see where screens sit), its work area from
	/// `screen.availLeft/Top/Width/Height`, and `devicePixelRatio`. Empty
	/// without `window.screen`.
	pub fn displays(&self) -> Vec<Display> {
		displays(&self.shared)
	}

	/// Always `None`: pages only see the pointer over them.
	pub const fn cursor_position(&self) -> Option<Vec2> {
		None
	}

	/// Keeps the screen (and so the system) awake through the Screen Wake
	/// Lock API while `Some` (both kinds); `None` releases it. The browser
	/// drops the lock while the page is hidden; it is re-acquired when the
	/// page is visible again. No-op without the API or a secure context; the
	/// browser may refuse.
	pub fn prevent_sleep(&mut self, keep: Option<KeepAwake>) {
		prevent_sleep(&self.shared, keep);
	}

	/// Hides keystrokes from other processes while `on` (macOS Secure
	/// Keyboard Entry). No-op: the browser owns keyboard input, and other
	/// pages never see this one's.
	pub const fn set_secure_input(&mut self, _on: bool) {}
}

/// The system state the host tracks per mounted canvas.
#[derive(Default)]
pub struct System {
	/// The accent color last reported (or read), to report only changes.
	accent:     Cell<Option<Rgba>>,
	/// `devicePixelRatio` when displays were last reported.
	scale:      Cell<f64>,
	/// The app wants the screen kept awake.
	keep:       Cell<bool>,
	/// A wake-lock request is in flight.
	requesting: Cell<bool>,
	/// The held `WakeLockSentinel`.
	sentinel:   RefCell<Option<JsValue>>,
}

/// Registers the listeners reporting accent-color, display and visibility
/// changes, and records the current accent color and scale.
pub fn install(shared: &Shared) {
	let system = &shared.system;
	system.accent.set(accent_color(shared));
	system.scale.set(shared.window.device_pixel_ratio());
	if let Some(list) = shared.window.match_media(DARK_QUERY).ok().flatten() {
		shared.listen(&list, "change", accent_change);
	}
	if let Ok(screen) = js_sys::Reflect::get(&shared.window, &"screen".into())
		&& screen.has_type::<web_sys::EventTarget>()
		&& js_sys::Reflect::has(&screen, &"onchange".into()).unwrap_or(false)
	{
		shared.listen(screen.unchecked_ref(), "change", screen_change);
	}
	shared.listen(&shared.window, "resize", window_resize);
	shared.listen(&shared.document, "visibilitychange", visibility_change);
}

/// Releases the wake lock (on unmount).
pub fn release(shared: &Shared) {
	shared.system.keep.set(false);
	release_sentinel(shared);
}

/// `navigator.setAppBadge(count)` for a numeric `text`, `setAppBadge()` for
/// any other, `clearAppBadge()` for `None`; nothing without the Badging API.
pub fn set_badge(shared: &Shared, text: Option<&str>) {
	let navigator = shared.window.navigator();
	let (name, args) = match text {
		None => ("clearAppBadge", js_sys::Array::new()),
		Some(text) => match text.trim().parse::<u64>() {
			#[expect(clippy::cast_precision_loss, reason = "badge counts are small")]
			Ok(count) => ("setAppBadge", js_sys::Array::of1(&JsValue::from_f64(count as f64))),
			Err(_) => ("setAppBadge", js_sys::Array::new()),
		},
	};
	if let Some(promise) = call(&navigator, name, &args) {
		settle(promise);
	}
}

/// The CSS `AccentColor` system color resolved on a probe element, or `None`
/// when the browser does not know the keyword.
pub fn accent_color(shared: &Shared) -> Option<Rgba> {
	let body = shared.document.body()?;
	let probe = shared
		.document
		.create_element("span")
		.ok()?
		.unchecked_into::<web_sys::HtmlElement>();
	let style = probe.style();
	style.set_property("color", "AccentColor").ok()?;
	// An unknown keyword leaves the declaration unset.
	if style.get_property_value("color").ok()?.is_empty() {
		return None;
	}
	let _ = style.set_property("display", "none");
	body.append_child(&probe).ok()?;
	let color = shared
		.window
		.get_computed_style(&probe)
		.ok()
		.flatten()
		.and_then(|computed| computed.get_property_value("color").ok());
	probe.remove();
	stencil_color::css::parse_rgb(&color?)
}

/// The screen as one primary [`Display`]: `screen.width/height` at the
/// origin, the work area from `availLeft/Top/Width/Height`, scaled by
/// `devicePixelRatio`. Empty without `window.screen`.
pub fn displays(shared: &Shared) -> Vec<Display> {
	let Ok(screen) = js_sys::Reflect::get(&shared.window, &"screen".into()) else {
		return Vec::new();
	};
	if screen.is_undefined() || screen.is_null() {
		return Vec::new();
	}
	let number = |name: &str| {
		js_sys::Reflect::get(&screen, &name.into())
			.ok()
			.and_then(|value| value.as_f64())
			.unwrap_or(0.0)
	};
	let frame = DRect { x: 0.0, y: 0.0, w: number("width"), h: number("height") };
	let work_area = DRect {
		x: number("availLeft"),
		y: number("availTop"),
		w: number("availWidth"),
		h: number("availHeight"),
	};
	vec![Display {
		frame:     frame.as_rect(),
		work_area: work_area.as_rect(),
		scale:     shared.window.device_pixel_ratio(),
		primary:   true,
	}]
}

/// Holds (`Some`, either kind) or releases (`None`) a screen wake lock,
/// re-acquired whenever the page becomes visible again.
pub fn prevent_sleep(shared: &Shared, keep: Option<KeepAwake>) {
	shared.system.keep.set(keep.is_some());
	if keep.is_some() {
		acquire(shared);
	} else {
		release_sentinel(shared);
	}
}

/// Requests a wake lock unless one is held or requested, or the page is
/// hidden (browsers refuse then; [`visibility_change`] retries).
fn acquire(shared: &Shared) {
	let system = &shared.system;
	let held = system
		.sentinel
		.borrow()
		.as_ref()
		.is_some_and(|sentinel| !property(sentinel, "released").is_truthy());
	if held || system.requesting.get() || shared.document.hidden() {
		return;
	}
	let Ok(wake_lock) = js_sys::Reflect::get(&shared.window.navigator(), &"wakeLock".into()) else {
		return;
	};
	if wake_lock.is_undefined() {
		return;
	}
	let Some(promise) = call(&wake_lock, "request", &js_sys::Array::of1(&"screen".into())) else {
		return;
	};
	system.requesting.set(true);
	let weak = shared.weak();
	wasm_bindgen_futures::spawn_local(async move {
		let sentinel = wasm_bindgen_futures::JsFuture::from(promise).await.ok();
		let Some(shared) = weak.upgrade() else {
			if let Some(sentinel) = sentinel {
				release_value(&sentinel);
			}
			return;
		};
		shared.system.requesting.set(false);
		let Some(sentinel) = sentinel else {
			tracing::debug!("the browser refused the screen wake lock");
			return;
		};
		if shared.system.keep.get() {
			shared.system.sentinel.replace(Some(sentinel));
		} else {
			release_value(&sentinel);
		}
	});
}

/// Releases the held wake lock, if any.
fn release_sentinel(shared: &Shared) {
	if let Some(sentinel) = shared.system.sentinel.take() {
		release_value(&sentinel);
	}
}

/// Calls `sentinel.release()`, settling its promise quietly.
fn release_value(sentinel: &JsValue) {
	if let Some(promise) = call(sentinel, "release", &js_sys::Array::new()) {
		settle(promise);
	}
}

/// The color scheme changed: [`Event::AccentColor`] when the accent color
/// resolves differently now.
fn accent_change(shared: &Shared, _event: &web_sys::Event) {
	let color = accent_color(shared);
	if shared.system.accent.replace(color) != color
		&& let Some(color) = color
	{
		shared.dispatch(Event::AccentColor(color));
	}
}

/// `screen` reported a change (Window Management API):
/// [`Event::DisplaysChanged`].
fn screen_change(shared: &Shared, _event: &web_sys::Event) {
	let scale = shared.window.device_pixel_ratio();
	shared.system.scale.set(scale);
	tracing::debug!(scale, "display changed");
	shared.dispatch(Event::DisplaysChanged);
}

/// The window resized: [`Event::DisplaysChanged`] when `devicePixelRatio`
/// changed with it (moved to another screen, or zoomed).
fn window_resize(shared: &Shared, _event: &web_sys::Event) {
	let scale = shared.window.device_pixel_ratio();
	#[expect(clippy::float_cmp, reason = "exact change detection of the same source value")]
	let changed = shared.system.scale.replace(scale) != scale;
	if changed {
		tracing::debug!(scale, "display changed");
		shared.dispatch(Event::DisplaysChanged);
	}
}

/// The page became visible: re-acquires the wake lock the browser released
/// when it was hidden.
fn visibility_change(shared: &Shared, _event: &web_sys::Event) {
	if shared.system.keep.get() && !shared.document.hidden() {
		acquire(shared);
	}
}

/// `target[name]`, or `undefined`.
fn property(target: &JsValue, name: &str) -> JsValue {
	js_sys::Reflect::get(target, &name.into()).unwrap_or(JsValue::UNDEFINED)
}

/// Calls method `name` of `target` with `args`, returning its promise;
/// `None` when the method is missing, throws or returns no promise.
fn call(target: &JsValue, name: &str, args: &js_sys::Array) -> Option<js_sys::Promise> {
	let method = property(target, name).dyn_into::<js_sys::Function>().ok()?;
	method
		.apply(target, args)
		.ok()?
		.dyn_into::<js_sys::Promise>()
		.ok()
}

/// Awaits `promise`, ignoring a rejection.
fn settle(promise: js_sys::Promise) {
	wasm_bindgen_futures::spawn_local(async move {
		let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
	});
}
