//! How macOS windows present: a pool of `IOSurface`s shown as a sublayer's
//! contents ([`Pool`]).
//!
//! A `CAMetalLayer` hands out at most three drawables, one on screen and two
//! queued. When the window server runs a refresh deeper than usual (commit to
//! glass in three refreshes, which happens display-wide under GPU load at
//! 165 Hz), a frame per refresh needs four, and the layer settles into showing
//! two refreshes out of three. The pool renders into its own [`COUNT`]
//! IOSurface-backed textures and shows each by setting it as the `contents` of
//! a sublayer of the window's `CAMetalLayer` (which itself never presents),
//! the way Chromium presents: the window server takes the newest contents at
//! each composite, and a surface is written again only once nothing shows or
//! reads it (`IOSurfaceIsInUse`).
//!
//! The window server composites again whatever a layer with new contents
//! covers, and blurs the desktop behind it again under a translucent window.
//! A grid of [`Tile`]s can show the frame instead. A small change
//! from the last ([`Lease::set_damage`]) replaces the contents of the tiles it
//! touches only. The others keep showing the last frame every tile took
//! ([`State::base`]), whose surface stays out of the pool meanwhile.
//! Separately, each reusable buffer tracks the changes since it last showed.
//! The final pass need only repair those pixels and this frame's changes,
//! even when the compositor still needs the whole surface.
//!
//! Frames publish from their command buffer's scheduled handler, so no thread
//! waits for Metal to schedule them ([`Lease::publish_when_scheduled`]);
//! frames presented inside the window's Core Animation transaction (live
//! resize, a display change, web view geometry) publish on the thread
//! committing it once scheduled, or from the scheduled handler when Metal
//! takes longer than that thread waits ([`Nest::publish`]). Publishing
//! is ordered by frame: an older frame whose handler runs late is dropped. The
//! sublayer's size always equals its frame's, pinned top-left, and it never
//! animates, so a resize neither stretches nor slides a frame.
//!
//! The window server reports no presentation time for contents. Each refresh
//! that shows a new frame releases the surface of the frame before, so
//! [`Pool::observe`] estimates which refresh showed each frame from the
//! surfaces it finds released, for the window's [`DisplayMonitor`] and as
//! `drawable shown` trace events.

use std::{
	ptr::NonNull,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::{Duration, Instant},
};

use block2::RcBlock;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFType, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColorSpace, kCGColorSpaceSRGB};
use objc2_foundation::{NSDictionary, NSNull, NSString};
use objc2_io_surface::{
	IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceColorSpace, kIOSurfaceHeight,
	kIOSurfacePixelFormat, kIOSurfaceWidth,
};
use objc2_metal::{
	MTLCommandBuffer, MTLDevice, MTLPixelFormat, MTLStorageMode, MTLTextureDescriptor,
	MTLTextureUsage,
};
use objc2_quartz_core::{
	CAAction, CAAutoresizingMask, CACurrentMediaTime, CAEdgeAntialiasingMask, CALayer, CAMetalLayer,
	CATransaction,
};
use parking_lot::{Condvar, Mutex};

use super::{Obj, device::Shared, resources::Texture};
use crate::{
	gpu::{
		Repair, clip,
		types::{Error, Format, SurfaceConfig},
	},
	presentation::DisplayMonitor,
};

/// Surfaces per window: the front, one the window server may still be
/// compositing from, and frames being drawn or waiting to show. A tiled
/// window can also hold a separate base.
const COUNT: usize = 5;

/// Side of a [`Tile`] in device pixels.
const TILE: u32 = 512;

/// Only trade a full update for a tighter crop when small updates stay put.
const PATCH_AFTER: u8 = 16;

/// One `IOSurface` and the Metal texture rendering into it.
struct Slot {
	surface: CFRetained<IOSurfaceRef>,
	texture: Texture,
	/// In device pixels.
	size:    [u32; 2],
	/// Leased to a frame that has not published it yet.
	leased:  AtomicBool,
}

// SAFETY: IOSurfaces are reference-counted system objects whose retain,
// release and `IOSurfaceIsInUse` work from any thread; the Metal texture is
// thread-safe, and only the frame holding the lease writes the pixels.
#[expect(clippy::non_send_fields_in_send_ty, reason = "see the safety comment")]
unsafe impl Send for Slot {}
// SAFETY: as above; shared access reads immutable handles or the atomic.
unsafe impl Sync for Slot {}

/// A published surface, watched until the window server releases it.
struct Watch {
	/// `None` once the window server released it and the pool let it go
	/// ([`Pool::release_spares`]): only its frame is still to account for.
	surface: Option<CFRetained<IOSurfaceRef>>,
	/// Its frame's place among published frames (from 1).
	frame:   u64,
	/// The window server took it: `IOSurfaceIsInUse` was seen true.
	taken:   bool,
}

// SAFETY: see `Slot`.
#[expect(clippy::non_send_fields_in_send_ty, reason = "see the safety comment")]
unsafe impl Send for Watch {}

/// A pooled surface and the pixels it lacks relative to the current front.
/// `None` requires a full repaint (new, leased, abandoned, or unknown damage).
struct Buffer {
	slot:  Arc<Slot>,
	stale: Option<Repair>,
}

fn pixels([_, _, w, h]: [u32; 4]) -> u64 {
	u64::from(w) * u64::from(h)
}

fn include(a: [u32; 4], b: [u32; 4]) -> [u32; 4] {
	let x = a[0].min(b[0]);
	let y = a[1].min(b[1]);
	let right = a[0].saturating_add(a[2]).max(b[0].saturating_add(b[2]));
	let bottom = a[1].saturating_add(a[3]).max(b[1].saturating_add(b[3]));
	[x, y, right - x, bottom - y]
}

/// Keep distant changes separate, but never blend a translucent piece twice
/// at the same pixel. A merge can reach an earlier rectangle: start over.
/// Give up rather than issuing unbounded draws for scattered damage.
fn accumulate(regions: &mut Repair, damage: &[[u32; 4]]) -> bool {
	for mut rect in damage.iter().copied() {
		if pixels(rect) == 0 {
			continue;
		}
		let mut i = 0;
		while i < regions.len() {
			let old = regions[i];
			let union = include(old, rect);
			if pixels(clip(rect, old)) != 0 || pixels(union) <= pixels(old) + pixels(rect) {
				regions.swap_remove(i);
				rect = union;
				i = 0;
			} else {
				i += 1;
			}
		}
		if regions.len() == regions.inline_size() {
			return false;
		}
		regions.push(rect);
	}
	true
}

