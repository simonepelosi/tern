//! Pages on Wayland: their frames on subsurfaces of the window, cut to the
//! web view's look.
//!
//! Wayland surfaces are rectangles, so the visible part of a page (its
//! rectangle within the clip, less its rounded corners and holes, in whole
//! points) is split into rectangles ([`region`]); each shows its crop of the
//! one frame buffer through `wp_viewport`, at the window's scale. The first
//! is the view's container subsurface, the others its children, so a frame
//! lands on all of them in one commit of the container. Corners and holes
//! are cut in whole points (aliased, like the Windows host's regions);
//! opacity goes through `wp_alpha_modifier_v1` where the compositor has it.
//!
//! Frames are GPU buffers shown as they are (`zwp_linux_dmabuf_v1`), or
//! pixels copied into shared memory; a GPU buffer the compositor refuses is
//! read back into shared memory instead. Geometry changes go out with the
//! window's next commit (the frame the app presents with them): the
//! container is synchronized with the window until the page's next frame,
//! and its surfaces are committed once for that commit, however often the
//! page moved meanwhile ([`Presenter::flush`]). `KWin` (through 6.8.4 at
//! least, KDE bug 529709) never applies the window's next update once a
//! synchronized subsurface with subsurfaces of its own commits twice before
//! its parent does: the whole window stops presenting, frame callbacks and
//! buffer releases included.

use std::{
	collections::HashMap,
	fs::File,
	os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd},
	rc::Rc,
	sync::OnceLock,
};

use wayland_client::protocol::{
	wl_buffer::WlBuffer, wl_region::WlRegion, wl_shm, wl_subsurface::WlSubsurface,
	wl_surface::WlSurface,
};
use wayland_protocols::wp::{
	alpha_modifier::v1::client::wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1,
	viewporter::client::wp_viewport::WpViewport,
};

use super::{Effects, region, slot_failed, still};
use crate::{
	DRect, DVec2, WebViewId, WebViewLook, WebViewSnapshot,
	linux::{
		now,
		wayland::Conn,
		web::{
			egl,
			engine::{Dmabuf, Format, Frame, Shm},
		},
	},
};

/// Most surfaces a page is split into; a look needing more shows with
/// square corners and holes.
const MAX_STRIPS: usize = 48;
/// Shared-memory buffers a page cycles through.
const SHM_SLOTS: usize = 3;
/// How long a frame callback may stay outstanding before the page draws on
/// (a surface the compositor does not repaint gets none).
const CALLBACK_TIMEOUT: f64 = 0.5;
/// How often a hidden page that still runs may draw (seconds).
const HIDDEN_PACE: f64 = 1.0 / 60.0;

/// The user data of a web view's surfaces: the window and view they show,
/// and which strip.
#[derive(Clone, Copy, Debug)]
pub struct WebSurface {
	/// The window.
	pub window: u64,
	/// The web view.
	pub view:   WebViewId,
	/// The strip (0: the container).
	pub strip:  usize,
}

/// What a frame buffer is (the user data of its `wl_buffer`, set once the
/// compositor created it).
#[derive(Clone, Copy, Debug)]
pub struct WebBuffer {
	/// The window.
	pub window: u64,
	/// The web view.
	pub view:   WebViewId,
	/// Which buffer.
	pub slot:   Slot,
}

/// The user data of a frame's `wl_buffer` (or of the request creating it).
pub type BufferData = OnceLock<WebBuffer>;

/// A buffer of a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
	/// Shared-memory slot `0..SHM_SLOTS` of generation `.1`.
	Shm(usize, u64),
	/// The engine's GPU buffer with this key.
	Dmabuf(usize),
}

/// The user data of a page's frame callback.
#[derive(Clone, Copy, Debug)]
pub struct WebFrame {
	/// The window.
	pub window: u64,
	/// The web view.
	pub view:   WebViewId,
}

/// One rectangle of a page's visible part: a surface showing its crop.
struct Strip {
	/// The surface.
	surface:    WlSurface,
	/// Its role (under the window for the container, else the container).
	subsurface: WlSubsurface,
	/// Crop and scale.
	viewport:   WpViewport,
	/// Opacity.
	alpha:      Option<WpAlphaModifierSurfaceV1>,
}

