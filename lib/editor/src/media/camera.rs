//! The camera for images and slides: where the content sits in the viewport
//! and how big, and everything that moves it — zoom steps, fit, pinch, pans
//! with a rubber band past the edges, flings, and spring flights between poses.
//!
//! Coordinates: the viewport is the view's stage in CSS px, `(0, 0)` at its
//! top-left; the image is in image px. A [`Pose`] maps one onto the other:
//! `view = origin + image · k`, `k` being CSS px per image px. `unit` is the
//! `k` of **100%** (one image px per CSS point, or fewer for dense images:
//! 0.5 for a 144 dpi PNG or an `@2x` name), so the zoom people read is
//! `k / unit`.
//!
//! Bounds: on an axis where the scaled image is narrower than the view it is
//! centered; where wider, it may pan until its edge meets the view's. Every
//! gesture may leave the pose past its bounds (a pinch beyond the zoom
//! range, a pan past an edge, a fling that overshoots); the camera then
//! **settles**: a spring flight to the nearest pose within bounds, started
//! when the gesture ends (or [`SETTLE_MS`] after the last wheel event, since
//! wheel events carry no phase).
//!
//! Flights interpolate the *visible center* in image space linearly and `k`
//! logarithmically, so a zoom looks like a steady dolly rather than a
//! lurch, driven by one critically damped spring on the progress `0 → 1`
//! (interruptible: a new flight starts from wherever the last one was).
//! Nothing here allocates.

pub use stencil_kit::scroll::SETTLE_MS;
use stencil_kit::{
	motion::fling::{DECELERATION, MAX_SPEED, SpringParams, rubber_band},
	scroll::{OVER_MAX, RESIST},
};
use stencil_math::{Rect, Size, Vec2};

/// The zoom steps of ⌘+/⌘− and the zoom menu (1 = 100%).
pub const STEPS: [f32; 12] =
	[0.25, 1.0 / 3.0, 0.5, 2.0 / 3.0, 1.0, 1.5, 2.0, 3.0, 4.0, 8.0, 16.0, 32.0];
/// The largest zoom (3200%).
pub const MAX_ZOOM: f32 = 32.0;
/// The smallest zoom when the fitted image is larger (25%).
pub const MIN_ZOOM: f32 = 0.25;
/// Largest margin around a fitted image (CSS px); smaller views use 3% of
/// their shorter side, so a picture-in-picture glance stays full.
const FIT_PAD: f32 = 16.0;
/// Margin around a fitted page, in CSS px.
const PAGE_PAD: f32 = 24.0;
/// A page can magnify up to eight times its fitted size.
const PAGE_MAX_ZOOM: f32 = 8.0;
/// How far a pinch may stretch past the zoom range, as a factor, before it
/// stops following the fingers (the rubber band of zoom).
const PINCH_STRETCH: f32 = 1.35;
/// Relative tolerance when comparing zooms (a step "equals" the current
/// zoom).
const EPS: f32 = 1e-3;
/// Spring of flights (s): critically damped, about a third of a second.
const FLIGHT_RESPONSE: f64 = 0.34;
/// Spring of flights on a touch screen (s): the smooth spring (.5, 0), as
/// Photos settles.
const TOUCH_RESPONSE: f64 = 0.5;
/// A fling slower than this ends (px/s).
const FLING_STOP: f32 = 12.0;
/// Natural-log zoom per CSS px of mouse-wheel travel: about 22% a 40 px
/// notch, as the canvas zooms.
const NOTCH_ZOOM: f32 = 0.005;

/// Whether scale `from` → `to` reaches `level` from either side (arriving
/// within [`EPS`] counts; leaving it does not, so a pass ticks once).
fn crosses(from: f32, to: f32, level: f32) -> bool {
	if level <= 0.0 {
		return false;
	}
	let (a, b) = (from / level - 1.0, to / level - 1.0);
	(a < -EPS && b >= -EPS) || (a > EPS && b <= EPS)
}

/// Where the image is: its scale and its top-left corner in the viewport.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
	/// CSS px per image px.
	pub k:      f32,
	/// The image's top-left corner in viewport CSS px.
	pub origin: Vec2,
}

/// A spring flight between two poses (see the module docs).
#[derive(Clone, Copy, Debug)]
struct Flight {
	/// Where it started.
	from: Pose,
	/// Where it lands.
	to:   Pose,
	/// Progress `0 → 1`.
	x:    f64,
	/// Progress per second.
	v:    f64,
	/// Last tick (ms).
	at:   Option<f64>,
	/// It lands in Fit mode.
	fit:  bool,
}

/// A pointer drag in progress.
#[derive(Clone, Copy, Debug)]
struct Drag {
	/// The pose's origin when it started, clamped.
	origin: Vec2,
	/// The pointer when it started.
	start:  Vec2,
}

/// How the content fits the viewport and where its zoom range ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Framing {
	Image,
	Page,
}

