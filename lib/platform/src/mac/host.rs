//! [`Host`]: the app's handle to its window, the window's layer and host
//! services (menus included); [`Window`]: a handle to any open window.

use std::{
	ffi::c_void,
	path::Path,
	ptr::NonNull,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use dispatch2::{DispatchQueue, MainThreadBound};
use objc2::{MainThreadMarker, MainThreadOnly, rc::Retained};
use objc2_app_kit::{
	NSApplication, NSApplicationActivationPolicy, NSColor, NSCursor, NSEventType, NSScreen,
	NSVisualEffectView, NSWindow, NSWindowOcclusionState, NSWindowOrderingMode,
};
use objc2_core_graphics::CGPath;
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, NSURL};
use objc2_quartz_core::{CACurrentMediaTime, CAMetalLayer, CAShapeLayer, CATransaction};

#[cfg(feature = "tray")]
use super::menu;
#[cfg(feature = "notifications")]
use super::notify;
#[cfg(feature = "share")]
use super::share;
use super::{
	Post as _, clipboard, dialog, dock, secure_input, shell, shortcuts, system,
	view::{Deferred, StencilView},
	window,
};
#[cfg(feature = "webview")]
use super::{webview::WebViews, wpe};
#[cfg(feature = "notifications")]
use crate::Notification;
#[cfg(feature = "share")]
use crate::ShareData;
#[cfg(feature = "tray")]
use crate::Tray;
use crate::{
	Accelerator, App, Backdrop, ClipboardData, Contents, Cursor, DSize, Decorations, DialogId,
	Display, DragData, DragOps, DropOp, FrameTime, HostError, Image, KeepAwake, Menu, MessageBox,
	OpenDialog, Progress, Rect, SaveDialog, Size, TextFieldFrame, TextInput, Vec2, WindowOptions,
};
#[cfg(feature = "webview")]
use crate::{EditCommand, WebNav, WebViewId, WebViewLook};

/// `CGSConnectionID`: a connection to the window server.
type CgsConnection = i32;

// The window server's own blur behind a window: private SkyLight calls
// (re-exported by CoreGraphics) that iTerm2 uses for its
// `background-blur`; there is no public API for a blur radius.
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
	/// The calling thread's window-server connection.
	fn CGSDefaultConnectionForThread() -> CgsConnection;
	/// Blurs what is behind window number `window` by `radius` points (0:
	/// no blur); a `CGError`, 0 on success.
	fn CGSSetWindowBackgroundBlurRadius(connection: CgsConnection, window: u32, radius: i32) -> i32;
}

/// The window-server blur (points) a `Backdrop::Material` shows under the
/// system's Reduce Transparency, where AppKit paints the vibrancy as an
/// opaque fill ([`Host::set_backdrop`]).
#[cfg(not(feature = "reduce-transparency"))]
const MATERIAL_BLUR: u32 = 56;

/// Handle passed to every [`App`](crate::App) callback: the window, its
/// `CAMetalLayer`, and host services (frame scheduling, cursor, text input,
/// clipboard, menus, drag and drop, window actions, system
/// services).
///
/// Main-thread only (it is only ever handed out on the main thread).
pub struct Host {
	/// The application window.
	window:     Retained<NSWindow>,
	/// The window's content view.
	view:       Retained<StencilView>,
	/// The view's backing layer.
	layer:      Retained<CAMetalLayer>,
	/// The vibrancy view behind the app's view, with a
	/// [`material`](WindowOptions::material).
	effect:     Option<Retained<NSVisualEffectView>>,
	/// Last backdrop requested by the app.
	backdrop:   Backdrop,
	/// The window's fill while its backdrop is [`Backdrop::Opaque`]
	/// ([`Self::set_background`]).
	background: stencil_color::Rgba,
	/// Mask of `effect`'s layer, created on the first
	/// [`set_material_clip`](Self::set_material_clip).
	clip:       Option<Retained<CAShapeLayer>>,
	/// The window's `hasShadow` from before the current material clip, while
	/// one is set.
	shadow:     Option<bool>,
	/// The app's web views.
	#[cfg(feature = "webview")]
	webviews:   WebViews,
	/// The app's web views WPE WebKit draws ([`wpe::enabled`] when they were
	/// made, until ABKit fails them: [`Host::recover_webview`]); the others
	/// are in `webviews`.
	#[cfg(feature = "webview")]
	wpe:        wpe::Views,
}

impl Host {
	/// Wraps the window, content view, its `CAMetalLayer` and the vibrancy
	/// view behind it, if any.
	pub(crate) const fn new(
		window: Retained<NSWindow>,
		view: Retained<StencilView>,
		layer: Retained<CAMetalLayer>,
		effect: Option<Retained<NSVisualEffectView>>,
	) -> Self {
		Self {
			window,
			view,
			layer,
			effect,
			backdrop: Backdrop::Material,
			background: stencil_color::Rgba::TRANSPARENT,
			clip: None,
			shadow: None,
			#[cfg(feature = "webview")]
			webviews: WebViews::new(),
			#[cfg(feature = "webview")]
			wpe: wpe::Views::new(),
		}
	}

	/// The `CAMetalLayer*` backing the view, for
	/// `stencil_gfx::Surface::from_metal_layer`. Valid for the life of the
	/// process.
	pub fn metal_layer(&self) -> NonNull<c_void> {
		NonNull::from(&*self.layer).cast()
	}

	/// Refresh rate of the window's current display (not the app's frame cap).
	pub fn refresh_hz(&self) -> f64 {
		self.view.display_hz()
	}

	/// Whether any of the window shows on screen: false while other windows
	/// cover it, it is minimized, on another Space, or the app is hidden.
	/// Frames may still run then, but the surface takes no frame for them
	/// (the renderer reads the same state), so nothing they paint shows.
	/// True too while a window that shows once attached attaches, and in
	/// [`Self::frame_before_showing`]: its first frame presents ahead of the
	/// window, so the window comes up with it.
	pub fn visible(&self) -> bool {
		self.view.opening()
			|| self
				.window
				.occlusionState()
				.contains(NSWindowOcclusionState::Visible)
	}

	/// The window driver's launch turned interactive (its first frame
	/// presented, input taken again): the app icon installs now
	/// ([`super::dock::after_launch`]), and the web views' host process
	/// starts a moment later ([`super::wpe::start_ahead`]).
	pub fn launched(&mut self) {
		super::dock::after_launch();
		#[cfg(feature = "webview")]
		super::wpe::start_ahead();
	}

	/// Current view size in points.
	pub fn size(&self) -> Size {
		let size = self.view.bounds().size;
		DSize { w: size.width, h: size.height }.as_size()
	}

	/// Backing scale factor (device pixels per point).
	pub fn scale(&self) -> f64 {
		self.window.backingScaleFactor()
	}

	/// Current time in seconds on the `CACurrentMediaTime` clock.
	pub fn now(&self) -> f64 {
		CACurrentMediaTime()
	}

	/// Whether the running frame is one for a window that shows right after
	/// it, which [`Self::visible`] counts as on screen.
	pub fn opening(&self) -> bool {
		self.view.opening()
	}

	/// Whether the running callback came from inside [`Window::show`]: the
	/// window is not up yet, and the run loop not back to taking input.
	pub fn showing(&self) -> bool {
		self.view.showing()
	}

	/// Runs `frame` at once, not on the next display refresh, for a hidden
	/// window the app shows right after ([`Window::show`]): the window comes
	/// up with what the frame draws.
	pub fn frame_before_showing(&mut self, frame: impl FnOnce(&mut Self, FrameTime)) {
		let view = self.view.clone();
		view.frame_before_showing(|time| frame(self, time));
	}

	/// Requests a [`frame`](crate::App::frame) on the next display refresh.
	pub fn request_frame(&mut self) {
		self.view.request_frame();
	}

	/// Runs requested frames on every n-th display refresh at most; `None`:
	/// every refresh. Synchronous resize frames are exempt.
	pub fn set_frame_limit(&mut self, hz: Option<f64>) {
		self.view.set_frame_limit(hz);
	}

	/// Whether requested frames wait for the display link's next tick
	/// (`true`, the default) or run unpaced (`false`): from the
	/// main queue as soon as they are wanted, the next one once the frame
	/// before returned, at most [`Self::set_frame_limit`]'s cap a second.
	/// No frames run while none is requested either way. Returns whether
	/// frames now wait for the display link (`paced`: macOS honours both).
	pub fn set_paced(&mut self, paced: bool) -> bool {
		self.view.set_paced(paced);
		paced
	}

	/// The running frame held back its work because it could not draw yet
	/// (unpaced): the cap does not count it, so the retry is not held back
	/// by it.
	pub fn frame_held(&mut self) {
		self.view.frame_held();
	}

	/// Requests a frame after `seconds` (an earlier pending request wins).
	pub fn request_frame_after(&mut self, seconds: f64) {
		self.view.request_frame_after(seconds);
	}

	/// Requests an ambient frame. The capped display link already paces
	/// these frames: waiting for a timer before asking for the next tick
	/// can miss it. Real timer deadlines still use
	/// [`Self::request_frame_after`].
	pub fn request_paced_frame(&mut self, wait: f64) {
		if self.view.link_paces(wait) {
			self.request_frame();
		} else {
			self.request_frame_after(wait);
		}
	}