impl Strip {
	/// Destroys its objects.
	fn destroy(&self) {
		if let Some(alpha) = &self.alpha {
			alpha.destroy();
		}
		self.viewport.destroy();
		self.subsurface.destroy();
		self.surface.destroy();
	}
}

/// A shared-memory frame buffer.
struct ShmSlot {
	/// The buffer.
	buffer: WlBuffer,
	/// Its memory.
	map:    *mut u8,
	/// Its size in bytes.
	len:    usize,
	/// Width in px.
	width:  u32,
	/// Height in px.
	height: u32,
	/// The compositor holds it.
	busy:   bool,
}

impl ShmSlot {
	/// Unmaps and destroys it.
	fn destroy(&self) {
		self.buffer.destroy();
		// SAFETY: the mapping made for this slot, unmapped once.
		unsafe { libc::munmap(self.map.cast(), self.len) };
	}
}

/// The compositor's buffer for one of the engine's GPU buffers.
struct HostDmabuf {
	/// The buffer, once created.
	buffer: Option<WlBuffer>,
	/// The compositor refused it.
	failed: bool,
	/// The compositor let go of it while it was the one shown.
	idle:   bool,
	/// The frame (its planes, for reading it back).
	frame:  Dmabuf,
}

/// The frame shown, or to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
	/// Nothing yet.
	None,
	/// A shared-memory slot.
	Shm(usize),
	/// A GPU buffer.
	Dmabuf(usize),
}

/// A web view's surfaces and frames.
pub struct Presenter {
	/// The compositor connection.
	wl:         Rc<Conn>,
	/// The window.
	window:     u64,
	/// The web view.
	view:       WebViewId,
	/// The surfaces; the first is the container (always there).
	strips:     Vec<Strip>,
	/// The rectangles they show (window points), as last laid out.
	rects:      Vec<[i32; 4]>,
	/// The page's rectangle (window points).
	page:       DRect,
	/// The look in effect.
	look:       WebViewLook,
	/// The app shows it.
	visible:    bool,
	/// The container has content (mapped).
	mapped:     bool,
	/// The container is synchronized with the window (geometry pending).
	synced:     bool,
	/// Geometry changed since the surfaces were last committed
	/// ([`flush`](Self::flush)).
	pending:    bool,
	/// Shared-memory slots.
	shm:        [Option<ShmSlot>; SHM_SLOTS],
	/// Generation of the shared-memory slots (bumped when they are dropped).
	generation: u64,
	/// The compositor's buffers for the engine's GPU buffers.
	dmabufs:    HashMap<usize, HostDmabuf>,
	/// The frame shown.
	shown:      Shown,
	/// A GPU frame waiting for its buffer to be created.
	waiting:    Option<usize>,
	/// A frame callback is outstanding since this time.
	callback:   Option<f64>,
	/// GPU buffers go through shared memory (the compositor refused one).
	read_back:  bool,
	/// Frames are read instead of shown until one of this aspect (width
	/// over height) comes ([`grab`](Self::grab)).
	grab:       Option<f64>,
}

impl Presenter {
	/// A hidden presenter for web view `view` of `window`, whose surface is
	/// `parent`. `None` without subsurfaces or the viewporter.
	pub fn new(wl: &Rc<Conn>, parent: &WlSurface, window: u64, view: WebViewId) -> Option<Self> {
		if wl.globals.subcompositor.is_none() || wl.globals.viewporter.is_none() {
			tracing::warn!(
				subcompositor = wl.globals.subcompositor.is_some(),
				viewporter = wl.globals.viewporter.is_some(),
				"the compositor lacks what web views need"
			);
			return None;
		}
		let mut presenter = Self {
			wl: Rc::clone(wl),
			window,
			view,
			strips: Vec::new(),
			rects: Vec::new(),
			page: DRect::default(),
			look: WebViewLook::default(),
			visible: true,
			mapped: false,
			synced: false,
			pending: false,
			shm: [None, None, None],
			generation: 0,
			dmabufs: HashMap::new(),
			shown: Shown::None,
			waiting: None,
			callback: None,
			read_back: false,
			grab: None,
		};
		let container = presenter.strip(wl, parent, 0);
		container.subsurface.set_desync();
		presenter.strips.push(container);
		Some(presenter)
	}

