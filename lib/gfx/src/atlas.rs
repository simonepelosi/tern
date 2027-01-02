//! Glyph atlases: texture-array pages (2048² by default) with shelf packing
//! and page-granular LRU eviction. Each array allocates the top of its first
//! page on demand, then grows to the whole page and toward its page limit as
//! glyphs fill it ([`Sheet::grow`]).
//! Small paths cached in the A8 atlas borrow rows no glyph has taken yet and
//! give them up as soon as a glyph finds no other room: a path without a slot
//! still draws through GPU coverage, a glyph without one is missing.
//! Glyphs use exact level-zero fetches. Scalable image sprites own isolated,
//! mipmapped textures rather than sharing these packed pages.

use std::{
	collections::hash_map::Entry,
	sync::atomic::{AtomicU64, Ordering},
};

#[cfg(any(windows, test))]
use stencil_color::LcdInk;
use stencil_hash::HashMap;
use stencil_math::Rect;

use crate::{
	Filter, Gpu, Layer, Renderer,
	gpu::{self, Format, TextureCopy, TextureDesc, TextureWrite, Uses},
	path::{PathAtlasKey, PathRaster},
	scene::{GlyphFormat, GlyphImage, GlyphKey, GlyphScene, GlyphSource, Scene},
};

/// Atlas page edge in texels.
const PAGE: u32 = 2048;
/// Rows the first page starts with: a few emoji or a window's labels do not
/// hold a whole page (16 MiB of RGBA).
const FIRST_ROWS: u32 = 256;
/// Pages in the A8 atlas.
const MONO_PAGES: u32 = 4;
/// Pages in the RGBA atlas: on Windows it also holds `ClearType` text
/// (`GlyphFormat::Lcd`), four bytes a texel.
const COLOR_PAGES: u32 = if cfg!(windows) { 4 } else { 2 };
/// Most frames between atlas compactions that do not make room.
const MAX_BACKOFF: u64 = 512;
/// Most path keys remembered without a slot ([`Atlas::remember_miss`]).
const MAX_PATH_MISSES: usize = 4096;
/// Scratch buffer capacity retained between atlas upload flushes.
const MAX_SCRATCH_CAP: usize = 512 * 1024;
/// Gaps between new shelves' bitmaps worth filling to save an upload, when
/// they outweigh the bitmaps.
const MAX_GAP_BYTES: usize = 64 * 1024;

/// A newly rasterized glyph or path bitmap waiting to be coalesced and
/// uploaded into its sheet's texture array.
#[derive(Debug)]
struct PendingUpload {
	page:    u32,
	x:       u32,
	y:       u32,
	w:       u32,
	h:       u32,
	stride:  u32,
	is_path: bool,
	data:    Vec<u8>,
}

/// Uploads `items` on `page` into `texture`: directly when there is one item,
/// or coalesced into one tight bounding-box `write_texture` through `scratch`.
fn upload_box(
	gpu: &Gpu,
	texture: &gpu::Texture,
	page: u32,
	bpp: usize,
	items: &[PendingUpload],
	scratch: &mut Vec<u8>,
) {
	match items {
		[] => {},
		[u] => gpu.device.write_texture(
			texture,
			&TextureWrite {
				at:     [u.x, u.y],
				size:   [u.w, u.h],
				layer:  page,
				mip:    0,
				stride: u.stride,
			},
			&u.data,
		),
		many => {
			let mut min_x = u32::MAX;
			let mut min_y = u32::MAX;
			let mut max_x = 0u32;
			let mut max_y = 0u32;
			for u in many {
				min_x = min_x.min(u.x);
				min_y = min_y.min(u.y);
				max_x = max_x.max(u.x + u.w);
				max_y = max_y.max(u.y + u.h);
			}
			let bw = max_x - min_x;
			let bh = max_y - min_y;
			let row_bytes = bw as usize * bpp;
			let total = row_bytes * bh as usize;
			scratch.clear();
			scratch.resize(total, 0);
			for u in many {
				let dx = (u.x - min_x) as usize * bpp;
				let dy = (u.y - min_y) as usize;
				let copy_bytes = u.w as usize * bpp;
				let src_stride = u.stride as usize;
				for row in 0..u.h as usize {
					let src_start = row * src_stride;
					let dst_start = (dy + row) * row_bytes + dx;
					scratch[dst_start..dst_start + copy_bytes]
						.copy_from_slice(&u.data[src_start..src_start + copy_bytes]);
				}
			}
			gpu.device.write_texture(
				texture,
				&TextureWrite {
					at:     [min_x, min_y],
					size:   [bw, bh],
					layer:  page,
					mip:    0,
					stride: row_bytes as u32,
				},
				scratch,
			);
		},
	}
}

/// Uploads `items` (already sorted by `(y, x)`) on `page`, coalescing
/// contiguous horizontal shelf allocations (`next.x == prev.x + prev.w + 1`)
/// into one `write_texture` per run without touching prior shelf contents.
fn upload_runs(
	gpu: &Gpu,
	texture: &gpu::Texture,
	page: u32,
	bpp: usize,
	items: &[PendingUpload],
	scratch: &mut Vec<u8>,
) {
	let mut start = 0;
	while start < items.len() {
		let mut end = start + 1;
		while end < items.len() {
			let prev = &items[end - 1];
			let next = &items[end];
			if next.y == prev.y && next.x == prev.x + prev.w + 1 {
				end += 1;
			} else {
				break;
			}
		}
		upload_box(gpu, texture, page, bpp, &items[start..end], scratch);
		start = end;
	}
}

/// Uploads `items` (sorted by `(y, x)`) of brand-new shelves on `page`, as
/// many whole shelves per bounding box as keep it from being mostly gaps
/// ([`MAX_GAP_BYTES`]). A shelf is never split: the box of its first part
/// could overwrite the other.
fn upload_shelves(
	gpu: &Gpu,
	texture: &gpu::Texture,
	page: u32,
	bpp: usize,
	items: &[PendingUpload],
	scratch: &mut Vec<u8>,
) {
	let (mut start, mut end) = (0, 0);
	let (mut left, mut right, mut used) = (u32::MAX, 0, 0);
	for shelf in items.chunk_by(|a, b| a.y == b.y) {
		let (mut shelf_left, mut shelf_right, mut height, mut shelf_used) = (u32::MAX, 0, 0, 0);
		for u in shelf {
			shelf_left = shelf_left.min(u.x);
			shelf_right = shelf_right.max(u.x + u.w);
			height = height.max(u.h);
			shelf_used += u.w as usize * u.h as usize * bpp;
		}
		if start < end {
			let width = right.max(shelf_right) - left.min(shelf_left);
			let rows = shelf[0].y + height - items[start].y;
			let gaps = width as usize * rows as usize * bpp - (used + shelf_used);
			if gaps > MAX_GAP_BYTES.max(used + shelf_used) {
				upload_box(gpu, texture, page, bpp, &items[start..end], scratch);
				start = end;
				(left, right, used) = (u32::MAX, 0, 0);
			}
		}
		left = left.min(shelf_left);
		right = right.max(shelf_right);
		used += shelf_used;
		end += shelf.len();
	}
	upload_box(gpu, texture, page, bpp, &items[start..], scratch);
}

/// Page size and independent page limits of the two glyph atlases.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AtlasGeometry {
	/// Page edge in texels.
	pub page:        u32,
	/// Maximum pages in the A8 atlas.
	pub mono_pages:  u32,
	/// Maximum pages in the RGBA atlas.
	pub color_pages: u32,
}

impl Default for AtlasGeometry {
	fn default() -> Self {
		Self { page: PAGE, mono_pages: MONO_PAGES, color_pages: COLOR_PAGES }
	}
}

/// Where a glyph lives in an atlas plus its bearings (device px).
#[derive(Copy, Clone, Debug)]
pub struct GlyphSlot {
	/// Array layer (page).
	pub page:   u32,
	/// Texel x.
	pub x:      u32,
	/// Texel y.
	pub y:      u32,
	/// Width in texels.
	pub w:      u32,
	/// Height in texels.
	pub h:      u32,
	/// Bitmap left minus pen x.
	pub left:   i32,
	/// Baseline to bitmap top.
	pub top:    i32,
	/// What its texels hold, and so its atlas ([`GlyphFormat::rgba`]).
	pub format: GlyphFormat,
}