/// Cut the patches out of the background without overlapping layers (even
/// translucent pixels must appear exactly once). A cut can split another
/// patch; each strip then takes only the part of it inside the strip.
fn partition(bounds: [u32; 4], patches: &[[u32; 4]], place: &mut impl FnMut([u32; 4])) {
	let [x, y, w, h] = bounds;
	if w == 0 || h == 0 {
		return;
	}
	for (i, &patch) in patches.iter().enumerate() {
		let hit @ [l, t, pw, ph] = clip(patch, bounds);
		if pw == 0 || ph == 0 {
			continue;
		}
		place(hit);
		let rest = &patches[i + 1..];
		partition([x, y, w, t - y], rest, place);
		partition([x, t + ph, w, y + h - (t + ph)], rest, place);
		partition([x, t, l - x, ph], rest, place);
		partition([l + pw, t, x + w - (l + pw), ph], rest, place);
		return;
	}
	place(bounds);
}

#[derive(Default)]
struct State {
	/// The surfaces of the current size.
	slots:       Vec<Buffer>,
	/// Lease order of `front`. While a newer frame is pending, `stale`
	/// doesn't yet include its damage.
	front_order: u64,
	/// The surface last published: never written while it shows.
	front:       Option<Arc<Slot>>,
	/// The surface of the last frame every tile took, which those no later
	/// frame touched still show.
	base:        Option<Arc<Slot>>,
	size:        [u32; 2],
	/// Frames leased so far: the order they publish in.
	leased:      u64,
	/// Published surfaces not yet released, while frames are measured or
	/// traced ([`Pool::observe`]).
	watched:     Vec<Watch>,
	/// Frames published so far, set with the last one's [`Self::watched`]
	/// entry: [`Pool::observe`] reads it here, never under
	/// [`Pool::published`], which a frame publishing on Metal's thread holds
	/// across a transaction commit and flush that wait for the window
	/// server.
	published:   u64,
	/// The last published frame [`Pool::observe`] accounted for.
	settled:     u64,
}

impl State {
	fn capacity(&self) -> usize {
		COUNT + usize::from(self.base.is_some())
	}

	/// A surface no frame holds, not on screen and not read by the window
	/// server.
	fn free(&self) -> Option<usize> {
		self.slots.iter().position(|Buffer { slot, .. }| {
			!slot.leased.load(Ordering::Acquire)
				&& [&self.front, &self.base]
					.into_iter()
					.flatten()
					.all(|shown| !Arc::ptr_eq(shown, slot))
				&& !slot.surface.is_in_use()
		})
	}
}

/// One cell of the grid showing a frame: a layer whose contents are the whole
/// surface, cropped to the cell.
struct Tile {
	layer: Obj<CALayer>,
	/// `[x, y, w, h]` in device pixels from the frame's top-left.
	rect:  [u32; 4],
	/// It shows [`State::base`], else the last frame published.
	based: bool,
}

impl Tile {
	/// Whether any of `damage` (`[x, y, w, h]`) touches it.
	fn hit(&self, damage: &[[u32; 4]]) -> bool {
		let [x, y, w, h] = self.rect;
		damage.iter().any(|&[left, top, width, height]| {
			left < x + w
				&& x < left.saturating_add(width)
				&& top < y + h
				&& y < top.saturating_add(height)
		})
	}
}

/// The sublayer of a window's `CAMetalLayer` showing frames, and the
/// surfaces they render into.
pub(super) struct Pool {
	/// Shows the whole surface or holds the tiles ([`Published::tiles`]).
	child:     Obj<CALayer>,
	state:     Mutex<State>,
	/// Held across the transaction showing a frame, so frames show in order.
	published: Mutex<Published>,
	monitor:   DisplayMonitor,
}

#[derive(Default)]
struct Published {
	/// [`State::leased`] of the frame shown last.
	order:     u64,
	/// Frames published so far.
	count:     u64,
	/// Scale of the configured buffers, never sampled from AppKit on a
	/// Metal scheduling thread.
	scale:     f64,
	/// Last applied device-pixel size on `child`.
	last_size: [u32; 2],
	/// The grid over `child`, or stationary patches and surrounding strips.
	tiles:     Vec<Tile>,
	/// The footprint of the last run of small changes, frozen once active.
	patches:   Repair,
	repeats:   u8,
	/// Pixels replaced without having changed since every tile last was
	/// ([`Self::mark`]). Strips and animation patches can differ greatly in
	/// size.
	excess:    u64,
}

impl Published {
	/// Learn the combined footprint across frames: a spinner and a title
	/// can tick at different rates. Once settled, give each its own layer.
	/// Never change the active partition without republishing every layer.
	fn track_patch(&mut self, size: [u32; 2], damage: Option<&[[u32; 4]]>) -> bool {
		let active = self.repeats == PATCH_AFTER;
		if active
			&& damage.is_some_and(|rects| {
				rects
					.iter()
					.all(|&r| self.patches.iter().any(|&p| include(p, r) == p))
			}) {
			return false;
		}
		if active {
			self.patches.clear();
			self.repeats = 0;
		}
		// Rolling damage (e.g. typing or a drag) should stay on the grid
		// until its footprint stops growing. Bound both layer count and area.
		let area = |patches: &Repair| patches.iter().copied().map(pixels).sum::<u64>();
		let before = area(&self.patches);
		let limit = pixels([0, 0, TILE, TILE]).min(pixels([0, 0, size[0], size[1]]) / 4);
		let gathered = damage.is_some_and(|rects| accumulate(&mut self.patches, rects));
		let after = area(&self.patches);
		if gathered && after != 0 && self.patches.len() <= 6 && after <= limit {
			self.repeats = if after == before { self.repeats + 1 } else { 1 };
		} else {
			self.patches.clear();
			self.repeats = 0;
		}
		active != (self.repeats == PATCH_AFTER)
	}

	/// Marks the tiles a frame that changed `damage` replaces as no longer
	/// based, or every tile as based when it replaces them all; returns
	/// which.
	///
	/// Tiles off the base always take the newest frame, changed or not, so no
	/// more than two surfaces show at once. Once those needless replacements
	/// add up to a whole frame, replacing every tile costs no more: the grid
	/// starts over from this one.
	fn mark(&mut self, damage: Option<&[[u32; 4]]>) -> bool {
		if let Some(damage) = damage {
			for tile in &mut self.tiles {
				if tile.hit(damage) {
					tile.based = false;
				} else if !tile.based {
					self.excess += pixels(tile.rect);
				}
			}
			let [w, h] = self.last_size;
			if self.excess < pixels([0, 0, w, h]) && self.tiles.iter().any(|tile| tile.based) {
				return false;
			}
		}
		self.excess = 0;
		for tile in &mut self.tiles {
			tile.based = true;
		}
		true
	}

	fn retire(&mut self, state: &mut State) {
		// Reject every lease from the old backing, including one whose
		// scheduled handler has not yet run. Keep the front until replaced.
		self.order = state.leased;
		self.last_size = [0, 0];
		state.slots.clear();
	}
}