	/// A new strip `index` under `parent`.
	fn strip(&self, wl: &Conn, parent: &WlSurface, index: usize) -> Strip {
		let qh = &wl.qh;
		let globals = &wl.globals;
		let data = WebSurface { window: self.window, view: self.view, strip: index };
		let surface = globals.compositor.create_surface(qh, data);
		let subcompositor = globals.subcompositor.as_ref().expect("checked in `new`");
		let subsurface = subcompositor.get_subsurface(&surface, parent, qh, ());
		let viewporter = globals.viewporter.as_ref().expect("checked in `new`");
		let viewport = viewporter.get_viewport(&surface, qh, ());
		let alpha = globals
			.alpha_modifier
			.as_ref()
			.map(|manager| manager.get_surface(&surface, qh, ()));
		Strip { surface, subsurface, viewport, alpha }
	}

	/// The container surface (for stacking).
	pub fn container(&self) -> &WlSurface {
		&self.strips[0].surface
	}

	/// The container's subsurface (for stacking).
	pub fn subsurface(&self) -> &WlSubsurface {
		&self.strips[0].subsurface
	}

	/// The page's rectangle (window points).
	pub const fn page(&self) -> DRect {
		self.page
	}

	/// The look in effect.
	pub const fn look(&self) -> &WebViewLook {
		&self.look
	}

	/// Where strip `strip` starts (window points).
	pub fn strip_origin(&self, strip: usize) -> Option<DVec2> {
		self
			.rects
			.get(strip)
			.map(|r| DVec2::new(f64::from(r[0]), f64::from(r[1])))
	}

	/// Whether the page shows at `pos` (window points).
	pub fn shows_at(&self, pos: crate::DVec2) -> bool {
		self.showing()
			&& self.rects.iter().any(|r| {
				pos.x >= f64::from(r[0])
					&& pos.x < f64::from(r[2])
					&& pos.y >= f64::from(r[1])
					&& pos.y < f64::from(r[3])
			})
	}

	/// The size in device px of the frame shown, if any.
	pub fn frame_size(&self) -> Option<(u32, u32)> {
		match self.shown {
			Shown::None => None,
			Shown::Shm(slot) => self.shm[slot].as_ref().map(|s| (s.width, s.height)),
			Shown::Dmabuf(key) => self
				.dmabufs
				.get(&key)
				.map(|d| (d.frame.width, d.frame.height)),
		}
	}

	/// Moves the page to `page` (window points) with `look` (and shows or
	/// hides it); goes out with the window's next commit, committed by
	/// [`flush`](Self::flush) (or the page's next frame, if that comes
	/// first).
	pub fn place(&mut self, page: DRect, look: Option<&WebViewLook>, visible: bool) {
		self.page = page;
		if let Some(look) = look {
			self.look.clone_from(look);
		}
		self.visible = visible;
		self.pending = true;
	}

	/// Commits the geometry placed since the last commit, for the window's
	/// commit that follows: once per window commit, as the container is
	/// synchronized (see the module).
	pub fn flush(&mut self) {
		if self.pending {
			let wl = Rc::clone(&self.wl);
			self.sync();
			self.commit(&wl, false);
		}
	}

	/// Holds the container's changes for the window's next commit.
	fn sync(&mut self) {
		if !self.synced {
			self.strips[0].subsurface.set_sync();
			self.synced = true;
		}
	}

	/// Lets the container's commits apply on their own again.
	fn desync(&mut self) {
		if self.synced {
			self.strips[0].subsurface.set_desync();
			self.synced = false;
		}
	}

	/// Whether the page shows at all: visible, untransformed, with a frame
	/// and something left of it.
	fn showing(&self) -> bool {
		self.visible
			&& self.look.transform.is_none()
			&& self.shown != Shown::None
			&& !self.rects.is_empty()
			&& (self.look.alpha > 0.0)
			&& (self.look.alpha >= 1.0 || self.strips[0].alpha.is_some())
	}