/// The camera (see the module docs).
#[derive(Clone, Debug)]
pub struct Camera {
	/// Fit and zoom bounds for the content.
	framing: Framing,
	/// Image size (image px).
	size:    Size,
	/// `k` at 100%.
	unit:    f32,
	/// Viewport size (CSS px).
	view:    Size,
	/// The shown pose (possibly past its bounds).
	pose:    Pose,
	/// Fit mode: the pose follows the viewport's size.
	fit:     bool,
	/// A flight in progress.
	flight:  Option<Flight>,
	/// A pointer drag in progress.
	drag:    Option<Drag>,
	/// A fling in progress: velocity (CSS px/s) and its last tick (ms).
	fling:   Option<(Vec2, Option<f64>)>,
	/// When the last wheel pan or pinch step happened (ms): the camera
	/// settles [`SETTLE_MS`] later.
	wheel:   Option<f64>,
	/// A pinch is in progress: its unclamped `k`.
	pinch:   Option<f32>,
	/// Pans rubber-band past the edges (else they stop there).
	elastic: bool,
	/// Flights take the touch screen's smooth spring.
	smooth:  bool,
	/// A pinch crossed the zoom range's end since [`Camera::take_limit`].
	limit:   bool,
}

impl Camera {
	/// A camera on a `size` image whose 100% is `unit` CSS px per image px,
	/// fitting a viewport not measured yet.
	pub const fn new(size: Size, unit: f32) -> Self {
		Self {
			framing: Framing::Image,
			size,
			unit,
			view: Size::ZERO,
			pose: Pose { k: unit, origin: Vec2::ZERO },
			fit: true,
			flight: None,
			drag: None,
			fling: None,
			wheel: None,
			pinch: None,
			elastic: true,
			smooth: false,
			limit: false,
		}
	}

	/// A page camera that zooms from Fit up to eight times Fit.
	pub const fn for_page(size: Size) -> Self {
		Self { framing: Framing::Page, smooth: true, ..Self::new(size, 1.0) }
	}

	/// Sets whether flights take the touch screen's smooth spring (.5, 0)
	/// rather than the pointer's quicker one (off at first).
	pub const fn set_smooth(&mut self, on: bool) {
		self.smooth = on;
	}

	/// Whether a pinch reached the end of the zoom range (25% or Fit, 3200%)
	/// since the last call: where a phone taps a haptic.
	pub const fn take_limit(&mut self) -> bool {
		std::mem::replace(&mut self.limit, false)
	}

	/// Sets whether pans rubber-band past the image's edges (on at first).
	pub const fn set_elastic(&mut self, on: bool) {
		self.elastic = on;
	}

	/// The image changed size (a live SVG edit) or density: keeps Fit, or
	/// the zoom and the visible center.
	pub fn set_image(&mut self, size: Size, unit: f32) {
		if self.size == size && self.unit == unit {
			return;
		}
		let zoom = self.zoom();
		self.size = size;
		self.unit = unit;
		self.stop();
		if self.fit {
			self.pose = self.fit_pose();
		} else {
			self.pose.k = zoom * unit;
			self.pose.origin = self.clamp_origin(self.pose.k, self.pose.origin);
		}
	}

	/// The viewport's size changed: Fit refits; otherwise the image point at
	/// the viewport's center stays there.
	pub fn set_view(&mut self, view: Size) {
		if self.view == view {
			return;
		}
		let old = self.view;
		self.view = view;
		if self.fit || old.w <= 0.0 || old.h <= 0.0 {
			self.stop();
			self.fit = true;
			self.pose = self.fit_pose();
			return;
		}
		let shift = Vec2::from((view - old) / 2.0);
		let origin = self.pose.origin + shift;
		if self.framing == Framing::Page {
			// A resize changes both ends of a page's zoom range.
			self.pose.origin = origin;
			let pose = self.pose_at(self.pose.k, self.center());
			self.jump(pose, pose.k == self.fit_k());
			return;
		}
		self.pose.origin = self.clamp_origin(self.pose.k, origin);
		if let Some(flight) = &mut self.flight {
			flight.to.origin += shift;
			flight.from.origin += shift;
		}
	}

	/// The shown pose.
	pub const fn pose(&self) -> Pose {
		self.pose
	}

	/// The image size (image px).
	pub const fn size(&self) -> Size {
		self.size
	}

	/// The viewport size (CSS px).
	pub const fn view(&self) -> Size {
		self.view
	}

	/// `k` at 100%.
	pub const fn unit(&self) -> f32 {
		self.unit
	}

	/// The zoom people read (1 = 100%).
	pub fn zoom(&self) -> f32 {
		self.pose.k / self.unit
	}

	/// The zoom the camera is headed for (a flight's landing), for steps
	/// pressed in quick succession.
	pub fn target_zoom(&self) -> f32 {
		self.flight.map_or(self.pose.k, |f| f.to.k) / self.unit
	}

	/// Whether the camera follows the viewport (Fit).
	pub const fn is_fit(&self) -> bool {
		self.fit
	}

	/// Whether the image is larger than the viewport on some axis (it can be
	/// panned).
	pub fn pannable(&self) -> bool {
		let k = self.pose.k;
		self.size.w * k > self.view.w + 0.5 || self.size.h * k > self.view.h + 0.5
	}

	/// Whether anything is moving (frames are needed).
	pub const fn moving(&self) -> bool {
		self.flight.is_some() || self.fling.is_some() || self.wheel.is_some()
	}

	/// `k` of Fit: contain within the padded viewport, without enlarging images.
	pub fn fit_k(&self) -> f32 {
		if self.size.w <= 0.0 || self.size.h <= 0.0 || self.view.w <= 0.0 || self.view.h <= 0.0 {
			return self.unit;
		}
		let short = self.view.w.min(self.view.h);
		let pad = 2.0
			* match self.framing {
				Framing::Image => (short * 0.03).clamp(0.0, FIT_PAD),
				Framing::Page => PAGE_PAD.min(short * 0.25),
			};
		let w = (self.view.w - pad).max(1.0);
		let h = (self.view.h - pad).max(1.0);
		let k = (w / self.size.w).min(h / self.size.h);
		match self.framing {
			Framing::Image => k.min(self.unit),
			Framing::Page => k,
		}
	}