impl Pool {
	/// Adds the showing sublayer to `parent`, filling it.
	pub(super) fn new(parent: &CAMetalLayer) -> Arc<Self> {
		let child = CALayer::layer();
		// No implicit animation: a frame's size, place and pixels change
		// together, at once.
		let none = NSNull::null();
		let keys = ["bounds", "position", "contents", "sublayers", "contentsScale", "hidden"]
			.map(NSString::from_str);
		let actions: Vec<&ProtocolObject<dyn CAAction>> = keys
			.iter()
			.map(|_| ProtocolObject::from_ref(&*none))
			.collect();
		let keys: Vec<&NSString> = keys.iter().map(|key| &**key).collect();
		child.setActions(Some(&NSDictionary::from_slices(&keys, &actions)));
		// Pinned to the parent's top-left corner as it resizes: top is y = 0
		// in a flipped parent, its height otherwise.
		let flipped = parent.isGeometryFlipped();
		child.setAnchorPoint(CGPoint::new(0.0, if flipped { 0.0 } else { 1.0 }));
		child.setAutoresizingMask(
			CAAutoresizingMask::LayerMaxXMargin
				| if flipped {
					CAAutoresizingMask::LayerMaxYMargin
				} else {
					CAAutoresizingMask::LayerMinYMargin
				},
		);
		CATransaction::begin();
		CATransaction::setDisableActions(true);
		child.setFrame(parent.bounds());
		child.setContentsScale(parent.contentsScale());
		parent.addSublayer(&child);
		CATransaction::commit();
		Arc::new(Self {
			child:     Obj(child),
			state:     Mutex::default(),
			published: Mutex::default(),
			monitor:   DisplayMonitor::new(true),
		})
	}

	/// A different display or profile can have the same size and scale.
	pub(super) fn reset_backing(&self) {
		let mut published = self.published.lock();
		let mut state = self.state.lock();
		tracing::info!(size = ?state.size, scale = published.scale, slots = state.slots.len(),
			"retiring IOSurface pool for display change");
		published.retire(&mut state);
	}

	/// Keep the old contents at their old scale until the replacement pixels,
	/// bounds and scale can be installed together in one CA transaction.
	pub(super) fn configure(&self, config: &SurfaceConfig, parent: &CAMetalLayer) {
		let scale = parent.contentsScale();
		let mut published = self.published.lock();
		if self.child.isOpaque() != config.opaque {
			self.child.setOpaque(config.opaque);
			for tile in &published.tiles {
				tile.layer.setOpaque(config.opaque);
			}
		}
		let mut state = self.state.lock();
		if state.size != config.size || published.scale != scale {
			tracing::debug!(old_size = ?state.size, size = ?config.size,
				old_scale = published.scale, scale, "reconfiguring IOSurface pool");
			published.retire(&mut state);
			state.size = config.size;
			published.scale = scale;
		}
	}

	/// Lets go of the surfaces nothing shows, reads or draws into: a window
	/// at rest needs only those on screen (tiles may show an older one than
	/// the last frame's), and frames make the others again as they overlap.
	pub(super) fn release_spares(&self) {
		let mut state = self.state.lock();
		let State { slots, front, base, watched, .. } = &mut *state;
		slots.retain(|Buffer { slot, .. }| {
			slot.leased.load(Ordering::Acquire)
				|| [&*front, &*base]
					.into_iter()
					.flatten()
					.any(|shown| Arc::ptr_eq(shown, slot))
				|| slot.surface.is_in_use()
		});
		// An idle window observes no refresh to end these. One the window
		// server never took counts as dropped with the next one shown.
		watched.retain_mut(|watch| {
			let Some(surface) = &watch.surface else {
				return true;
			};
			let held = surface.is_in_use()
				|| slots
					.iter()
					.map(|buffer| &buffer.slot)
					.chain(front.as_ref())
					.chain(base.as_ref())
					.any(|slot| std::ptr::eq(&*slot.surface, &**surface));
			if !held {
				watch.surface = None;
			}
			held || watch.taken
		});
	}

	/// Whether a frame could lease a surface now.
	pub(super) fn available(&self) -> bool {
		let state = self.state.lock();
		state.slots.len() < state.capacity() || state.free().is_some()
	}

	/// The window's presentation measurements.
	pub(super) fn monitor(&self) -> DisplayMonitor {
		self.monitor.clone()
	}

	/// Leases a free surface, making one up to [`State::capacity`];
	/// `None` while every surface is out.
	///
	/// # Errors
	/// [`Error::OutOfMemory`] or [`Error::CreateSurface`]: the surface or
	/// its texture could not be made.
	pub(super) fn lease(self: &Arc<Self>, shared: &Shared) -> Result<Option<Lease>, Error> {
		let mut state = self.state.lock();
		let (slot, stale) = match state.free() {
			Some(index) => {
				let current = state.front_order == state.leased;
				let buffer = &mut state.slots[index];
				// Taking this also invalidates a lease dropped without publishing.
				(Arc::clone(&buffer.slot), buffer.stale.take().filter(|_| current))
			},
			None if state.slots.len() < state.capacity() => {
				let slot = Arc::new(make(shared, state.size)?);
				state
					.slots
					.push(Buffer { slot: Arc::clone(&slot), stale: None });
				tracing::debug!(size = ?state.size, slots = state.slots.len(),
					"allocated sRGB IOSurface");
				(slot, None)
			},
			None => return Ok(None),
		};
		slot.leased.store(true, Ordering::Release);
		state.leased += 1;
		Ok(Some(Lease {
			slot,
			pool: Arc::clone(self),
			order: state.leased,
			at: CACurrentMediaTime(),
			tiled: false,
			damage: None,
			stale,
		}))
	}

	/// Sizes `child` for frames of `size` device pixels and lays the tiles
	/// out over it, reusing their layers. Inside the transaction showing the
	/// first such frame, which every tile takes.
	fn lay_out(&self, published: &mut Published, size: [u32; 2], tiled: bool) {
		let [width, height] = size;
		let scale = published.scale;
		let points = |px: u32| f64::from(px) / scale;
		self.child.setContentsScale(scale);
		let mut bounds = self.child.bounds();
		bounds.size = CGSize::new(points(width), points(height));
		self.child.setBounds(bounds);
		published.last_size = size;
		if !tiled {
			for tile in published.tiles.drain(..) {
				tile.layer.removeFromSuperlayer();
			}
			return;
		}
		if published.tiles.is_empty() {
			// SAFETY: nil clears the previous single surface.
			unsafe { self.child.setContents(None) };
		}
		// Sublayers count y from the bottom unless the geometry flips, and
		// `contentsRect` does unless the contents flip with it.
		let flipped = self
			.child
			.superlayer()
			.is_some_and(|parent| parent.isGeometryFlipped());
		let contents_flipped = self.child.contentsAreFlipped();
		let opaque = self.child.isOpaque();
		let mut count = 0;
		let mut place = |[x, y, w, h]: [u32; 4]| {
			if w == 0 || h == 0 {
				return;
			}
			if count == published.tiles.len() {
				let layer = CALayer::layer();
				layer.setOpaque(opaque);
				// Tiles meet on whole device pixels: a smoothed edge
				// would let what is behind show through as a seam.
				layer.setEdgeAntialiasingMask(CAEdgeAntialiasingMask::empty());
				self.child.addSublayer(&layer);
				published
					.tiles
					.push(Tile { layer: Obj(layer), rect: [0; 4], based: false });
			}
			let tile = &mut published.tiles[count];
			count += 1;
			tile.rect = [x, y, w, h];
			let up = height - y - h;
			let at = CGPoint::new(points(x), points(if flipped { y } else { up }));
			tile.layer.setContentsScale(scale);
			tile
				.layer
				.setFrame(CGRect::new(at, CGSize::new(points(w), points(h))));
			let (fw, fh) = (f64::from(width), f64::from(height));
			let top = f64::from(if contents_flipped { y } else { up });
			tile.layer.setContentsRect(CGRect::new(
				CGPoint::new(f64::from(x) / fw, top / fh),
				CGSize::new(f64::from(w) / fw, f64::from(h) / fh),
			));
		};
		if published.repeats == PATCH_AFTER {
			partition([0, 0, width, height], &published.patches, &mut place);
		} else {
			for y in (0..height).step_by(TILE as usize) {
				for x in (0..width).step_by(TILE as usize) {
					place([x, y, TILE.min(width - x), TILE.min(height - y)]);
				}
			}
		}
		for tile in published.tiles.drain(count..) {
			tile.layer.removeFromSuperlayer();
		}
	}

