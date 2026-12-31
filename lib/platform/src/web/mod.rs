//! Browser host: an HTML canvas driven by the page's event loop. Frames come
//! from `requestAnimationFrame`, size from a `ResizeObserver` and
//! `devicePixelRatio`, input from DOM events, and typing and IME
//! composition from a hidden `<textarea>` placed at the caret. The window
//! menu contributes its accelerators only (the page has no menu bar);
//! context menus are an HTML overlay the host draws over the page. The
//! app's AccessKit tree is mirrored into a transparent ARIA subtree over the
//! canvas, which screen readers read and act on (see `a11y`). Drag and drop
//! runs on HTML5 drag events (see `drag`): drops onto the canvas carry text,
//! URLs and file contents (no paths), their [`Event::Drop`](crate::Event::Drop)
//! arriving once the files are read; drags out start only from a press
//! (the browser starts them) and carry text and URLs. File choosers,
//! downloads, message boxes (an in-page modal like the context menu),
//! notifications and the clipboard's flavors go through the matching web
//! APIs (see `dialog`, `notify`, `clipboard`, `shell`), sharing through Web
//! Share (see `share`), and `web+` URL schemes through
//! `registerProtocolHandler`, a handled link arriving as an `open-url` query
//! parameter (see `associations`). Spell checking and secure storage are
//! unavailable (see `spelling`, `secrets`). A panic stops the canvas and
//! tells the page with a `stencil-crash` event (see `crash`).
//!
//! Pointer input is DOM Pointer Events on the canvas, captured from the
//! press: the mouse is [`Pointer::MOUSE`](crate::Pointer::MOUSE) whatever
//! id the browser gives it, pens and touches carry their `pointerId`,
//! `pressure`, pen `tiltX`/`tiltY` and `isPrimary`. A pen or finger contact
//! is the left button, taps counting like clicks (a fingertip-wide slop); a
//! pen in range hovers; `pointercancel` of a contact is
//! [`Event::PointerCancel`](crate::Event::PointerCancel). The canvas takes
//! `touch-action: none` (no browser panning, zooming or double-tap zoom:
//! the document scrolls, long-presses and pinches from the touches itself)
//! and no tap highlight or touch callout. Chrome and Firefox report
//! trackpad pinches as Ctrl+wheel, which becomes phaseless
//! [`Event::Magnify`](crate::Event::Magnify) steps; Safari's `GestureEvent`s
//! become phased `Magnify` and [`Event::Rotate`](crate::Event::Rotate).
//! Wheel events carry no gesture or momentum phases. Browsers expose no
//! smart magnify (two-finger double tap), discrete swipe or Force Touch
//! pressure stages, so [`Event::SmartMagnify`](crate::Event::SmartMagnify),
//! [`Event::Swipe`](crate::Event::Swipe) and
//! [`Event::Pressure`](crate::Event::Pressure) never arrive; two-finger
//! navigation swipes stay horizontal wheel scrolls (the browser's own
//! back-swipe applies when the app leaves them unconsumed).

mod a11y;
pub mod associations;
mod clipboard;
mod crash;
mod dialog;
mod drag;
mod events;
mod host;
mod input;
mod menu;
#[cfg(feature = "notifications")]
mod notify;
mod picture;
#[cfg(feature = "secrets")]
pub mod secrets;
#[cfg(any(feature = "share", feature = "associations"))]
mod share;
mod shared;
mod shell;
#[cfg(feature = "spelling")]
pub mod spelling;
mod system;
#[cfg(feature = "webview")]
mod webview;
/// Web views off: the canvas keeps no frames.
#[cfg(not(feature = "webview"))]
mod webview {
	/// The canvas's web views: none.
	#[derive(Default)]
	pub struct WebViews;

	impl WebViews {
		/// No-op: there are no frames to remove.
		#[inline]
		pub const fn unmount(&self) {}
	}
}

use std::rc::Rc;

pub use dialog::download_blob;
pub(crate) use events::MULTI_CLICK;
pub use host::{Host, Proxy};
pub use input::browser_keymap;
pub use picture::rasterize_svg;
pub use shared::touch_first;
use shared::{INPUT_FONT_MIN, Shared};
use web_sys::HtmlCanvasElement;

use crate::{App, WindowOptions};

/// The app attached to a canvas by [`run`](crate::run). Dropping it unmounts
/// the app; keep it alive (or `std::mem::forget` it) for as long as the
/// canvas should run.
pub struct Mount {
	/// The mounted canvas's state.
	shared: Rc<Shared>,
}

impl Mount {
	/// Detaches every listener, stops frames and timers, removes the
	/// text-input element, the accessibility mirror and any open context
	/// menu, and drops the app.
	pub fn unmount(self) {
		self.shared.unmount();
	}
}

impl Drop for Mount {
	fn drop(&mut self) {
		self.shared.unmount();
	}
}

impl std::fmt::Debug for Mount {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Mount")
	}
}

/// Prepares `canvas` (focusable, no touch gestures or selection, `options`
/// background until the first frame), adds the text-input element and the
/// accessibility mirror next to it, registers the listeners and attaches
/// `app`.
pub fn run(canvas: HtmlCanvasElement, options: &WindowOptions, app: Box<dyn App>) -> Mount {
	tracing::info!("app launched");
	let style = canvas.style();
	// CSS hex notation, `#rrggbbaa`.
	let background = options.background.to_rgba8().to_string();
	for (property, value) in [
		("background-color", background.as_str()),
		("touch-action", "none"),
		("-webkit-tap-highlight-color", "transparent"),
		("-webkit-touch-callout", "none"),
		("user-select", "none"),
		("-webkit-user-select", "none"),
		("outline", "none"),
	] {
		let _ = style.set_property(property, value);
	}
	if !canvas.has_attribute("tabindex") {
		canvas.set_tab_index(0);
	}
	let shared = Shared::new(canvas);
	prepare_text_input(&shared);
	shared.a11y.mount(&shared.canvas);
	events::install(&shared);
	crash::watch(&shared);
	shared.attach(app);
	associations::deliver_launch_url(&shared);
	Mount { shared }
}

/// Styles the text-input element (invisible, inert to the pointer, sized by
/// the caret, its text never small enough for iOS to zoom into) and inserts
/// it after the canvas so it scrolls with it.
fn prepare_text_input(shared: &Shared) {
	let textarea = &shared.textarea;
	for (name, value) in [
		("autocomplete", "off"),
		("autocorrect", "off"),
		("autocapitalize", "off"),
		("spellcheck", "false"),
		("tabindex", "-1"),
		("aria-hidden", "true"),
	] {
		let _ = textarea.set_attribute(name, value);
	}
	let style = textarea.style();
	for (property, value) in [
		("position", "absolute"),
		("left", "0"),
		("top", "0"),
		("width", "1px"),
		("height", "1px"),
		("margin", "0"),
		("padding", "0"),
		("border", "0"),
		("outline", "none"),
		("resize", "none"),
		("overflow", "hidden"),
		("white-space", "pre"),
		("line-height", "1"),
		("opacity", "0"),
		("pointer-events", "none"),
		("color", "transparent"),
		("background", "transparent"),
		("caret-color", "transparent"),
	] {
		let _ = style.set_property(property, value);
	}
	let _ = style.set_property("font-size", &format!("{INPUT_FONT_MIN}px"));
	let next = shared.canvas.next_sibling();
	let inserted = shared
		.canvas
		.parent_node()
		.is_some_and(|parent| parent.insert_before(textarea, next.as_ref()).is_ok());
	if !inserted && let Some(body) = shared.document.body() {
		let _ = body.append_child(textarea);
	}
}