	/// Caps the display link at `hz` frames a second while the app's frames
	/// need no more (paced ambient animation), letting a variable-refresh
	/// display (`ProMotion`) refresh slower; `None` (the default) is the
	/// display's full rate. Requested frames come at the link's next tick at
	/// that rate. Only on the built-in display: on another the link keeps
	/// that display's own rate, and takes the cap again back on the built-in
	/// one. No effect on macOS 13, whose clock is a timer.
	pub fn set_frame_rate(&mut self, hz: Option<f64>) {
		self.view.set_frame_rate(hz);
	}

	/// A handle other threads use to wake the app on the main thread
	/// ([`App::wake`](crate::App::wake)).
	pub fn proxy(&self) -> Proxy {
		Proxy::new(&self.view)
	}

	/// Resizes the window so its content (the view) is `size` points; the
	/// view reports it through [`App::resized`](crate::App::resized) after the
	/// current callback returns.
	pub fn set_content_size(&mut self, size: Size) {
		let size = size.as_dsize();
		self
			.window()
			.submit(Mutation::Size(NSSize::new(size.w, size.h)));
	}

	/// Clips the window's vibrancy [`material`](WindowOptions::material) to
	/// `clip` (view points, top-left origin, and corner radius in points,
	/// clamped to half the shorter side), or removes the clip (`None`), so
	/// content growing like a droplet does not sit on a full-window frosted
	/// rectangle. The app's `CAMetalLayer` is unaffected (its transparent
	/// pixels already clip the content). No-op without a material.
	///
	/// Cheap enough to call every frame: it swaps the path of a `CAShapeLayer`
	/// mask, without implicit animations. The mask does not follow window
	/// resizes; set it again after one. While clipped the window has no shadow
	/// (AppKit would outline the full window, or lag the animated shape by a
	/// window-server round trip per frame); removing the clip restores it and
	/// recomputes it for the unclipped window.
	pub fn set_material_clip(&mut self, clip: Option<(Rect, f64)>) {
		let Some(effect) = &self.effect else {
			return;
		};
		let Some(layer) = effect.layer() else {
			return;
		};
		CATransaction::begin();
		CATransaction::setDisableActions(true);
		if let Some((rect, radius)) = clip {
			let rect = rect.as_drect();
			let mask = self.clip.get_or_insert_with(CAShapeLayer::new);
			mask.setFrame(layer.bounds());
			// Top-left view points → the vibrancy view's space (bottom-left,
			// same frame) → its layer's.
			let rect = NSRect::new(
				NSPoint::new(rect.x, rect.y),
				NSSize::new(rect.w.max(0.0), rect.h.max(0.0)),
			);
			let rect = effect.convertRectToLayer(effect.convertRect_fromView(rect, Some(&self.view)));
			let radius = radius.clamp(0.0, rect.size.width.min(rect.size.height) / 2.0);
			// SAFETY: a null transform is allowed; the radius fits the rect.
			let path = unsafe { CGPath::with_rounded_rect(rect, radius, radius, std::ptr::null()) };
			mask.setPath(Some(&path));
			if layer.mask().is_none() {
				// SAFETY: the mask is a standalone layer (no superlayer), owned by
				// `self.clip` and set on this one layer only.
				unsafe { layer.setMask(Some(mask)) };
			}
			if self.shadow.is_none() {
				self.shadow = Some(self.window.hasShadow());
				self.window.setHasShadow(false);
				// The mask, not the full window, now defines the outline.
				if !effect.isHidden() {
					self.window.setBackgroundColor(Some(&NSColor::clearColor()));
				}
			}
		} else {
			// SAFETY: clearing the mask.
			unsafe { layer.setMask(None) };
			if let Some(shadow) = self.shadow.take() {
				if !effect.isHidden() {
					self
						.window
						.setBackgroundColor(Some(&window::material_fill()));
				}
				self.window.setHasShadow(shadow);
				self.window.invalidateShadow();
			}
		}
		CATransaction::commit();
	}

	/// Shows the window's [`material`](WindowOptions::material)
	/// (`Backdrop::Material`), or hides it and has the window server blur the
	/// desktop behind the window instead (`Backdrop::Blur`, the radius
	/// clamped to 0–100 points; 0 leaves it sharp), so the app's translucent
	/// pixels are all that tints it, or makes the window opaque, filled with
	/// [`Self::set_background`]'s color (`Backdrop::Opaque`; the app makes
	/// its swapchain opaque too). No-op without a material. The blur is
	/// best effort: a window server that refuses it leaves the desktop sharp.
	///
	/// With an unclipped material or blur the background is white at 0.001 alpha
	/// instead of clear: AppKit then fills the window's rounded frame, and the
	/// window server shapes the blur to it (over a clear background it blurs the
	/// full rectangle, square corners included).
	///
	/// Under the system's Reduce Transparency AppKit paints the vibrancy as
	/// an opaque fill, so without the `reduce-transparency` feature the
	/// material shows as the window server's blur ([`MATERIAL_BLUR`]) while
	/// the setting is on, and follows it as it changes: the window looks the
	/// same either way.
	pub fn set_backdrop(&mut self, backdrop: Backdrop) {
		self.backdrop = backdrop;
		#[cfg(not(feature = "reduce-transparency"))]
		let backdrop = if backdrop == Backdrop::Material && self.view.reduce_transparency() {
			Backdrop::Blur(MATERIAL_BLUR)
		} else {
			backdrop
		};
		let Some(effect) = &self.effect else {
			return;
		};
		let radius = match backdrop {
			Backdrop::Material | Backdrop::Opaque => 0,
			Backdrop::Blur(radius) => radius.min(100),
		};
		effect.setHidden(backdrop != Backdrop::Material);
		self.window.setOpaque(backdrop == Backdrop::Opaque);
		self.fill(backdrop);
		if let Ok(window) = u32::try_from(self.window.windowNumber()) {
			// SAFETY: plain values; the window number names this process's
			// on-screen window, and an invalid one only returns an error.
			unsafe {
				CGSSetWindowBackgroundBlurRadius(
					CGSDefaultConnectionForThread(),
					window,
					radius.cast_signed(),
				);
			}
		}
	}

	/// The color behind the app's pixels while [`Backdrop::Opaque`] makes the
	/// window opaque: the window's and its layer's fill where no frame has
	/// drawn yet (a live resize's new edge), at full alpha. Call with the
	/// document's background; cheap when unchanged.
	pub fn set_background(&mut self, color: stencil_color::Rgba) {
		if self.background == color {
			return;
		}
		self.background = color;
		if self.backdrop == Backdrop::Opaque && self.effect.is_some() {
			self.fill(Backdrop::Opaque);
		}
	}

	/// Fills the window behind the app's pixels for `backdrop`
	/// ([`Self::set_backdrop`]), and its layer with the same opaque color
	/// while opaque (clear otherwise, as the view made it).
	fn fill(&self, backdrop: Backdrop) {
		let fill = match backdrop {
			Backdrop::Material if self.shadow.is_some() => NSColor::clearColor(),
			Backdrop::Material | Backdrop::Blur(_) => window::material_fill(),
			Backdrop::Opaque => window::ns_color(self.background.with_alpha(1.0)),
		};
		self.window.setBackgroundColor(Some(&fill));
		let layer = if backdrop == Backdrop::Opaque {
			fill
		} else {
			NSColor::clearColor()
		};
		self.layer.setBackgroundColor(Some(&layer.CGColor()));
	}

	/// Whether the window server can limit a backdrop update to the
	/// changed part of the frame. Bare windows have no effect view.
	pub fn tiled_backdrop(&self) -> bool {
		self.effect.is_some() && self.shadow.is_none() && self.backdrop.blurs()
	}

	/// Applies the last requested backdrop again: Reduce Transparency
	/// changed what it shows as ([`Self::set_backdrop`]).
	#[cfg(not(feature = "reduce-transparency"))]
	pub(crate) fn refresh_backdrop(&mut self) {
		self.set_backdrop(self.backdrop);
	}

	/// Lets mouse events pass through the window to whatever is below it
	/// (`on`), or has the window receive them again (macOS
	/// `ignoresMouseEvents`; [`WindowOptions::click_through`] is the
	/// initial state). The app decides per frame where it wants the mouse,
	/// such as only over its drawn shape in a [`Chrome::Bare`] window, and
	/// calls this as the pointer moves: a repeat of the current state is
	/// skipped.
	///
	/// [`Chrome::Bare`]: crate::Chrome::Bare
	pub fn set_click_through(&mut self, on: bool) {
		if self.window.ignoresMouseEvents() != on {
			self.window.setIgnoresMouseEvents(on);
		}
	}

	/// Lets clicks in the rendered view activate and raise the window (the
	/// default). `false` still delivers mouse events without taking focus.
	pub fn set_click_activates_window(&mut self, on: bool) {
		self.view.set_click_activates_window(on);
	}

	/// Whether the user is live-resizing the window.
	pub fn live_resizing(&self) -> bool {
		self.view.live_resizing()
	}

	/// Whether the screen or backing properties changed since the renderer
	/// last configured its display buffers, even if the pixel size is equal.
	pub fn take_backing_change(&mut self) -> bool {
		self.view.take_backing_change()
	}

	/// Whether the window is entering or in full screen, or will be once a
	/// [`toggle_fullscreen`](Self::toggle_fullscreen) that waits ran.
	pub fn is_fullscreen(&self) -> bool {
		self.view.wants_fullscreen()
	}

	/// Width the topbar must reserve at its leading edge for the native
	/// traffic lights: the configured close-button x plus the native button
	/// group width plus 12 pt; 0 in full screen and while the app draws its
	/// own ([`Decorations::Client`]). Stable across resizes.
	pub fn traffic_lights_inset(&self) -> f64 {
		self.view.traffic_lights_inset()
	}