	/// Recomputes the rectangles and makes or drops strips to match.
	fn layout(&mut self, wl: &Conn) {
		let mut rects = region(self.page, &self.look, true, 1.0);
		if rects.len() > MAX_STRIPS {
			rects = region(self.page, &self.look, false, 1.0);
			rects.truncate(MAX_STRIPS);
		}
		self.rects = rects;
		let wanted = self.rects.len().max(1);
		while self.strips.len() > wanted {
			if let Some(strip) = self.strips.pop() {
				strip.destroy();
			}
		}
		let container = self.strips[0].surface.clone();
		while self.strips.len() < wanted {
			let strip = self.strip(wl, &container, self.strips.len());
			self.strips.push(strip);
		}
	}

	/// Commits every strip: the frame's crops when `fresh` (a new frame,
	/// with a frame callback), else only geometry; the container last.
	fn commit(&mut self, wl: &Conn, fresh: bool) {
		if self.pending {
			self.layout(wl);
		}
		let showing = self.showing();
		let buffer = self.buffer();
		let (bw, bh) = self.frame_size().unwrap_or((1, 1));
		let page = self.page;
		let sx = f64::from(bw) / page.w.max(1.0);
		let sy = f64::from(bh) / page.h.max(1.0);
		let origin = self.rects.first().copied().unwrap_or_default();
		let input = self.look.interactive || self.look.wheel;
		let alpha = (self.look.alpha.clamp(0.0, 1.0) * f64::from(u32::MAX)).round() as u32;
		for (i, strip) in self.strips.iter().enumerate().rev() {
			let surface = &strip.surface;
			match (showing, &buffer, self.rects.get(i)) {
				(true, Some(buffer), Some(r)) => {
					if i == 0 {
						strip.subsurface.set_position(r[0], r[1]);
					} else {
						strip
							.subsurface
							.set_position(r[0] - origin[0], r[1] - origin[1]);
					}
					let (w, h) = (r[2] - r[0], r[3] - r[1]);
					let crop =
						|at: f64, scale: f64, limit: u32| ((at * scale).max(0.0)).min(f64::from(limit));
					let x0 = crop(f64::from(r[0]) - page.x, sx, bw);
					let y0 = crop(f64::from(r[1]) - page.y, sy, bh);
					let x1 = crop(f64::from(r[2]) - page.x, sx, bw);
					let y1 = crop(f64::from(r[3]) - page.y, sy, bh);
					// Whole 1/256 px inside the buffer (the protocol rejects a
					// source reaching past it).
					let fixed = |v: f64| (v * 256.0).floor() / 256.0;
					let (x0, y0) = (fixed(x0), fixed(y0));
					let cw = (fixed(x1) - x0).max(1.0 / 256.0).min(f64::from(bw) - x0);
					let ch = (fixed(y1) - y0).max(1.0 / 256.0).min(f64::from(bh) - y0);
					strip.viewport.set_source(x0, y0, cw, ch);
					strip.viewport.set_destination(w.max(1), h.max(1));
					if let Some(modifier) = &strip.alpha {
						modifier.set_multiplier(alpha);
					}
					if input {
						surface.set_input_region(None);
					} else {
						let region: WlRegion = wl.globals.compositor.create_region(&wl.qh, ());
						surface.set_input_region(Some(&region));
						region.destroy();
					}
					surface.attach(Some(buffer), 0, 0);
					if fresh || !self.mapped {
						surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
					}
				},
				_ => surface.attach(None, 0, 0),
			}
			if i == 0 && fresh && showing {
				surface.frame(&wl.qh, WebFrame { window: self.window, view: self.view });
				self.callback = Some(now());
			} else if i == 0 && fresh {
				// A hidden page that still runs (a driven one) draws on at
				// [`HIDDEN_PACE`]: no frame callback comes for it.
				self.callback = Some(now() - CALLBACK_TIMEOUT + HIDDEN_PACE);
			}
			surface.commit();
		}
		self.pending = false;
		self.mapped = showing && buffer.is_some();
		// The compositor holds only attached buffers: a hidden page's frame
		// (a driven page runs on hidden) is free once the next comes, an
		// attached one until the compositor lets it go.
		let held = self.mapped;
		match self.shown {
			Shown::Shm(index) => {
				if let Some(slot) = self.shm[index].as_mut() {
					slot.busy = held;
				}
			},
			Shown::Dmabuf(key) => {
				if let Some(host) = self.dmabufs.get_mut(&key) {
					host.idle = !held;
				}
			},
			Shown::None => {},
		}
	}