#[derive(Clone, Debug, Default)]
struct Shelf {
	y: u32,
	h: u32,
	x: u32,
}

/// Takes `w` texels of the shortest of `shelves` that holds `h` rows, unless
/// it would waste many.
fn shelve(shelves: &mut [Shelf], w: u32, h: u32, edge: u32) -> Option<(u32, u32)> {
	let s = shelves
		.iter_mut()
		.filter(|s| s.h >= h && s.h <= h + h / 3 + 2 && s.x + w <= edge)
		.min_by_key(|s| s.h)?;
	let x = s.x;
	s.x += w;
	Some((x, s.y))
}

#[derive(Clone, Debug, Default)]
struct Page {
	/// Glyph shelves, stacked down from the top.
	shelves:      Vec<Shelf>,
	/// First row under the glyph shelves.
	next_y:       u32,
	/// First row below every shelf already uploaded in a previous flush:
	/// shelves at `y >= clean_y` are brand new in the current batch and can
	/// coalesce into bounding-box uploads without overwriting older glyphs.
	clean_y:      u32,
	/// Shelves of cached paths, stacked up from the bottom: without them the
	/// page is as if it had held glyphs alone.
	path_shelves: Vec<Shelf>,
	/// Rows the path shelves take.
	path_rows:    u32,
	/// Last frame that drew a glyph of it. Paths do not count: they keep no
	/// page from its eviction.
	last_used:    u64,
}

impl Page {
	/// Shelf-allocates `w x h` (plus a 1 texel gutter) for a glyph on a page
	/// `edge` texels wide and `rows` high. Shelves stack downward, so a page
	/// given more rows keeps its glyphs.
	fn alloc(&mut self, w: u32, h: u32, edge: u32, rows: u32) -> Option<(u32, u32)> {
		let (w, h) = (w + 1, h + 1);
		if let Some(at) = shelve(&mut self.shelves, w, h, edge) {
			return Some(at);
		}
		if self.next_y + self.path_rows + h > rows || w > edge {
			return None;
		}
		let y = self.next_y;
		self.next_y += h;
		self.shelves.push(Shelf { y, h, x: w });
		Some((0, y))
	}

	/// [`Self::alloc`] for a cached path, from the bottom of the page.
	fn alloc_path(&mut self, w: u32, h: u32, edge: u32, rows: u32) -> Option<(u32, u32)> {
		let (w, h) = (w + 1, h + 1);
		if let Some(at) = shelve(&mut self.path_shelves, w, h, edge) {
			return Some(at);
		}
		if self.next_y + self.path_rows + h > rows || w > edge {
			return None;
		}
		self.path_rows += h;
		let y = rows - self.path_rows;
		self.path_shelves.push(Shelf { y, h, x: w });
		Some((0, y))
	}

	fn drop_paths(&mut self) {
		self.path_shelves.clear();
		self.path_rows = 0;
	}
}

/// What a page gave up for a glyph ([`Sheet::alloc`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Freed {
	Nothing,
	/// Its cached paths.
	Paths,
	/// Everything it held.
	Page,
}

/// One texture array (A8 or RGBA), with one layer per page. With no pages
/// a single 1×1 layer keeps the array binding valid.
#[derive(Debug)]
struct Sheet {
	texture:   gpu::Texture,
	format:    Format,
	pages:     Vec<Page>,
	/// Most layers the array grows to; beyond, full pages are evicted.
	max_pages: u32,
	bpp:       u32,
	/// Width of a page, and its height once whole.
	edge:      u32,
	/// Rows the pages have: fewer than `edge` only while there is one.
	rows:      u32,
	/// Last frame in which a placement grew it (0: none yet).
	grown:     u64,
	/// Last frame in which a glyph found no room (0: none yet).
	overflow:  u64,
	/// Last frame that started with a compaction (0: none yet).
	compacted: u64,
	/// Frames from one compaction to the next while they do not make room.
	backoff:   u64,
	/// Newly rasterized uploads buffered during a frame's prepass.
	pending:   Vec<PendingUpload>,
}

/// A `layers`-layer array texture of `format`, each layer `size` texels.
fn array_texture(
	device: &gpu::Device,
	format: Format,
	size: [u32; 2],
	layers: u32,
) -> gpu::Texture {
	device.texture(&TextureDesc {
		layers: Some(layers),
		..TextureDesc::new(
			"glyph atlas",
			format,
			size,
			Uses::SAMPLED | Uses::COPY_DST | Uses::COPY_SRC,
		)
	})
}

impl Sheet {
	/// An empty array that grows up to `max_pages`.
	fn new(device: &gpu::Device, format: Format, edge: u32, max_pages: u32) -> Self {
		Self {
			texture: array_texture(device, format, [1, 1], 1),
			format,
			pages: Vec::new(),
			max_pages,
			bpp: format.texel_bytes(),
			edge,
			// Growing copies in submissions of its own, which D3D11 has a frame
			// wait for once enough are in flight.
			rows: match device.info().api {
				gpu::Api::Direct3D11 => edge,
				_ => FIRST_ROWS.min(edge),
			},
			grown: 0,
			overflow: 0,
			compacted: 0,
			backoff: 1,
			pending: Vec::new(),
		}
	}

	/// Flushes buffered uploads into [`Self::texture`], coalescing brand-new
	/// shelves into few uploads per page ([`upload_shelves`]) and contiguous
	/// horizontal shelf runs into one upload per run.
	fn flush_uploads(&mut self, gpu: &Gpu, scratch: &mut Vec<u8>) {
		if self.pending.is_empty() {
			for page in &mut self.pages {
				page.clean_y = page.next_y;
			}
			return;
		}
		if self.pending.len() == 1 {
			if let Some(u) = self.pending.pop() {
				gpu.device.write_texture(
					&self.texture,
					&TextureWrite {
						at:     [u.x, u.y],
						size:   [u.w, u.h],
						layer:  u.page,
						mip:    0,
						stride: u.stride,
					},
					&u.data,
				);
			}
			for page in &mut self.pages {
				page.clean_y = page.next_y;
			}
			return;
		}
		let mut pending = std::mem::take(&mut self.pending);
		pending.sort_unstable_by_key(|u| (u.page, u.is_path, u.y, u.x));
		let bpp = self.bpp as usize;
		let mut i = 0;
		while i < pending.len() {
			let page = pending[i].page;
			let mut page_end = i + 1;
			while page_end < pending.len() && pending[page_end].page == page {
				page_end += 1;
			}
			let page_items = &pending[i..page_end];
			let path_split = page_items.partition_point(|u| !u.is_path);
			let glyphs = &page_items[..path_split];
			let paths = &page_items[path_split..];
			let clean_y = self.pages.get(page as usize).map_or(0, |p| p.clean_y);
			let new_split = glyphs.partition_point(|u| u.y < clean_y);
			upload_runs(gpu, &self.texture, page, bpp, &glyphs[..new_split], scratch);
			upload_shelves(gpu, &self.texture, page, bpp, &glyphs[new_split..], scratch);
			upload_runs(gpu, &self.texture, page, bpp, paths, scratch);
			i = page_end;
		}
		for page in &mut self.pages {
			page.clean_y = page.next_y;
		}
		if scratch.capacity() > MAX_SCRATCH_CAP {
			scratch.clear();
			scratch.shrink_to(0);
		}
	}

	/// Allocates the first page's top rows, doubles its rows up to a whole
	/// page, then doubles the layers (at most `max_pages`), copying what
	/// exists on the GPU. The copy's submission runs after
	/// the uploads queued so far (they reach the old texture first, then the
	/// copy) and before the frame's work, which samples the new texture
	/// once a canvas rebinds it ([`Atlas::textures`]). The first page gets at
	/// least `need` rows, at most all, and loses its cached paths when it gets
	/// more ([`Atlas::grew`]). Returns whether it grew.
	fn grow(&mut self, gpu: &Gpu, need: u32, scratch: &mut Vec<u8>) -> bool {
		self.grow_up_to(gpu, need, self.max_pages, scratch)
	}