	/// Who draws the window's controls: [`Decorations::Server`] while the
	/// native traffic lights show (integrated chrome, or any window in full
	/// screen, whose titlebar AppKit owns), [`Decorations::Client`] while
	/// the app draws its own in their place
	/// ([`Chrome::Client`](crate::Chrome::Client) as opened, or switched to
	/// it by [`Self::request_decorations`]) and for frameless
	/// ([`Chrome::None`](crate::Chrome::None),
	/// [`Chrome::Bare`](crate::Chrome::Bare)) windows.
	pub fn decorations(&self) -> Decorations {
		self.view.decorations()
	}

	/// Shows the native traffic lights in the topbar
	/// ([`Decorations::Server`]) or hides them for the app's own
	/// ([`Decorations::Client`]), in place of what the window's chrome had
	/// at open; full screen still shows them.
	/// Frameless ([`Chrome::None`](crate::Chrome::None),
	/// [`Chrome::Bare`](crate::Chrome::Bare)) windows ignore it, as every
	/// window does a repeat of the current request.
	pub fn request_decorations(&mut self, decorations: Decorations) {
		self.window().submit(Mutation::Decorations(decorations));
	}

	/// Minimizes the window into the Dock after the current callback returns.
	pub fn minimize(&mut self) {
		self.view.defer(Deferred::Minimize);
	}

	/// Zooms the window to fill the screen or back (the green traffic light
	/// ⌥-clicked) after the current callback returns.
	pub fn toggle_maximized(&mut self) {
		self.view.defer(Deferred::Zoom);
	}

	/// Zooms the window to fill the screen after the current callback
	/// returns, unless it is in full screen or already zoomed; a window not
	/// shown yet (in [`attached`](crate::App::attached)) shows zoomed.
	pub fn maximize(&mut self) {
		self.view.defer(Deferred::Maximize);
	}

	/// While the window is zoomed or in full screen, where it restores to:
	/// its content size in points and its frame's top-left corner in screen
	/// points (the space of [`Window::frame`]); `None` otherwise. A window
	/// zoomed other than by `zoom:` (tiled to fill the screen) gives its own.
	pub fn restored_place(&self) -> Option<(Size, Vec2)> {
		let frame = if self.view.is_fullscreen() {
			self.view.windowed()
		} else if self.window.isZoomed() {
			self.view.unzoomed().unwrap_or_else(|| self.window.frame())
		} else {
			return None;
		};
		let content = self.window.contentRectForFrameRect(frame).size;
		let at: Rect = window::rect_from_screen(self.window.mtm(), frame).as_rect();
		Some((DSize { w: content.width, h: content.height }.as_size(), at.origin()))
	}

	/// Enters or leaves full screen (the green traffic light clicked) after
	/// the current callback returns and any window's transition ended; a
	/// second call before that takes it back.
	pub fn toggle_fullscreen(&mut self) {
		self.view.toggle_fullscreen();
	}

	/// Re-centers the traffic lights in a topbar `height` points tall (apps
	/// whose topbar changes height; starts at
	/// [`WindowOptions::titlebar_height`](crate::WindowOptions::titlebar_height)).
	pub fn set_titlebar_height(&mut self, height: f64) {
		self.window().submit(Mutation::Titlebar(height));
	}

	/// Sets the mouse cursor shown over the view.
	pub fn set_cursor(&mut self, cursor: Cursor) {
		self.view.set_cursor(cursor);
	}

	/// Hides the pointer while the user types, until the mouse moves
	/// (`NSCursor setHiddenUntilMouseMoves:`, as `NSTextView` does).
	pub fn hide_pointer(&mut self) {
		NSCursor::setHiddenUntilMouseMoves(true);
	}

	/// Locks the pointer to the window (`on`): it hides and stays where it
	/// is, and the mouse's moves arrive as
	/// [`Event::PointerDelta`](crate::Event::PointerDelta) instead of
	/// [`Event::PointerMove`](crate::Event::PointerMove), for an app that
	/// drives something with relative motion (a remote screen, a game).
	/// `false` frees it. The window losing key frees it too
	/// ([`Event::PointerUnlocked`](crate::Event::PointerUnlocked)).
	pub fn set_pointer_lock(&mut self, on: bool) {
		self.view.set_pointer_lock(on);
	}

	/// Starts a native window drag. Only effective while handling
	/// [`Event::PointerDown`](crate::Event::PointerDown); runs after the
	/// callback returns.
	pub fn begin_window_drag(&mut self) {
		if let Some(event) = self.view.current_event()
			&& event.r#type() == NSEventType::LeftMouseDown
		{
			self.view.defer(Deferred::Drag(event));
		}
	}

	/// Performs the system titlebar double-click action (System Settings →
	/// Desktop & Dock: zoom, minimize, or nothing). Runs after the callback
	/// returns.
	pub fn titlebar_double_click(&mut self) {
		self.view.defer(Deferred::TitlebarDoubleClick);
	}

	/// Focuses (`Some`) or blurs (`None`) native text input. While focused,
	/// unconsumed key-downs go through the input system and arrive as
	/// [`Event::Text`](crate::Event::Text),
	/// [`Event::Preedit`](crate::Event::Preedit) and
	/// [`Event::Command`](crate::Event::Command); the caret places the IME
	/// candidate window.
	pub fn set_text_input(&mut self, input: Option<&TextInput>) {
		self
			.view
			.set_text_input(input.map(|input| input.caret.as_drect()));
	}

	/// Always `false`: the input system reads no field
	/// ([`TextInput::field`] stays `None`).
	pub const fn reads_text_fields(&self) -> bool {
		false
	}

	/// No-op: nothing asks for handwriting targets
	/// ([`Event::FindTextFields`](crate::Event::FindTextFields)).
	pub const fn set_text_fields(&mut self, _fields: &[TextFieldFrame]) {}

	/// Turns input methods on (the default) or off for focused text input:
	/// off, keys type what the keyboard layout has on them, no input method
	/// composes, and while a field is focused the system switches to the
	/// last Roman keyboard layout (ABC, U.S.), as in password fields, and
	/// back after.
	pub fn set_ime(&mut self, on: bool) {
		self.view.set_ime(on);
	}

	/// Makes the text editing commands of keys what Windows and Linux bind
	/// them to (`on`) instead of AppKit's, for a keyboard whose Ctrl and ⌘
	/// the system swaps (Karabiner, Modifier Keys): the ⌘ AppKit reports is
	/// the Ctrl key, so ⌘← (Ctrl+←) moves a word left and Home to the
	/// line's start; the chords PCs leave unbound in text (⌥←, ⌃A) keep
	/// AppKit's bindings, as typing and input methods do. Off by default.
	pub fn set_pc_keys(&mut self, on: bool) {
		self.view.set_pc_keys(on);
	}

	/// Makes held keys type again and again (`on`) instead of going to the
	/// input system, whose press-and-hold accent menu swallows the repeats.
	/// Off by default.
	pub fn set_key_repeat(&mut self, on: bool) {
		self.view.set_key_repeat(on);
	}

	/// Treats right Option as Control, leaving left Option unchanged.
	/// Uses the swapped Control role when [`Self::set_pc_keys`] is on.
	/// Off by default.
	pub fn set_right_option_as_control(&mut self, on: bool) {
		self.view.set_right_option_as_control(on);
	}

	/// Whether the key press being delivered goes to the menu bar next
	/// should the app leave it, so the app can hold it
	/// ([`hold_key`](Self::hold_key)).
	pub fn menus_next(&self) -> bool {
		self.view.menus_next()
	}

	/// Gives the menu bar the key press being delivered before the app acts
	/// on it: a shortcut the app did not give a menu item itself (one of
	/// macOS's window tiling, or set in System Settings › Keyboard › App
	/// Shortcuts) performs its item; any other key comes back as
	/// [`Event::KeyUnclaimed`](crate::Event::KeyUnclaimed).
	pub fn hold_key(&mut self) {
		self.view.hold_key();
	}

	/// Drops the composition the input system holds, committing nothing:
	/// the app committed it itself (`discardMarkedText`).
	pub fn end_composition(&mut self) {
		self.view.discard_composition();
	}

	/// Plain text on the general pasteboard.
	pub fn clipboard_text(&self) -> Option<String> {
		clipboard::text()
	}

	/// The general pasteboard for a worker thread to read
	/// ([`Clipboard::detach`](crate::Clipboard::detach)): another app's
	/// promised data is rendered while the read waits, so a paste reads it
	/// off the UI thread.
	pub fn clipboard_reader(&self) -> Box<dyn crate::Clipboard + Send> {
		Box::new(clipboard::GeneralClipboard)
	}

	/// Replaces the general pasteboard's contents with plain text.
	pub fn set_clipboard_text(&mut self, text: &str) {
		clipboard::set_text(text);
	}

	/// Every flavor on the clipboard (Electron `clipboard.read*`).
	///
	/// macOS: the general pasteboard's plain text (`public.utf8-plain-text`),
	/// HTML (`public.html`), image (PNG, else TIFF, decoded to straight-alpha
	/// sRGB RGBA8 at scale 1) and file URLs (as paths).
	pub fn clipboard(&self) -> ClipboardData {
		clipboard::read()
	}

	/// Every flavor on the clipboard but the image, left `None`: a paste
	/// that hands the picture on as it was copied
	/// ([`Clipboard::data_undecoded`](crate::Clipboard::data_undecoded))
	/// decodes it only when it must ([`Self::clipboard`]), skipping the
	/// CoreGraphics read of a screenshot.
	///
	/// macOS: as [`Self::clipboard`], reading no image flavor.
	pub fn clipboard_undecoded(&self) -> ClipboardData {
		clipboard::read_undecoded()
	}