	/// Shows `lease`'s frame unless a later frame showed already. `nested`:
	/// inside the window's open transaction, which commits it.
	fn publish(&self, lease: &Lease, nested: bool) {
		let mut published = self.published.lock();
		if lease.order <= published.order {
			return;
		}
		// Damage counts from the frame leased before: one that never showed
		// leaves what else changed unknown.
		let follows = lease.order == published.order + 1;
		published.order = lease.order;
		published.count += 1;
		let frame = published.count;
		let slot = &lease.slot;
		CATransaction::begin();
		CATransaction::setDisableActions(true);
		let tiled = lease.tiled && slot.size.iter().any(|&side| side > TILE);
		let mut layout = published.last_size != slot.size || tiled == published.tiles.is_empty();
		let damage = lease
			.damage
			.as_deref()
			.filter(|_| tiled && follows && !layout);
		layout |= published.track_patch(slot.size, damage);
		if layout {
			self.lay_out(&mut published, slot.size, tiled);
		}
		// SAFETY: an IOSurface is toll-free bridged to the `contents` object
		// Core Animation takes, and the slot keeps it alive past the commit.
		let show = |layer: &CALayer| unsafe {
			layer.setContents(Some(NonNull::from(&*slot.surface).cast::<AnyObject>().as_ref()));
		};
		let whole = if tiled {
			let whole = published.mark(damage.filter(|_| !layout));
			for tile in published.tiles.iter().filter(|tile| whole || !tile.based) {
				show(&tile.layer);
			}
			whole
		} else {
			show(&self.child);
			true
		};
		CATransaction::commit();
		if !nested {
			CATransaction::flush();
		}
		tracing::trace!(
			target: "stencil_platform::drawables",
			layer = self.monitor.id(),
			frame,
			nested,
			since_lease_ms = (CACurrentMediaTime() - lease.at) * 1000.0,
			"drawable published"
		);
		// Keep the front pointer in the same publication order as contents:
		// a delayed older callback must not make the visible slot leasable.
		let watch = tracing::enabled!(tracing::Level::TRACE) || self.monitor.collecting();
		if watch {
			self.monitor.acquired(frame_id(frame), lease.at);
		}
		let mut state = self.state.lock();
		let changed = lease.damage.as_deref().filter(|_| follows);
		for buffer in &mut state.slots {
			if Arc::ptr_eq(&buffer.slot, slot) {
				buffer.stale = Some(Repair::new());
			} else if let Some(old) = &mut buffer.stale
				&& !changed.is_some_and(|rects| accumulate(old, rects))
			{
				buffer.stale = None;
			}
		}
		state.front_order = lease.order;
		state.front = Some(Arc::clone(slot));
		if whole {
			state.base = tiled.then(|| Arc::clone(slot));
		}
		state.published = frame;
		if watch {
			state
				.watched
				.push(Watch { surface: Some(slot.surface.clone()), frame, taken: false });
		}
	}

	/// Accounts for the frames the window server showed since the last call,
	/// with the refresh that began at `vsync` (`CACurrentMediaTime` seconds):
	/// a surface it released was replaced on screen by the frame published
	/// after it. The window calls it once per refresh.
	pub(super) fn observe(&self, vsync: f64) {
		let mut state = self.state.lock();
		let published = state.published;
		if state.watched.is_empty() {
			state.settled = published;
			return;
		}
		let mut shown = None;
		let capacity = state.capacity() as u64;
		state.watched.retain_mut(|watch| {
			if watch
				.surface
				.as_ref()
				.is_some_and(|surface| surface.is_in_use())
			{
				watch.taken = true;
				return true;
			}
			if watch.taken {
				shown = shown.max(Some(watch.frame + 1));
				return false;
			}
			// Not taken yet, or replaced before the window server took it.
			watch.frame + capacity > published
		});
		let Some(shown) = shown.filter(|&frame| frame > state.settled && frame <= published) else {
			return;
		};
		// Frames published between the last shown and this one never reached
		// the screen, except one that replaced only part of a surface still
		// showing: nothing tells when, or whether, it did.
		for frame in state.settled + 1..shown {
			if state
				.watched
				.iter()
				.any(|watch| watch.taken && watch.frame + 1 == frame)
			{
				self.monitor.forget(frame_id(frame));
				continue;
			}
			self.monitor.shown(frame_id(frame), 0.0);
			tracing::trace!(
				target: "stencil_platform::drawables",
				layer = self.monitor.id(),
				frame,
				"drawable dropped"
			);
		}
		state.settled = shown;
		drop(state);
		let counters = self.monitor.shown(frame_id(shown), vsync);
		tracing::trace!(
			target: "stencil_platform::drawables",
			layer = self.monitor.id(),
			frame = shown,
			queued = published - shown,
			dropped = false,
			estimated = true,
			ago_ms = (CACurrentMediaTime() - vsync) * 1000.0,
			counter.frame.shown_interval_ms = counters.and_then(|(interval, _)| interval),
			counter.frame.glass_latency = counters.map(|(_, latency)| f64::from(latency)),
			"drawable shown"
		);
	}

	/// Takes the sublayer out of its parent (the surface is going away).
	pub(super) fn remove(&self) {
		self.child.removeFromSuperlayer();
	}
}

/// The [`DisplayMonitor`] id of the `frame`-th published frame.
fn frame_id(frame: u64) -> usize {
	usize::try_from(frame).unwrap_or(usize::MAX)
}