	/// Like [`Self::grow`], capping layer count at `max_layers`.
	fn grow_up_to(&mut self, gpu: &Gpu, need: u32, max_layers: u32, scratch: &mut Vec<u8>) -> bool {
		let old = self.pages.len() as u32;
		let cap = max_layers.min(self.max_pages);
		let (layers, rows) = if old == 0 {
			(1, self.rows.max(need).min(self.edge))
		} else if self.rows < self.edge {
			(old, (self.rows * 2).max(need).min(self.edge))
		} else if old < cap {
			((old * 2).min(cap), self.rows)
		} else {
			return false;
		};
		if (layers, rows) == (old, self.rows) {
			return false;
		}
		tracing::debug!(from = old, to = layers, rows, format = ?self.format, "growing the glyph atlas");
		let texture = array_texture(&gpu.device, self.format, [self.edge, rows], layers);
		// No room for more pages: the ones it has stay, and evict as full ones
		// do.
		if texture.is_void() {
			return false;
		}
		if old != 0 {
			if !self.pending.is_empty() {
				self.flush_uploads(gpu, scratch);
			}
			let mut commands = gpu.device.commands();
			commands.copy(&TextureCopy {
				src:       &self.texture,
				src_at:    [0, 0],
				dst:       &texture,
				dst_at:    [0, 0],
				size:      [self.edge, self.rows],
				layers:    old,
				dst_layer: 0,
			});
			gpu.device.submit([commands], None);
		}
		if rows != self.rows {
			// The old bottom is now in the way of the glyph shelves.
			for page in &mut self.pages {
				page.drop_paths();
			}
		}
		self.texture = texture;
		self.rows = rows;
		self.pages.resize_with(layers as usize, Page::default);
		true
	}

	/// Gives the first page the rows that glyphs of `sizes`, placed next and
	/// in this order, take: growing step by step meanwhile would submit a
	/// copy at each.
	fn reserve(
		&mut self,
		gpu: &Gpu,
		sizes: impl Iterator<Item = (u32, u32)>,
		scratch: &mut Vec<u8>,
	) {
		if !self.pages.is_empty() && self.rows == self.edge {
			return;
		}
		let mut page = self.pages.first().cloned().unwrap_or_default();
		let free = self.rows - page.path_rows;
		page.drop_paths();
		let mut need = 0;
		for (w, h) in sizes {
			if page.alloc(w, h, self.edge, self.edge).is_none() {
				need = self.edge;
				break;
			}
			need = page.next_y;
		}
		if need > 0 && (self.pages.is_empty() || need > free) {
			self.grow(gpu, need.next_power_of_two(), scratch);
		}
	}

	/// Replaces all pages with the empty binding. Keeps the cleared pages
	/// usable if even that allocation fails. Returns whether it shrank.
	fn shrink(&mut self, gpu: &Gpu) -> bool {
		if self.pages.is_empty() {
			return false;
		}
		let empty = Self::new(&gpu.device, self.format, self.edge, self.max_pages);
		if empty.texture.is_void() {
			return false;
		}
		tracing::debug!(from = self.pages.len(), format = ?self.format, "shrinking the glyph atlas");
		*self = empty;
		true
	}

	/// Starts `frame`. Right after a frame in which a glyph found no room,
	/// empties every page, so this frame packs the glyphs it draws instead of
	/// finding them pinned again: eviction takes whole pages, and once a
	/// frame's glyphs are scattered over every page (each page holding some
	/// that a later frame drew there) no page can go, however little of it
	/// is in use. A compaction whose own frame still runs out of room (its
	/// glyphs do not fit even packed) doubles the wait before the next.
	/// Returns whether the pages were emptied.
	fn begin_frame(&mut self, frame: u64) -> bool {
		let overflowed = self.overflow != 0 && self.overflow + 1 == frame;
		if self.compacted != 0 && self.compacted + 1 == frame {
			self.backoff = if overflowed {
				(self.backoff * 2).min(MAX_BACKOFF)
			} else {
				1
			};
		}
		if !overflowed || frame < self.compacted + self.backoff {
			return false;
		}
		for page in &mut self.pages {
			*page = Page::default();
		}
		self.compacted = frame;
		true
	}

	/// Pages and rows allocated: a change replaced the texture.
	const fn extent(&self) -> (usize, u32) {
		(self.pages.len(), self.rows)
	}

	/// Pages cached paths may use: all but the last, unless it is the only one.
	fn path_pages(&self) -> u32 {
		self.max_pages.saturating_sub(1).max(1)
	}

	/// Rows to grow the first page to for `h` more in `frame`. A second growth
	/// in one frame takes the whole page: a run of new glyphs no batch
	/// announced ([`Self::reserve`]) copies a few times at most.
	fn rows_for(&self, h: u32, frame: u64) -> u32 {
		if self.grown == frame {
			return self.edge;
		}
		let used = self
			.pages
			.first()
			.map_or(0, |page| page.next_y + page.path_rows);
		(used + h + 1).min(self.edge).next_power_of_two()
	}

	/// Allocates `w x h` for a glyph, growing the array when full
	/// ([`Self::grow`]) and, once it cannot, taking the rows of a page's cached
	/// paths, else evicting the least recently used page not touched in
	/// `frame`. Returns the slot and what its page gave up.
	fn alloc(
		&mut self,
		gpu: &Gpu,
		w: u32,
		h: u32,
		frame: u64,
		scratch: &mut Vec<u8>,
	) -> Option<(u32, u32, u32, Freed)> {
		let mut from = 0;
		loop {
			for (i, p) in self.pages.iter_mut().enumerate().skip(from) {
				if let Some((x, y)) = p.alloc(w, h, self.edge, self.rows) {
					p.last_used = frame;
					return Some((i as u32, x, y, Freed::Nothing));
				}
			}
			// Only new pages can take it, once the first has all its rows.
			from = if self.rows < self.edge {
				0
			} else {
				self.pages.len()
			};
			if !self.grow(gpu, self.rows_for(h, frame), scratch) {
				break;
			}
			self.grown = frame;
		}
		// Flush pending writes before reclaiming path rows or evicting a page so
		// earlier uploads land in strict placement order.
		if !self.pending.is_empty() {
			self.flush_uploads(gpu, scratch);
		}
		// Also on a page in use this frame: no plan has read a path's slot yet,
		// as a frame places all its glyphs before it plans. Frames submitted
		// earlier sample what the page held then, as after an eviction.
		for (i, p) in self.pages.iter_mut().enumerate() {
			if p.path_rows > 0 && p.next_y + h < self.rows {
				p.drop_paths();
				p.last_used = frame;
				let (x, y) = p.alloc(w, h, self.edge, self.rows)?;
				return Some((i as u32, x, y, Freed::Paths));
			}
		}
		// Too tall for a page that could not grow: emptying one would not help.
		if h >= self.rows {
			return None;
		}
		let (victim, _) = self
			.pages
			.iter()
			.enumerate()
			.filter(|(_, p)| p.last_used < frame)
			.min_by_key(|(_, p)| p.last_used)?;
		let page = &mut self.pages[victim];
		*page = Page { last_used: frame, ..Page::default() };
		let (x, y) = page.alloc(w, h, self.edge, self.rows)?;
		Some((victim as u32, x, y, Freed::Page))
	}

	/// Allocates `w x h` for a cached path in the free rows of the pages paths
	/// may use ([`Self::path_pages`]), growing the array up to those but
	/// evicting nothing.
	fn alloc_path(
		&mut self,
		gpu: &Gpu,
		w: u32,
		h: u32,
		frame: u64,
		scratch: &mut Vec<u8>,
	) -> Option<(u32, u32, u32)> {
		let cap = self.path_pages();
		loop {
			for (i, p) in self.pages.iter_mut().take(cap as usize).enumerate() {
				if let Some((x, y)) = p.alloc_path(w, h, self.edge, self.rows) {
					return Some((i as u32, x, y));
				}
			}
			if !self.grow_up_to(gpu, self.rows_for(h, frame), cap, scratch) {
				return None;
			}
			self.grown = frame;
		}
	}
}

/// A frame's glyph misses, gathered for batched rasterization. Collects the
/// misses (through `collect`) only when placement encounters its first miss.
pub struct GlyphPass<'a> {
	source:  &'a mut dyn GlyphSource,
	collect: Option<&'a mut dyn FnMut(&mut Atlas)>,
}