	/// The type names present on the clipboard, distinct, in pasteboard
	/// order: what to look up prefixed types (`com.apple.freeform.CRLAsset.*`)
	/// in before [`Self::clipboard_flavors`].
	///
	/// macOS: the UTIs of every item of the general pasteboard
	/// (`NSPasteboard.pasteboardItems`, each item's `types`).
	pub fn clipboard_types(&self) -> Vec<String> {
		clipboard::types()
	}

	/// The raw bytes of each of `types` present on the clipboard, in
	/// pasteboard order (the first occurrence of each type wins; absent types
	/// are skipped).
	///
	/// macOS: walks the general pasteboard's items, each item's types in
	/// order, reading `dataForType:` of the requested ones.
	pub fn clipboard_flavors(&self, types: &[&str]) -> Vec<(String, Vec<u8>)> {
		clipboard::flavors(types)
	}

	/// Replaces the clipboard with the flavors in `data` (empty data clears
	/// it).
	///
	/// macOS: one pasteboard item holds the text, HTML, image (as PNG) and
	/// the custom flavors (by UTI); each file follows as a file-URL item.
	pub fn set_clipboard(&mut self, data: &ClipboardData) {
		clipboard::write(data);
	}

	/// Asks the user for files or directories to open (Electron
	/// `dialog.showOpenDialog`); the answer arrives as
	/// [`Event::Dialog`](crate::Event::Dialog) with
	/// [`DialogResult::Open`](crate::DialogResult::Open) (empty when
	/// canceled). Never blocks: the dialog shows after the current callback
	/// returns.
	///
	/// macOS: an `NSOpenPanel` sheet on this window. Filters merge into its
	/// allowed content types (looked up by extension; `*` allows any file),
	/// as the panel has no type menu. Closing the window before the sheet ends
	/// drops the answer.
	pub fn open_dialog(&mut self, dialog: &OpenDialog) -> DialogId {
		dialog::open(&self.view, dialog)
	}

	/// Asks the user where to save (Electron `dialog.showSaveDialog`); the
	/// answer arrives as [`Event::Dialog`](crate::Event::Dialog) with
	/// [`DialogResult::Save`](crate::DialogResult::Save). Never blocks.
	///
	/// macOS: an `NSSavePanel` sheet on this window; the filters' extensions
	/// become its allowed content types, the first one appended to a name
	/// without one. Closing the window drops the answer.
	pub fn save_dialog(&mut self, dialog: &SaveDialog) -> DialogId {
		dialog::save(&self.view, dialog, None)
	}

	/// Asks where to save like [`save_dialog`](Self::save_dialog), then writes
	/// `contents` there; the outcome arrives as
	/// [`Event::Dialog`](crate::Event::Dialog) with
	/// [`DialogResult::Written`](crate::DialogResult::Written).
	///
	/// macOS: the file is written on a background thread (replacing an
	/// existing one); closing the window drops the answer, not the write.
	pub fn save_file(&mut self, dialog: &SaveDialog, contents: Contents) -> DialogId {
		dialog::save(&self.view, dialog, Some(contents))
	}

	/// Shows a message box (Electron `dialog.showMessageBox`); the chosen
	/// button arrives as [`Event::Dialog`](crate::Event::Dialog) with
	/// [`DialogResult::Message`](crate::DialogResult::Message). Never blocks.
	///
	/// macOS: an `NSAlert` sheet on this window, or, while the window is not
	/// on screen (an accessory's never is), an alert of its own that comes to
	/// the front and answers before the app's next turn (no title; warnings
	/// and errors get the caution badge). Buttons are added in order (the first
	/// is the prominent, trailing one); Return presses `default`, Escape
	/// `cancel` and nothing else has a key equivalent. The checkbox is the
	/// alert's suppression button. A sheet ended by closing the window answers
	/// `cancel` (else `default`), but the answer is dropped with the window.
	pub fn message_box(&mut self, message: &MessageBox) -> DialogId {
		dialog::message_box(&self.view, message)
	}

	/// Whether the identified native sheet is visible on this window.
	pub fn dialog_showing(&self, id: DialogId) -> bool {
		dialog::is_showing(&self.view, id)
	}

	/// Ends a showing sheet with `answer`; its normal dialog event follows.
	/// A missing sheet or incompatible answer leaves all sheets untouched.
	pub fn answer_dialog(
		&mut self,
		id: DialogId,
		answer: crate::DialogResponse<'_>,
	) -> Result<(), HostError> {
		dialog::answer(&self.view, id, answer)
	}

	/// Opens `url` with the system's handler for its scheme (Electron
	/// `shell.openExternal`).
	///
	/// macOS: `NSWorkspace openURL:`; fails for a malformed URL or a scheme
	/// without a handler.
	pub fn open_url(&mut self, url: &str) -> Result<(), HostError> {
		shell::open_url(url)
	}

	/// Opens `path` with its default app (Electron `shell.openPath`).
	///
	/// macOS: `NSWorkspace openURL:` with the file URL; fails when the path
	/// does not exist or no app opens it.
	pub fn open_path(&mut self, path: &Path) -> Result<(), HostError> {
		shell::open_path(path)
	}

	/// Shows `path` selected in the file manager (Electron
	/// `shell.showItemInFolder`).
	///
	/// macOS: `open -R`; fails when the path does not exist. Waits for Finder:
	/// a worker reveals through [`OpenTarget`](crate::OpenTarget) instead.
	pub fn reveal_path(&mut self, path: &Path) -> Result<(), HostError> {
		shell::reveal_path(path)
	}

	/// Moves `path` to the Trash or Recycle Bin (Electron
	/// `shell.trashItem`).
	///
	/// macOS: `NSFileManager trashItemAtURL:resultingItemURL:error:` (the
	/// free [`trash`](stencil_os::trash::trash)); the error carries its
	/// localized description.
	pub fn trash_path(&mut self, path: &Path) -> Result<(), HostError> {
		crate::host_trash::trash_path(path)
	}

	/// Shows the system share UI for `data` anchored to `anchor` (view
	/// points) after the current callback returns (Electron's `ShareMenu`
	/// popup); the outcome arrives as
	/// [`Event::ShareFinished`](crate::Event::ShareFinished) with the chosen
	/// service's name, or `None` when dismissed or failed.
	///
	/// macOS: an `NSSharingServicePicker` popover below `anchor` with the
	/// text, the URLs and the files (as file URLs); the title becomes the
	/// chosen service's subject (Mail's subject line). Closing the window
	/// before the picker shows drops the request.
	///
	/// # Errors
	/// [`HostError::Unsupported`] when `data` holds nothing to share (no text,
	/// valid URL or file).
	#[cfg(feature = "share")]
	pub fn share(&mut self, data: &ShareData, anchor: Rect) -> Result<(), HostError> {
		share::share(&self.view, data, anchor.as_drect())
	}

	/// Plays the system alert sound (Electron `shell.beep`).
	///
	/// macOS: `NSBeep`.
	pub fn beep(&mut self) {
		shell::beep();
	}

	/// Posts `notification` from this window, replacing one with the same
	/// id; clicks arrive here as
	/// [`Event::NotificationClicked`](crate::Event::NotificationClicked). The
	/// first post asks the user for permission. The window's notifications
	/// are removed when it closes.
	///
	/// macOS: `UNUserNotificationCenter`, only for a bundled app
	/// (`Err(Unsupported)` for an unbundled binary such as `cargo run`'s).
	/// Posts wait for the permission answer and are dropped when refused;
	/// once refused, posts fail with [`HostError::Failed`] until the user
	/// allows notifications in System Settings. Notifications also show
	/// while the app is frontmost. A click that relaunches a quit app is not
	/// delivered.
	#[cfg(feature = "notifications")]
	pub fn notify(&mut self, notification: &Notification) -> Result<(), HostError> {
		notify::notify(&self.view, notification)
	}

	/// Removes the notification `id` from the notification center, shown or
	/// pending. No-op when there is none.
	#[cfg(feature = "notifications")]
	pub fn remove_notification(&mut self, id: &str) {
		notify::remove(id);
	}

	/// Registers with the system's push service. No-op: a Mac app is not
	/// reached by remote notifications, so no
	/// [`Event::PushToken`](crate::Event::PushToken) follows.
	#[cfg(feature = "notifications")]
	pub const fn register_push(&mut self) {}

	/// Replaces the keys pushed payloads are opened with. No-op: nothing is
	/// pushed to a Mac app.
	#[cfg(feature = "notifications")]
	pub const fn set_push_keys(&mut self, _keys: &[crate::PushKey]) {}

	/// Whether live surfaces can show. Never: macOS has no Live Activities
	/// for a Mac app.
	#[cfg(feature = "notifications")]
	pub const fn live_activities(&self) -> bool {
		false
	}

	/// Shows the live surface `activity`, or updates it when it runs.
	/// Always [`LiveActivityError::Unsupported`](crate::LiveActivityError)
	/// on macOS.
	#[cfg(feature = "notifications")]
	pub const fn live_activity(
		&mut self,
		_activity: &crate::LiveActivity,
	) -> Result<(), crate::LiveActivityError> {
		Err(crate::LiveActivityError::Unsupported)
	}

	/// Ends the live surface `id`. No-op: a Mac app shows none.
	#[cfg(feature = "notifications")]
	pub const fn end_live_activity(
		&mut self,
		_id: &str,
		_state: Option<&str>,
		_end: crate::LiveActivityEnd,
	) {
	}