	/// The smallest `k` a zoom may rest at.
	pub fn min_k(&self) -> f32 {
		let fit = self.fit_k();
		match self.framing {
			Framing::Image => fit.min(MIN_ZOOM * self.unit),
			Framing::Page => fit,
		}
	}

	/// The largest `k` a zoom may rest at.
	pub fn max_k(&self) -> f32 {
		match self.framing {
			Framing::Image => MAX_ZOOM * self.unit,
			Framing::Page => PAGE_MAX_ZOOM * self.fit_k(),
		}
	}

	/// The allowed origins on `axis` at scale `k`: one centered value when
	/// the image is narrower than the view, else the range where it covers
	/// the view.
	fn bounds(&self, axis: usize, k: f32) -> (f32, f32) {
		let size = Vec2::from(self.size);
		let view = Vec2::from(self.view);
		let (w, v) = (size[axis] * k, view[axis]);
		if w <= v {
			let c = (v - w) / 2.0;
			(c, c)
		} else {
			(v - w, 0.0)
		}
	}

	/// `origin` moved into bounds at scale `k`.
	fn clamp_origin(&self, k: f32, origin: Vec2) -> Vec2 {
		Vec2::from([0, 1].map(|axis| {
			let (lo, hi) = self.bounds(axis, k);
			origin[axis].clamp(lo, hi)
		}))
	}

	/// Fit's pose: centered at [`Self::fit_k`].
	pub fn fit_pose(&self) -> Pose {
		let k = self.fit_k();
		Pose { k, origin: self.clamp_origin(k, Vec2::ZERO) }
	}

	/// The pose at scale `k` keeping the image point under viewport point
	/// `anchor` where it is, then clamped (`k` too).
	pub fn pose_at(&self, k: f32, anchor: Vec2) -> Pose {
		let k = k.clamp(self.min_k(), self.max_k());
		let r = k / self.pose.k;
		let origin = Vec2::from([0, 1].map(|i| anchor[i] - (anchor[i] - self.pose.origin[i]) * r));
		Pose { k, origin: self.clamp_origin(k, origin) }
	}

	/// Stops every motion where it is.
	pub const fn stop(&mut self) {
		self.flight = None;
		self.fling = None;
		self.wheel = None;
		self.drag = None;
		self.pinch = None;
	}

	/// Jumps to `pose`.
	pub const fn jump(&mut self, pose: Pose, fit: bool) {
		self.stop();
		self.pose = pose;
		self.fit = fit;
	}

	/// Flies to `pose` (or jumps, when `instant`).
	pub fn fly(&mut self, pose: Pose, fit: bool, instant: bool) {
		if instant || self.view.w <= 0.0 {
			self.jump(pose, fit);
			return;
		}
		let v = self
			.flight
			.map_or_default(|f| if f.x < 1.0 { f.v.max(0.0) } else { 0.0 });
		self.stop();
		self.fit = false;
		self.flight = Some(Flight { from: self.pose, to: pose, x: 0.0, v: v * 0.5, at: None, fit });
	}

	/// Zooms to `zoom` (1 = 100%) keeping the image point under `anchor`
	/// (clamped).
	pub fn zoom_to(&mut self, zoom: f32, anchor: Vec2, instant: bool) {
		let pose = self.pose_at(zoom * self.unit, anchor);
		let fit = (pose.k - self.fit_k()).abs() <= EPS * pose.k && !self.pannable_at(pose.k);
		self.fly(pose, fit, instant);
	}

	/// Whether the image overflows the view at scale `k`.
	fn pannable_at(&self, k: f32) -> bool {
		self.size.w * k > self.view.w + 0.5 || self.size.h * k > self.view.h + 0.5
	}

	/// Fits the image (⌘0, `0`).
	pub fn fit(&mut self, instant: bool) {
		let pose = self.fit_pose();
		self.fly(pose, true, instant);
	}

	/// The next zoom step above (`up`) or below the zoom the camera is
	/// headed for; Fit counts as a step between its neighbors. `None` at
	/// the end of the range.
	pub fn step(&self, up: bool) -> Option<f32> {
		let zoom = self.target_zoom();
		let fit = self.fit_k() / self.unit;
		let min = self.min_k() / self.unit;
		let candidates = STEPS
			.iter()
			.copied()
			.chain(std::iter::once(fit))
			.filter(|&s| s >= min - EPS && s <= MAX_ZOOM);
		if up {
			candidates
				.filter(|&s| s > zoom * (1.0 + EPS))
				.fold(None, |best: Option<f32>, s| Some(best.map_or(s, |b| b.min(s))))
		} else {
			candidates
				.filter(|&s| s < zoom * (1.0 - EPS))
				.fold(None, |best: Option<f32>, s| Some(best.map_or(s, |b| b.max(s))))
		}
	}

	/// A mouse wheel's vertical travel `dy` (CSS px, web convention:
	/// positive turns toward the user and zooms out) zooms about `anchor`,
	/// compounding from the zoom in flight so a quick spin adds up. Fit is a
	/// detent: travel that would carry the zoom across it stops there.
	pub fn wheel_zoom(&mut self, dy: f32, anchor: Vec2) {
		let from = self.target_zoom();
		let fit = self.fit_k() / self.unit;
		let mut to = from * (-dy * NOTCH_ZOOM).exp();
		let (was, next) = (from / fit - 1.0, to / fit - 1.0);
		if was.abs() > EPS && was * next < 0.0 {
			to = fit;
		}
		// At the end of the range a still camera stays still.
		let k = (to * self.unit).clamp(self.min_k(), self.max_k());
		if self.flight.is_none() && (k / self.pose.k - 1.0).abs() <= EPS {
			return;
		}
		self.zoom_to(to, anchor, false);
	}