	/// The buffer of the frame shown.
	fn buffer(&self) -> Option<WlBuffer> {
		match self.shown {
			Shown::None => None,
			Shown::Shm(slot) => self.shm[slot].as_ref().map(|s| s.buffer.clone()),
			Shown::Dmabuf(key) => self.dmabufs.get(&key).and_then(|d| d.buffer.clone()),
		}
	}

	/// Reads the page's next frames instead of showing them (the one shown
	/// stays) until one of `aspect` (width over height, to the pixel)
	/// comes, which goes out as [`Effects::grabbed`]; `None` shows frames
	/// again.
	pub const fn grab(&mut self, aspect: Option<f64>) {
		self.grab = aspect;
	}

	/// A frame read while grabbing: handed back at once, and taken when it
	/// has the aspect waited for.
	fn grabbed(&mut self, frame: &Frame<'_>, aspect: f64) -> Effects {
		let mut effects = Effects { frame_done: true, ..Effects::default() };
		if let Frame::Dmabuf(dmabuf) = frame
			&& (!self.dmabufs.contains_key(&dmabuf.key) || self.shown != Shown::Dmabuf(dmabuf.key))
		{
			effects.release.push(dmabuf.key);
		}
		let still = still(frame, aspect);
		if still.is_some() {
			self.grab = None;
			effects.grabbed = still;
		}
		effects
	}

	/// Shows a new frame of the page.
	pub fn frame(&mut self, frame: Frame<'_>) -> Effects {
		let wl = Rc::clone(&self.wl);
		let wl = &*wl;
		if let Some(aspect) = self.grab {
			return self.grabbed(&frame, aspect);
		}
		let mut effects = Effects::default();
		match frame {
			Frame::Shm(shm) => {
				if !self.copy(wl, &shm) {
					effects.frame_done = true;
					return effects;
				}
			},
			Frame::Patch(patch) => {
				if !self.patch_rgba(wl, &patch) {
					effects.frame_done = true;
					return effects;
				}
			},
			Frame::Dmabuf(dmabuf) => {
				let key = dmabuf.key;
				let fallback = self.read_back || wl.globals.dmabuf.is_none();
				if fallback {
					let pixels = egl::read_back(&dmabuf);
					effects.release.push(key);
					match pixels {
						Some(shm) if self.copy_rgba(wl, &shm) => {},
						_ => {
							effects.frame_done = true;
							return effects;
						},
					}
				} else {
					match self.dmabufs.get_mut(&key) {
						Some(host) if host.failed => {
							effects.release.push(key);
							effects.frame_done = true;
							return effects;
						},
						Some(host) => host.frame = dmabuf,
						None => {
							self.import(wl, dmabuf);
						},
					}
					if self.dmabufs.get(&key).is_some_and(|d| d.buffer.is_none()) {
						if let Some(old) = self.waiting.replace(key) {
							effects.release.push(old);
						}
						return effects;
					}
					self.show_dmabuf(key, &mut effects);
				}
			},
		}
		self.desync();
		self.commit(wl, true);
		effects
	}

	/// Makes GPU buffer `key` the one shown. The one it replaces goes back
	/// to the engine when the compositor lets it go, or now if it already
	/// did (while hidden).
	fn show_dmabuf(&mut self, key: usize, effects: &mut Effects) {
		if let Shown::Dmabuf(old) = self.shown
			&& old != key
			&& self.dmabufs.get(&old).is_some_and(|d| d.idle)
		{
			effects.release.push(old);
		}
		if let Some(host) = self.dmabufs.get_mut(&key) {
			host.idle = false;
		}
		self.shown = Shown::Dmabuf(key);
	}