/// A surface leased to one frame until it publishes or drops it.
pub(super) struct Lease {
	slot:             Arc<Slot>,
	pool:             Arc<Pool>,
	order:            u64,
	/// When the frame took it (`CACurrentMediaTime` seconds).
	at:               f64,
	/// The presentation mode at acquisition, independent of later changes.
	pub(super) tiled: bool,
	/// See [`Self::set_damage`].
	damage:           Option<Vec<[u32; 4]>>,
	/// Changes since this slot last showed, up to the previous frame.
	stale:            Option<Repair>,
}

impl Lease {
	/// Records what the frame changed of the one leased before it, as
	/// `[x, y, w, h]` in device pixels from the top-left (`None`: unknown).
	pub(super) fn set_damage(&mut self, damage: Option<Vec<[u32; 4]>>) {
		self.damage = damage;
	}

	/// Scissors for a retained final pass. Loading old tiles to overwrite
	/// most of the frame costs more bandwidth than clearing and copying it.
	pub(super) fn repair_area(&mut self) -> Option<Repair> {
		let mut regions = self.stale.take()?;
		let [width, height] = self.slot.size;
		(accumulate(&mut regions, self.damage.as_deref()?)
			&& !regions.is_empty()
			&& regions.iter().copied().map(pixels).sum::<u64>() < pixels([0, 0, width, height]) / 2)
			.then_some(regions)
	}

	pub(super) fn texture(&self) -> Texture {
		self.slot.texture.clone()
	}

	/// Shows the frame inside the window's open Core Animation transaction,
	/// on the thread committing it, once its command buffer is scheduled.
	pub(super) fn publish_nested(self) {
		self.pool.publish(&self, true);
	}

	/// Shows the frame inside the window's open Core Animation transaction,
	/// on the thread committing it, once `buffer` (not committed yet) is
	/// scheduled ([`Nest::publish`]).
	pub(super) fn nest_when_scheduled(self, buffer: &ProtocolObject<dyn MTLCommandBuffer>) -> Nest {
		let handoff = Arc::new(Handoff {
			state:     Mutex::new(Handing {
				lease:     Some(self),
				scheduled: false,
				late:      false,
			}),
			scheduled: Condvar::new(),
		});
		let handed = Arc::clone(&handoff);
		let handler = RcBlock::new(move |_: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
			let mut state = handed.state.lock();
			state.scheduled = true;
			let late = if state.late { state.lease.take() } else { None };
			drop(state);
			handed.scheduled.notify_all();
			if let Some(lease) = late {
				lease.pool.publish(&lease, false);
			}
		});
		// SAFETY: the buffer is not committed yet; Metal copies the block
		// (retaining it) and calls it once, with the buffer, on its own
		// thread; the block owns everything it reads.
		unsafe { buffer.addScheduledHandler(RcBlock::as_ptr(&handler)) };
		Nest(handoff)
	}

	/// Shows the frame from `buffer`'s scheduled handler: Metal has taken
	/// its work, which the window server waits for before reading the
	/// surface.
	pub(super) fn publish_when_scheduled(self, buffer: &ProtocolObject<dyn MTLCommandBuffer>) {
		let lease = Mutex::new(Some(self));
		let handler = RcBlock::new(move |_: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
			let lease = lease.lock().take();
			if let Some(lease) = lease {
				lease.pool.publish(&lease, false);
			}
		});
		// SAFETY: the buffer is not committed yet; Metal copies the block
		// (retaining it) and calls it once, with the buffer, on its own
		// thread; the block owns everything it reads.
		unsafe { buffer.addScheduledHandler(RcBlock::as_ptr(&handler)) };
	}
}

impl Drop for Lease {
	fn drop(&mut self) {
		self.slot.leased.store(false, Ordering::Release);
	}
}

/// A frame to show inside the window's open Core Animation transaction once
/// its command buffer is scheduled ([`Lease::nest_when_scheduled`]).
pub(super) struct Nest(Arc<Handoff>);

/// A [`Nest`]'s frame, handed between the thread committing the transaction
/// and its command buffer's scheduled handler.
struct Handoff {
	state:     Mutex<Handing>,
	/// Notified as Metal schedules the command buffer.
	scheduled: Condvar,
}

struct Handing {
	/// The frame, until one side shows it.
	lease:     Option<Lease>,
	/// Metal scheduled the command buffer.
	scheduled: bool,
	/// The committing thread stopped waiting: the scheduled handler shows
	/// the frame.
	late:      bool,
}

impl Nest {
	/// On the thread committing the window's transaction: shows the frame
	/// inside it once Metal scheduled its command buffer, waiting at most
	/// `wait`. A frame scheduled later shows from its scheduled handler,
	/// outside the transaction, so a GPU backed up or hung for seconds never
	/// holds the thread; a frame published since supersedes it. Whether it
	/// showed the frame.
	pub(super) fn publish(self, wait: Duration) -> bool {
		let deadline = Instant::now() + wait;
		let mut state = self.0.state.lock();
		while !state.scheduled
			&& !self
				.0
				.scheduled
				.wait_until(&mut state, deadline)
				.timed_out()
		{}
		if !state.scheduled {
			state.late = true;
			return false;
		}
		let lease = state.lease.take();
		drop(state);
		if let Some(lease) = lease {
			lease.publish_nested();
		}
		true
	}
}

/// A BGRA8 `IOSurface` of `width` × `height`, tagged sRGB like the layer, and
/// a texture rendering into it.
fn make(shared: &Shared, [width, height]: [u32; 2]) -> Result<Slot, Error> {
	let (w, h) = (CFNumber::new_i64(width.into()), CFNumber::new_i64(height.into()));
	let bytes = CFNumber::new_i32(4);
	let bgra = CFNumber::new_i32(i32::from_be_bytes(*b"BGRA"));
	// SAFETY: immutable IOSurface framework constants.
	let keys = unsafe {
		[kIOSurfaceWidth, kIOSurfaceHeight, kIOSurfaceBytesPerElement, kIOSurfacePixelFormat]
	};
	let values: [&CFType; 4] = [&w, &h, &bytes, &bgra];
	let properties = CFDictionary::from_slices(&keys, &values);
	// SAFETY: the four properties of a single-plane BGRA8 surface, each the
	// CFNumber its key takes.
	let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }
		.ok_or_else(|| Error::OutOfMemory(format!("{width}×{height} IOSurface")))?;
	// SAFETY: immutable CoreGraphics color-space name constant.
	let profile = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
		.and_then(|space| space.property_list())
		.ok_or_else(|| Error::CreateSurface("cannot serialize sRGB for IOSurface".into()))?;
	// SAFETY: kIOSurfaceColorSpace takes CGColorSpaceCopyPropertyList output.
	unsafe { surface.set_value(kIOSurfaceColorSpace, &profile) };
	let descriptor = MTLTextureDescriptor::new();
	descriptor.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
	// SAFETY: the surface's own, non-zero size.
	unsafe {
		descriptor.setWidth(width as usize);
		descriptor.setHeight(height as usize);
	}
	descriptor.setUsage(MTLTextureUsage::RenderTarget);
	descriptor.setStorageMode(if shared.unified {
		MTLStorageMode::Shared
	} else {
		MTLStorageMode::Managed
	});
	let texture = shared
		.raw
		.newTextureWithDescriptor_iosurface_plane(&descriptor, &surface, 0)
		.ok_or_else(|| Error::CreateSurface(format!("{width}×{height} IOSurface texture")))?;
	Ok(Slot {
		surface,
		texture: Texture::from_raw(Obj(texture), Format::Bgra8),
		size: [width, height],
		leased: AtomicBool::new(false),
	})
}