	/// The toggle of smart magnify, double-click and `f`: from Fit (or any
	/// zoom below 100%) to 100% at `anchor`; from 100% or above back to Fit.
	/// An image already at 100% when fitted toggles with 200%.
	pub fn toggle(&mut self, anchor: Vec2) {
		let close = if self.fit_k() >= self.unit * (1.0 - EPS) {
			2.0
		} else {
			1.0
		};
		if self.target_zoom() < close * (1.0 - EPS) {
			self.zoom_to(close, anchor, false);
		} else {
			self.fit(false);
		}
	}

	/// A pinch step: scales by `factor` about `anchor`, following the
	/// fingers exactly within the zoom range and with resistance past it,
	/// without clamping the origin (the fingers may drag the image off
	/// center; it settles when the pinch ends).
	pub fn pinch(&mut self, factor: f32, anchor: Vec2) {
		if !factor.is_finite() || factor <= 0.0 {
			return;
		}
		self.flight = None;
		self.fling = None;
		self.fit = false;
		let before = self.pinch.unwrap_or(self.pose.k);
		let raw = before * factor;
		self.pinch = Some(raw);
		let (lo, hi) = (self.min_k(), self.max_k());
		let inside = |k: f32| (lo..=hi).contains(&k);
		self.limit |= inside(before) && !inside(raw);
		let k = if raw > hi {
			hi * (raw / hi).powf(0.3).min(PINCH_STRETCH)
		} else if raw < lo {
			lo / (lo / raw).powf(0.3).min(PINCH_STRETCH)
		} else {
			raw
		};
		let r = k / self.pose.k;
		self.pose.origin =
			Vec2::from([0, 1].map(|i| anchor[i] - (anchor[i] - self.pose.origin[i]) * r));
		self.pose.k = k;
	}

	/// Whether the zoom went from scale `k` across Fit or 100% to the pose
	/// shown now (a touch screen's detents: a pinch ticks as it passes
	/// them).
	pub fn crossed_detent(&self, k: f32) -> bool {
		[self.fit_k(), self.unit]
			.into_iter()
			.any(|level| crosses(k, self.pose.k, level))
	}

	/// Whether a phased pinch is still active.
	pub const fn pinching(&self) -> bool {
		self.pinch.is_some()
	}

	/// The pinch ended: settles into bounds about `anchor`.
	pub fn pinch_end(&mut self, anchor: Vec2, instant: bool) {
		self.pinch = None;
		self.settle_about(anchor, instant);
	}

	/// Flies to the pose within bounds nearest the shown one (zoom clamped
	/// about `anchor`).
	fn settle_about(&mut self, anchor: Vec2, instant: bool) {
		let pose = self.pose_at(self.pose.k, anchor);
		let fit = (pose.k - self.fit_k()).abs() <= EPS * pose.k && !self.pannable_at(pose.k);
		if pose == self.pose {
			self.fit = fit;
			return;
		}
		self.fly(pose, fit, instant);
	}

	/// A wheel or two-finger scroll pan by `delta` (CSS px, web convention:
	/// positive scrolls toward the end, so the image moves up/left) at time
	/// `now` (ms). Past an edge the image follows [`RESIST`] of the fingers,
	/// at most [`OVER_MAX`] px; it settles [`SETTLE_MS`] after the last one.
	pub fn wheel(&mut self, delta: Vec2, now: f64) {
		self.flight = None;
		self.fling = None;
		for axis in 0..2 {
			let d = -delta[axis];
			if d == 0.0 {
				continue;
			}
			let (lo, hi) = self.bounds(axis, self.pose.k);
			let cur = self.pose.origin[axis];
			let over = cur - cur.clamp(lo, hi);
			let next = if !self.elastic {
				(cur + d).clamp(lo, hi)
			} else if over == 0.0 {
				let moved = cur + d;
				let inside = moved.clamp(lo, hi);
				inside + (moved - inside) * RESIST
			} else {
				let stretched = over + d * RESIST;
				if stretched.signum() == over.signum() {
					cur.clamp(lo, hi) + stretched
				} else {
					// Back inside: the rest of the travel moves freely.
					(cur.clamp(lo, hi) + stretched / RESIST).clamp(lo, hi)
				}
			};
			let edge = next.clamp(lo, hi);
			self.pose.origin[axis] = edge + (next - edge).clamp(-OVER_MAX, OVER_MAX);
		}
		if self.pannable() {
			self.fit = false;
		}
		self.wheel = Some(now);
	}

	/// A pointer drag starts at viewport point `at`.
	pub fn drag_start(&mut self, at: Vec2) {
		self.flight = None;
		self.fling = None;
		self.wheel = None;
		let origin = self.clamp_origin(self.pose.k, self.pose.origin);
		self.drag = Some(Drag { origin, start: at });
	}

	/// Whether a pointer drag is in progress.
	pub const fn dragging(&self) -> bool {
		self.drag.is_some()
	}

