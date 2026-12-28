//! How a page shows: its frames over the window's content, cut to the web
//! view's look, by the display server's means.
//!
//! - Wayland ([`wayland`]): subsurfaces of the window, one per rectangle of the
//!   page's visible part, cropped and scaled by `wp_viewport`; GPU frames shown
//!   as they are (`zwp_linux_dmabuf_v1`), else read back into shared memory;
//!   changes go out with the window's next commit.
//! - X11 ([`x11`]): one child window of the window, shaped (SHAPE) to the
//!   visible part in whole pixels, which takes no input (the window gets every
//!   event, routed to pages by where they show); frames are put into it as
//!   pixels (`MIT-SHM`, else core `PutImage`), GPU frames read back first;
//!   changes apply at once.
//!
//! The visible part is the page's rectangle within the clip, less its
//! rounded corners and holes ([`region`]). [`Presenter`] is either one,
//! behind the calls the web views make; what only Wayland's has (buffer
//! releases, imports, frame callbacks) is reached through its variant.

mod wayland;
mod x11;

use stencil_math::DCorners;
pub use wayland::{BufferData, Slot, WebFrame, WebSurface};

use super::{egl, engine::Frame};
use crate::{
	DRect, DVec2, WebViewHole, WebViewId, WebViewLook, WebViewSnapshot, webengine::Effects,
};

/// A web view's surfaces (Wayland) or child window (X11) and its frames.
#[expect(clippy::large_enum_variant, reason = "one per web view, behind its `Rc`")]
pub enum Presenter {
	/// Subsurfaces of the window.
	Wayland(wayland::Presenter),
	/// A child window of the window.
	X11(x11::Presenter),
}

/// Forwards a call to the server's presenter.
macro_rules! each {
	($self:expr, $p:ident => $call:expr) => {
		match $self {
			Presenter::Wayland($p) => $call,
			Presenter::X11($p) => $call,
		}
	};
}

impl Presenter {
	/// A hidden presenter for web view `view` of `window` on Wayland, whose
	/// surface is `parent`. `None` without subsurfaces or the viewporter.
	pub fn wayland(
		wl: &std::rc::Rc<crate::linux::wayland::Conn>,
		parent: &wayland_client::protocol::wl_surface::WlSurface,
		window: u64,
		view: WebViewId,
	) -> Option<Self> {
		wayland::Presenter::new(wl, parent, window, view).map(Self::Wayland)
	}

	/// A hidden presenter for web view `view` in a child window of X window
	/// `parent`, or why there is none.
	pub fn x11(
		x: &std::rc::Rc<crate::linux::x11::Conn>,
		parent: u32,
		view: WebViewId,
	) -> Result<Self, String> {
		x11::Presenter::new(x, parent, view).map(Self::X11)
	}

	/// The page's rectangle (window points).
	pub const fn page(&self) -> DRect {
		each!(self, p => p.page())
	}

	/// The look in effect.
	pub const fn look(&self) -> &WebViewLook {
		each!(self, p => p.look())
	}

	/// Where strip `strip` (Wayland: a surface; X11: the child window, `0`)
	/// starts (window points).
	pub fn strip_origin(&self, strip: usize) -> Option<DVec2> {
		each!(self, p => p.strip_origin(strip))
	}

	/// Whether the page shows and takes the pointer at `pos` (window
	/// points): in its visible part, interactive or taking the wheel.
	pub fn takes_input_at(&self, pos: crate::DVec2) -> bool {
		let look = self.look();
		(look.interactive || look.wheel) && each!(self, p => p.shows_at(pos))
	}

	/// Moves the page to `page` (window points) with `look` (and shows or
	/// hides it): with the window's next commit (Wayland), or at once
	/// (X11).
	pub fn place(&mut self, page: DRect, look: Option<&WebViewLook>, visible: bool) {
		each!(self, p => p.place(page, look, visible));
	}

	/// Commits what [`place`](Self::place) left for the window's next commit
	/// (Wayland), right before the window commits; X11 placed it at once.
	pub fn flush(&mut self) {
		if let Self::Wayland(p) = self {
			p.flush();
		}
	}

	/// The window's scale changed: an X11 child, placed in pixels, is placed
	/// anew (Wayland's subsurfaces are in points: nothing changes).
	pub fn rescaled(&mut self) {
		if let Self::X11(p) = self {
			p.rescaled();
		}
	}

	/// Stacks this page just above `below`.
	pub fn stack_above(&self, below: &Self) {
		match (self, below) {
			(Self::Wayland(p), Self::Wayland(below)) => {
				p.subsurface().place_above(below.container());
			},
			(Self::X11(p), Self::X11(below)) => p.stack_above(below),
			_ => {},
		}
	}