#[cfg(test)]
mod tests {
	use objc2_io_surface::IOSurfaceLockOptions;
	use objc2_metal::{
		MTLCommandQueue, MTLCreateSystemDefaultDevice, MTLOrigin, MTLRegion, MTLSize, MTLTexture,
	};
	use objc2_quartz_core::{CARenderer, kCARendererMetalCommandQueue};
	use stencil_thread::{Builder, Qos};

	use super::*;
	use crate::gpu::{
		faults::Faults,
		metal::Device,
		types::{Format, Pacing},
	};

	fn config(size: [u32; 2]) -> SurfaceConfig {
		SurfaceConfig { format: Format::Bgra8, size, pacing: Pacing::Fifo, opaque: true, latency: 2 }
	}

	fn pool() -> (Arc<Pool>, Arc<Shared>) {
		let raw = MTLCreateSystemDefaultDevice().expect("a Metal device");
		let device = Device::open(&raw, Arc::new(Faults::default())).unwrap();
		let parent = CAMetalLayer::new();
		let pool = Pool::new(&parent);
		pool.configure(&config([64, 48]), &parent);
		(pool, Arc::clone(device.shared()))
	}

	#[test]
	fn backing_move_publishes_scale_bounds_and_pixels_together() {
		let (pool, shared) = pool();
		let parent = CAMetalLayer::new();
		parent.addSublayer(&pool.child);
		parent.setContentsScale(2.0);
		pool.configure(&config([128, 96]), &parent);
		pool.lease(&shared).unwrap().unwrap().publish_nested();
		let late = pool.lease(&shared).unwrap().unwrap();
		let original = pool.state.lock().front.clone().unwrap();
		parent.setContentsScale(1.0);
		pool.configure(&config([64, 48]), &parent);
		late.publish_nested();
		assert_eq!(pool.child.contentsScale(), 2.0);
		assert!(Arc::ptr_eq(&original, pool.state.lock().front.as_ref().unwrap()));
		let next = pool.lease(&shared).unwrap().unwrap();
		// A second move before Metal's scheduled handler must not resize
		// pixels already drawn for the 1x display.
		parent.setContentsScale(2.0);
		next.publish_nested();
		assert_eq!(pool.child.contentsScale(), 1.0);
		let bounds = pool.child.bounds();
		assert_eq!((bounds.size.width, bounds.size.height), (64.0, 48.0));
	}

	#[test]
	fn equal_size_display_change_retires_old_buffers_and_keeps_srgb() {
		let (pool, shared) = pool();
		let old = pool.lease(&shared).unwrap().unwrap();
		let slot = Arc::clone(&old.slot);
		drop(old);
		pool.reset_backing();
		let next = pool.lease(&shared).unwrap().unwrap();
		assert!(!Arc::ptr_eq(&slot, &next.slot));
		// SAFETY: immutable framework keys and a serialized color space.
		unsafe {
			let profile = next.slot.surface.value(kIOSurfaceColorSpace).unwrap();
			let actual = CGColorSpace::with_property_list(&profile).unwrap();
			let srgb = CGColorSpace::with_name(Some(kCGColorSpaceSRGB)).unwrap();
			assert_eq!(actual, srgb);
		}
	}

	#[test]
	fn a_frame_scheduled_late_never_replaces_a_newer_one() {
		let (pool, shared) = pool();
		let older = pool.lease(&shared).unwrap().unwrap();
		let newer = pool.lease(&shared).unwrap().unwrap();
		let newer_surface = NonNull::from(&*newer.slot.surface);
		newer.publish_nested();
		older.publish_nested();
		let state = pool.state.lock();
		let front = state.front.as_ref().expect("a frame showed");
		assert_eq!(NonNull::from(&*front.surface), newer_surface);
		assert_eq!(pool.published.lock().count, 1);
	}

	/// A frame presented inside the window's transaction whose command
	/// buffer Metal does not schedule (here: behind one enqueued and not
	/// committed) lets the committing thread go after the wait, unshown.
	#[test]
	fn a_nested_frame_never_holds_the_thread_past_its_wait_for_scheduling() {
		let (pool, shared) = pool();
		let blocker = shared.queue.commandBuffer().expect("a command buffer");
		// Command buffers are scheduled in the order they were enqueued.
		blocker.enqueue();
		let buffer = shared.queue.commandBuffer().expect("a command buffer");
		let nest = pool
			.lease(&shared)
			.unwrap()
			.unwrap()
			.nest_when_scheduled(&buffer);
		buffer.commit();
		let wait = Duration::from_millis(50);
		let start = Instant::now();
		assert!(!nest.publish(wait), "Metal scheduled a command buffer behind an uncommitted one");
		assert!(start.elapsed() < wait + Duration::from_secs(2));
		assert_eq!(pool.published.lock().count, 0, "the late frame showed in the transaction");
		blocker.commit();
		buffer.waitUntilCompleted();
	}

	/// The window accounts for the frames shown every refresh on the UI
	/// thread, while a frame publishing from Metal's thread may hold the
	/// transaction lock for as long as the window server takes to commit:
	/// the accounting never waits for it.
	#[test]
	fn accounting_for_shown_frames_never_waits_for_a_frame_publishing() {
		let (pool, shared) = pool();
		pool.lease(&shared).unwrap().unwrap().publish_nested();
		let (sent, observed) = flume::bounded(1);
		std::thread::scope(|scope| {
			let publishing = pool.published.lock();
			Builder::new("metal-pool-test", Qos::User)
				.spawn_scoped(scope, || {
					pool.observe(CACurrentMediaTime());
					let _ = sent.send(());
				})
				.unwrap();
			let observed = observed.recv_timeout(Duration::from_secs(5));
			drop(publishing);
			assert!(observed.is_ok(), "the accounting waited for the publishing frame");
		});
		assert_eq!(pool.state.lock().settled, 1);
	}

	const RED: u32 = 0xffff_0000;
	const GREEN: u32 = 0xff00_ff00;
	const BLUE: u32 = 0xff00_00ff;
	const WHITE: u32 = 0xffff_ffff;

	fn show(pool: &Arc<Pool>, shared: &Shared, color: u32, damage: Option<Vec<[u32; 4]>>) {
		let mut lease = pool.lease(shared).unwrap().expect("a free surface");
		lease.tiled = true;
		paint(lease, color, damage);
	}