	/// Asks the compositor for a buffer of `dmabuf`.
	fn import(&mut self, wl: &Conn, dmabuf: Dmabuf) {
		let Some(manager) = &wl.globals.dmabuf else {
			return;
		};
		let data: BufferData = OnceLock::new();
		let _ = data.set(WebBuffer {
			window: self.window,
			view:   self.view,
			slot:   Slot::Dmabuf(dmabuf.key),
		});
		let params = manager.create_params(&wl.qh, data);
		for (i, plane) in dmabuf.planes.iter().enumerate() {
			// SAFETY: the engine keeps the plane's descriptor open while its
			// buffer lives; the request duplicates it as it is sent.
			let fd = unsafe { BorrowedFd::borrow_raw(plane.fd) };
			params.add(
				fd,
				i as u32,
				plane.offset,
				plane.stride,
				(plane.modifier >> 32) as u32,
				plane.modifier as u32,
			);
		}
		params.create(
			dmabuf.width as i32,
			dmabuf.height as i32,
			dmabuf.format,
			wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::Flags::empty(
			),
		);
		self.dmabufs.insert(dmabuf.key, HostDmabuf {
			buffer: None,
			failed: false,
			idle:   false,
			frame:  dmabuf,
		});
	}

	/// The compositor created (`Some`) or refused GPU buffer `key`'s
	/// buffer; a frame waiting for it shows now (refused: read back).
	pub fn imported(&mut self, key: usize, buffer: Option<WlBuffer>) -> Effects {
		let mut effects = Effects::default();
		let wl = Rc::clone(&self.wl);
		let wl = &*wl;
		let Some(host) = self.dmabufs.get_mut(&key) else {
			if let Some(buffer) = buffer {
				buffer.destroy();
			}
			return effects;
		};
		if let Some(buffer) = buffer {
			host.buffer = Some(buffer);
		} else {
			tracing::warn!("the compositor refused a GPU buffer, reading frames back instead");
			host.failed = true;
			self.read_back = true;
		}
		if self.waiting == Some(key) {
			self.waiting = None;
			if self.read_back {
				let pixels = self
					.dmabufs
					.get(&key)
					.and_then(|d| egl::read_back(&d.frame));
				effects.release.push(key);
				match pixels {
					Some(shm) if self.copy_rgba(wl, &shm) => {},
					_ => {
						effects.frame_done = true;
						return effects;
					},
				}
			} else {
				self.show_dmabuf(key, &mut effects);
			}
			self.desync();
			self.commit(wl, true);
		}
		effects
	}

	/// The compositor let go of buffer `slot`.
	pub fn released(&mut self, slot: Slot) -> Effects {
		let mut effects = Effects::default();
		match slot {
			Slot::Shm(index, generation) => {
				if generation == self.generation
					&& let Some(slot) = &mut self.shm[index]
				{
					slot.busy = false;
				}
			},
			Slot::Dmabuf(key) => {
				if self.shown == Shown::Dmabuf(key) {
					if let Some(host) = self.dmabufs.get_mut(&key) {
						host.idle = true;
					}
				} else if self.waiting != Some(key) {
					effects.release.push(key);
				}
			},
		}
		effects
	}

	/// The engine destroyed GPU buffer `key`.
	pub fn gone(&mut self, key: usize) {
		if let Some(host) = self.dmabufs.remove(&key)
			&& let Some(buffer) = host.buffer
		{
			buffer.destroy();
		}
		if self.waiting == Some(key) {
			self.waiting = None;
		}
	}

	/// The frame callback arrived: the page may draw its next frame.
	pub const fn frame_done(&mut self) -> bool {
		self.callback.take().is_some()
	}

	/// When the outstanding frame callback counts as lost.
	pub fn due(&self) -> Option<f64> {
		self.callback.map(|since| since + CALLBACK_TIMEOUT)
	}

	/// A frame callback outstanding too long counts as done (`true`).
	pub fn service(&mut self, now: f64) -> bool {
		if self
			.callback
			.is_some_and(|since| now - since > CALLBACK_TIMEOUT)
		{
			self.callback = None;
			return true;
		}
		false
	}