	/// Reads the page's next frames instead of showing them (the one shown
	/// stays) until one of `aspect` (width over height, to the pixel)
	/// comes, which goes out as [`Effects::grabbed`]; `None` shows frames
	/// again.
	pub const fn grab(&mut self, aspect: Option<f64>) {
		each!(self, p => p.grab(aspect));
	}

	/// Shows a new frame of the page.
	pub fn frame(&mut self, frame: Frame<'_>) -> Effects {
		let _span = tracing::trace_span!("web_present").entered();
		each!(self, p => p.frame(frame))
	}

	/// The engine destroyed GPU buffer `key`.
	pub fn gone(&mut self, key: usize) {
		if let Self::Wayland(p) = self {
			p.gone(key);
		}
	}

	/// When the page may draw next without being told otherwise: when an
	/// outstanding frame callback counts as lost (Wayland), or a refresh
	/// after the frame put (X11).
	pub fn due(&self) -> Option<f64> {
		each!(self, p => p.due())
	}

	/// Whether the page may draw its next frame at `now` (see
	/// [`due`](Self::due)).
	pub fn service(&mut self, now: f64) -> bool {
		each!(self, p => p.service(now))
	}

	/// A still of the frame shown (premultiplied RGBA).
	pub fn snapshot(&self) -> Option<WebViewSnapshot> {
		each!(self, p => p.snapshot())
	}

	/// Destroys the surfaces or window and the buffers; the GPU buffers to
	/// hand back.
	pub fn destroy(&mut self) -> Vec<usize> {
		each!(self, p => p.destroy())
	}
}

/// `frame`'s still if it has `aspect` (width over height, within 2 px),
/// as premultiplied RGBA (a GPU frame read back).
fn still(frame: &Frame<'_>, aspect: f64) -> Option<WebViewSnapshot> {
	let fits =
		|width: u32, height: u32| (f64::from(width) - aspect * f64::from(height)).abs() <= 2.0;
	match frame {
		Frame::Shm(shm) => fits(shm.width, shm.height).then(|| shm.still()),
		Frame::Patch(_) => None,
		Frame::Dmabuf(dmabuf) => fits(dmabuf.width, dmabuf.height)
			.then(|| egl::read_back(dmabuf))
			.flatten(),
	}
}

/// Logs the first failure to make a frame buffer (they repeat per frame
/// while the cause lasts).
fn slot_failed(what: &'static str, error: impl std::fmt::Display) {
	static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
	if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
		tracing::warn!(%error, "{what} (further failures are not logged)");
	}
}

/// The visible part of a page at `page` (window points) with `look`, as
/// rectangles `[x0, y0, x1, y1]` in whole units of `scale` per point
/// (window points on Wayland at 1, pixels on X11; the page rounded to
/// them): within the clip, less the rounded corners and holes (`round`:
/// their radii cut as steps of a unit, else square), largest first.
pub fn region(page: DRect, look: &WebViewLook, round: bool, scale: f64) -> Vec<[i32; 4]> {
	let whole = |r: DRect| -> [i32; 4] {
		let (x, y, width, height) = (r.x * scale, r.y * scale, r.w * scale, r.h * scale);
		[
			x.round() as i32,
			y.round() as i32,
			(x + width.max(0.0)).round() as i32,
			(y + height.max(0.0)).round() as i32,
		]
	};
	let mut bounds = whole(page);
	if let Some(clip) = look.clip {
		let c = whole(clip.as_drect());
		bounds = [bounds[0].max(c[0]), bounds[1].max(c[1]), bounds[2].min(c[2]), bounds[3].min(c[3])];
	}
	if bounds[2] <= bounds[0] || bounds[3] <= bounds[1] {
		return Vec::new();
	}
	let zoom = if look.zoom > 0.0 { look.zoom } else { 1.0 };
	let radius = if round {
		look.radius * (scale * zoom)
	} else {
		DCorners::ZERO
	};
	let mut rects: Vec<[i32; 4]> = rounded(whole(page), radius)
		.into_iter()
		.filter_map(|r| intersect(r, bounds))
		.collect();
	for hole in &look.holes {
		let WebViewHole { rect, radius } = *hole;
		let radius = radius * scale;
		let cut = rounded(whole(rect.as_drect()), if round { radius } else { DCorners::ZERO });
		for c in cut {
			rects = rects.into_iter().flat_map(|r| subtract(r, c)).collect();
		}
	}
	rects.sort_by_key(|r| std::cmp::Reverse(i64::from(r[2] - r[0]) * i64::from(r[3] - r[1])));
	rects
}

