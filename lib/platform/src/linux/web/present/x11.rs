//! Pages on X11: their frames in a child window of the window, cut to the
//! web view's look.
//!
//! The child is placed at the page's visible part in pixels (points times
//! the scale): the bounding box of its rectangles ([`region`], in whole
//! pixels), shaped to them with the SHAPE extension (where the server has
//! it; else the box shows whole). It takes no input (an empty input shape):
//! the window gets every pointer event and routes it to the page shown
//! there, as the server would have, so crossing into a page is no leave of
//! the window. Children are opaque (the screen's 24-bit `TrueColor` visual,
//! else the 32-bit one with alpha forced opaque): a page's translucent
//! parts show black, and a translucent page hides
//! ([`Host::webview_alpha`](crate::Host::webview_alpha) is `false`).
//!
//! Frames are pixels: a shared-memory frame is copied (a GPU frame read
//! back first, [`egl::read_back`]) into one of two images, then put into
//! the child with `MIT-SHM` (an image in memory the server maps, released
//! by its completion event), else, where the server cannot map the host's
//! memory (a remote server), with core `PutImage` requests in bands within
//! the request size limit. A frame whose size is off the page's pixels by
//! more than 2 px (a layout catching up, a page box the look scales) is
//! scaled to them, nearest pixel. Changes apply at once: the child moves,
//! reshapes and restacks as the page is placed and ordered. With no frame
//! callbacks on X11, the page may draw its next frame a refresh period of
//! the monitor the window opened on after the last one was put (hidden: at
//! 60 Hz). The image last put repaints the child when the server exposes
//! it, and is the page's snapshot.

use std::{
	cell::Cell,
	fs::File,
	os::fd::{FromRawFd, OwnedFd},
	rc::Rc,
};

use x11rb::{
	connection::{Connection as _, RequestConnection as _},
	protocol::{
		shape::{self, ConnectionExt as _, SK, SO},
		shm::{self, ConnectionExt as _},
		xproto::{
			ClipOrdering, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux,
			EventMask, Gravity, ImageFormat, ImageOrder, Rectangle, StackMode, VisualClass,
			WindowClass,
		},
	},
};

use super::{Effects, region, slot_failed, still};
use crate::{
	DRect, DVec2, WebViewId, WebViewLook, WebViewSnapshot,
	linux::{
		now,
		web::{
			egl,
			engine::{Format, Frame},
		},
		x11::Conn,
	},
};

/// Images a page cycles through (one shown, one to fill while the server
/// may still read it).
const SLOTS: usize = 2;
/// How often a hidden page that still runs may draw (seconds).
const HIDDEN_PACE: f64 = 1.0 / 60.0;
/// Most rectangles a child is shaped to; a look needing more shows with
/// square corners and holes.
const MAX_RECTS: usize = 2048;
/// Bytes of a `PutImage` request before its data (with BIG-REQUESTS'
/// longer length).
const PUT_HEADER: usize = 28;
/// Frames off the page's pixels by up to this many px show unscaled.
const SLACK: u32 = 2;

thread_local! {
	/// Whether `MIT-SHM` maps the host's memory: unknown until first asked,
	/// `false` once an attach failed (a remote server).
	static SHM: Cell<Option<bool>> = const { Cell::new(None) };
}

/// How the server takes the child's pixels.
#[derive(Clone, Copy, Debug)]
struct Target {
	/// The child's visual.
	visual:   u32,
	/// Its depth (24, or 32 with alpha forced opaque).
	depth:    u8,
	/// A colormap of the visual.
	colormap: u32,
	/// The server's images are most significant byte first: pixels are
	/// `A R G B` in memory instead of `B G R A`.
	swap:     bool,
}