	/// The Reduce Motion accessibility setting.
	pub fn reduce_motion(&self) -> bool {
		self.view.reduce_motion()
	}

	/// The Reduce Transparency accessibility setting. Requires
	/// `reduce-transparency`.
	#[cfg(feature = "reduce-transparency")]
	pub fn reduce_transparency(&self) -> bool {
		self.view.reduce_transparency()
	}

	/// The Increase Contrast accessibility setting.
	pub fn increase_contrast(&self) -> bool {
		self.view.increase_contrast()
	}

	/// The Differentiate Without Color accessibility setting.
	pub fn differentiate_without_color(&self) -> bool {
		self.view.differentiate_without_color()
	}

	/// Whether the effective appearance is dark.
	pub fn dark_appearance(&self) -> bool {
		self.view.dark_appearance()
	}

	/// Whether an assistive technology is reading this window (macOS:
	/// `VoiceOver` or another AX client activated the adapter; Windows: a UI
	/// Automation client asked; web: always true — browsers don't reveal
	/// screen readers).
	///
	/// macOS: a client read the tree within the last few seconds; every read
	/// first brings it current through
	/// [`Event::AccessibilityRead`](crate::Event::AccessibilityRead), the first
	/// one with the complete tree.
	pub fn accessibility_active(&self) -> bool {
		self.view.accessibility().is_active()
	}

	/// Replaces or amends this window's accessibility tree: an AccessKit
	/// update whose node bounds are in view points (top-left origin, the same
	/// space as `Event` positions) and whose root is the window node. Ignored
	/// while inactive. Hosts convert units/coordinates for their adapter
	/// themselves (e.g. scale transform on the root).
	///
	/// macOS: the root node gets a backing-scale transform (AccessKit's macOS
	/// adapter works in backing pixels), reapplied when the scale changes;
	/// after activation, updates without a complete tree are ignored until
	/// one arrives. `VoiceOver` notifications are posted before this returns.
	pub fn update_accessibility(&mut self, update: accesskit::TreeUpdate) {
		self.view.accessibility().update(&self.view, update);
	}

	/// This window's menu. macOS: the menu bar while this window is key
	/// (windows without one leave the current bar in place; `None` puts back
	/// [`Menu::standard`] if this window's menu is showing; the standard menu
	/// shows until any window installs one). Windows: the window's menu bar
	/// (`None` removes it; no bar by default) and its accelerators. Web:
	/// accelerators only (no visible bar).
	///
	/// Choosing an action (or typing its accelerator, which AppKit matches as
	/// a key equivalent after the app declined the key) delivers
	/// [`Event::Menu`](crate::Event::Menu); Edit roles arrive as
	/// [`Event::Command`](crate::Event::Command); other roles are performed by
	/// AppKit. The window's menu is removed when it closes.
	pub fn set_menu(&mut self, menu: Option<&Menu>) {
		self.view.set_menu(menu);
	}

	/// Shows `menu` as a context menu with its top-left at `at` (view points),
	/// after the current callback returns; replaces an open one. Delivers
	/// [`Event::Menu`](crate::Event::Menu) (chosen action; roles are
	/// performed) then [`Event::MenuClosed`](crate::Event::MenuClosed).
	///
	/// A request replaced or closed before it showed delivers nothing.
	pub fn popup_menu(&mut self, menu: &Menu, at: Vec2) {
		self.view.popup_menu(menu, at.as_dvec2());
	}

	/// Closes the open context menu (Electron `closePopup`);
	/// [`Event::MenuClosed`](crate::Event::MenuClosed) follows. No-op without
	/// one.
	pub fn close_popup_menu(&mut self) {
		self.view.close_popup_menu();
	}

	/// The Dock icon's menu (macOS; its actions reach this window's app).
	/// No-op elsewhere.
	///
	/// App-wide: the last window to set one wins; `None` (or closing the
	/// window) removes it only if this window set the current one.
	#[cfg(feature = "tray")]
	pub fn set_dock_menu(&mut self, menu: Option<&Menu>) {
		menu::set_dock_menu(self.view.mtm(), &self.view, menu);
	}

	/// This window's tray icon (macOS status item, Windows notification-area
	/// icon); `None` removes it; removed when the window closes. No-op on the
	/// web.
	///
	/// Repeated calls update the status item in place.
	#[cfg(feature = "tray")]
	pub fn set_tray(&mut self, tray: Option<&Tray>) {
		self.view.set_tray(tray);
	}

	/// Answers the [`Event::DragEnter`](crate::Event::DragEnter)/
	/// [`Event::DragOver`](crate::Event::DragOver) being handled: the
	/// operation a drop here would perform, or `None` to reject (the answer
	/// for any event the app leaves unanswered). An operation outside the
	/// event's `allowed` set rejects. No-op outside those events.
	///
	/// macOS: the answer is AppKit's reply to the same `draggingEntered:`/
	/// `draggingUpdated:` call. A query that arrives while this window's app
	/// is mid-callback is queued; AppKit then gets the drag's previous answer
	/// (none right after entering), and the queued event's answer serves the
	/// following updates. A move answers `NSDragOperationGeneric` when the
	/// source allows only that.
	pub fn set_drop_operation(&mut self, op: Option<DropOp>) {
		self.view.set_drop_operation(op);
	}

	/// Drags `data` out of the window, starting from the pointer press or
	/// drag being handled (no-op otherwise): `image` follows the pointer,
	/// held at its point (image points from its top-left; a small default
	/// image when `None`); `allowed` is what targets may do. Runs after the
	/// callback returns; ends with
	/// [`Event::DragEnded`](crate::Event::DragEnded).
	///
	/// macOS: an `NSDraggingSession` from the current mouse-down or
	/// mouse-dragged event, with one item per file (file URL), per URL and
	/// for the text; blobs are ignored and empty data does nothing. The
	/// default image is the files' Finder icon, else a gray rounded square,
	/// held at its center. The drag loop swallows the button release: the
	/// host delivers it as [`Event::PointerUp`](crate::Event::PointerUp) at
	/// the drop point (view points, possibly outside the view) right before
	/// `DragEnded`. Dropping back onto this app's windows delivers their
	/// drag events as for any other source.
	pub fn start_drag(&mut self, data: &DragData, image: Option<(&Image, Vec2)>, allowed: DragOps) {
		self
			.view
			.start_drag(data, image.map(|(image, at)| (image, at.as_dvec2())), allowed);
	}

	/// Terminates the application after the current callback returns: also
	/// the yes to [`Event::QuitRequested`](crate::Event::QuitRequested). It
	/// holds though this window closes meanwhile.
	pub fn quit(&mut self) {
		self.answer_quit(window::terminate);
	}

	/// The no to an [`Event::QuitRequested`](crate::Event::QuitRequested)
	/// the app consumed: a logout, restart or shutdown waiting for it stops.
	/// It holds though this window closes meanwhile.
	pub fn cancel_quit(&mut self) {
		self.answer_quit(window::cancel_quit);
	}

	/// Runs `answer` after the current callback returns, whatever becomes of
	/// this window: the system waits for the app, not for a window.
	fn answer_quit(&self, answer: fn(MainThreadMarker)) {
		let command = QueuedCommand(CommandTarget::App(self.view.mtm(), answer));
		crate::window_commands::submit(command);
	}

	/// Brings the app to the front from wherever the user is (a global
	/// shortcut's quick-terminal toggle): unhides and activates it, its key
	/// window coming forward, and this window when none is on screen.
	///
	/// macOS: `NSApp.unhide` + `activateIgnoringOtherApps`; a minimized or
	/// hidden-away window is ordered front as the key window. An accessory
	/// ([`WindowOptions::accessory`]) is only activated: its window is never
	/// shown.
	pub fn activate_app(&mut self) {
		self.window().mutate(|w| {
			let app = NSApplication::sharedApplication(w.view.mtm());
			app.unhide(None);
			#[allow(deprecated, reason = "`activate` does not focus unbundled (cargo run) apps")]
			app.activateIgnoringOtherApps(true);
			if app.activationPolicy() != NSApplicationActivationPolicy::Accessory
				&& !app
					.windows()
					.iter()
					.any(|w| w.isVisible() && !w.isMiniaturized())
			{
				w.window.deminiaturize(None);
				w.window.makeKeyAndOrderFront(None);
			}
		});
	}

	/// Hides the app (every window), giving the front to the app before it
	/// (macOS: `NSApp.hide`, ⌘H).
	pub fn hide_app(&mut self) {
		self
			.window()
			.mutate(|w| NSApplication::sharedApplication(w.view.mtm()).hide(None));
	}

	/// Closes this window after the current callback returns, without
	/// asking its app ([`Event::CloseRequested`](crate::Event::CloseRequested)).
	pub fn close(&mut self) {
		self.view.defer(Deferred::Close);
	}

	/// Sets (`Some`) or clears (`None`) the Dock icon's badge (Electron
	/// `app.dock.setBadge`). App-wide: the last call from any window wins.
	pub fn set_badge(&mut self, text: Option<&str>) {
		dock::set_badge(self.view.mtm(), text);
	}

	/// macOS always supports runtime Dock icon updates.
	pub const fn app_icon_supported(&self) -> bool {
		true
	}

	/// Sets the Dock and app-switcher icon to `choice` (`None` restores the
	/// primary app icon). App-wide: the last call from any window wins.
	pub fn set_app_icon(&mut self, choice: Option<&crate::AppIconChoice>) {
		dock::set_app_icon(self.view.mtm(), choice);
	}