impl<'a> GlyphPass<'a> {
	/// A pass over `source`, collecting the frame's misses with `collect` when
	/// the source can rasterize them in parallel.
	pub(crate) fn new(
		source: &'a mut dyn GlyphSource,
		collect: &'a mut dyn FnMut(&mut Atlas),
	) -> Self {
		let collect = source.supports_parallel_rasterization().then_some(collect);
		Self { source, collect }
	}

	/// A pass over `source` that never collects, for test preparations.
	#[cfg(test)]
	pub(crate) const fn serial(source: &'a mut dyn GlyphSource) -> Self {
		Self { source, collect: None }
	}

	/// Rasterizes `key`, or takes the scene the GPU draws it from, collecting
	/// (and rasterizing the batch) on the first miss if collecting. Another
	/// page eviction can expose misses after collection.
	fn rasterize(&mut self, gpu: &Gpu, atlas: &mut Atlas, key: GlyphKey) -> Option<Miss> {
		if let Some(collect) = self.collect.take() {
			collect(atlas);
			atlas.rasterize_queued(self.source);
			atlas.reserve_batch(gpu);
		}
		let batched = atlas.batch_keys.remove(&key);
		if let Some(scene) = self.source.scene(key) {
			return Some(Miss::Scene(Box::new(scene)));
		}
		match batched {
			Some(at) => atlas.batch[at].1.take(),
			None => self.source.rasterize(key),
		}
		.map(Miss::Image)
	}
}

/// What fills a missed glyph's slot.
enum Miss {
	/// A bitmap uploaded from memory.
	Image(GlyphImage),
	/// A scene the GPU draws into the slot ([`Painter::paint`]).
	Scene(Box<GlyphScene>),
}

/// Painter atlas pages: a glyph scene draws no glyph runs, so the painter's
/// own atlas stays at its smallest.
const PAINTER_ATLAS: AtlasGeometry =
	AtlasGeometry { page: 16, mono_pages: 1, color_pages: 1 };

/// A color matrix (straight RGBA rows, bias last) that keeps alpha and
/// makes the color white: premultiplied, every channel is the alpha, so an
/// A8 target keeps the coverage.
const WHITE: [[f32; 5]; 4] =
	[[0.0, 0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 0.0, 1.0], [
		0.0, 0.0, 0.0, 1.0, 0.0,
	]];

/// Where a rasterized monochrome path lives in the A8 atlas, plus its device-px
/// origin relative to the path transform's translation.
#[derive(Copy, Clone, Debug)]
pub struct PathSlot {
	pub page: u32,
	pub x:    u32,
	pub y:    u32,
	pub w:    u32,
	pub h:    u32,
	pub ox:   i32,
	pub oy:   i32,
}

/// A path atlas key as the frame's prepass left it ([`Atlas::lookup_path`]).
#[derive(Copy, Clone, Debug)]
pub enum PathLookup {
	Placed(PathSlot),
	/// Covers nothing.
	Empty,
	/// Draws through GPU path coverage; asking for it again would not help.
	Uncached,
	/// Not asked for yet, or since room may have appeared.
	Absent,
}

/// Why a path has no slot.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum PathMiss {
	/// Covers nothing.
	Empty,
	/// Not one the atlas takes ([`PathRaster::Skip`]).
	Skip,
	/// Found no room. Forgotten once some may have appeared
	/// ([`Atlas::retry_paths`]).
	Full,
}

/// Glyph cache over the A8 and RGBA atlases, filled lazily from a
/// [`GlyphSource`].
#[derive(Debug)]
pub struct Atlas {
	/// Globally unique monotonic identifier of this atlas instance.
	id:             u64,
	mono:           Sheet,
	color:          Sheet,
	glyphs:         HashMap<u64, Option<GlyphSlot>>,
	/// Paths cached in the A8 atlas.
	paths:          HashMap<PathAtlasKey, PathSlot>,
	/// Paths asked for that have no slot.
	path_misses:    HashMap<PathAtlasKey, PathMiss>,
	/// Keys of the glyphs whose CPU rasters are pending in [`Self::batch`],
	/// each its index there. Slots and uploads happen only when `get` visits
	/// them.
	batch_keys:     HashMap<GlyphKey, usize>,
	/// Rasters gathered for a batch, `None` until a source fills it: the
	/// counterpart of [`Self::batch_keys`], indexed by its values.
	batch:          Vec<(GlyphKey, Option<GlyphImage>)>,
	/// Bumped whenever placed glyphs or paths move or vanish (page eviction,
	/// rows taken back from paths, clear): slots read under one epoch stay
	/// valid while it lasts.
	epoch:          u64,
	/// Bumped whenever a sheet's texture is replaced: bindings made under an
	/// earlier count sample the old textures.
	textures:       u64,
	/// Glyphs that found no room (every page in use this frame) so far.
	unplaced:       u64,
	/// Draws [`GlyphScene`]s for their slots, made on the first one.
	painter:        Option<Box<Painter>>,
	/// Whether newly rasterized bitmaps are buffered into each sheet's
	/// `pending` list until [`Self::finish_uploads`].
	batching:       bool,
	/// Reusable CPU scratch buffer for coalescing pending uploads into one
	/// `write_texture` call.
	upload_scratch: Vec<u8>,
	/// The variants the source named for each grayscale glyph and LCD ink
	/// bucket. Also holds failed placements until planning has seen them.
	#[cfg(any(windows, test))]
	subpixel:       HashMap<(GlyphKey, LcdInk), GlyphKey>,
	#[cfg(test)]
	lookups:        usize,
}

/// A glyph key as the frame's prepass left it ([`Atlas::lookup`]).
#[derive(Copy, Clone, Debug)]
pub enum Lookup {
	/// Placed in this slot.
	Placed(GlyphSlot),
	/// No ink: nothing to draw.
	Inkless,
	/// Found no room (or was never looked up).
	Absent,
}

/// Pages per atlas a [`PageSet`] can name.
const SET_PAGES: u32 = 32;

/// A set of atlas pages (A8 pages in the low half, RGBA in the high half),
/// for marking the pages of glyph slots read in an earlier frame as used.
pub type PageSet = u64;

impl GlyphSlot {
	/// This slot's page as a [`PageSet`], `None` beyond what one can name.
	pub const fn page_set(&self) -> Option<PageSet> {
		if self.page >= SET_PAGES {
			return None;
		}
		Some(1 << (self.page + if self.format.rgba() { SET_PAGES } else { 0 }))
	}
}

impl Atlas {
	/// Creates two empty arrays. Each grows independently up to `geo`'s
	/// page limit as glyphs of its format arrive.
	pub fn new(device: &gpu::Device, geo: AtlasGeometry) -> Self {
		static NEXT_ID: AtomicU64 = AtomicU64::new(1);
		let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
		let caps = device.caps();
		let edge = geo.page.clamp(16, caps.max_texture_size);
		let sheet =
			|format, pages: u32| Sheet::new(device, format, edge, pages.clamp(1, caps.max_layers));
		Self {
			id,
			mono: sheet(Format::R8, geo.mono_pages),
			color: sheet(Format::Rgba8, geo.color_pages),
			glyphs: HashMap::default(),
			paths: HashMap::default(),
			path_misses: HashMap::default(),
			batch_keys: HashMap::default(),
			batch: Vec::new(),
			epoch: 0,
			textures: 0,
			unplaced: 0,
			painter: None,
			batching: false,
			upload_scratch: Vec::new(),
			#[cfg(any(windows, test))]
			subpixel: HashMap::default(),
			#[cfg(test)]
			lookups: 0,
		}
	}

	/// Texel bytes of both arrays, including the 1×1 bindings when empty.
	pub fn bytes(&self) -> u64 {
		self.mono.texture.bytes() + self.color.texture.bytes()
	}

	/// Forgets every glyph and releases both arrays' pages under memory
	/// pressure. Later frames allocate pages again on demand. Between frames.
	pub fn shrink(&mut self, gpu: &Gpu) {
		self.clear();
		let mono = self.mono.shrink(gpu);
		let color = self.color.shrink(gpu);
		if mono || color {
			self.textures += 1;
		}
	}

