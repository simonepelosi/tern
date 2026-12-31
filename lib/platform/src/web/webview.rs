//! Web views ([`crate::WebViewId`]): `<iframe>`s placed over the canvas
//! (absolutely, in the canvas's offset parent, like the text-input element),
//! at the rectangles the app gives in CSS px.
//!
//! The page sees what any embedding page sees: a frame's `load`, `focus` and
//! `blur`, and — for a same-origin frame only — its address, title and
//! history. So a cross-origin page reports [`WebViewEvent::Progress`] (a
//! navigation starts at 0.1 and loads at 1), [`WebViewEvent::Focus`] or
//! [`WebViewEvent::PointerFocus`], and the address the app asked for;
//! back, forward and stop reach only same-origin
//! frames, reload sets the address again. Only a same-origin frame reports
//! scrolling ([`WebViewEvent::Scrolled`], a `scroll` listener on its
//! document); a cross-origin page runs no script of the app's to tell it.
//! Sites that refuse framing (`X-Frame-Options`, `frame-ancestors`) show the
//! browser's own refusal. New
//! windows are the browser's (`target="_blank"` opens a tab).
//!
//! A frame's [`WebViewLook`] is CSS on the `<iframe>`: `border-radius`,
//! `opacity`, `pointer-events` (the wheel goes with the rest: a frame
//! taking no clicks takes no wheel either), a `matrix3d` `transform` (from
//! the frame's top-left), and a `mask` (an SVG image) leaving the clip and
//! cutting the holes; `z-index` stacks frames. The page draws
//! with the page it sits on, so it moves in the same frame as the canvas.
//! Cross-origin frames cannot be captured: no stills.

use std::fmt::Write as _;

use stencil_math::DCorners;
use wasm_bindgen::JsCast;
use web_sys::{EventTarget, HtmlIFrameElement};

use super::shared::{Handler, Listener, Shared};
use crate::{DRect, Event, WebNav, WebViewEvent, WebViewId, WebViewLook};

/// One frame over the canvas.
struct Frame {
	/// The id the app knows it by.
	id:        WebViewId,
	/// The element.
	element:   HtmlIFrameElement,
	/// Its `load`, `focus` and `blur` listeners.
	listeners: Vec<Listener>,
	/// The `scroll` listener on a same-origin frame's document, put on at
	/// each load ([`scrolled`]).
	scroll:    std::cell::RefCell<Option<Listener>>,
	/// Its page's last reported scroll offset ([`WebViewEvent::Scrolled`]).
	offset:    std::cell::Cell<f64>,
	/// The address last asked for (what a cross-origin frame reports).
	url:       String,
	/// Its place over the canvas, in CSS px.
	rect:      DRect,
	/// How it shows.
	look:      WebViewLook,
}

/// The canvas's web views.
#[derive(Default)]
pub struct WebViews(std::cell::RefCell<Vec<Frame>>);

impl WebViews {
	/// Removes every frame (unmount).
	pub fn unmount(&self) {
		for frame in self.0.take() {
			remove(frame);
		}
	}
}

/// Removes `frame` and its listeners.
fn remove(frame: Frame) {
	for listener in frame.listeners {
		listener.remove();
	}
	if let Some(listener) = frame.scroll.take() {
		listener.remove();
	}
	frame.element.remove();
}