	/// Bounces the Dock icon until the app is activated (`critical`) or
	/// once (`NSApp.requestUserAttention`); activating the app ends it.
	/// No-op while the app is active.
	pub fn request_attention(&mut self, critical: bool) {
		dock::request_attention(self.view.mtm(), critical);
	}

	/// Shows `progress` as a bar over the Dock icon: accent-colored,
	/// striped across the whole bar while indeterminate, red for
	/// [`Progress::Error`], yellow for [`Progress::Paused`];
	/// [`Progress::None`] restores the plain icon. App-wide: the last call
	/// from any window wins.
	///
	/// The tile shows the app icon (`NSApp.applicationIconImage` at the
	/// first call) as a still snapshot redrawn on each call.
	pub fn set_progress(&mut self, progress: Progress) {
		dock::set_progress(self.view.mtm(), progress);
	}

	/// Sets the window title. The integrated topbar hides it: it names the
	/// window in the Window menu, Mission Control and the Dock's window
	/// list.
	pub fn set_title(&mut self, title: &str) {
		self.window.setTitle(&NSString::from_str(title));
	}

	/// Sets (`Some`) or clears (`None`) the file the window represents
	/// (`representedURL`): Mission Control and the Window menu show its
	/// icon. The integrated topbar hides the title bar's proxy icon.
	pub fn set_represented_path(&mut self, path: Option<&Path>) {
		let url = path.and_then(NSURL::from_file_path);
		self.window.setRepresentedURL(url.as_deref());
	}

	/// Marks the window's document as having unsaved changes (the dot in
	/// the close button, `documentEdited`).
	pub fn set_edited(&mut self, edited: bool) {
		self.window.setDocumentEdited(edited);
	}

	/// Adds `path` to the app's recent documents
	/// (`noteNewRecentDocumentURL:`), listed by the Dock menu; choosing one
	/// arrives as [`Event::OpenFiles`](crate::Event::OpenFiles). AppKit keeps
	/// the list per bundle: bundled apps only, and only for file types the
	/// bundle declares (`CFBundleDocumentTypes`).
	pub fn add_recent_document(&mut self, path: &Path) {
		dock::add_recent_document(self.view.mtm(), path);
	}

	/// Empties the app's recent documents.
	pub fn clear_recent_documents(&mut self) {
		dock::clear_recent_documents(self.view.mtm());
	}

	/// Registers `accelerator` system-wide for this window (Electron
	/// `globalShortcut.register`): pressing it in any app delivers
	/// [`Event::GlobalShortcut`](crate::Event::GlobalShortcut) here, until
	/// it is unregistered or the window closes.
	///
	/// macOS: a Carbon hot key (no Accessibility permission needed) on the
	/// physical key that types the accelerator's character on the current
	/// ASCII-capable keyboard layout at registration (Shift added when only
	/// Shift types it, e.g. `CmdOrCtrl+Plus` is ⇧⌘= on US keyboards), else
	/// on the US layout; modifiers must match exactly. Registered
	/// exclusively: fails when this app already registered the same keys,
	/// another app holds them exclusively, no key types the character, or
	/// it is a double tap ([`Accelerator::double_tap`]).
	/// System shortcuts (Spotlight, screenshots, …) are not Carbon hot keys:
	/// they are not reported as taken, and the system keeps them.
	pub fn register_global_shortcut(&mut self, accelerator: Accelerator) -> Result<(), HostError> {
		shortcuts::register(&self.view, accelerator)
	}

	/// Unregisters `accelerator` if this window registered it (the same
	/// value it passed to
	/// [`register_global_shortcut`](Self::register_global_shortcut)).
	pub fn unregister_global_shortcut(&mut self, accelerator: Accelerator) {
		shortcuts::unregister(&self.view, accelerator);
	}

	/// Seconds since the user last used the keyboard, mouse or trackpad
	/// (Electron `powerMonitor.getSystemIdleTime`, fractional); always
	/// `Some` on macOS.
	pub fn idle_seconds(&self) -> Option<f64> {
		Some(system::idle_seconds())
	}

	/// The system accent color (`NSColor.controlAccentColor`); changes
	/// arrive as [`Event::AccentColor`](crate::Event::AccentColor).
	pub fn accent_color(&self) -> Option<stencil_color::Rgba> {
		system::accent_color()
	}

	/// The connected displays (`NSScreen.screens`), primary (menu bar)
	/// first; changes arrive as
	/// [`Event::DisplaysChanged`](crate::Event::DisplaysChanged).
	pub fn displays(&self) -> Vec<Display> {
		system::displays(self.view.mtm())
	}

	/// The mouse position in screen points, top-left origin of the primary
	/// display (the space of [`Window::frame`]); always `Some` on macOS.
	pub fn cursor_position(&self) -> Option<Vec2> {
		Some(system::cursor_position(self.view.mtm()).as_vec2())
	}

	/// Keeps the system (and with [`KeepAwake::Display`], the display) from
	/// idle sleep while `Some`, for this window (Electron
	/// `powerSaveBlocker`); `None` or closing the window releases it.
	///
	/// macOS: an `IOKit` power assertion (`PreventUserIdleSystemSleep` or
	/// `PreventUserIdleDisplaySleep`) named after the process; a change of
	/// kind replaces it. The system may still sleep for a closed lid or a
	/// low battery, or if `IOKit` refuses the assertion.
	pub fn prevent_sleep(&mut self, keep: Option<KeepAwake>) {
		system::prevent_sleep(&self.view, keep);
	}

	/// Turns the global input monitor on or off for this window: while on,
	/// every key down and scroll anywhere on the system arrives as
	/// [`Event::GlobalInput`](crate::Event::GlobalInput) (without the key's
	/// identity); closing the window turns it off.
	///
	/// macOS: a listen-only `CGEventTap` on the login session, which needs
	/// Input Monitoring ([`Permission::InputMonitoring`](crate::Permission));
	/// without it nothing arrives and the tap is retried every 5 s while on.
	#[cfg(feature = "global-input")]
	pub fn set_input_monitor(&mut self, on: bool) {
		super::global_input::set(&self.view, on);
	}

	/// Hides keystrokes from other processes' event taps and global
	/// monitors while `on` (Secure Keyboard Entry), for this window; `false`
	/// or closing the window drops its wish.
	///
	/// macOS: Carbon `EnableSecureEventInput`, held once app-wide while the
	/// app is active and any window asks.
	pub fn set_secure_input(&mut self, on: bool) {
		secure_input::set(&self.view, on);
	}

	/// Embeds a web view loading `url` (nothing while empty) at `rect` (view
	/// points) over the app's surface, keeping its cookies, storage and
	/// caches in `store`; what it does arrives as
	/// [`Event::WebView`](crate::Event::WebView) under the returned id.
	///
	/// macOS: a `WKWebView` subview above the `CAMetalLayer`; the window
	/// closing removes it. The default store is `WebKit`'s default website
	/// data store, a named one a persistent store of its own (macOS 14 and
	/// later; before, one kept for the process's life), a private page a
	/// non-persistent store of its own. With a `proxy` (macOS 14 and later)
	/// the page loads through it, in `store` or a store of the proxy's realm
	/// beside it (`WKWebsiteDataStore.proxyConfigurations`); older systems
	/// load it directly. Where WPE WebKit is installed (`~/.o2/lib/abkit`), and
	/// with `STENCIL_WEBKIT=agent`, the app's pages are drawn by it instead
	/// ([`wpe`]): a layer-backed view of the page's frames in the same place,
	/// the engine in an `ABHost` child process, a page one of its blocks
	/// and a store one of its profiles; it loads every page directly. With
	/// `STENCIL_WEBKIT=wpe` the engine runs in this process, its stores
	/// directories of the app's own as on Linux; any other value keeps
	/// `WKWebView`. A web view whose page WPE WebKit cannot serve (no engine
	/// loads, ABKit was given up) becomes a `WKWebView` after all
	/// ([`recover_webview`](Self::recover_webview)). Either engine serves
	/// every page (`needs` changes nothing).
	#[cfg(feature = "webview")]
	pub fn create_webview(
		&mut self,
		url: &str,
		rect: Rect,
		store: crate::WebStore<'_>,
		proxy: Option<crate::WebProxy<'_>>,
		_needs: crate::WebNeeds,
	) -> WebViewId {
		let id = WebViewId::next();
		if wpe::enabled() {
			self
				.wpe
				.create(id, &self.view, url, rect.as_drect(), store, proxy);
		} else {
			self
				.webviews
				.create(id, &self.view, url, rect.as_drect(), store, proxy);
		}
		id
	}

	/// Recovers web view `id` from a failure of its page that was WPE
	/// WebKit's, not the page's ([`wpe::Views::recover`]): the page opens
	/// again in a new `ABHost`, or the view becomes a `WKWebView` loading
	/// its address, placed, styled, shown and stacked as it was. Whether it
	/// did: the failure is then not the app's to hear (the view's
	/// [`dispatch`](StencilView::dispatch) drops it).
	#[cfg(feature = "webview")]
	pub(crate) fn recover_webview(&mut self, id: WebViewId) -> bool {
		let Some(recovery) = self.wpe.recover(id) else {
			return false;
		};
		if let wpe::Recovery::Moved(moved) = recovery {
			let webviews = &mut self.webviews;
			webviews.create(id, &self.view, &moved.url, moved.rect, moved.store(), moved.proxy());
			webviews.update(id, moved.rect, Some(&moved.look));
			webviews.restack(&self.view, id, moved.rank);
			webviews.set_visible(id, moved.visible);
			if moved.focused {
				webviews.focus(id, true);
			}
		}
		true
	}