	/// Forgets every glyph (a new key space, e.g. a new font system).
	pub fn clear(&mut self) {
		tracing::debug!(glyphs = self.glyphs.len(), "clearing the glyph atlas");
		self.batching = false;
		self.glyphs.clear();
		self.paths.clear();
		self.path_misses.clear();
		#[cfg(any(windows, test))]
		self.subpixel.clear();
		self.epoch += 1;
		for sheet in [&mut self.mono, &mut self.color] {
			sheet.pending.clear();
			for page in &mut sheet.pages {
				*page = Page::default();
			}
		}
	}

	/// Globally unique monotonic identifier of this atlas instance.
	pub const fn id(&self) -> u64 {
		self.id
	}

	/// The current epoch: slots read under an earlier one may be stale.
	pub const fn epoch(&self) -> u64 {
		self.epoch
	}

	/// Counts the sheets' texture replacements: bindings of the textures
	/// made under another count are stale.
	pub const fn textures(&self) -> u64 {
		self.textures
	}

	/// How many lookups so far found no room for their glyph.
	pub const fn unplaced(&self) -> u64 {
		self.unplaced
	}

	/// Whether some glyph found no room in `frame`.
	pub const fn overflowed(&self, frame: u64) -> bool {
		frame != 0 && (self.mono.overflow == frame || self.color.overflow == frame)
	}

	/// Starts `frame`: compacts each atlas that ran out of room in the frame
	/// before ([`Sheet::begin_frame`]), forgetting its glyphs (a new epoch).
	pub fn begin_frame(&mut self, frame: u64) {
		for rgba in [false, true] {
			let sheet = if rgba {
				&mut self.color
			} else {
				&mut self.mono
			};
			let compacted = sheet.begin_frame(frame);
			#[cfg(any(windows, test))]
			let failed_last_frame = frame > 1 && sheet.overflow == frame - 1;
			if compacted {
				tracing::debug!(rgba, "compacting the glyph atlas: the last frame ran out of room");
				self
					.glyphs
					.retain(|_, slot| slot.is_none_or(|slot| slot.format.rgba() != rgba));
				if !rgba {
					self.paths.clear();
					self.retry_paths();
				}
				self.epoch += 1;
			}
			#[cfg(any(windows, test))]
			if rgba {
				if compacted {
					self.subpixel.clear();
				} else if failed_last_frame {
					// When compaction backs off, discard last frame's failed
					// placements.
					self
						.subpixel
						.retain(|_, variant| self.glyphs.contains_key(&variant.0));
				}
			}
		}
	}

	/// Marks `pages` used in `frame` (not evictable until the next frame),
	/// as [`Self::get`] does for the pages of the slots it returns.
	pub fn touch(&mut self, pages: PageSet, frame: u64) {
		let mut rest = pages;
		while rest != 0 {
			let bit = rest.trailing_zeros();
			rest &= rest - 1;
			let (sheet, page) = if bit >= SET_PAGES {
				(&mut self.color, bit - SET_PAGES)
			} else {
				(&mut self.mono, bit)
			};
			if let Some(p) = sheet.pages.get_mut(page as usize) {
				p.last_used = frame;
			}
		}
	}

	/// The A8 array (binding 4).
	pub const fn mono(&self) -> &gpu::Texture {
		&self.mono.texture
	}

	/// Follows a sheet that may have grown since it had `before`
	/// ([`Sheet::extent`]): new rows end the slots of the first page's cached
	/// paths ([`Sheet::grow_up_to`]).
	fn grew(&mut self, rgba: bool, before: (usize, u32)) {
		let now = if rgba {
			self.color.extent()
		} else {
			self.mono.extent()
		};
		if now == before {
			return;
		}
		self.textures += 1;
		if rgba {
			return;
		}
		if now.1 != before.1 {
			self.forget_paths(0, None);
		}
		self.retry_paths();
	}

	/// Forgets the cached paths of A8 page `page`, which dropped them, and
	/// remembers them as a `miss`, if any.
	fn forget_paths(&mut self, page: u32, miss: Option<PathMiss>) {
		let before = self.paths.len();
		let misses = &mut self.path_misses;
		self.paths.retain(|&key, slot| {
			if slot.page != page {
				return true;
			}
			if let Some(miss) = miss {
				remember_miss(misses, key, miss);
			}
			false
		});
		if self.paths.len() != before {
			self.epoch += 1;
		}
	}

	/// Lets paths that found no room be asked for again.
	fn retry_paths(&mut self) {
		self.path_misses.retain(|_, miss| *miss != PathMiss::Full);
	}

	/// What [`Self::get_path`] did with `key`, read-only during planning.
	pub(crate) fn lookup_path(&self, key: PathAtlasKey) -> PathLookup {
		if let Some(&slot) = self.paths.get(&key) {
			return PathLookup::Placed(slot);
		}
		match self.path_misses.get(&key) {
			Some(PathMiss::Empty) => PathLookup::Empty,
			Some(PathMiss::Skip | PathMiss::Full) => PathLookup::Uncached,
			None => PathLookup::Absent,
		}
	}

	/// Looks up or rasterizes a small monochrome path into the A8 atlas, where
	/// it takes no room from glyphs. Only after the frame's glyphs are placed
	/// ([`Sheet::alloc`]).
	pub fn get_path(
		&mut self,
		gpu: &Gpu,
		key: PathAtlasKey,
		rasterize: impl FnOnce(u32) -> PathRaster,
		frame: u64,
	) -> PathLookup {
		let known = self.lookup_path(key);
		if !matches!(known, PathLookup::Absent) {
			return known;
		}
		// Two border texels and the gutter must fit too.
		let max_dim = self.mono.edge.saturating_sub(3).min(128);
		let r = match rasterize(max_dim) {
			PathRaster::Skip => {
				remember_miss(&mut self.path_misses, key, PathMiss::Skip);
				return PathLookup::Uncached;
			},
			PathRaster::Empty => {
				remember_miss(&mut self.path_misses, key, PathMiss::Empty);
				return PathLookup::Empty;
			},
			PathRaster::Raster(r) => r,
		};
		let extent = self.mono.extent();
		let placed = self
			.mono
			.alloc_path(gpu, r.w, r.h, frame, &mut self.upload_scratch);
		self.grew(false, extent);
		let Some((page, x, y)) = placed else {
			remember_miss(&mut self.path_misses, key, PathMiss::Full);
			return PathLookup::Uncached;
		};
		if self.batching {
			self.mono.pending.push(PendingUpload {
				page,
				x,
				y,
				w: r.w,
				h: r.h,
				stride: r.w,
				is_path: true,
				data: r.data,
			});
		} else {
			gpu.device.write_texture(
				&self.mono.texture,
				&TextureWrite {
					at:     [x, y],
					size:   [r.w, r.h],
					layer:  page,
					mip:    0,
					stride: r.w,
				},
				&r.data,
			);
		}
		let slot = PathSlot { page, x, y, w: r.w, h: r.h, ox: r.ox, oy: r.oy };
		self.paths.insert(key, slot);
		PathLookup::Placed(slot)
	}

	/// The RGBA array (binding 5).
	pub const fn color(&self) -> &gpu::Texture {
		&self.color.texture
	}

	#[cfg(test)]
	pub(crate) const fn lookups(&self) -> usize {
		self.lookups
	}

	/// Queues a scene's absent glyphs through [`Self::queue_raster`].
	pub(crate) fn queue_scene(&mut self, scene: &Scene) {
		for run in scene.glyph_runs() {
			for glyph in run.glyphs {
				self.queue_raster(glyph.key);
			}
		}
	}

	/// Queues an absent glyph once, without touching or allocating atlas pages.
	fn queue_raster(&mut self, key: GlyphKey) {
		if self.glyphs.contains_key(&key.0) {
			return;
		}
		let next = self.batch.len();
		if let Entry::Vacant(entry) = self.batch_keys.entry(key) {
			entry.insert(next);
			self.batch.push((key, None));
		}
	}

	/// Rasterizes the queued keys through `source`, unless there are too few:
	/// short runs do not pay for a dispatch, so below 32 it clears them
	/// instead, letting [`Self::get`] rasterize each on its own.
	fn rasterize_queued(&mut self, source: &mut dyn GlyphSource) {
		if self.batch.len() >= 32 {
			let _span =
				tracing::trace_span!("glyph_raster_batch", glyphs = self.batch.len()).entered();
			source.rasterize_batch(&mut self.batch);
		} else {
			self.clear_rasters();
		}
	}