impl Target {
	/// A 24-bit `TrueColor` visual with 8-bit channels (the screen's own),
	/// else the 32-bit one, either with 32-bit pixels; `None` without.
	fn of(x: &Conn) -> Option<Self> {
		let setup = x.xcb.setup();
		let screen = &setup.roots[x.screen];
		let packed = |depth: u8| {
			setup
				.pixmap_formats
				.iter()
				.any(|f| f.depth == depth && f.bits_per_pixel == 32)
		};
		let swap = setup.image_byte_order == ImageOrder::MSB_FIRST;
		let rgb = screen
			.allowed_depths
			.iter()
			.filter(|d| d.depth == screen.root_depth)
			.flat_map(|d| d.visuals.iter())
			.any(|v| {
				v.visual_id == screen.root_visual
					&& v.class == VisualClass::TRUE_COLOR
					&& v.red_mask == 0x00ff_0000
					&& v.green_mask == 0x0000_ff00
					&& v.blue_mask == 0x0000_00ff
			});
		if screen.root_depth == 24 && rgb && packed(24) {
			return Some(Self {
				visual: screen.root_visual,
				depth: 24,
				colormap: screen.default_colormap,
				swap,
			});
		}
		let argb = x.argb?;
		packed(32).then_some(Self { visual: argb.id, depth: 32, colormap: argb.colormap, swap })
	}

	/// The server's pixel of premultiplied `[b, g, r, a]`, opaque when
	/// `opaque` or the child has alpha (which would show through).
	const fn pixel(self, [b, g, r, a]: [u8; 4], opaque: bool) -> [u8; 4] {
		let a = if opaque || self.depth == 32 { 255 } else { a };
		if self.swap {
			[a, r, g, b]
		} else {
			[b, g, r, a]
		}
	}

	/// Premultiplied `[r, g, b, a]` of the server's pixel `px`.
	const fn rgba(self, px: [u8; 4]) -> [u8; 4] {
		if self.swap {
			[px[1], px[2], px[3], px[0]]
		} else {
			[px[2], px[1], px[0], px[3]]
		}
	}
}

/// Where an image's pixels are.
enum Memory {
	/// Shared with the server (`MIT-SHM` segment `seg`).
	Shm {
		/// The segment.
		seg: u32,
		/// The mapping.
		map: *mut u8,
		/// Its size in bytes.
		len: usize,
	},
	/// The host's only (put with `PutImage`).
	Heap(Vec<u8>),
}

/// A frame image: packed rows of server pixels.
struct Image {
	/// Its pixels.
	memory: Memory,
	/// Width in px.
	width:  u32,
	/// Height in px.
	height: u32,
	/// Puts of it the server has not finished reading.
	busy:   u32,
}

impl Image {
	/// Its pixels.
	fn bytes(&self) -> &[u8] {
		match &self.memory {
			// SAFETY: the image's mapping, `len` bytes, alive until `free`.
			Memory::Shm { map, len, .. } => unsafe { std::slice::from_raw_parts(*map, *len) },
			Memory::Heap(bytes) => bytes,
		}
	}

	/// Its pixels, to write (not while the server reads them: `busy` is 0).
	fn bytes_mut(&mut self) -> &mut [u8] {
		match &mut self.memory {
			// SAFETY: as above, written only while no put of it is pending.
			Memory::Shm { map, len, .. } => unsafe { std::slice::from_raw_parts_mut(*map, *len) },
			Memory::Heap(bytes) => bytes,
		}
	}

	/// Detaches and unmaps its segment (the server finishes the puts
	/// before it, in order).
	fn free(&self, x: &Conn) {
		if let Memory::Shm { seg, map, len } = self.memory {
			let _ = x.xcb.shm_detach(seg);
			// SAFETY: the mapping made for this image, unmapped once.
			unsafe { libc::munmap(map.cast(), len) };
		}
	}
}