/// Adds a frame loading `url` (blank while empty) at `rect` over `shared`'s
/// canvas.
pub fn create(shared: &Shared, url: &str, rect: DRect) -> WebViewId {
	let id = WebViewId::next();
	let element = shared
		.document
		.create_element("iframe")
		.expect("iframe is a valid element name")
		.unchecked_into::<HtmlIFrameElement>();
	let style = element.style();
	for (property, value) in [
		("position", "absolute"),
		("margin", "0"),
		("padding", "0"),
		("border", "0"),
		("background", "white"),
	] {
		let _ = style.set_property(property, value);
	}
	let _ = element.set_attribute("allow", "clipboard-read; clipboard-write; fullscreen");
	let target: &EventTarget = element.as_ref();
	let handlers: [(&'static str, Handler); 3] =
		[("load", loaded), ("focus", focused), ("blur", blurred)];
	let listeners = handlers
		.into_iter()
		.filter_map(|(kind, handler)| shared.listener(target, kind, handler, false))
		.collect();
	let next = shared.canvas.next_sibling();
	let inserted = shared
		.canvas
		.parent_node()
		.is_some_and(|parent| parent.insert_before(&element, next.as_ref()).is_ok());
	if !inserted
		&& let Some(body) = shared.document.body()
		&& let Err(e) = body.append_child(&element)
	{
		tracing::debug!(error = ?e, "cannot insert the web view frame");
	}
	tracing::debug!(id = ?id, "web view created");
	let rank = shared.webviews.0.borrow().len() + 1;
	let _ = element.style().set_property("z-index", &rank.to_string());
	let frame = Frame {
		id,
		element,
		listeners,
		scroll: std::cell::RefCell::new(None),
		offset: std::cell::Cell::new(0.0),
		url: String::new(),
		rect,
		look: WebViewLook::default(),
	};
	place(shared, &frame);
	shared.webviews.0.borrow_mut().push(frame);
	navigate(shared, id, url);
	id
}

/// Positions `frame` over the canvas: at its rectangle (zoomed: laid out at
/// the page's box, scaled from its top-left; the mask's `100% 100%` size
/// follows), or (transformed) at the canvas origin, its box's size, mapped
/// by its matrix. A page zoom lays the frame out at that box over it,
/// scaled up by it ([`restyle`]): the embedding page cannot zoom a
/// cross-origin document itself.
fn place(shared: &Shared, frame: &Frame) {
	let origin = shared.canvas_origin();
	let r = frame.rect;
	let style = frame.element.style();
	let look = &frame.look;
	let page = (f64::from(look.size.w), f64::from(look.size.h));
	let (at, size) = match &look.transform {
		None if (look.zoom - 1.0).abs() > 1e-6 => ((origin.x + r.x, origin.y + r.y), page),
		None => ((origin.x + r.x, origin.y + r.y), (r.w, r.h)),
		Some(_) => ((origin.x, origin.y), page),
	};
	let page_zoom = page_zoom(look);
	let size = (size.0 / page_zoom, size.1 / page_zoom);
	let _ = style.set_property("left", &format!("{}px", at.0));
	let _ = style.set_property("top", &format!("{}px", at.1));
	let _ = style.set_property("width", &format!("{}px", size.0.max(0.0)));
	let _ = style.set_property("height", &format!("{}px", size.1.max(0.0)));
	mask(frame);
}

/// Masks `frame` to its clip and holes (a luminance SVG mask in the frame's
/// own coordinates), or removes the mask without either. A transformed
/// frame has no mask: its clip and holes are in page coordinates the
/// transform does not map back.
fn mask(frame: &Frame) {
	let style = frame.element.style();
	let look = &frame.look;
	if look.transform.is_some() || (look.clip.is_none() && look.holes.is_empty()) {
		let _ = style.remove_property("mask-image");
		let _ = style.remove_property("-webkit-mask-image");
		return;
	}
	let r = frame.rect;
	let local = |x: DRect| x - r.origin();
	let shown = look
		.clip
		.map_or(DRect { x: 0.0, y: 0.0, ..r }, |clip| local(clip.as_drect()));
	// Holes paint black into a luminance mask inside the image, so
	// overlapping holes stay cut; the image's alpha masks the frame.
	let mut svg = format!(
		"<svg xmlns='http://www.w3.org/2000/svg' width='{w}' height='{h}'><defs><mask id='m' \
		 maskUnits='userSpaceOnUse'><rect x='{x}' y='{y}' width='{sw}' height='{sh}' fill='white'/>",
		w = r.w.max(0.0),
		h = r.h.max(0.0),
		x = shown.x,
		y = shown.y,
		sw = shown.w.max(0.0),
		sh = shown.h.max(0.0),
	);
	for hole in &look.holes {
		let path = rounded(local(hole.rect.as_drect()), hole.radius);
		let _ = write!(svg, "<path fill='black' d='{path}'/>");
	}
	svg.push_str(
		"</mask></defs><rect width='100%' height='100%' fill='white' mask='url(#m)'/></svg>",
	);
	let url = format!("url(\"data:image/svg+xml,{}\")", svg.replace('#', "%23"));
	for (property, value) in [
		("mask-image", url.as_str()),
		("-webkit-mask-image", url.as_str()),
		("mask-size", "100% 100%"),
		("-webkit-mask-size", "100% 100%"),
		("mask-repeat", "no-repeat"),
		("-webkit-mask-repeat", "no-repeat"),
	] {
		let _ = style.set_property(property, value);
	}
}

/// An SVG path of `rect` with corner radii `radius` (top-left, top-right,
/// bottom-right, bottom-left), clamped to fit.
fn rounded(rect: DRect, radius: DCorners) -> String {
	let (x0, y0) = (rect.x, rect.y);
	let (x1, y1) = (rect.x + rect.w.max(0.0), rect.y + rect.h.max(0.0));
	let fit = (x1 - x0).min(y1 - y0) / 2.0;
	let DCorners { top_left: tl, top_right: tr, bottom_right: br, bottom_left: bl } = radius;
	let (tl, tr, br, bl) =
		(tl.clamp(0.0, fit), tr.clamp(0.0, fit), br.clamp(0.0, fit), bl.clamp(0.0, fit));
	format!(
		"M{a} {y0}H{b}A{tr} {tr} 0 0 1 {x1} {c}V{d}A{br} {br} 0 0 1 {e} {y1}H{f}A{bl} {bl} 0 0 1 \
		 {x0} {g}V{h}A{tl} {tl} 0 0 1 {a} {y0}Z",
		a = x0 + tl,
		b = x1 - tr,
		c = y0 + tr,
		d = y1 - br,
		e = x1 - br,
		f = x0 + bl,
		g = y1 - bl,
		h = y0 + tl,
	)
}

/// Moves frame `id` to `rect` and, with `look`, gives it its corners,
/// transform, opacity, pointer input, clip and holes, placing it once for
/// both. `look.scrollbars` is not applied: the embedding page cannot style
/// a cross-origin frame's document. `look.isolated` sandboxes the frame
/// (`allow-scripts` only: an opaque origin) with no referrer; a change
/// reloads the page, as a sandbox only applies to the next navigation.
pub fn update(shared: &Shared, id: WebViewId, rect: DRect, look: Option<&WebViewLook>) {
	let mut frames = shared.webviews.0.borrow_mut();
	let Some(frame) = frames.iter_mut().find(|f| f.id == id) else {
		return;
	};
	frame.rect = rect;
	if let Some(look) = look {
		let isolated = frame.look.isolated;
		frame.look.clone_from(look);
		restyle(frame);
		if isolated != look.isolated && !frame.url.is_empty() {
			frame.element.set_src(&frame.url);
		}
	}
	place(shared, frame);
}

/// Applies `frame`'s look as CSS on its element.
fn restyle(frame: &Frame) {
	let look = &frame.look;
	if look.isolated {
		let _ = frame.element.set_attribute("sandbox", "allow-scripts");
		let _ = frame.element.set_attribute("referrerpolicy", "no-referrer");
	} else {
		let _ = frame.element.remove_attribute("sandbox");
		let _ = frame.element.remove_attribute("referrerpolicy");
	}
	let style = frame.element.style();
	let [tl, tr, br, bl] = look.radius.to_array();
	let _ = style.set_property("border-radius", &format!("{tl}px {tr}px {br}px {bl}px"));
	let _ = style.set_property("opacity", &look.alpha.clamp(0.0, 1.0).to_string());
	let _ = style.set_property("pointer-events", if look.interactive { "auto" } else { "none" });
	let page_zoom = page_zoom(look);
	match &look.transform {
		None if (look.zoom * page_zoom - 1.0).abs() > 1e-6 => {
			let _ = style.set_property("transform-origin", "0 0");
			let scale = look.zoom * page_zoom;
			let _ = style.set_property("transform", &format!("scale({scale})"));
		},
		None => {
			let _ = style.remove_property("transform");
		},
		Some(m) => {
			let mut matrix = String::from("matrix3d(");
			for (i, v) in m.to_cols_array().iter().enumerate() {
				let _ = write!(matrix, "{}{v}", if i == 0 { "" } else { "," });
			}
			let _ = write!(matrix, ") scale({page_zoom})");
			let _ = style.set_property("transform-origin", "0 0");
			let _ = style.set_property("transform", &matrix);
		},
	}
}

/// `look`'s page zoom (1 when unset or not positive).
fn page_zoom(look: &WebViewLook) -> f64 {
	if look.page_zoom > 0.0 {
		look.page_zoom
	} else {
		1.0
	}
}

/// Stacks the frames in `order`, back to front (others go behind, in their
/// current order).
pub fn order(shared: &Shared, order: &[WebViewId]) {
	for frame in shared.webviews.0.borrow().iter() {
		let rank = order
			.iter()
			.position(|id| *id == frame.id)
			.map_or_default(|at| at + 1);
		let _ = frame
			.element
			.style()
			.set_property("z-index", &(rank + 1).to_string());
	}
}

/// Shows or hides frame `id` (a hidden one gives focus back to the canvas).
pub fn set_visible(shared: &Shared, id: WebViewId, visible: bool) {
	let element = with_frame(shared, id, |f| f.element.clone());
	if let Some(element) = element {
		let _ = element
			.style()
			.set_property("display", if visible { "block" } else { "none" });
		if !visible && shared.is_active(&element) {
			super::shared::focus(&shared.canvas);
		}
	}
}

/// Loads `url` in frame `id` (nothing while empty).
pub fn navigate(shared: &Shared, id: WebViewId, url: &str) {
	if url.is_empty() {
		return;
	}
	let element = {
		let mut frames = shared.webviews.0.borrow_mut();
		let Some(frame) = frames.iter_mut().find(|f| f.id == id) else {
			return;
		};
		url.clone_into(&mut frame.url);
		frame.element.clone()
	};
	element.set_src(url);
	report(shared, id, WebViewEvent::Progress(0.1));
}

/// Moves frame `id` through its history (same-origin only), reloads or
/// stops it.
pub fn go(shared: &Shared, id: WebViewId, nav: WebNav) {
	let Some((element, url)) = with_frame(shared, id, |f| (f.element.clone(), f.url.clone())) else {
		return;
	};
	let window = element.content_window();
	match nav {
		WebNav::Back => {
			if let Some(history) = window.and_then(|w| w.history().ok()) {
				let _ = history.back();
			}
		},
		WebNav::Forward => {
			if let Some(history) = window.and_then(|w| w.history().ok()) {
				let _ = history.forward();
			}
		},
		WebNav::Reload => navigate(shared, id, &url),
		WebNav::Stop => {
			if let Some(window) = window {
				let _ = window.stop();
			}
		},
	}
}

/// Gives frame `id` keyboard focus, or hands it back to the canvas.
pub fn focus(shared: &Shared, id: WebViewId, on: bool) {
	let Some(element) = with_frame(shared, id, |f| f.element.clone()) else {
		return;
	};
	if on {
		super::shared::focus(&element);
	} else if shared.is_active(&element) {
		shared.focus_input();
	}
}

/// Removes frame `id`.
pub fn destroy(shared: &Shared, id: WebViewId) {
	let frame = {
		let mut frames = shared.webviews.0.borrow_mut();
		let Some(at) = frames.iter().position(|f| f.id == id) else {
			return;
		};
		frames.swap_remove(at)
	};
	tracing::debug!(id = ?id, "web view destroyed");
	remove(frame);
}

/// `f` of frame `id`, while it exists.
fn with_frame<R>(shared: &Shared, id: WebViewId, f: impl FnOnce(&Frame) -> R) -> Option<R> {
	shared
		.webviews
		.0
		.borrow()
		.iter()
		.find(|frame| frame.id == id)
		.map(f)
}

/// The frame `event` happened on.
fn frame_of(
	shared: &Shared,
	event: &web_sys::Event,
) -> Option<(WebViewId, HtmlIFrameElement, String)> {
	let target = event.target()?;
	shared
		.webviews
		.0
		.borrow()
		.iter()
		.find(|f| {
			let element: &EventTarget = f.element.as_ref();
			*element == target
		})
		.map(|f| (f.id, f.element.clone(), f.url.clone()))
}

/// Delivers `event` about frame `id` to the app.
fn report(shared: &Shared, id: WebViewId, event: WebViewEvent) {
	shared.dispatch(Event::WebView { id, event });
}

/// A frame loaded: done, with its address and title (a same-origin frame's
/// own, else the address asked for) and history.
fn loaded(shared: &Shared, event: &web_sys::Event) {
	let Some((id, element, asked)) = frame_of(shared, event) else {
		return;
	};
	let window = element.content_window();
	let url = window
		.as_ref()
		.and_then(|w| w.location().href().ok())
		.filter(|href| !href.is_empty() && href != "about:blank")
		.unwrap_or(asked);
	let document = element.content_document();
	watch_scroll(shared, id, document.as_ref());
	let title = document.map(|d| d.title());
	let mut events = vec![WebViewEvent::Progress(1.0), WebViewEvent::Url(url)];
	if let Some(title) = title {
		events.push(WebViewEvent::Title(title));
		let length = window
			.and_then(|w| w.history().ok())
			.and_then(|h| h.length().ok());
		events.push(WebViewEvent::History { back: length.is_some_and(|n| n > 1), forward: false });
	}
	shared.dispatch_all(events.into_iter().map(|event| Event::WebView { id, event }));
}

/// Listens for frame `id`'s new document scrolling (`document`: a
/// same-origin frame's; a cross-origin one's is out of reach and reports no
/// scrolling), in place of its last document's listener.
fn watch_scroll(shared: &Shared, id: WebViewId, document: Option<&web_sys::Document>) {
	let listener = document.and_then(|d| shared.listener(d.as_ref(), "scroll", scrolled, true));
	let old = with_frame(shared, id, |f| {
		f.offset.set(0.0);
		f.scroll.replace(listener)
	});
	if let Some(Some(old)) = old {
		old.remove();
	}
}

/// A same-origin frame's page scrolled (its document, or a tall element of
/// its own: half its window or more): reported as
/// [`WebViewEvent::Scrolled`] with its offset.
fn scrolled(shared: &Shared, event: &web_sys::Event) {
	let Some(current) = event.current_target() else {
		return;
	};
	let found = shared.webviews.0.borrow().iter().find_map(|f| {
		let document = f.element.content_document()?;
		let target: &EventTarget = document.as_ref();
		(*target == current).then(|| (f.id, document, f.element.content_window()))
	});
	let Some((id, document, Some(window))) = found else {
		return;
	};
	let target = event.target();
	let root = target.as_ref().is_none_or(|t| {
		let doc: &EventTarget = document.as_ref();
		*t == *doc
			|| document.document_element().is_some_and(|e| {
				let e: &EventTarget = e.as_ref();
				*t == *e
			})
			|| document.body().is_some_and(|b| {
				let b: &EventTarget = b.as_ref();
				*t == *b
			})
	});
	let y = if root {
		window.scroll_y().unwrap_or(0.0)
	} else {
		let Some(element) = target.and_then(|t| t.dyn_into::<web_sys::Element>().ok()) else {
			return;
		};
		let tall = window
			.inner_height()
			.ok()
			.and_then(|h| h.as_f64())
			.is_some_and(|h| f64::from(element.client_height()) * 2.0 >= h);
		if !tall {
			return;
		}
		f64::from(element.scroll_top())
	};
	let event = with_frame(shared, id, |f| crate::webview::scrolled(&f.offset, y)).flatten();
	if let Some(event) = event {
		report(shared, id, event);
	}
}

/// Focusing a frame's contents can blur the outer window without firing
/// `focus` on the iframe. A press marks the iframe `:active` even across
/// origins; `focus()` and autofocus alone do not.
pub(super) fn focused(shared: &Shared, _: &web_sys::Event) {
	let Some(active) = shared.document.active_element() else {
		return;
	};
	let id = shared
		.webviews
		.0
		.borrow()
		.iter()
		.find(|f| f.element.is_same_node(Some(active.as_ref())))
		.map(|f| f.id);
	if let Some(id) = id {
		let event = if active.matches(":active").unwrap_or(false) {
			WebViewEvent::PointerFocus
		} else {
			WebViewEvent::Focus(true)
		};
		report(shared, id, event);
	}
}

/// A frame gave up keyboard focus.
fn blurred(shared: &Shared, event: &web_sys::Event) {
	if let Some((id, ..)) = frame_of(shared, event) {
		report(shared, id, WebViewEvent::Focus(false));
	}
}