	/// The dragging pointer is at `at`: the image follows it, rubber-banding
	/// past the edges (`UIScrollView`'s curve).
	pub fn drag_to(&mut self, at: Vec2) {
		let Some(drag) = self.drag else {
			return;
		};
		let view = Vec2::from(self.view);
		for axis in 0..2 {
			let raw = drag.origin[axis] + at[axis] - drag.start[axis];
			let (lo, hi) = self.bounds(axis, self.pose.k);
			let inside = raw.clamp(lo, hi);
			let band = if self.elastic {
				rubber_band(f64::from(raw - inside), f64::from(view[axis])) as f32
			} else {
				0.0
			};
			self.pose.origin[axis] = inside + band;
		}
		if self.pannable() {
			self.fit = false;
		}
	}

	/// The drag ended with the pointer moving at `velocity` (CSS px/s):
	/// flings on, or settles when past an edge.
	pub fn drag_end(&mut self, velocity: Vec2) {
		if self.drag.take().is_none() {
			return;
		}
		let inside = self.clamp_origin(self.pose.k, self.pose.origin);
		let max = MAX_SPEED as f32;
		let v = velocity.clamp(Vec2::splat(-max), Vec2::splat(max));
		if inside != self.pose.origin || v.length() < FLING_STOP * 4.0 {
			self.settle_about(self.center(), false);
			return;
		}
		// Axes where the image cannot move do not fling.
		let v = Vec2::from([0, 1].map(|axis| {
			let (lo, hi) = self.bounds(axis, self.pose.k);
			if lo == hi { 0.0 } else { v[axis] }
		}));
		self.fling = Some((v, None));
	}

	/// Pans by `delta` CSS px at once, within bounds (arrow keys).
	pub fn nudge(&mut self, delta: Vec2) {
		let base = self.flight.map_or(self.pose, |f| f.to);
		let origin = self.clamp_origin(base.k, base.origin + delta);
		if origin == base.origin {
			return;
		}
		self.fly(Pose { k: base.k, origin }, false, false);
	}

	/// The viewport's center.
	pub fn center(&self) -> Vec2 {
		Vec2::from(self.view / 2.0)
	}

	/// Advances flights, flings and the wheel settle to `now` (ms); true
	/// while anything still moves.
	pub fn tick(&mut self, now: f64) -> bool {
		if let Some(at) = self.wheel
			&& self.pinch.is_none()
			&& now - at >= SETTLE_MS
		{
			self.wheel = None;
			self.settle_about(self.center(), false);
		}
		if let Some((mut v, at)) = self.fling {
			let dt = at.map_or_default(|at| (now - at).max(0.0));
			let decay = DECELERATION.powf(dt) as f32;
			let mut stopped = true;
			for axis in 0..2 {
				v[axis] *= decay;
				let (lo, hi) = self.bounds(axis, self.pose.k);
				let next = self.pose.origin[axis] + v[axis] * (dt / 1000.0) as f32;
				if next < lo || next > hi {
					// Past an edge the image bounces: the overshoot damps
					// hard and the spring takes over.
					let edge = next.clamp(lo, hi);
					let bounce = if self.elastic {
						(next - edge).clamp(-OVER_MAX, OVER_MAX) * 0.5
					} else {
						0.0
					};
					self.pose.origin[axis] = edge + bounce;
					v[axis] = 0.0;
				} else {
					self.pose.origin[axis] = next;
				}
				stopped &= v[axis].abs() < FLING_STOP;
			}
			if stopped {
				self.fling = None;
				self.settle_about(self.center(), false);
			} else {
				self.fling = Some((v, Some(now)));
			}
		}
		if let Some(mut flight) = self.flight {
			let dt = flight
				.at
				.map_or_default(|at| ((now - at) / 1000.0).clamp(0.0, 0.05));
			let response = if self.smooth {
				TOUCH_RESPONSE
			} else {
				FLIGHT_RESPONSE
			};
			let spring = SpringParams::from_response(response, 1.0);
			let (x, v) = spring.eval(flight.x - 1.0, flight.v, dt);
			flight.x = x + 1.0;
			flight.v = v;
			flight.at = Some(now);
			if (1.0 - flight.x).abs() < 1e-3 && flight.v.abs() < 1e-2 {
				self.pose = flight.to;
				self.fit = flight.fit;
				self.flight = None;
			} else {
				self.pose = interpolate(flight.from, flight.to, self.view, flight.x as f32);
				self.flight = Some(flight);
			}
		}
		self.moving()
	}

	/// The image point (image px, fractional) under viewport point `at`.
	pub fn to_image(&self, at: Vec2) -> Vec2 {
		Vec2::from([0, 1].map(|i| (at[i] - self.pose.origin[i]) / self.pose.k))
	}

	/// The image pixel under viewport point `at`, when it is over the image.
	pub fn pixel_at(&self, at: Vec2) -> Option<(u32, u32)> {
		let image = self.to_image(at);
		(image.x >= 0.0 && image.y >= 0.0 && image.x < self.size.w && image.y < self.size.h)
			.then_some((image.x as u32, image.y as u32))
	}

	/// The image's rectangle in the viewport.
	pub fn rect(&self) -> Rect {
		let Pose { k, origin } = self.pose;
		Rect::from_origin_size(origin, self.size * k)
	}

	/// The part of the image the viewport shows, in image px (empty when
	/// none).
	pub fn visible(&self) -> Rect {
		let lo = self.to_image(Vec2::ZERO);
		let hi = self.to_image(self.view.into());
		Rect::from_corners(lo.max(Vec2::ZERO), hi.min(Vec2::from(self.size)))
	}
}