/// A web view's child window and its frames.
pub struct Presenter {
	/// The connection.
	x:       Rc<Conn>,
	/// The child window.
	window:  u32,
	/// Its graphics context.
	gc:      u32,
	/// How it takes pixels.
	target:  Target,
	/// The server has SHAPE.
	shape:   bool,
	/// The page's rectangle (window points).
	page:    DRect,
	/// The look in effect.
	look:    WebViewLook,
	/// The app shows it.
	visible: bool,
	/// The page's visible part (window pixels), as last laid out.
	rects:   Vec<[i32; 4]>,
	/// The child's rectangle (window pixels) while mapped.
	bounds:  Option<[i32; 4]>,
	/// What it is shaped to (window pixels).
	shaped:  Vec<[i32; 4]>,
	/// The frame images.
	images:  [Option<Image>; SLOTS],
	/// The one shown.
	shown:   Option<usize>,
	/// When the page may draw its next frame.
	pending: Option<f64>,
	/// Seconds between refreshes of the window's monitor.
	period:  f64,
	/// Frames are read instead of shown until one of this aspect (width
	/// over height) comes ([`grab`](Self::grab)).
	grab:    Option<f64>,
	/// Rows of a crop for `PutImage`.
	scratch: Vec<u8>,
}

impl Presenter {
	/// A hidden presenter for web view `view` in a new child window of
	/// `parent`, or why there is none.
	pub fn new(x: &Rc<Conn>, parent: u32, view: WebViewId) -> Result<Self, String> {
		let xcb = x.xcb;
		let target = Target::of(x)
			.ok_or_else(|| String::from("the X server has no 24-bit TrueColor visual for pages"))?;
		let window = xcb
			.generate_id()
			.map_err(|e| format!("no X id for a page: {e}"))?;
		let gc = xcb
			.generate_id()
			.map_err(|e| format!("no X id for a page: {e}"))?;
		let aux = CreateWindowAux::new()
			.background_pixmap(x11rb::NONE)
			.border_pixel(0)
			.bit_gravity(Gravity::NORTH_WEST)
			.colormap(target.colormap)
			.event_mask(EventMask::EXPOSURE);
		xcb.create_window(
			target.depth,
			window,
			parent,
			0,
			0,
			1,
			1,
			0,
			WindowClass::INPUT_OUTPUT,
			target.visual,
			&aux,
		)
		.and_then(|_| xcb.create_gc(gc, window, &CreateGCAux::new().graphics_exposures(0)))
		.map_err(|e| format!("cannot make a page's X window: {e}"))?;
		let shape = xcb
			.extension_information(shape::X11_EXTENSION_NAME)
			.ok()
			.flatten()
			.is_some();
		if shape {
			let _ =
				xcb.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, window, 0, 0, &[]);
		}
		let origin = xcb
			.translate_coordinates(parent, x.root, 0, 0)
			.ok()
			.and_then(|cookie| cookie.reply().ok())
			.map_or_default(|r| (i32::from(r.dst_x), i32::from(r.dst_y)));
		let period = x.refresh_period([origin.0, origin.1, 1, 1]);
		tracing::debug!(view = view.0, window, depth = target.depth, shape, "page window made");
		Ok(Self {
			x: Rc::clone(x),
			window,
			gc,
			target,
			shape,
			page: DRect::default(),
			look: WebViewLook::default(),
			visible: true,
			rects: Vec::new(),
			bounds: None,
			shaped: Vec::new(),
			images: [None, None],
			shown: None,
			pending: None,
			period,
			grab: None,
			scratch: Vec::new(),
		})
	}

	/// The child window.
	pub const fn window(&self) -> u32 {
		self.window
	}

	/// The page's rectangle (window points).
	pub const fn page(&self) -> DRect {
		self.page
	}

	/// The look in effect.
	pub const fn look(&self) -> &WebViewLook {
		&self.look
	}

	/// Where the child window starts (window points), while it shows
	/// (`strip` 0: there is one).
	pub fn strip_origin(&self, strip: usize) -> Option<DVec2> {
		let scale = self.x.scale.get();
		self
			.bounds
			.filter(|_| strip == 0)
			.map(|b| DVec2::new(f64::from(b[0]) / scale, f64::from(b[1]) / scale))
	}

	/// Whether the page shows at `pos` (window points).
	pub fn shows_at(&self, pos: DVec2) -> bool {
		let scale = self.x.scale.get();
		let (px, py) = (pos.x * scale, pos.y * scale);
		self.bounds.is_some()
			&& self.shaped.iter().any(|r| {
				px >= f64::from(r[0])
					&& px < f64::from(r[2])
					&& py >= f64::from(r[1])
					&& py < f64::from(r[3])
			})
	}

	/// Moves the page to `page` (window points) with `look` (and shows or
	/// hides it), at once.
	pub fn place(&mut self, page: DRect, look: Option<&WebViewLook>, visible: bool) {
		self.page = page;
		if let Some(look) = look {
			self.look.clone_from(look);
		}
		self.visible = visible;
		self.layout();
		self.apply(false);
	}

	/// The window's scale changed: the page is placed anew in pixels.
	pub fn rescaled(&mut self) {
		self.layout();
		self.apply(false);
	}

	/// Recomputes the visible part in window pixels.
	fn layout(&mut self) {
		let scale = self.x.scale.get();
		let mut rects = region(self.page, &self.look, true, scale);
		if rects.len() > MAX_RECTS {
			rects = region(self.page, &self.look, false, scale);
			rects.truncate(MAX_RECTS);
		}
		self.rects = rects;
	}

	/// The page's top-left corner and size in window pixels.
	fn page_px(&self) -> [i32; 4] {
		let scale = self.x.scale.get();
		let x0 = (self.page.x * scale).round() as i32;
		let y0 = (self.page.y * scale).round() as i32;
		let x1 = ((self.page.x + self.page.w.max(0.0)) * scale).round() as i32;
		let y1 = ((self.page.y + self.page.h.max(0.0)) * scale).round() as i32;
		[x0, y0, x1 - x0, y1 - y0]
	}

	/// Whether the page shows: visible, untransformed, opaque, with a frame
	/// and something left of it.
	fn showing(&self) -> bool {
		self.visible
			&& self.look.transform.is_none()
			&& self.look.alpha >= 1.0
			&& self.shown.is_some()
			&& !self.rects.is_empty()
	}

	/// Moves, reshapes, maps or unmaps the child for the page's state;
	/// puts the frame shown when `fresh` (a new one) or the child's
	/// content moved.
	fn apply(&mut self, fresh: bool) {
		let xcb = self.x.xcb;
		let image = self.shown.and_then(|i| self.images[i].as_ref());
		let visible: Vec<[i32; 4]> = match image {
			Some(image) if self.showing() => {
				let [ox, oy, ..] = self.page_px();
				let frame = [ox, oy, ox + image.width as i32, oy + image.height as i32];
				self
					.rects
					.iter()
					.filter_map(|r| super::intersect(*r, frame))
					.collect()
			},
			_ => Vec::new(),
		};
		let Some(bounds) = visible
			.iter()
			.copied()
			.reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])
		else {
			if self.bounds.take().is_some() {
				let _ = xcb.unmap_window(self.window);
			}
			self.shaped.clear();
			return;
		};
		let moved = self.bounds != Some(bounds);
		if moved {
			let aux = ConfigureWindowAux::new()
				.x(bounds[0])
				.y(bounds[1])
				.width((bounds[2] - bounds[0]) as u32)
				.height((bounds[3] - bounds[1]) as u32);
			let _ = xcb.configure_window(self.window, &aux);
		}
		if self.shape && (moved || visible != self.shaped) {
			if visible.len() == 1 {
				let _ = xcb.shape_mask(SO::SET, SK::BOUNDING, self.window, 0, 0, x11rb::NONE);
			} else {
				let rectangles: Vec<Rectangle> = visible
					.iter()
					.map(|r| Rectangle {
						x:      (r[0] - bounds[0]) as i16,
						y:      (r[1] - bounds[1]) as i16,
						width:  (r[2] - r[0]) as u16,
						height: (r[3] - r[1]) as u16,
					})
					.collect();
				let _ = xcb.shape_rectangles(
					SO::SET,
					SK::BOUNDING,
					ClipOrdering::UNSORTED,
					self.window,
					0,
					0,
					&rectangles,
				);
			}
		}
		self.shaped = visible;
		if self.bounds.replace(bounds).is_none() {
			let _ = xcb.map_window(self.window);
		}
		if fresh || moved {
			self.put();
		}
	}

	/// Puts the frame shown into the child, cropped to it.
	fn put(&mut self) {
		let (Some(bounds), Some(index)) = (self.bounds, self.shown) else {
			return;
		};
		let [ox, oy, ..] = self.page_px();
		let xcb = self.x.xcb;
		let depth = self.target.depth;
		let Some(image) = self.images[index].as_mut() else {
			return;
		};
		let src_x = (bounds[0] - ox).max(0) as u32;
		let src_y = (bounds[1] - oy).max(0) as u32;
		let width = ((bounds[2] - bounds[0]) as u32).min(image.width.saturating_sub(src_x));
		let height = ((bounds[3] - bounds[1]) as u32).min(image.height.saturating_sub(src_y));
		if width == 0 || height == 0 {
			return;
		}
		let _span = tracing::trace_span!("web_put", width, height).entered();
		match &image.memory {
			Memory::Shm { seg, .. } => {
				let put = xcb.shm_put_image(
					self.window,
					self.gc,
					image.width as u16,
					image.height as u16,
					src_x as u16,
					src_y as u16,
					width as u16,
					height as u16,
					0,
					0,
					depth,
					ImageFormat::Z_PIXMAP.into(),
					true,
					*seg,
					0,
				);
				if put.is_ok() {
					image.busy += 1;
				}
			},
			Memory::Heap(bytes) => {
				let stride = image.width as usize * 4;
				let row = width as usize * 4;
				let limit = xcb.maximum_request_bytes().saturating_sub(PUT_HEADER);
				let band = (limit / row).clamp(1, height as usize);
				let mut y = 0;
				while y < height as usize {
					let rows = band.min(height as usize - y);
					let top = (src_y as usize + y) * stride + src_x as usize * 4;
					let data = if row == stride {
						&bytes[top..top + rows * row]
					} else {
						self.scratch.clear();
						for r in 0..rows {
							self
								.scratch
								.extend_from_slice(&bytes[top + r * stride..][..row]);
						}
						&self.scratch[..]
					};
					let _ = xcb.put_image(
						ImageFormat::Z_PIXMAP,
						self.window,
						self.gc,
						width as u16,
						rows as u16,
						0,
						y as i16,
						0,
						depth,
						data,
					);
					y += rows;
				}
			},
		}
	}

	/// Stacks the child just above `below`'s.
	pub fn stack_above(&self, below: &Self) {
		let aux = ConfigureWindowAux::new()
			.sibling(below.window)
			.stack_mode(StackMode::ABOVE);
		let _ = self.x.xcb.configure_window(self.window, &aux);
	}

	/// Reads the page's next frames instead of showing them (the one shown
	/// stays) until one of `aspect` (width over height, to the pixel)
	/// comes, which goes out as [`Effects::grabbed`]; `None` shows frames
	/// again.
	pub const fn grab(&mut self, aspect: Option<f64>) {
		self.grab = aspect;
	}

	/// Shows a new frame of the page: copies it into a free image and puts
	/// it; the page draws on a refresh later.
	pub fn frame(&mut self, frame: Frame<'_>) -> Effects {
		let mut effects = Effects::default();
		if let Frame::Dmabuf(dmabuf) = &frame {
			effects.release.push(dmabuf.key);
		}
		if let Some(aspect) = self.grab {
			effects.frame_done = true;
			effects.grabbed = still(&frame, aspect);
			if effects.grabbed.is_some() {
				self.grab = None;
			}
			return effects;
		}
		let [.., pw, ph] = self.page_px();
		let fit = |w: u32, h: u32| {
			let near = |a: u32, b: i32| u32::try_from(b).is_ok_and(|b| a.abs_diff(b) <= SLACK);
			if near(w, pw) && near(h, ph) || pw <= 0 || ph <= 0 {
				(w, h)
			} else {
				(pw as u32, ph as u32)
			}
		};
		let target = self.target;
		let copied = match frame {
			Frame::Shm(shm) => {
				let (w, h) = fit(shm.width, shm.height);
				let opaque = shm.format == Format::Xrgb8888;
				self.copy(w, h, |to| {
					blit(to, (w, h), shm.data, shm.stride as usize, (shm.width, shm.height), |px| {
						target.pixel(px, opaque)
					});
				})
			},
			Frame::Patch(patch) => {
				let Some(prev_idx) = self.shown else {
					effects.frame_done = true;
					return effects;
				};
				let matches = self.images[prev_idx]
					.as_ref()
					.is_some_and(|img| img.width == patch.width && img.height == patch.height);
				if !matches {
					effects.frame_done = true;
					return effects;
				}
				let Some(index) = self.slot(patch.width, patch.height) else {
					effects.frame_done = true;
					return effects;
				};
				if index != prev_idx {
					let prev_bytes = self.images[prev_idx]
						.as_ref()
						.expect("prev exists")
						.bytes()
						.to_vec();
					if let Some(img) = self.images[index].as_mut() {
						img.bytes_mut().copy_from_slice(&prev_bytes);
					}
				}
				if let Some(img) = self.images[index].as_mut() {
					let stride = patch.width as usize * 4;
					let to = img.bytes_mut();
					for (rect, bytes) in &patch.regions {
						let row_bytes = rect.width as usize * 4;
						for r in 0..rect.height as usize {
							let dst_off = (rect.y as usize + r) * stride + rect.x as usize * 4;
							let src_off = r * row_bytes;
							if let (Some(dst), Some(src)) = (
								to.get_mut(dst_off..dst_off + row_bytes),
								bytes.get(src_off..src_off + row_bytes),
							) {
								for (d, s) in dst
									.as_chunks_mut::<4>()
									.0
									.iter_mut()
									.zip(src.as_chunks::<4>().0)
								{
									*d = target.pixel([s[2], s[1], s[0], s[3]], false);
								}
							}
						}
					}
					self.shown = Some(index);
					true
				} else {
					false
				}
			},
			Frame::Dmabuf(dmabuf) => match egl::read_back(&dmabuf) {
				Some(pixels) => {
					let (w, h) = fit(pixels.width, pixels.height);
					let stride = pixels.width as usize * 4;
					let size = (pixels.width, pixels.height);
					self.copy(w, h, |to| {
						blit(to, (w, h), &pixels.rgba, stride, size, |[r, g, b, a]| {
							target.pixel([b, g, r, a], false)
						});
					})
				},
				None => false,
			},
		};
		if !copied {
			effects.frame_done = true;
			return effects;
		}
		self.apply(true);
		let pace = if self.bounds.is_some() {
			self.period
		} else {
			HIDDEN_PACE
		};
		self.pending = Some(now() + pace);
		effects
	}

	/// Fills a free image of `width` × `height` with `fill` and makes it the
	/// one shown; `false` when none is free.
	fn copy(&mut self, width: u32, height: u32, fill: impl FnOnce(&mut [u8])) -> bool {
		let Some(index) = self.slot(width, height) else {
			return false;
		};
		let Some(image) = self.images[index].as_mut() else {
			return false;
		};
		fill(image.bytes_mut());
		self.shown = Some(index);
		true
	}

	/// A free image of `width` × `height` (not the one shown, not read by
	/// the server), made if needed; images of another size are dropped.
	fn slot(&mut self, width: u32, height: u32) -> Option<usize> {
		if self
			.images
			.iter()
			.flatten()
			.any(|i| i.width != width || i.height != height)
		{
			for image in &mut self.images {
				if let Some(old) = image.take() {
					old.free(&self.x);
				}
			}
			self.shown = None;
		}
		let free = (0..SLOTS).find(|&i| {
			Some(i) != self.shown && self.images[i].as_ref().is_some_and(|image| image.busy == 0)
		});
		if free.is_some() {
			return free;
		}
		let empty = (0..SLOTS).find(|&i| self.images[i].is_none())?;
		self.images[empty] = Some(self.make(width, height)?);
		Some(empty)
	}

	/// A new image of `width` × `height`: shared with the server where it
	/// maps the host's memory, else the host's.
	fn make(&self, width: u32, height: u32) -> Option<Image> {
		let len = (width as usize)
			.checked_mul(height as usize)?
			.checked_mul(4)?;
		if len == 0 || width > u32::from(u16::MAX) || height > u32::from(u16::MAX) {
			return None;
		}
		let memory = self
			.shared(len)
			.unwrap_or_else(|| Memory::Heap(vec![0; len]));
		Some(Image { memory, width, height, busy: 0 })
	}

	/// `len` bytes of memory attached to the server as an `MIT-SHM`
	/// segment (by descriptor, `MIT-SHM` 1.2), or `None` where it cannot
	/// be.
	fn shared(&self, len: usize) -> Option<Memory> {
		let xcb = self.x.xcb;
		let usable = SHM.get().unwrap_or_else(|| {
			let usable = xcb
				.extension_information(shm::X11_EXTENSION_NAME)
				.ok()
				.flatten()
				.is_some()
				&& xcb
					.shm_query_version()
					.ok()
					.and_then(|cookie| cookie.reply().ok())
					.is_some_and(|v| (v.major_version, v.minor_version) >= (1, 2));
			if !usable {
				tracing::info!("the X server lacks MIT-SHM 1.2, pages are put with PutImage");
			}
			SHM.set(Some(usable));
			usable
		});
		if !usable {
			return None;
		}
		// SAFETY: a NUL-terminated name; the result is checked.
		let fd = unsafe { libc::memfd_create(c"stencil-web-x11".as_ptr(), libc::MFD_CLOEXEC) };
		if fd < 0 {
			slot_failed("memfd_create failed", std::io::Error::last_os_error());
			return None;
		}
		// SAFETY: a new descriptor nobody else owns.
		let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
		if let Err(e) = file.set_len(len as u64) {
			slot_failed("cannot size the frame memory", e);
			return None;
		}
		// SAFETY: maps the whole new file, shared, for this image only.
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
		let attached = xcb.generate_id().ok().and_then(|seg| {
			let cookie = xcb.shm_attach_fd(seg, OwnedFd::from(file), true).ok()?;
			cookie.check().ok().map(|()| seg)
		});
		let Some(seg) = attached else {
			tracing::info!("the X server cannot map the host's memory, pages are put with PutImage");
			SHM.set(Some(false));
			// SAFETY: the mapping made above, unused.
			unsafe { libc::munmap(map, len) };
			return None;
		};
		Some(Memory::Shm { seg, map: map.cast(), len })
	}

	/// The server finished reading segment `seg` for a put.
	pub fn completed(&mut self, seg: u32) {
		for image in self.images.iter_mut().flatten() {
			if matches!(image.memory, Memory::Shm { seg: s, .. } if s == seg) {
				image.busy = image.busy.saturating_sub(1);
			}
		}
	}

	/// The server exposed the child: the frame shown goes in again.
	pub fn exposed(&mut self) {
		self.put();
	}

	/// When the page may draw its next frame.
	pub const fn due(&self) -> Option<f64> {
		self.pending
	}

	/// Whether the page may draw its next frame at `now` (`true` once).
	pub fn service(&mut self, now: f64) -> bool {
		if self.pending.is_some_and(|due| now + 0.001 >= due) {
			self.pending = None;
			return true;
		}
		false
	}

	/// A still of the frame shown (premultiplied RGBA).
	pub fn snapshot(&self) -> Option<WebViewSnapshot> {
		let image = self.images[self.shown?].as_ref()?;
		let mut rgba = Vec::with_capacity(image.bytes().len());
		for px in image.bytes().as_chunks::<4>().0 {
			rgba.extend_from_slice(&self.target.rgba(*px));
		}
		Some(WebViewSnapshot { width: image.width, height: image.height, rgba })
	}

	/// Destroys the child and its images; no GPU buffer is held.
	pub fn destroy(&mut self) -> Vec<usize> {
		for image in &mut self.images {
			if let Some(image) = image.take() {
				image.free(&self.x);
			}
		}
		self.shown = None;
		let _ = self.x.xcb.free_gc(self.gc);
		let _ = self.x.xcb.destroy_window(self.window);
		Vec::new()
	}
}