	/// Gives each atlas's first page the rows the batch's rasters take
	/// ([`Sheet::reserve`]).
	fn reserve_batch(&mut self, gpu: &Gpu) {
		for rgba in [false, true] {
			let (sheet, scratch) = if rgba {
				(&mut self.color, &mut self.upload_scratch)
			} else {
				(&mut self.mono, &mut self.upload_scratch)
			};
			let most = sheet.edge - 1;
			let sizes = self
				.batch
				.iter()
				.filter_map(|(_, image)| image.as_ref())
				.filter(|image| image.format.rgba() == rgba && image.width > 0 && image.height > 0)
				.map(|image| (image.width.min(most), image.height.min(most)));
			let before = sheet.extent();
			sheet.reserve(gpu, sizes, scratch);
			self.grew(rgba, before);
		}
	}

	/// Buffers subsequent glyph and path bitmap uploads until
	/// [`Self::finish_uploads`], coalescing brand-new shelves and contiguous
	/// horizontal shelf runs into fewer `write_texture` calls.
	pub(crate) const fn begin_uploads(&mut self) {
		self.batching = true;
	}

	/// Flushes buffered glyph and path bitmap uploads, stops batching, and
	/// drops every pending CPU raster.
	pub(crate) fn finish_uploads(&mut self, gpu: &Gpu) {
		self.batching = false;
		self.mono.flush_uploads(gpu, &mut self.upload_scratch);
		self.color.flush_uploads(gpu, &mut self.upload_scratch);
		self.clear_rasters();
	}

	/// Drops every pending raster and its key.
	pub(crate) fn clear_rasters(&mut self) {
		self.batch_keys.clear();
		self.batch.clear();
	}

	/// What [`Self::get`] did with `key`, read-only (planning after the
	/// frame's glyph prepass).
	pub fn lookup(&self, key: GlyphKey) -> Lookup {
		match self.glyphs.get(&key.0) {
			Some(Some(slot)) => Lookup::Placed(*slot),
			Some(None) => Lookup::Inkless,
			None => Lookup::Absent,
		}
	}

	/// Places the subpixel variant of grayscale glyph `key` for text in
	/// `ink` as [`Self::get`] places a key, when the source names one
	/// ([`GlyphSource::subpixel`]).
	#[cfg(any(windows, test))]
	pub(crate) fn get_subpixel(
		&mut self,
		gpu: &Gpu,
		glyphs: &mut GlyphPass<'_>,
		key: GlyphKey,
		ink: LcdInk,
		frame: u64,
	) -> Option<GlyphSlot> {
		let variant = match self.subpixel.entry((key, ink)) {
			Entry::Occupied(entry) => *entry.get(),
			Entry::Vacant(entry) => *entry.insert(glyphs.source.subpixel(key, ink)?),
		};
		self.get(gpu, glyphs, variant, frame)
	}

	/// What [`Self::get_subpixel`] did with `key` and `ink`, read-only:
	/// `None` when the source named no variant.
	#[cfg(any(windows, test))]
	pub(crate) fn lookup_subpixel(&self, key: GlyphKey, ink: LcdInk) -> Option<Lookup> {
		self
			.subpixel
			.get(&(key, ink))
			.map(|&variant| self.lookup(variant))
	}

	/// Looks up (rasterizing and uploading on a miss) the slot for `key`.
	/// `None` for inkless glyphs or when every page is in use this frame.
	pub fn get(
		&mut self,
		gpu: &Gpu,
		glyphs: &mut GlyphPass<'_>,
		key: GlyphKey,
		frame: u64,
	) -> Option<GlyphSlot> {
		#[cfg(test)]
		{
			self.lookups += 1;
		}
		if let Some(entry) = self.glyphs.get(&key.0) {
			let slot = (*entry)?;
			let sheet = if slot.format.rgba() {
				&mut self.color
			} else {
				&mut self.mono
			};
			sheet.pages[slot.page as usize].last_used = frame;
			return Some(slot);
		}
		let Some(miss) = glyphs.rasterize(gpu, self, key) else {
			self.glyphs.insert(key.0, None);
			return None;
		};
		let (width, height, left, top, format) = match &miss {
			Miss::Image(img) => (img.width, img.height, img.left, img.top, img.format),
			Miss::Scene(glyph) => {
				let format = if glyph.color {
					GlyphFormat::Color
				} else {
					GlyphFormat::Mask
				};
				(glyph.width, glyph.height, glyph.left, glyph.top, format)
			},
		};
		if width == 0 || height == 0 {
			self.glyphs.insert(key.0, None);
			return None;
		}
		let rgba = format.rgba();
		let sheet = if rgba {
			&mut self.color
		} else {
			&mut self.mono
		};
		let (w, h) = (width.min(sheet.edge - 1), height.min(sheet.edge - 1));
		// A bitmap's row bytes; a scene has none.
		let stride = match &miss {
			Miss::Image(img) => {
				let stride = width.checked_mul(sheet.bpp);
				let bytes = stride.and_then(|s| (s as usize).checked_mul(height as usize));
				let Some(stride) = stride.filter(|_| bytes.is_some_and(|n| img.data.len() >= n)) else {
					self.glyphs.insert(key.0, None);
					return None;
				};
				stride
			},
			Miss::Scene(_) => 0,
		};
		if w == 0 || h == 0 {
			self.glyphs.insert(key.0, None);
			return None;
		}
		let (sheet, scratch) = if rgba {
			(&mut self.color, &mut self.upload_scratch)
		} else {
			(&mut self.mono, &mut self.upload_scratch)
		};
		let extent = sheet.extent();
		let placed = sheet.alloc(gpu, w, h, frame, scratch);
		self.grew(rgba, extent);
		let (sheet, scratch) = if rgba {
			(&mut self.color, &mut self.upload_scratch)
		} else {
			(&mut self.mono, &mut self.upload_scratch)
		};
		let Some((page, x, y, freed)) = placed else {
			sheet.overflow = frame;
			if self.unplaced == 0 {
				tracing::warn!(
					width = w,
					height = h,
					rgba,
					"no room in the glyph atlas: every page is in use"
				);
			}
			self.unplaced += 1;
			return None;
		};
		match miss {
			Miss::Image(img) => {
				if self.batching {
					sheet.pending.push(PendingUpload {
						page,
						x,
						y,
						w,
						h,
						stride,
						is_path: false,
						data: img.data,
					});
				} else {
					gpu.device.write_texture(
						&sheet.texture,
						&TextureWrite { at: [x, y], size: [w, h], layer: page, mip: 0, stride },
						&img.data,
					);
					sheet.pages[page as usize].clean_y = sheet.pages[page as usize].next_y;
				}
			},
			Miss::Scene(glyph) => {
				if !sheet.pending.is_empty() {
					sheet.flush_uploads(gpu, scratch);
				}
				let painter = self
					.painter
					.get_or_insert_with(|| Box::new(Painter::new(gpu)));
				let sheet = if rgba {
					&mut self.color
				} else {
					&mut self.mono
				};
				painter.paint(gpu, *glyph, &sheet.texture, page, [x, y], [w, h]);
				sheet.pages[page as usize].clean_y = sheet.pages[page as usize].next_y;
			},
		}
		match freed {
			Freed::Nothing => {},
			Freed::Paths => {
				tracing::debug!(page, "taking cached paths' rows for a glyph");
				// Not to be asked for again right away: they would take what the
				// next glyph needs, and each round costs an epoch.
				self.forget_paths(page, Some(PathMiss::Full));
			},
			Freed::Page => {
				tracing::debug!(page, rgba, "evicting a glyph atlas page");
				#[cfg(any(windows, test))]
				if rgba {
					// Only evict aliases of this page, not failures planning has yet
					// to see.
					self.subpixel.retain(
						|_, variant| !matches!(self.glyphs.get(&variant.0), Some(Some(slot)) if slot.page == page),
					);
				}
				self
					.glyphs
					.retain(|_, s| s.is_none_or(|s| s.format.rgba() != rgba || s.page != page));
				self.epoch += 1;
				if !rgba {
					self.forget_paths(page, None);
					if page < self.mono.path_pages() {
						self.retry_paths();
					}
				}
			},
		}
		let slot = GlyphSlot { page, x, y, w, h, left, top, format };
		self.glyphs.insert(key.0, Some(slot));
		Some(slot)
	}
}