/// The pose `t` of the way from `a` to `b`: the visible center (image
/// space) linearly, the scale logarithmically.
fn interpolate(a: Pose, b: Pose, view: Size, t: f32) -> Pose {
	let view = Vec2::from(view);
	let center = |p: Pose| [0, 1].map(|i| (view[i] / 2.0 - p.origin[i]) / p.k);
	let (ca, cb) = (center(a), center(b));
	let k = (a.k.ln() + (b.k.ln() - a.k.ln()) * t).exp();
	let c = [0, 1].map(|i| ca[i] + (cb[i] - ca[i]) * t);
	Pose { k, origin: Vec2::from([0, 1].map(|i| view[i] / 2.0 - c[i] * k)) }
}

/// The mip level to draw at device px per image px `scale`: the smallest
/// level still at least as sharp as the screen (level `n` is `2ⁿ` times
/// smaller), capped at `levels − 1`.
pub fn level(scale: f32, levels: usize) -> usize {
	if scale >= 1.0 || levels <= 1 || scale <= 0.0 {
		return 0;
	}
	let n = ((1.0 / scale).log2() + 1e-4).floor() as usize;
	n.min(levels - 1)
}

/// The grid cells of `cell`-px tiles over a `size` image that rectangle
/// `rect` (`[x0, y0, x1, y1]`, same units) touches: column and row ranges.
pub fn tiles_over(
	size: [u32; 2],
	cell: u32,
	rect: Rect,
) -> (std::ops::Range<u32>, std::ops::Range<u32>) {
	let cols = size[0].div_ceil(cell);
	let rows = size[1].div_ceil(cell);
	if rect.w <= 0.0 || rect.h <= 0.0 {
		return (0..0, 0..0);
	}
	let span = |lo: f32, hi: f32, n: u32| {
		let a = (lo.max(0.0) / cell as f32).floor() as u32;
		let b = ((hi / cell as f32).ceil().max(0.0) as u32).min(n);
		a.min(b)..b
	};
	(span(rect.x, rect.right(), cols), span(rect.y, rect.bottom(), rows))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn cam(size: Size, unit: f32, view: Size) -> Camera {
		let mut c = Camera::new(size, unit);
		c.set_view(view);
		c
	}

	/// Lands the flight under way at once.
	fn land(c: &mut Camera) {
		if let Some(f) = c.flight {
			c.jump(f.to, f.fit);
		}
	}

	fn close(a: f32, b: f32) -> bool {
		(a - b).abs() < 1e-3 * a.abs().max(1.0)
	}

	#[test]
	fn fit_contains_and_never_upscales() {
		let c = cam(Size::new(4000.0, 2000.0), 1.0, Size::new(1000.0, 800.0));
		let r = c.rect();
		assert!(r.w <= 1000.0 && r.h <= 800.0 && close(r.w / r.h, 2.0));
		assert!(close(r.x + r.w / 2.0, 500.0) && close(r.y + r.h / 2.0, 400.0));
		// A small image stays at 100%, centered.
		let c = cam(Size::new(100.0, 50.0), 1.0, Size::new(1000.0, 800.0));
		assert_eq!(c.zoom(), 1.0);
		assert_eq!(c.rect(), Rect::new(450.0, 375.0, 100.0, 50.0));
		// A dense one at its own 100%: half its pixels in CSS px.
		let c = cam(Size::new(400.0, 200.0), 0.5, Size::new(1000.0, 800.0));
		assert_eq!(c.rect().w, 200.0);
		assert_eq!(c.zoom(), 1.0);
	}

	#[test]
	fn anchor_stays_under_the_pointer_across_zooms() {
		let mut c = cam(Size::new(4000.0, 3000.0), 1.0, Size::new(800.0, 600.0));
		c.zoom_to(1.0, Vec2::new(400.0, 300.0), true);
		let anchor = Vec2::new(210.0, 170.0);
		let before = c.to_image(anchor);
		for &z in &STEPS[4..] {
			c.zoom_to(z, anchor, true);
			let after = c.to_image(anchor);
			assert!(
				close(before.x, after.x) && close(before.y, after.y),
				"{z}: {before:?} → {after:?}"
			);
		}
		// Pinch steps too.
		c.zoom_to(1.0, anchor, true);
		let before = c.to_image(anchor);
		for _ in 0..10 {
			c.pinch(1.07, anchor);
		}
		let after = c.to_image(anchor);
		assert!(close(before.x, after.x) && close(before.y, after.y));
	}

	#[test]
	fn steps_walk_the_table_and_include_fit() {
		let mut c = cam(Size::new(4000.0, 3000.0), 1.0, Size::new(800.0, 600.0));
		let fit = c.fit_k();
		assert!(fit < 0.25);
		// From Fit, down is the end of the range; up is 25%.
		assert_eq!(c.step(false), None);
		assert_eq!(c.step(true), Some(0.25));
		c.zoom_to(1.0, c.center(), true);
		assert_eq!(c.step(true), Some(1.5));
		assert_eq!(c.step(false), Some(2.0 / 3.0));
		c.zoom_to(32.0, c.center(), true);
		assert_eq!(c.step(true), None);
		// Steps pressed during a flight count from its landing.
		c.zoom_to(1.0, c.center(), true);
		c.zoom_to(1.5, c.center(), false);
		assert_eq!(c.step(true), Some(2.0));
	}

	#[test]
	fn wheel_zoom_keeps_the_pointer_and_stops_at_fit() {
		// Fit is about 47%, room above and below it.
		let mut c = cam(Size::new(1600.0, 1200.0), 1.0, Size::new(800.0, 600.0));
		let fit = c.fit_k();
		assert!(fit > MIN_ZOOM * 1.5);
		let anchor = Vec2::new(210.0, 170.0);
		let before = c.to_image(anchor);
		// Two notches toward the screen: 22% each, about the pointer.
		c.wheel_zoom(-40.0, anchor);
		land(&mut c);
		c.wheel_zoom(-40.0, anchor);
		land(&mut c);
		assert!(close(c.pose().k, fit * 0.4f32.exp()));
		let after = c.to_image(anchor);
		assert!(close(before.x, after.x) && close(before.y, after.y));
		// Back past Fit stops on it; the next notch goes on below it.
		c.wheel_zoom(200.0, anchor);
		land(&mut c);
		assert!(c.is_fit() && close(c.pose().k, fit));
		c.wheel_zoom(40.0, anchor);
		land(&mut c);
		assert!(c.pose().k < fit);
		// During a flight notches count from its landing.
		c.fit(true);
		c.wheel_zoom(-40.0, anchor);
		c.wheel_zoom(-40.0, anchor);
		assert!(close(c.target_zoom(), fit * 0.4f32.exp()));
		// Past the top of the range the camera starts no flight.
		c.zoom_to(MAX_ZOOM, anchor, true);
		c.wheel_zoom(-40.0, anchor);
		assert!(!c.moving());
	}

	#[test]
	fn zoom_is_clamped_and_pinch_rubber_bands_back() {
		let mut c = cam(Size::new(1000.0, 1000.0), 1.0, Size::new(500.0, 500.0));
		c.zoom_to(100.0, Vec2::ZERO, true);
		assert_eq!(c.zoom(), MAX_ZOOM);
		for _ in 0..40 {
			c.pinch(1.2, Vec2::new(250.0, 250.0));
		}
		assert!(c.zoom() > MAX_ZOOM && c.zoom() <= MAX_ZOOM * PINCH_STRETCH + EPS);
		c.pinch_end(Vec2::new(250.0, 250.0), false);
		let mut now = 0.0;
		while c.tick(now) {
			now += 8.0;
			assert!(now < 3000.0, "the settle never lands");
		}
		assert!(close(c.zoom(), MAX_ZOOM));
		// Below Fit, too.
		for _ in 0..80 {
			c.pinch(0.8, Vec2::new(100.0, 100.0));
		}
		assert!(c.pose().k < c.min_k());
		c.pinch_end(Vec2::new(100.0, 100.0), true);
		assert!(close(c.pose().k, c.min_k()));
		assert_eq!(c.rect().x, c.bounds(0, c.pose().k).0);
	}

	#[test]
	fn wheel_rubber_band_settles_to_the_edge() {
		let mut c = cam(Size::new(2000.0, 2000.0), 1.0, Size::new(500.0, 500.0));
		c.zoom_to(1.0, Vec2::ZERO, true);
		assert_eq!(c.pose().origin, Vec2::ZERO);
		// Scrolling up past the top edge stretches, with resistance, capped.
		c.wheel(Vec2::new(0.0, -100.0), 0.0);
		let over = c.pose().origin.y;
		assert!(over > 0.0 && over < 100.0 * RESIST + 0.01);
		for i in 1..50 {
			c.wheel(Vec2::new(0.0, -100.0), f64::from(i));
		}
		assert!(c.pose().origin.y <= OVER_MAX + 1e-3);
		// Nothing settles while events keep coming, then it springs back.
		assert!(c.tick(60.0));
		assert!(c.pose().origin.y > 0.0);
		let mut now = 60.0;
		while c.tick(now) {
			now += 8.0;
		}
		assert!(now >= 49.0 + SETTLE_MS);
		assert!(c.pose().origin.y.abs() < 1e-3);
	}

	#[test]
	fn drag_past_the_edge_springs_back_and_flings_stay_in_bounds() {
		let mut c = cam(Size::new(2000.0, 1000.0), 1.0, Size::new(500.0, 500.0));
		c.zoom_to(1.0, Vec2::ZERO, true);
		c.drag_start(Vec2::new(100.0, 100.0));
		c.drag_to(Vec2::new(400.0, 100.0));
		let x = c.pose().origin.x;
		assert!(x > 0.0 && x < 300.0, "past the left edge the image lags: {x}");
		c.drag_end(Vec2::ZERO);
		let mut now = 0.0;
		while c.tick(now) {
			now += 8.0;
		}
		assert!(c.pose().origin.x.abs() < 1e-3);
		// A fast throw coasts, stops at the far edge and lands inside.
		c.drag_start(Vec2::new(100.0, 100.0));
		c.drag_to(Vec2::new(90.0, 100.0));
		c.drag_end(Vec2::new(-6000.0, 0.0));
		let mut now = 0.0;
		while c.tick(now) {
			now += 8.0;
			assert!(now < 10_000.0);
		}
		assert!(close(c.pose().origin.x, 500.0 - 2000.0));
	}

	#[test]
	fn toggle_goes_between_fit_and_100_percent_at_the_point() {
		let mut c = cam(Size::new(4000.0, 3000.0), 1.0, Size::new(800.0, 600.0));
		let at = Vec2::new(400.0, 300.0);
		let target = c.to_image(at);
		c.toggle(at);
		land(&mut c);
		assert_eq!(c.zoom(), 1.0);
		let after = c.to_image(at);
		assert!(close(target.x, after.x) && close(target.y, after.y));
		c.toggle(at);
		land(&mut c);
		assert!(c.is_fit() && c.zoom() < 1.0);
		// Already at 100% when fitted: toggles with 200%.
		let mut c = cam(Size::new(100.0, 100.0), 1.0, Size::new(800.0, 600.0));
		c.toggle(c.center());
		land(&mut c);
		assert_eq!(c.zoom(), 2.0);
		c.toggle(c.center());
		land(&mut c);
		assert_eq!(c.zoom(), 1.0);
		assert!(c.is_fit());
	}

	#[test]
	fn a_pinch_crosses_fit_and_100_percent_once_each() {
		let mut c = cam(Size::new(4000.0, 3000.0), 1.0, Size::new(800.0, 600.0));
		let fit = c.fit_k();
		let mut ticks = 0;
		// Fit → past 100% in small steps, then back below Fit.
		for factor in std::iter::repeat_n(1.05, 40).chain(std::iter::repeat_n(0.95, 80)) {
			let k = c.pose().k;
			c.pinch(factor, c.center());
			ticks += usize::from(c.crossed_detent(k));
		}
		assert!(c.pose().k < fit);
		// Out: 100%; back: 100%, then Fit.
		assert_eq!(ticks, 3);
		assert!(crosses(0.5, 1.0, 1.0) && crosses(2.0, 1.0, 1.0));
		assert!(!crosses(1.0, 1.2, 1.0) && !crosses(0.5, 0.8, 1.0));
	}

	#[test]
	fn a_smooth_flight_takes_longer_and_lands_the_same() {
		let landing = |smooth: bool| {
			let mut c = cam(Size::new(4000.0, 3000.0), 1.0, Size::new(800.0, 600.0));
			c.set_smooth(smooth);
			c.zoom_to(1.0, c.center(), false);
			let mut t = 0.0;
			while c.tick(t) {
				t += 16.0;
			}
			(t, c.zoom())
		};
		let (quick, z1) = landing(false);
		let (smooth, z2) = landing(true);
		assert!(smooth > quick);
		assert_eq!((z1, z2), (1.0, 1.0));
	}

	#[test]
	fn flights_land_exactly_and_resize_refits() {
		let mut c = cam(Size::new(4000.0, 3000.0), 1.0, Size::new(800.0, 600.0));
		c.zoom_to(4.0, Vec2::new(100.0, 100.0), false);
		let target = c.flight.unwrap().to;
		let mut now = 0.0;
		while c.tick(now) {
			now += 1000.0 / 120.0;
			assert!(now < 2000.0);
		}
		assert_eq!(c.pose(), target);
		c.fit(true);
		c.set_view(Size::new(400.0, 300.0));
		// 3% of the shorter side as margin: 282 px of height to fill.
		assert!(c.is_fit() && close(c.rect().h, 300.0 - 2.0 * 9.0));
	}

	#[test]
	fn pixel_readout_maps_the_pointer_to_image_pixels() {
		let mut c = cam(Size::new(64.0, 32.0), 1.0, Size::new(640.0, 320.0));
		c.zoom_to(8.0, Vec2::ZERO, true);
		c.jump(Pose { k: 8.0, origin: Vec2::new(10.0, 20.0) }, false);
		assert_eq!(c.pixel_at(Vec2::new(10.0, 20.0)), Some((0, 0)));
		assert_eq!(c.pixel_at(Vec2::new(17.9, 27.9)), Some((0, 0)));
		assert_eq!(c.pixel_at(Vec2::new(18.0, 28.0)), Some((1, 1)));
		assert_eq!(c.pixel_at(Vec2::new(10.0 + 63.0 * 8.0 + 7.9, 20.0)), Some((63, 0)));
		assert_eq!(c.pixel_at(Vec2::new(10.0 + 64.0 * 8.0, 20.0)), None);
		assert_eq!(c.pixel_at(Vec2::new(9.9, 20.0)), None);
	}

	#[test]
	fn mip_level_is_the_smallest_as_sharp_as_the_screen() {
		assert_eq!(level(2.0, 5), 0);
		assert_eq!(level(1.0, 5), 0);
		assert_eq!(level(0.99, 5), 0);
		assert_eq!(level(0.5, 5), 1);
		assert_eq!(level(0.3, 5), 1);
		assert_eq!(level(0.25, 5), 2);
		assert_eq!(level(0.01, 5), 4);
		assert_eq!(level(0.1, 1), 0);
	}

	#[test]
	fn tiles_cover_exactly_the_visible_rect() {
		assert_eq!(tiles_over([3000, 2000], 1024, Rect::new(0.0, 0.0, 3000.0, 2000.0)), (0..3, 0..2));
		assert_eq!(
			tiles_over(
				[3000, 2000],
				1024,
				Rect::from_corners(Vec2::new(1023.0, 10.0), Vec2::new(1025.0, 20.0))
			),
			(0..2, 0..1)
		);
		assert_eq!(
			tiles_over([3000, 2000], 1024, Rect::new(1024.0, 1024.0, 1024.0, 976.0)),
			(1..2, 1..2)
		);
		assert_eq!(
			tiles_over(
				[3000, 2000],
				1024,
				Rect::from_corners(Vec2::new(2900.0, 1990.0), Vec2::new(5000.0, 5000.0))
			),
			(2..3, 1..2)
		);
		assert_eq!(tiles_over([3000, 2000], 1024, Rect::new(10.0, 10.0, 0.0, 10.0)), (0..0, 0..0));
	}
}