/// Writes `src` (rows of `stride` bytes, `size` px) into `dst` (packed
/// rows of `to` px), scaled to the nearest pixel where the sizes differ,
/// each pixel through `pixel`.
fn blit(
	dst: &mut [u8],
	to: (u32, u32),
	src: &[u8],
	stride: usize,
	size: (u32, u32),
	pixel: impl Fn([u8; 4]) -> [u8; 4],
) {
	let (dw, dh) = (to.0 as usize, to.1 as usize);
	let (sw, sh) = (size.0 as usize, size.1 as usize);
	if sw == 0 || sh == 0 {
		return;
	}
	for y in 0..dh {
		let sy = if dh == sh { y } else { y * sh / dh };
		let from = src[sy * stride..][..sw * 4].as_chunks::<4>().0;
		let row = dst[y * dw * 4..][..dw * 4].as_chunks_mut::<4>().0;
		if dw == sw {
			for (to, from) in row.iter_mut().zip(from) {
				*to = pixel(*from);
			}
		} else {
			for (x, to) in row.iter_mut().enumerate() {
				*to = pixel(from[x * sw / dw]);
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn blit_copies_pixels_through_the_mapping_and_scales_to_the_nearest() {
		let src = [1, 2, 3, 4, 5, 6, 7, 8, 9, 9, 9, 9, 0, 0, 0, 0];
		let mut dst = [0; 16];
		blit(&mut dst, (2, 2), &src, 8, (2, 2), |[b, g, r, _]| [b, g, r, 255]);
		assert_eq!(dst, [1, 2, 3, 255, 5, 6, 7, 255, 9, 9, 9, 255, 0, 0, 0, 255]);
		let mut wide = [0; 32];
		blit(&mut wide, (4, 2), &src, 8, (2, 2), |px| px);
		assert_eq!(&wide[..16], &[1, 2, 3, 4, 1, 2, 3, 4, 5, 6, 7, 8, 5, 6, 7, 8]);
	}

	#[test]
	fn pixels_follow_the_server_byte_order() {
		let lsb = Target { visual: 0, depth: 24, colormap: 0, swap: false };
		let msb = Target { swap: true, ..lsb };
		let argb = Target { depth: 32, ..lsb };
		assert_eq!(lsb.pixel([1, 2, 3, 4], false), [1, 2, 3, 4]);
		assert_eq!(lsb.pixel([1, 2, 3, 4], true), [1, 2, 3, 255]);
		assert_eq!(msb.pixel([1, 2, 3, 4], false), [4, 3, 2, 1]);
		assert_eq!(argb.pixel([1, 2, 3, 4], false), [1, 2, 3, 255]);
		assert_eq!(lsb.rgba([1, 2, 3, 4]), [3, 2, 1, 4]);
		assert_eq!(msb.rgba(msb.pixel([1, 2, 3, 4], false)), [3, 2, 1, 4]);
	}
}