	/// Readies `store` for a page about to load `url` (nothing for a
	/// private store, whose pages each have their own): `ABHost` connects
	/// to its server (TCP, and TLS for `https`), WPE WebKit in this process
	/// connects or looks its host up. `WKWebView` offers apps no connecting
	/// ahead of a page: nothing while it draws them.
	#[cfg(feature = "webview")]
	pub fn warm_web(&mut self, store: crate::WebStore<'_>, url: &str) {
		wpe::Views::warm(store, url);
	}

	/// Erases every cookie, storage and cache entry of `store` (a private
	/// one: nothing, its data goes with its view), in either engine's
	/// keeping; once erased, this window's web views keeping their data
	/// there reload.
	#[cfg(feature = "webview")]
	pub fn clear_web_data(&mut self, store: crate::WebStore<'_>) {
		self.wpe.clear(store);
		self.webviews.clear(store, self.view.mtm());
	}

	/// Runs `op` on web view `id`'s page ([`WebCall`](crate::WebCall)); the
	/// answer arrives as [`WebViewEvent::Answer`](crate::WebViewEvent::Answer)
	/// with `call`, unless this returns it (the host answered at once).
	#[cfg(feature = "webview-drive")]
	pub fn webview_call(
		&mut self,
		id: WebViewId,
		call: u64,
		op: crate::WebCall,
	) -> Option<Result<crate::WebAnswer, String>> {
		if self.wpe.has(id) {
			return self.wpe.call(id, call, op);
		}
		self.webviews.call(id, call, op)
	}

	/// Shows or hides web view `id`; hiding it gives focus back to the
	/// app's view.
	#[cfg(feature = "webview")]
	pub fn set_webview_visible(&mut self, id: WebViewId, visible: bool) {
		if self.wpe.has(id) {
			self.wpe.set_visible(id, visible);
		} else {
			self.webviews.set_visible(id, visible);
		}
	}

	/// Does nothing: this engine opens no popups of its own, every new window
	/// is the app's ([`WebViewEvent::NewWindow`](crate::WebViewEvent::NewWindow)).
	#[cfg(feature = "webview")]
	pub const fn set_webview_popups(&mut self, _id: WebViewId, _on: bool) {}

	/// Loads `url` in web view `id`.
	#[cfg(feature = "webview")]
	pub fn webview_navigate(&mut self, id: WebViewId, url: &str) {
		if self.wpe.has(id) {
			self.wpe.navigate(id, url);
		} else {
			self.webviews.navigate(id, url);
		}
	}

	/// Moves web view `id` through its history, reloads or stops it.
	#[cfg(feature = "webview")]
	pub fn webview_go(&mut self, id: WebViewId, nav: WebNav) {
		if self.wpe.has(id) {
			self.wpe.go(id, nav);
		} else {
			self.webviews.go(id, nav);
		}
	}

	/// Carries Edit command `command` (Undo, Redo, Cut, Copy, Paste, Select
	/// All) out in web view `id`'s page as its Edit menu item does: a row
	/// of the context menu an ABKit page asked for
	/// ([`WebViewEvent::ContextMenu`](crate::WebViewEvent::ContextMenu)),
	/// which the app shows. `WKWebView`'s pages show their own menu and
	/// take nothing here.
	#[cfg(feature = "webview")]
	pub fn webview_edit(&mut self, id: WebViewId, command: EditCommand) {
		self.wpe.edit(id, command);
	}

	/// Gives web view `id` keyboard focus (`true`: it becomes first
	/// responder), or hands it back to the app's view.
	#[cfg(feature = "webview")]
	pub fn focus_webview(&mut self, id: WebViewId, focus: bool) {
		if self.wpe.has(id) {
			self.wpe.focus(id, focus);
		} else {
			self.webviews.focus(id, focus);
		}
	}

	/// Removes web view `id`.
	#[cfg(feature = "webview")]
	pub fn destroy_webview(&mut self, id: WebViewId) {
		if self.wpe.has(id) {
			self.wpe.destroy(id);
		} else {
			self.webviews.destroy(id);
		}
	}

	/// Moves web view `id` to `rect` (view points) and, with `look` (the CSS
	/// of the element it fills), restyles it: one placement for both, so the
	/// page never lays out at a rectangle paired with a look it is leaving.
	///
	/// macOS: the web view sits in a container view clipped to
	/// `look.clip` with `alphaValue`, whose `hitTest:` passes clicks (and,
	/// unless `look.wheel`, the wheel) to the app's view while the page is
	/// not interactive, and all input in its holes; even corner radii round
	/// the web view's layer, uneven ones and holes become the container's
	/// `CAShapeLayer` mask.
	#[cfg(feature = "webview")]
	pub fn place_webview(&mut self, id: WebViewId, rect: Rect, look: Option<&WebViewLook>) {
		if self.wpe.has(id) {
			self.wpe.update(id, rect.as_drect(), look);
		} else {
			self.webviews.update(id, rect.as_drect(), look);
		}
	}

	/// Stacks the web views in `order`, back to front (views it leaves out
	/// go behind), without taking any out of the window.
	#[cfg(feature = "webview")]
	pub fn order_webviews(&mut self, order: &[WebViewId]) {
		self.wpe.order(&self.view, order);
		self.webviews.order(&self.view, order);
	}

	/// Takes a still of web view `id`'s page, delivered as
	/// [`WebViewEvent::Snapshot`](crate::WebViewEvent::Snapshot)
	/// (`takeSnapshotWithConfiguration:`, the pixels copied on a worker
	/// thread).
	#[cfg(feature = "webview")]
	pub fn webview_snapshot(&mut self, id: WebViewId) {
		if self.wpe.has(id) {
			self.wpe.snapshot(id);
		} else {
			self.webviews.snapshot(id);
		}
	}

	/// Opens web view `id`'s Web Inspector in a window of its own (`None`,
	/// also when there is no such view), or says where it is instead.
	///
	/// macOS: `WebKit`'s inspector window, as Safari's Develop menu opens it.
	#[cfg(feature = "webview")]
	pub fn inspect_webview(&mut self, id: WebViewId) -> Option<crate::WebInspector> {
		if self.wpe.has(id) {
			return self.wpe.inspect(id);
		}
		self.webviews.inspect(id)
	}

	/// Opens a Core Animation transaction without implicit animations for
	/// this frame's web view placements: with the surface presenting with
	/// transactions, the frame presented before
	/// [`commit_geometry`](Self::commit_geometry) shows together with them.
	pub fn begin_geometry(&mut self) {
		CATransaction::begin();
		CATransaction::setDisableActions(true);
	}

	/// Commits the transaction [`begin_geometry`](Self::begin_geometry)
	/// opened.
	pub fn commit_geometry(&mut self) {
		CATransaction::commit();
	}

	/// Whether web views move in the same displayed frame as what the app
	/// presents between [`begin_geometry`](Self::begin_geometry) and
	/// [`commit_geometry`](Self::commit_geometry): yes.
	#[cfg(feature = "webview")]
	pub const fn webviews_in_step(&self) -> bool {
		true
	}

	/// Always `true`: a web view is made at once.
	#[cfg(feature = "webview")]
	pub const fn webviews_ready(&self) -> bool {
		true
	}

	/// Whether a web view can show transformed
	/// ([`WebViewLook::transform`]): yes, through its container's layer
	/// transform.
	#[cfg(feature = "webview")]
	pub const fn webview_transforms(&self) -> bool {
		true
	}

	/// Whether a web view can show translucent ([`WebViewLook::alpha`]
	/// below 1): yes, through its container's `alphaValue`.
	#[cfg(feature = "webview")]
	pub const fn webview_alpha(&self) -> bool {
		true
	}

	/// Whether a web view takes stills of its page
	/// ([`webview_snapshot`](Self::webview_snapshot) answers): yes.
	#[cfg(feature = "webview")]
	pub const fn webview_stills(&self) -> bool {
		true
	}

	/// Whether web view `id`'s page shows in the app's own scene: its frames
	/// come as [`WebViewEvent::Frame`](crate::WebViewEvent::Frame) for the app
	/// to draw where the page's element shows, and its view only takes input
	/// (where nothing paints over it: the look's holes). Pages WPE WebKit
	/// draws (ABKit) do; `WKWebView`'s show in a view of their own above the
	/// app's.
	#[cfg(feature = "webview")]
	pub fn webview_in_scene(&self, id: crate::WebViewId) -> bool {
		self.wpe.has(id)
	}

	/// Whether web view `id`'s page stops being presented while it is kept
	/// live out of sight ([`WebViewLook::offstage`](crate::WebViewLook::offstage)),
	/// so that it must leave that state as soon as nothing keeps it live. An
	/// `ABHost`'s pages do; one an engine draws in the app's process, and
	/// `WKWebView`'s, draw on, muted until they show.
	#[cfg(feature = "webview")]
	pub fn webview_suspends(&self, id: crate::WebViewId) -> bool {
		self.wpe.hosted(id)
	}

	/// The timestamp of the input event being delivered (seconds on
	/// [`now`](Self::now)'s clock: `NSEvent.timestamp`), `None` outside one.
	pub fn event_time(&self) -> Option<f64> {
		self.view.current_event().map(|event| event.timestamp())
	}

	/// Predicted positions of the pointer move being delivered (DOM
	/// `getPredictedEvents()`): none, AppKit predicts no tablet or mouse
	/// points.
	pub const fn predicted(&self) -> Vec<crate::PointerSample> {
		Vec::new()
	}

	/// A handle to this callback's window.
	pub fn window(&self) -> Window {
		Window::new(self.window.clone(), self.view.clone())
	}