/// Remembers why the path `key` has no slot, so that it is not rasterized
/// again just to find out. Full of old keys, the memory starts over.
fn remember_miss(misses: &mut HashMap<PathAtlasKey, PathMiss>, key: PathAtlasKey, miss: PathMiss) {
	if misses.len() >= MAX_PATH_MISSES {
		misses.clear();
	}
	misses.insert(key, miss);
}

/// Draws [`GlyphScene`]s into atlas slots: a renderer of its own and, per
/// atlas format, one target every glyph draws into the top-left corner of,
/// a power of two on each side that grows to the largest glyph seen, so a
/// run of new glyphs allocates no texture per glyph.
#[derive(Debug)]
struct Painter {
	renderer: Renderer,
	/// The RGBA target.
	color:    Option<gpu::Texture>,
	/// The A8 target.
	mono:     Option<gpu::Texture>,
}

impl Painter {
	fn new(gpu: &Gpu) -> Self {
		Self {
			renderer: Renderer::with_atlas_geometry(gpu, PAINTER_ATLAS),
			color:    None,
			mono:     None,
		}
	}

	/// Draws `glyph` and copies its `size` texels into `page` of the atlas
	/// array `dst` at `at`, in one submission after the uploads queued so
	/// far: no texel visits the CPU. A glyph for the A8 atlas is drawn
	/// white ([`WHITE`]) into an A8 target, which keeps its alpha.
	fn paint(
		&mut self,
		gpu: &Gpu,
		glyph: GlyphScene,
		dst: &gpu::Texture,
		page: u32,
		at: [u32; 2],
		size: [u32; 2],
	) {
		let _span = tracing::trace_span!("glyph_scene", width = size[0], height = size[1]).entered();
		let mut scene = glyph.scene;
		let (format, target) = if glyph.color {
			(Format::Rgba8, &mut self.color)
		} else {
			let mut layer = Layer::new(Rect::new(0.0, 0.0, size[0] as f32, size[1] as f32));
			layer.filters.push(Filter::ColorMatrix(WHITE));
			let mut white = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			white.push_layer(layer);
			white.append(&mut scene);
			white.pop_layer();
			scene = white;
			(Format::R8, &mut self.mono)
		};
		let max = gpu.device.caps().max_texture_size;
		let fits = |t: &gpu::Texture| {
			let [w, h] = t.size();
			size[0] <= w && size[1] <= h
		};
		if !target.as_ref().is_some_and(fits) {
			let old = target.as_ref().map_or([0; 2], |t| t.size());
			let edge = |i: usize| size[i].next_power_of_two().max(old[i]).min(max);
			tracing::debug!(width = edge(0), height = edge(1), ?format, "glyph painter target");
			*target = Some(gpu.device.texture(&TextureDesc::new(
				"glyph painter target",
				format,
				[edge(0), edge(1)],
				Uses::TARGET | Uses::COPY_SRC,
			)));
		}
		let Some(target) = target else {
			return;
		};
		let copy = TextureCopy {
			src: target,
			src_at: [0, 0],
			dst,
			dst_at: at,
			size,
			layers: 1,
			dst_layer: page,
		};
		self.renderer.paint_glyph(gpu, &scene, &copy);
	}
}

#[cfg(test)]
mod tests {
	use std::{cell::Cell, ops::Range};

	use stencil_color::Rgb8;
	use stencil_math::{Mat2, Vec2};
	use stencil_path::{FillRule, PathBuilder};

	use super::*;
	use crate::path::{RasterizedPath, path_atlas_key, path_shape_key};

	/// Solid squares this many px wide, whatever the key.
	struct Squares(u32);

	impl GlyphSource for Squares {
		fn rasterize(&mut self, _: GlyphKey) -> Option<GlyphImage> {
			let Self(side) = *self;
			Some(GlyphImage {
				width: side,
				height: side,
				data: vec![255; (side * side) as usize],
				..Default::default()
			})
		}
	}

	fn atlas(gpu: &Gpu, page: u32, mono_pages: u32) -> Atlas {
		Atlas::new(&gpu.device, AtlasGeometry { page, mono_pages, color_pages: 1 })
	}

	/// How many of the glyphs `keys`, `side` px squares, `frame` places.
	fn place(atlas: &mut Atlas, gpu: &Gpu, side: u32, keys: Range<u64>, frame: u64) -> usize {
		let mut squares = Squares(side);
		let mut glyphs = GlyphPass::serial(&mut squares);
		keys
			.filter(|&key| atlas.get(gpu, &mut glyphs, GlyphKey(key), frame).is_some())
			.count()
	}

	fn path_key(phase: u8) -> PathAtlasKey {
		let path = PathBuilder::from_circle(Vec2::ZERO, 3.0).unwrap();
		let shape = path_shape_key(&path, FillRule::NonZero, None, Mat2::IDENTITY, 1.0);
		path_atlas_key(shape, [phase, 0])
	}

	/// A 6 px path in its border.
	fn path_raster() -> PathRaster {
		PathRaster::Raster(RasterizedPath { ox: 0, oy: 0, w: 8, h: 8, data: vec![255; 64] })
	}

	/// A 16 px page holds four 6 px glyphs with their gutters, or two of them
	/// over a cached path. Every glyph the atlas has room for without the path
	/// is placed, also when its page is in use this frame.
	#[test]
	fn glyphs_take_the_rows_of_cached_paths_before_going_missing() {
		let gpu = Gpu::new().unwrap();
		for pages in [1, 2] {
			let mut atlas = atlas(&gpu, 16, pages);
			assert_eq!(place(&mut atlas, &gpu, 6, 0..1, 1), 1);
			let placed = atlas.get_path(&gpu, path_key(0), |_| path_raster(), 1);
			assert!(matches!(placed, PathLookup::Placed(_)), "{placed:?} beside one glyph");
			let epoch = atlas.epoch();
			let all = u64::from(pages) * 4;
			assert_eq!(place(&mut atlas, &gpu, 6, 0..all, 2), all as usize, "{pages} pages");
			assert!(!atlas.overflowed(2));
			let now = atlas.lookup_path(path_key(0));
			assert!(matches!(now, PathLookup::Uncached), "{now:?} in rows a glyph took");
			assert_ne!(atlas.epoch(), epoch, "plans that drew the path from its slot are stale");
		}
	}

	#[test]
	fn cached_paths_leave_the_last_page_to_glyphs() {
		let gpu = Gpu::new().unwrap();
		let mut atlas = atlas(&gpu, 16, 2);
		// One page full, and room beside the fifth glyph on the last one.
		assert_eq!(place(&mut atlas, &gpu, 6, 0..5, 1), 5);
		let placed = atlas.get_path(&gpu, path_key(0), |_| path_raster(), 1);
		assert!(matches!(placed, PathLookup::Uncached), "{placed:?}");
	}

	#[test]
	fn a_path_without_room_is_rasterized_again_only_once_a_page_empties() {
		let gpu = Gpu::new().unwrap();
		let mut atlas = atlas(&gpu, 16, 2);
		let rasters = Cell::new(0);
		let ask = |atlas: &mut Atlas, frame| {
			let raster = |_| {
				rasters.set(rasters.get() + 1);
				path_raster()
			};
			atlas.get_path(&gpu, path_key(0), raster, frame)
		};
		assert_eq!(place(&mut atlas, &gpu, 6, 0..4, 1), 4);
		for frame in 1..4 {
			let placed = ask(&mut atlas, frame);
			assert!(matches!(placed, PathLookup::Uncached), "{placed:?} in a full page");
			assert_eq!(rasters.get(), 1, "frame {frame}");
		}
		// Fills the other page, then evicts the first for a single glyph.
		assert_eq!(place(&mut atlas, &gpu, 6, 4..8, 4), 4);
		assert_eq!(place(&mut atlas, &gpu, 6, 8..9, 5), 1);
		let placed = ask(&mut atlas, 5);
		assert!(matches!(placed, PathLookup::Placed(_)), "{placed:?} in the emptied page");
		assert_eq!(rasters.get(), 2);
	}