/// `r` with corner radii `radius` (top-left, top-right, bottom-right,
/// bottom-left, in its units) as horizontal bands, each row of a corner
/// inset by where the arc crosses its middle.
fn rounded(r: [i32; 4], radius: DCorners) -> Vec<[i32; 4]> {
	let (w, h) = (r[2] - r[0], r[3] - r[1]);
	if w <= 0 || h <= 0 {
		return Vec::new();
	}
	let fit = f64::from(w.min(h)) / 2.0;
	let DCorners { top_left: tl, top_right: tr, bottom_right: br, bottom_left: bl } = radius;
	let (tl, tr, br, bl) =
		(tl.clamp(0.0, fit), tr.clamp(0.0, fit), br.clamp(0.0, fit), bl.clamp(0.0, fit));
	let inset = |radius: f64, from_edge: f64| -> i32 {
		if from_edge >= radius {
			return 0;
		}
		let d = radius - from_edge;
		(radius - (radius * radius - d * d).max(0.0).sqrt()).round() as i32
	};
	let mut bands: Vec<[i32; 4]> = Vec::new();
	for y in r[1]..r[3] {
		let top = f64::from(y - r[1]) + 0.5;
		let bottom = f64::from(r[3] - y) - 0.5;
		let left = inset(tl, top).max(inset(bl, bottom));
		let right = inset(tr, top).max(inset(br, bottom));
		let band = [r[0] + left, y, r[2] - right, y + 1];
		match bands.last_mut() {
			Some(last) if last[0] == band[0] && last[2] == band[2] && last[3] == y => last[3] = y + 1,
			_ => bands.push(band),
		}
	}
	bands.retain(|b| b[2] > b[0]);
	bands
}

/// The overlap of `a` and `b`, if any.
fn intersect(a: [i32; 4], b: [i32; 4]) -> Option<[i32; 4]> {
	let r = [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])];
	(r[2] > r[0] && r[3] > r[1]).then_some(r)
}

/// `a` less `b`: up to four rectangles (above, below, left, right).
fn subtract(a: [i32; 4], b: [i32; 4]) -> Vec<[i32; 4]> {
	let Some(i) = intersect(a, b) else {
		return vec![a];
	};
	let mut out = Vec::with_capacity(4);
	if i[1] > a[1] {
		out.push([a[0], a[1], a[2], i[1]]);
	}
	if i[3] < a[3] {
		out.push([a[0], i[3], a[2], a[3]]);
	}
	if i[0] > a[0] {
		out.push([a[0], i[1], i[0], i[3]]);
	}
	if i[2] < a[2] {
		out.push([i[2], i[1], a[2], i[3]]);
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::Rect;

	/// The area `rects` cover (they never overlap).
	fn area(rects: &[[i32; 4]]) -> i64 {
		rects
			.iter()
			.map(|r| i64::from(r[2] - r[0]) * i64::from(r[3] - r[1]))
			.sum()
	}

	/// Whether point `(x, y)` (a pixel's top-left) is covered.
	fn covers(rects: &[[i32; 4]], x: i32, y: i32) -> bool {
		rects
			.iter()
			.any(|r| x >= r[0] && x < r[2] && y >= r[1] && y < r[3])
	}

	#[test]
	fn a_clipped_page_with_a_hole_shows_only_what_is_left() {
		let page = DRect { x: 10.0, y: 20.0, w: 100.0, h: 50.0 };
		let look = WebViewLook {
			clip: Some(Rect::new(0.0, 30.0, 500.0, 500.0)),
			holes: vec![WebViewHole {
				rect:   Rect::new(50.0, 40.0, 20.0, 10.0),
				radius: DCorners::ZERO,
			}],
			..WebViewLook::default()
		};
		let rects = region(page, &look, true, 1.0);
		assert_eq!(area(&rects), 100 * 40 - 20 * 10);
		assert!(!covers(&rects, 10, 25), "above the clip");
		assert!(!covers(&rects, 55, 45), "inside the hole");
		assert!(covers(&rects, 49, 45) && covers(&rects, 70, 45));
	}

	#[test]
	fn rounded_corners_cut_only_the_corners() {
		let page = DRect { x: 0.0, y: 0.0, w: 40.0, h: 40.0 };
		let look =
			WebViewLook { radius: DCorners::new(8.0, 0.0, 0.0, 8.0), ..WebViewLook::default() };
		let rects = region(page, &look, true, 1.0);
		assert!(!covers(&rects, 0, 0) && !covers(&rects, 0, 39), "rounded corners");
		assert!(covers(&rects, 39, 0) && covers(&rects, 39, 39), "square corners");
		assert!(covers(&rects, 0, 20) && covers(&rects, 8, 0), "edges past the arcs");
		assert!(rects.len() < 20);
	}

	#[test]
	fn a_page_clipped_away_shows_nothing() {
		let page = DRect { x: 0.0, y: 0.0, w: 40.0, h: 40.0 };
		let look =
			WebViewLook { clip: Some(Rect::new(100.0, 0.0, 10.0, 10.0)), ..WebViewLook::default() };
		assert!(region(page, &look, true, 1.0).is_empty());
	}
}