	/// Opens another window driven by its own `app`, exactly like the first
	/// one: `app` receives [`attached`](crate::App::attached) and its first
	/// [`resized`](crate::App::resized) + [`frame`](crate::App::frame)
	/// synchronously, before this returns, then its own frames, events and
	/// wakes. The window stays open (and `app` alive) until it closes.
	pub fn open_window(&mut self, options: WindowOptions, app: impl App) -> Window {
		window::open_window(self.view.mtm(), &options, Box::new(app))
	}
}

/// A handle to an open window, from [`Host::window`] or
/// [`Host::open_window`]. Main-thread only.
///
/// Native window mutations requested from an app callback run in order after
/// the outermost callback, even when they target a different window.
#[derive(Clone)]
pub struct Window {
	/// The window.
	window: Retained<NSWindow>,
	/// Its content view (the app's view).
	view:   Retained<StencilView>,
}

enum Mutation {
	Action(fn(&Window)),
	Frame(Rect),
	Position(Vec2),
	Size(NSSize),
	Titlebar(f64),
	Decorations(Decorations),
	Show(bool),
	Attach(Window),
}

enum CommandTarget {
	View(Retained<StencilView>, Deferred),
	Window(Window, Mutation),
	/// For the whole app: no window has to be open for it.
	App(MainThreadMarker, fn(MainThreadMarker)),
}

pub(crate) struct QueuedCommand(CommandTarget);

impl QueuedCommand {
	pub(super) fn deferred(view: Retained<StencilView>, action: Deferred) -> Self {
		Self(CommandTarget::View(view, action))
	}

	pub(crate) fn apply(self) {
		match self.0 {
			CommandTarget::View(view, action) => {
				if view.is_attached() {
					view.perform(action);
				}
			},
			CommandTarget::Window(w, action) if w.is_open() => match action {
				Mutation::Action(apply) => apply(&w),
				Mutation::Frame(frame) => {
					let frame = window::rect_to_screen(w.window.mtm(), frame.as_drect());
					w.window.setFrame_display(frame, true);
				},
				Mutation::Position(at) => {
					let point = Rect::from_origin_size(at, Size::default());
					let screen = window::rect_to_screen(w.window.mtm(), point.as_drect());
					w.window.setFrameTopLeftPoint(screen.origin);
				},
				Mutation::Size(size) => w.window.setContentSize(size),
				Mutation::Titlebar(height) => w.view.set_titlebar_height(height),
				Mutation::Decorations(decorations) => w.view.request_decorations(decorations),
				Mutation::Show(activate) => w.show_now(activate),
				Mutation::Attach(parent) => {
					if parent.is_open() {
						w.show_attached_now(&parent);
					}
				},
			},
			CommandTarget::Window(..) => {},
			CommandTarget::App(mtm, action) => action(mtm),
		}
	}
}

impl Window {
	fn mutate(&self, action: fn(&Self)) {
		self.submit(Mutation::Action(action));
	}

	fn submit(&self, action: Mutation) {
		crate::window_commands::submit(QueuedCommand(CommandTarget::Window(self.clone(), action)));
	}

	/// Wraps a window and its app's view.
	pub(crate) const fn new(window: Retained<NSWindow>, view: Retained<StencilView>) -> Self {
		Self { window, view }
	}

	/// Shows the window. `activate` orders it front as the key window and
	/// activates the app; otherwise it is ordered front without becoming key
	/// or activating the app (Electron `showInactive`).
	pub fn show(&self, activate: bool) {
		self.submit(Mutation::Show(activate));
	}

	fn show_now(&self, activate: bool) {
		self.view.while_showing(|| {
			if activate {
				self.window.makeKeyAndOrderFront(None);
				#[allow(deprecated, reason = "`activate` does not focus unbundled (cargo run) apps")]
				NSApplication::sharedApplication(self.window.mtm()).activateIgnoringOtherApps(true);
			} else {
				self.window.orderFrontRegardless();
			}
		});
	}

	/// Shows the window as a child of `parent` without making it key
	/// (Electron's `parent` + `showInactive`): it stays ordered directly
	/// above `parent` and moves with it, in lockstep, while `parent` is
	/// dragged. [`hide`](Self::hide) detaches it again.
	pub fn show_attached(&self, parent: &Self) {
		self.submit(Mutation::Attach(parent.clone()));
	}

	fn show_attached_now(&self, parent: &Self) {
		if self.window.parentWindow().as_deref() != Some(&*parent.window) {
			// SAFETY: both windows are open and main-thread owned; AppKit keeps
			// the child in the parent's `childWindows` until it is removed in
			// `hide` or either window closes.
			unsafe {
				parent
					.window
					.addChildWindow_ordered(&self.window, NSWindowOrderingMode::Above);
			}
		}
		self.window.orderFrontRegardless();
	}

	/// Hides the window (orders it out; it stays open), detaching it from its
	/// parent window first so the parent does not bring it back.
	pub fn hide(&self) {
		self.mutate(Self::hide_now);
	}

	fn hide_now(&self) {
		if let Some(parent) = self.window.parentWindow() {
			parent.removeChildWindow(&self.window);
		}
		self.window.orderOut(None);
	}

	/// Makes the window key (it takes typing) without activating the app:
	/// a [`non_activating`](crate::WindowOptions::non_activating) panel
	/// takes the keyboard while another app stays active; another window
	/// becomes key once its app is active.
	pub fn make_key(&self) {
		self.mutate(|w| w.window.makeKeyAndOrderFront(None));
	}

	/// Gives the keyboard back after [`make_key`](Self::make_key): a key
	/// window orders out and straight back in without becoming key, so the
	/// active app's window takes typing again (AppKit lets no window resign
	/// key status directly).
	pub fn resign_key(&self) {
		self.mutate(Self::resign_key_now);
	}

	fn resign_key_now(&self) {
		if self.window.isKeyWindow() {
			self.window.orderOut(None);
			self.window.orderFrontRegardless();
		}
	}

	/// Whether the window is on screen.
	pub fn is_visible(&self) -> bool {
		self.window.isVisible()
	}

	/// Whether the window is still open.
	pub fn is_open(&self) -> bool {
		self.view.is_attached()
	}

	/// Asks the window to close as its close button would: its app may keep
	/// it open ([`Event::CloseRequested`](crate::Event::CloseRequested)).
	/// A window without a close button (a bare one) closes the same way.
	pub fn request_close(&self) {
		self.mutate(|w| {
			if !w.view.dispatch(crate::Event::CloseRequested) {
				w.window.close();
			}
		});
	}

	/// The window frame in screen points, top-left origin (the space of
	/// [`WindowOptions::position`]).
	pub fn frame(&self) -> Rect {
		window::rect_from_screen(self.window.mtm(), self.window.frame()).as_rect()
	}

	/// Moves and resizes the window frame (screen points, top-left origin).
	pub fn set_frame(&self, frame: Rect) {
		self.submit(Mutation::Frame(frame));
	}

	/// Moves the top-left corner in screen points, preserving any queued resize.
	pub fn set_position(&self, at: Vec2) {
		self.submit(Mutation::Position(at));
	}

	/// The usable area (without menu bar and Dock) of the screen the window
	/// is on, or of the main screen when it is off screen; screen points,
	/// top-left origin.
	pub fn work_area(&self) -> Rect {
		let mtm = self.window.mtm();
		self
			.window
			.screen()
			.or_else(|| NSScreen::mainScreen(mtm))
			.map_or_default(|screen| window::rect_from_screen(mtm, screen.visibleFrame()).as_rect())
	}

	/// Schedules a [`frame`](crate::App::frame) of this window's app on the
	/// next display refresh.
	pub fn request_frame(&self) {
		self.view.request_frame();
	}

	/// A handle other threads use to wake this window's app.
	pub fn proxy(&self) -> Proxy {
		Proxy::new(&self.view)
	}
}

impl std::fmt::Debug for Window {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Window")
			.field("frame", &self.frame())
			.finish()
	}
}

/// Wakes the app on the main thread from any thread.
///
/// A [`wake`](Self::wake) schedules one [`App::wake`](crate::App::wake) on
/// the main dispatch queue (serviced by the main run loop in every mode)
/// unless one already waits there. The app drains all of its pending work
/// per wake, so that one covers it: a worker waking per item (the daemon
/// client wakes per frame) costs one wake per main-queue turn, not a backlog
/// that keeps the main thread busy long after the work stopped.
#[derive(Clone)]
pub struct Proxy {
	/// The content view, only touched on the main thread.
	view:   Arc<MainThreadBound<Retained<StencilView>>>,
	/// A wake waits on the main queue; shared by every proxy of the view.
	queued: Arc<AtomicBool>,
}

impl Proxy {
	/// The proxy of `view`.
	fn new(view: &Retained<StencilView>) -> Self {
		Self {
			view:   Arc::new(MainThreadBound::new(view.clone(), view.mtm())),
			queued: view.wake_queued(),
		}
	}

	/// Schedules [`App::wake`](crate::App::wake) on the main thread.
	pub fn wake(&self) {
		if self.queued.swap(true, Ordering::AcqRel) {
			return;
		}
		let view = Arc::clone(&self.view);
		let queued = Arc::clone(&self.queued);
		DispatchQueue::main().post(move || {
			// Cleared before the app runs, so a wake posted meanwhile queues
			// the next one; acquiring makes the work posted before every
			// covered wake visible to this one.
			queued.swap(false, Ordering::AcqRel);
			if let Some(mtm) = MainThreadMarker::new() {
				view.get(mtm).wake();
			}
		});
	}
}

impl std::fmt::Debug for Proxy {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Proxy")
	}
}