	/// Paths lie at the bottom of the rows a short page has. More rows put
	/// that in the middle, where glyphs come to lie.
	#[test]
	fn a_page_given_more_rows_moves_its_cached_paths_out_of_the_way() {
		let gpu = Gpu::new().unwrap();
		if gpu.api() == gpu::Api::Direct3D11 {
			// Its pages start whole.
			return;
		}
		let mut atlas = atlas(&gpu, 1024, 1);
		let ask = |atlas: &mut Atlas, frame| match atlas.get_path(
			&gpu,
			path_key(0),
			|_| path_raster(),
			frame,
		) {
			PathLookup::Placed(slot) => slot,
			other => panic!("{other:?} in an empty page"),
		};
		let slot = ask(&mut atlas, 1);
		assert!(slot.y + slot.h <= FIRST_ROWS);
		let epoch = atlas.epoch();
		// Taller than what the path leaves of the first rows.
		let side = FIRST_ROWS - 4;
		assert_eq!(place(&mut atlas, &gpu, side, 0..1, 2), 1);
		assert_ne!(atlas.epoch(), epoch);
		let slot = ask(&mut atlas, 2);
		assert!(slot.y > side, "{slot:?} under a {side} px glyph");
	}

	#[derive(Default)]
	struct LcdGlyphs(usize);

	impl GlyphSource for LcdGlyphs {
		fn rasterize(&mut self, _: GlyphKey) -> Option<GlyphImage> {
			Some(GlyphImage {
				width: 12,
				height: 12,
				data: vec![255; 12 * 12 * 4],
				// Exercise the same RGBA page lifecycle on hosts without LCD
				// glyphs.
				format: cfg_select! {
					windows => GlyphFormat::Lcd,
					_ => GlyphFormat::Color,
				},
				..GlyphImage::default()
			})
		}

		fn subpixel(&mut self, key: GlyphKey, ink: LcdInk) -> Option<GlyphKey> {
			self.0 += 1;
			let [r, g, b] = ink.tables();
			Some(GlyphKey((key.0 << 9) | u64::from(r) | (u64::from(g) << 3) | (u64::from(b) << 6)))
		}
	}

	#[test]
	fn cleartype_reuses_ink_within_a_bucket() {
		let gpu = Gpu::new().unwrap();
		let mut atlas =
			Atlas::new(&gpu.device, AtlasGeometry { page: 64, mono_pages: 1, color_pages: 1 });
		let mut source = LcdGlyphs::default();
		let key = GlyphKey(1);
		let black = Rgb8([0; 3]).into();
		let same = Rgb8([31; 3]).into();
		let mut pass = GlyphPass::serial(&mut source);
		let first = atlas.get_subpixel(&gpu, &mut pass, key, black, 1).unwrap();
		assert!(
			matches!(atlas.lookup_subpixel(key, same), Some(Lookup::Placed(slot)) if slot.x == first.x && slot.y == first.y)
		);
		atlas.get_subpixel(&gpu, &mut pass, key, same, 1).unwrap();
		for ink in [Rgb8([32, 0, 0]), Rgb8([0, 32, 0]), Rgb8([0, 0, 32]), Rgb8([255; 3])] {
			let slot = atlas
				.get_subpixel(&gpu, &mut pass, key, ink.into(), 1)
				.unwrap();
			assert_ne!((slot.x, slot.y), (first.x, first.y));
		}
		assert_eq!(source.0, 5, "each distinct ink bucket consults the source once");
	}

	#[test]
	fn cleartype_drops_only_evicted_or_failed_placements() {
		let gpu = Gpu::new().unwrap();
		let mut atlas =
			Atlas::new(&gpu.device, AtlasGeometry { page: 16, mono_pages: 1, color_pages: 2 });
		let mut source = LcdGlyphs::default();
		let mut pass = GlyphPass::serial(&mut source);
		let ink = Rgb8([0; 3]).into();
		let [a, b, c] = [GlyphKey(1), GlyphKey(2), GlyphKey(3)];
		let first = atlas.get_subpixel(&gpu, &mut pass, a, ink, 1).unwrap();
		let second = atlas.get_subpixel(&gpu, &mut pass, b, ink, 1).unwrap();
		assert_ne!(first.page, second.page);

		atlas.begin_frame(2);
		atlas.get_subpixel(&gpu, &mut pass, b, ink, 2).unwrap();
		let third = atlas.get_subpixel(&gpu, &mut pass, c, ink, 2).unwrap();
		assert_eq!(first.page, third.page);
		assert!(atlas.lookup_subpixel(a, ink).is_none());
		assert!(
			matches!(atlas.lookup_subpixel(b, ink), Some(Lookup::Placed(slot)) if slot.page == second.page)
		);
		assert!(
			matches!(atlas.lookup_subpixel(c, ink), Some(Lookup::Placed(slot)) if slot.page == first.page)
		);
		assert!(atlas.get_subpixel(&gpu, &mut pass, a, ink, 2).is_none());
		assert!(matches!(atlas.lookup_subpixel(a, ink), Some(Lookup::Absent)));

		// Compaction on frame 3 still leaves only two slots. Frame 4 backs off
		// from compaction but the failed placement must not outlive frame 3.
		atlas.begin_frame(3);
		atlas.get_subpixel(&gpu, &mut pass, b, ink, 3).unwrap();
		atlas.get_subpixel(&gpu, &mut pass, c, ink, 3).unwrap();
		assert!(atlas.get_subpixel(&gpu, &mut pass, a, ink, 3).is_none());
		atlas.begin_frame(4);
		assert!(atlas.lookup_subpixel(a, ink).is_none());
		assert!(matches!(atlas.lookup_subpixel(b, ink), Some(Lookup::Placed(_))));
		assert!(matches!(atlas.lookup_subpixel(c, ink), Some(Lookup::Placed(_))));
		atlas.get_subpixel(&gpu, &mut pass, a, ink, 4).unwrap();
	}

	#[test]
	fn batched_uploads_preserve_new_and_existing_shelf_texels() {
		let gpu = Gpu::new().unwrap();
		let mut atlas =
			Atlas::new(&gpu.device, AtlasGeometry { page: 32, mono_pages: 1, color_pages: 1 });
		struct SolidGlyphs;
		impl GlyphSource for SolidGlyphs {
			fn rasterize(&mut self, key: GlyphKey) -> Option<GlyphImage> {
				let val = (key.0 as u8).saturating_mul(37).max(1);
				let (w, h) = if key.0 <= 2 { (6, 6) } else { (6, 10) };
				Some(GlyphImage {
					width:  w,
					height: h,
					left:   0,
					top:    h as i32,
					data:   vec![val; (w * h) as usize],
					format: GlyphFormat::Mask,
				})
			}
		}
		let mut source = SolidGlyphs;
		let mut pass = GlyphPass::serial(&mut source);

		// Frame 1: brand-new shelves coalesce into one bounding-box upload.
		atlas.begin_frame(1);
		atlas.begin_uploads();
		let g1 = atlas.get(&gpu, &mut pass, GlyphKey(1), 1).unwrap();
		let g2 = atlas.get(&gpu, &mut pass, GlyphKey(2), 1).unwrap();
		let g3 = atlas.get(&gpu, &mut pass, GlyphKey(3), 1).unwrap();
		atlas.finish_uploads(&gpu);

		// Frame 2: appending to an existing shelf must not overwrite Frame 1's
		// glyphs.
		atlas.begin_frame(2);
		atlas.begin_uploads();
		let g4 = atlas.get(&gpu, &mut pass, GlyphKey(4), 2).unwrap();
		let g5 = atlas.get(&gpu, &mut pass, GlyphKey(5), 2).unwrap();
		atlas.finish_uploads(&gpu);

		for (key, slot) in [(1u8, g1), (2, g2), (3, g3), (4, g4), (5, g5)] {
			let expected = key.saturating_mul(37).max(1);
			let read = gpu
				.device
				.read_texture(atlas.mono(), [slot.x, slot.y, slot.w, slot.h]);
			assert!(
				read.iter().all(|&b| b == expected),
				"glyph {key} at ({}, {}, {}x{}) had unexpected texels",
				slot.x,
				slot.y,
				slot.w,
				slot.h
			);
		}
	}
}