	/// A free shared-memory slot of `width` × `height`, made if needed.
	fn slot(&mut self, wl: &Conn, width: u32, height: u32) -> Option<usize> {
		if self
			.shm
			.iter()
			.flatten()
			.any(|s| s.width != width || s.height != height)
		{
			for slot in &mut self.shm {
				if let Some(old) = slot.take() {
					old.destroy();
				}
			}
			self.generation += 1;
			if let Shown::Shm(_) = self.shown {
				self.shown = Shown::None;
			}
		}
		let current = match self.shown {
			Shown::Shm(slot) => Some(slot),
			_ => None,
		};
		if let Some(free) = (0..SHM_SLOTS)
			.find(|&i| Some(i) != current && self.shm[i].as_ref().is_some_and(|s| !s.busy))
		{
			return Some(free);
		}
		let empty = (0..SHM_SLOTS).find(|&i| self.shm[i].is_none())?;
		self.shm[empty] = Some(self.make_slot(wl, empty, width, height)?);
		Some(empty)
	}

	/// A shared-memory buffer of `width` × `height` for slot `index`.
	fn make_slot(&self, wl: &Conn, index: usize, width: u32, height: u32) -> Option<ShmSlot> {
		let Some(shm) = wl.globals.shm.as_ref() else {
			slot_failed("the compositor has no wl_shm", "");
			return None;
		};
		let stride = width as usize * 4;
		let len = stride * height as usize;
		if len == 0 {
			return None;
		}
		// SAFETY: a NUL-terminated name; the result is checked.
		let fd = unsafe { libc::memfd_create(c"stencil-web".as_ptr(), libc::MFD_CLOEXEC) };
		if fd < 0 {
			slot_failed("memfd_create failed", std::io::Error::last_os_error());
			return None;
		}
		// SAFETY: a new descriptor nobody else owns.
		let fd = unsafe { OwnedFd::from_raw_fd(fd) };
		let file = File::from(fd);
		if let Err(e) = file.set_len(len as u64) {
			slot_failed("cannot size the frame memory", e);
			return None;
		}
		// SAFETY: maps the whole new file, shared, for this slot only.
		let map = unsafe {
			libc::mmap(
				std::ptr::null_mut(),
				len,
				libc::PROT_READ | libc::PROT_WRITE,
				libc::MAP_SHARED,
				std::os::fd::AsRawFd::as_raw_fd(&file),
				0,
			)
		};
		if map == libc::MAP_FAILED {
			slot_failed("mmap failed", std::io::Error::last_os_error());
			return None;
		}
		let pool = shm.create_pool(file.as_fd(), len as i32, &wl.qh, ());
		let data: BufferData = OnceLock::new();
		let _ = data.set(WebBuffer {
			window: self.window,
			view:   self.view,
			slot:   Slot::Shm(index, self.generation),
		});
		let buffer = pool.create_buffer(
			0,
			width as i32,
			height as i32,
			stride as i32,
			wl_shm::Format::Argb8888,
			&wl.qh,
			data,
		);
		pool.destroy();
		Some(ShmSlot { buffer, map: map.cast(), len, width, height, busy: false })
	}

	/// Copies `frame` into a free slot and makes it the one shown; `false`
	/// when no slot is free.
	fn copy(&mut self, wl: &Conn, frame: &Shm<'_>) -> bool {
		let Some(index) = self.slot(wl, frame.width, frame.height) else {
			return false;
		};
		let slot = self.shm[index].as_mut().expect("just found");
		let row = frame.width as usize * 4;
		let opaque = frame.format == Format::Xrgb8888;
		for y in 0..frame.height as usize {
			let from = &frame.data[y * frame.stride as usize..][..row];
			// SAFETY: the slot holds `height` rows of `row` bytes.
			let to = unsafe { std::slice::from_raw_parts_mut(slot.map.add(y * row), row) };
			to.copy_from_slice(from);
			if opaque {
				for px in to.as_chunks_mut::<4>().0 {
					px[3] = 255;
				}
			}
		}
		slot.busy = true;
		self.shown = Shown::Shm(index);
		true
	}