	/// A solid fill with an off-center marker to catch inverted crops.
	fn paint(mut lease: Lease, color: u32, damage: Option<Vec<[u32; 4]>>) {
		let surface = &lease.slot.surface;
		// SAFETY: the lease's surface is only written here, within its
		// `bytes_per_row × height` bytes, while locked.
		unsafe {
			surface.lock(IOSurfaceLockOptions::empty(), std::ptr::null_mut());
			let stride = surface.bytes_per_row() / 4;
			let pixels = std::slice::from_raw_parts_mut(
				surface.base_address().cast::<u32>().as_ptr(),
				stride * surface.height(),
			);
			pixels.fill(color);
			pixels[64 * stride + 128] = BLUE;
			surface.unlock(IOSurfaceLockOptions::empty(), std::ptr::null_mut());
		}
		lease.set_damage(damage);
		lease.publish_nested();
	}

	/// What Core Animation draws for `root` (`size` pixels) at each of `at`,
	/// counted from the top-left.
	fn drawn(shared: &Shared, root: &CALayer, size: [u32; 2], at: &[[u32; 2]]) -> Vec<u32> {
		let [width, height] = size.map(|v| v as usize);
		let descriptor = MTLTextureDescriptor::new();
		descriptor.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
		// SAFETY: a non-zero size.
		unsafe {
			descriptor.setWidth(width);
			descriptor.setHeight(height);
		}
		descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
		descriptor.setStorageMode(MTLStorageMode::Shared);
		let target = shared.raw.newTextureWithDescriptor(&descriptor).unwrap();
		// SAFETY: an immutable QuartzCore constant, and the queue it takes.
		let renderer = unsafe {
			let queue: &AnyObject = (*shared.queue).as_ref();
			let options = NSDictionary::from_slices(&[kCARendererMetalCommandQueue], &[queue]);
			CARenderer::rendererWithMTLTexture_options(&target, Some(options.cast_unchecked()))
		};
		renderer.setLayer(Some(root));
		renderer.setBounds(root.bounds());
		CATransaction::flush();
		// SAFETY: no time stamp.
		unsafe { renderer.beginFrameAtTime_timeStamp(CACurrentMediaTime(), std::ptr::null_mut()) };
		renderer.addUpdateRect(root.bounds());
		renderer.render();
		renderer.endFrame();
		let after = shared.queue.commandBuffer().unwrap();
		after.commit();
		after.waitUntilCompleted();
		renderer.setLayer(None);
		at.iter()
			.map(|&[x, y]| {
				let mut pixel = 0_u32;
				let region = MTLRegion {
					// The renderer draws bottom-up.
					origin: MTLOrigin { x: x as usize, y: height - 1 - y as usize, z: 0 },
					size:   MTLSize { width: 1, height: 1, depth: 1 },
				};
				// SAFETY: one BGRA8 pixel inside the texture, into four bytes.
				unsafe {
					target.getBytes_bytesPerRow_fromRegion_mipmapLevel(
						NonNull::from(&mut pixel).cast(),
						4,
						region,
						0,
					);
				}
				pixel
			})
			.collect()
	}

	/// A frame that changed a corner replaces the tiles there only, and what
	/// each shows is its own part of the frame, whichever way the window's
	/// layers count y.
	#[test]
	fn a_frame_replaces_only_the_tiles_it_changed() {
		const SIZE: [u32; 2] = [1100, 600];
		// The middle of each tile, row by row.
		const TILES: [[u32; 2]; 6] =
			[[256, 256], [768, 256], [1060, 256], [256, 556], [768, 556], [1060, 556]];
		for flipped in [false, true] {
			let raw = MTLCreateSystemDefaultDevice().expect("a Metal device");
			let device = Device::open(&raw, Arc::new(Faults::default())).unwrap();
			let shared = device.shared();
			let parent = CAMetalLayer::new();
			parent.setGeometryFlipped(flipped);
			parent.setFrame(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1100.0, 600.0)));
			let pool = Pool::new(&parent);
			pool.configure(&SurfaceConfig { opaque: false, ..config(SIZE) }, &parent);
			// Each offscreen renderer can hold on to the surfaces it drew
			// until its autorelease pool drains, like the app's event loop.
			let drawn =
				|at: &[[u32; 2]]| objc2::rc::autoreleasepool(|_| drawn(shared, &parent, SIZE, at));

			// Switch from a single surface without a resize. No tiles may
			// inherit the previous frame's contents.
			paint(pool.lease(shared).unwrap().unwrap(), WHITE, None);
			let marker = [[127, 64], [128, 64], [128, 65]];
			assert_eq!(drawn(&marker), [WHITE, BLUE, WHITE], "single, flipped: {flipped}");
			show(&pool, shared, RED, Some(vec![[0, 0, 1, 1]]));
			assert_eq!(drawn(&marker), [RED, BLUE, RED], "tiled, flipped: {flipped}");
			assert_eq!(drawn(&TILES), [RED; 6], "flipped: {flipped}");
			show(&pool, shared, GREEN, Some(vec![[600, 10, 8, 8]]));
			assert_eq!(drawn(&TILES), [RED, GREEN, RED, RED, RED, RED], "flipped: {flipped}");
			// Straddling two tiles; the one before follows the newest frame.
			show(&pool, shared, BLUE, Some(vec![[508, 520, 8, 8]]));
			assert_eq!(drawn(&TILES), [RED, BLUE, RED, BLUE, BLUE, RED], "flipped: {flipped}");
			// Tiles meet without a gap.
			assert_eq!(
				drawn(&[[511, 300], [512, 300], [300, 511], [300, 512]]),
				[RED, BLUE, RED, BLUE],
				"flipped: {flipped}"
			);
			// A frame that never showed takes its damage with it.
			drop(pool.lease(shared).unwrap().unwrap());
			show(&pool, shared, WHITE, Some(vec![[0, 0, 1, 1]]));
			assert_eq!(drawn(&TILES), [WHITE; 6], "flipped: {flipped}");
			// Repeated changes right against two edges leave no room for
			// two of the strips. Only the exact patch should take green.
			let patch = || Some(vec![[1036, 0, 32, 64], [1068, 0, 32, 64]]);
			for _ in 0..PATCH_AFTER {
				show(&pool, shared, WHITE, patch());
			}
			show(&pool, shared, GREEN, patch());
			assert_eq!(
				drawn(&[[1035, 20], [1036, 20], [1099, 63], [1099, 64]]),
				[WHITE, GREEN, GREEN, WHITE],
				"patch, flipped: {flipped}"
			);
			// Motion leaving the patch must replace the old strips too.
			show(&pool, shared, RED, Some(vec![[200, 240, 64, 64]]));
			assert_eq!(drawn(&TILES), [RED; 6], "leaving patch, flipped: {flipped}");
			// Two distant animations tick on alternating frames. Neither
			// should invalidate the strip between them, even across a seam.
			let title = [480, 16, 96, 24];
			let spinner = [560, 500, 20, 24];
			for i in 0..=PATCH_AFTER {
				show(&pool, shared, WHITE, Some(vec![if i % 2 == 0 { title } else { spinner }]));
			}
			show(&pool, shared, GREEN, Some(vec![title, spinner]));
			assert_eq!(
				drawn(&[[479, 16], [480, 16], [575, 39], [576, 39], [565, 300], [565, 512], [
					565, 524
				]]),
				[WHITE, GREEN, GREEN, WHITE, WHITE, GREEN, WHITE],
				"distant patches, flipped: {flipped}"
			);
			// Switching back removes the entire grid, not just the front tile.
			paint(pool.lease(shared).unwrap().unwrap(), GREEN, Some(vec![[0, 0, 1, 1]]));
			assert_eq!(drawn(&TILES), [GREEN; 6], "flipped: {flipped}");
			assert!(pool.state.lock().base.is_none());
		}
	}

	/// Tiles no longer changing keep taking new frames only until that cost a
	/// whole frame; and the surface under the others is never drawn into.
	#[test]
	fn motion_that_moved_on_settles_and_never_draws_into_a_surface_showing() {
		let raw = MTLCreateSystemDefaultDevice().expect("a Metal device");
		let device = Device::open(&raw, Arc::new(Faults::default())).unwrap();
		let shared = device.shared();
		let parent = CAMetalLayer::new();
		let pool = Pool::new(&parent);
		pool.configure(&config([2048, 1024]), &parent);
		let stale = || {
			let published = pool.published.lock();
			published.tiles.iter().filter(|tile| !tile.based).count()
		};
		show(&pool, shared, RED, None);
		show(&pool, shared, RED, Some(vec![[0, 0, 1024, 1024]]));
		assert_eq!(stale(), 4);
		let mut wasted = 0;
		for _ in 0..20 {
			let base = pool.state.lock().base.clone().unwrap();
			let mut lease = pool.lease(shared).unwrap().unwrap();
			assert!(!Arc::ptr_eq(&lease.slot, &base), "drew into a surface on screen");
			lease.tiled = true;
			paint(lease, RED, Some(vec![[2000, 1000, 8, 8]]));
			wasted += stale().saturating_sub(1);
		}
		assert!(wasted <= 8, "{wasted} tiles replaced for nothing");
		assert_eq!(stale(), 1);
	}

	#[test]
	fn a_reused_surface_repairs_all_changes_since_it_last_showed() {
		let (pool, shared) = pool();
		let next = |damage| {
			let mut lease = pool.lease(&shared).unwrap().unwrap();
			lease.set_damage(Some(vec![damage]));
			lease
		};
		let a = [4, 6, 3, 5];
		let b = [56, 39, 7, 8];
		next(a).publish_nested();
		let mut fresh = next(b);
		assert_eq!(fresh.repair_area(), None);
		fresh.publish_nested();
		let mut repair = next(a);
		let areas = repair.repair_area().unwrap();
		assert_eq!(areas.len(), 2);
		assert!(areas.contains(&a) && areas.contains(&b));
		repair.publish_nested();

		// Neither a pending frame nor an abandoned lease can be used as
		// the previous frame, even if its surface was previously valid.
		let pending = next(b);
		let mut ahead = next(a);
		assert_eq!(ahead.repair_area(), None);
		ahead.publish_nested();
		drop(pending);
		let mut reused = next(b);
		assert_eq!(reused.repair_area(), None);
		reused.publish_nested();
		drop(next(a));
		assert_eq!(next(b).repair_area(), None);
	}

	#[test]
	fn overlapping_changes_never_blend_a_pixel_twice() {
		let mut areas = Repair::new();
		// The last change extends the second over the first one's corner.
		let damage = [[1, 1, 3, 3], [2, 8, 4, 2], [5, 2, 2, 7], [0, 0, 0, 4]];
		assert!(accumulate(&mut areas, &damage));
		for y in 0..10 {
			for x in 0..7 {
				let covers = |r: &&[u32; 4]| pixels(clip([x, y, 1, 1], **r)) > 0;
				let count = areas.iter().filter(covers).count();
				assert!(count <= 1);
				if damage.iter().any(|r| covers(&r)) {
					assert_eq!(count, 1, "missed ({x}, {y})");
				}
			}
		}
	}

	#[test]
	fn a_resting_window_keeps_the_surface_on_screen_and_those_out() {
		let (pool, shared) = pool();
		let mut leases: Vec<Lease> = (0..COUNT)
			.map(|_| pool.lease(&shared).unwrap().unwrap())
			.collect();
		leases.remove(0).publish_nested();
		let out = leases.remove(0);
		drop(leases);
		pool.release_spares();
		{
			let state = pool.state.lock();
			assert_eq!(state.slots.len(), 2);
			let kept = |slot: &Arc<Slot>| {
				state
					.slots
					.iter()
					.any(|buffer| Arc::ptr_eq(&buffer.slot, slot))
			};
			assert!(kept(&out.slot));
			let front = state.front.as_ref().expect("a frame showed");
			assert!(kept(front));
		}
		assert!(pool.lease(&shared).unwrap().is_some(), "the next frame makes one again");
	}

	/// Measuring frames keeps no surface a resting window let go of, and
	/// still accounts for the ones the window server took.
	#[test]
	fn a_resting_window_watches_no_surface_it_let_go_of() {
		let (pool, shared) = pool();
		let leases: Vec<Lease> = (0..3)
			.map(|_| pool.lease(&shared).unwrap().unwrap())
			.collect();
		// The window server took the second frame, never the first.
		let watched = leases
			.iter()
			.zip(1..)
			.map(|(lease, frame)| Watch {
				surface: Some(lease.slot.surface.clone()),
				frame,
				taken: frame == 2,
			})
			.collect();
		for lease in leases {
			lease.publish_nested();
		}
		pool.state.lock().watched = watched;
		pool.release_spares();
		let left: Vec<_> = pool
			.state
			.lock()
			.watched
			.iter()
			.map(|watch| (watch.frame, watch.surface.is_some()))
			.collect();
		assert_eq!(left, [(2, false), (3, true)]);
		pool.observe(CACurrentMediaTime());
		assert_eq!(pool.state.lock().settled, 3, "the third replaced the second on screen");
	}

	#[test]
	fn the_surface_on_screen_and_those_out_are_never_leased_again() {
		let (pool, shared) = pool();
		let mut leases: Vec<Lease> = (0..COUNT)
			.map(|_| pool.lease(&shared).unwrap().unwrap())
			.collect();
		assert!(!pool.available());
		assert!(pool.lease(&shared).unwrap().is_none());
		leases.remove(0).publish_nested();
		// The published one is on screen; the others are still drawing.
		assert!(pool.lease(&shared).unwrap().is_none());
		drop(leases.remove(0));
		let again = pool.lease(&shared).unwrap().expect("a returned surface");
		let front = pool.state.lock().front.clone().unwrap();
		assert!(!Arc::ptr_eq(&again.slot, &front));
	}
}