	/// Copies premultiplied RGBA (a GPU frame read back) into a free slot
	/// and makes it the one shown.
	fn copy_rgba(&mut self, wl: &Conn, frame: &WebViewSnapshot) -> bool {
		let Some(index) = self.slot(wl, frame.width, frame.height) else {
			return false;
		};
		let slot = self.shm[index].as_mut().expect("just found");
		// SAFETY: the slot holds `width * height` pixels.
		let to = unsafe { std::slice::from_raw_parts_mut(slot.map, slot.len) };
		for (to, from) in to
			.as_chunks_mut::<4>()
			.0
			.iter_mut()
			.zip(frame.rgba.as_chunks::<4>().0)
		{
			*to = [from[2], from[1], from[0], from[3]];
		}
		slot.busy = true;
		self.shown = Shown::Shm(index);
		true
	}

	/// Applies dirty-region RGBA8 updates into a free slot (seeding from the
	/// previously shown slot when switching buffers) and makes it the one shown.
	fn patch_rgba(&mut self, wl: &Conn, patch: &crate::WebPatch) -> bool {
		let prev = match self.shown {
			Shown::Shm(idx)
				if self.shm[idx]
					.as_ref()
					.is_some_and(|s| s.width == patch.width && s.height == patch.height) =>
			{
				Some(idx)
			},
			_ => None,
		};
		let Some(prev_idx) = prev else {
			return false;
		};
		let Some(index) = self.slot(wl, patch.width, patch.height) else {
			return false;
		};
		let stride = patch.width as usize * 4;
		if index != prev_idx {
			let len = self.shm[prev_idx].as_ref().expect("prev exists").len;
			let src = self.shm[prev_idx].as_ref().expect("prev exists").map;
			let dst = self.shm[index].as_ref().expect("slot exists").map;
			// SAFETY: distinct mapped slots of equal length `len`.
			unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
		}
		let slot = self.shm[index].as_mut().expect("just found");
		// SAFETY: `slot.map` maps `slot.len == stride * height` writable bytes.
		let to = unsafe { std::slice::from_raw_parts_mut(slot.map, slot.len) };
		for (rect, bytes) in &patch.regions {
			let row_bytes = rect.width as usize * 4;
			for r in 0..rect.height as usize {
				let dst_off = (rect.y as usize + r) * stride + rect.x as usize * 4;
				let src_off = r * row_bytes;
				if let (Some(dst), Some(src)) =
					(to.get_mut(dst_off..dst_off + row_bytes), bytes.get(src_off..src_off + row_bytes))
				{
					for (d, s) in dst
						.as_chunks_mut::<4>()
						.0
						.iter_mut()
						.zip(src.as_chunks::<4>().0)
					{
						*d = [s[2], s[1], s[0], s[3]];
					}
				}
			}
		}
		slot.busy = true;
		self.shown = Shown::Shm(index);
		true
	}

	/// A still of the frame shown (premultiplied RGBA).
	pub fn snapshot(&self) -> Option<WebViewSnapshot> {
		match self.shown {
			Shown::None => None,
			Shown::Shm(index) => {
				let slot = self.shm[index].as_ref()?;
				// SAFETY: the slot's mapping, read while no frame is copied in.
				let from = unsafe { std::slice::from_raw_parts(slot.map, slot.len) };
				let mut rgba = Vec::with_capacity(slot.len);
				for px in from.as_chunks::<4>().0 {
					rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
				}
				Some(WebViewSnapshot { width: slot.width, height: slot.height, rgba })
			},
			Shown::Dmabuf(key) => egl::read_back(&self.dmabufs.get(&key)?.frame),
		}
	}

	/// Destroys the surfaces and buffers; the GPU buffers to hand back.
	pub fn destroy(&mut self) -> Vec<usize> {
		for strip in self.strips.drain(..).rev() {
			strip.destroy();
		}
		for slot in &mut self.shm {
			if let Some(slot) = slot.take() {
				slot.destroy();
			}
		}
		let mut release = Vec::new();
		for (key, host) in self.dmabufs.drain() {
			if let Some(buffer) = host.buffer {
				buffer.destroy();
			}
			release.push(key);
		}
		release
	}
}
