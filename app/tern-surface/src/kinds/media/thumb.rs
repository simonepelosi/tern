//! Thumbnails: blob pictures a kind draws into an element of its own (an
//! attachment's tile, an avatar, a carousel's strip), sharing the view's
//! [`ImageCache`] with `image` nodes: one small decode and upload per blob,
//! decoded off the UI thread, landing when ready and drawn again when a blob
//! that was absent arrives ([`super::arrived`]).
//!
//! A still keeps only its middle, at a tile's size ([`crop`]): a screenshot
//! of a long page takes a few MB, however many a turn took. One whose middle
//! is bare (a strip with its text at one end, a page empty past its header)
//! shows what it holds elsewhere instead ([`still`]).
//!
//! [`thumb`] mounts `.sf-thumb` (a painted raster frame or the same scoped
//! SVG as an `image`) into the host and flags it `.sf-thumb-ready` while the
//! pixels show, or `.sf-thumb-failed` when the blob cannot be drawn; the
//! caller's CSS has the frame cover its host (`width/height: 100%`,
//! `object-fit: cover`) and shows its own fallback meanwhile.
//! Each thumbnail has a view-wide `key` (e.g. `"<node id>#thumb"`); the
//! caller releases it with [`thumb_release`] when its node unmounts. An SVG
//! thumbnail stands on the plate it reads on, as an `image` does
//! ([`super::plate`]).

use stencil_image::PremulBitmap;
use stencil_ui::color::PremulRgba8;

use super::*;

/// The box, in px, a thumbnail's pixels cover: a work run's leading tile
/// (326 × 186 CSS px) at 2×, with room for a larger font size.
const COVERS: [u32; 2] = [768, 432];

/// How far each channel of a pixel may be from the ground's and still belong
/// to it: a lossy codec shades a flat color unevenly.
const GROUND_SPREAD: u8 = 16;

/// The longest side, in px, a picture with a bare middle is searched at.
const SEARCHED: u32 = 1024;

/// The narrowest shape kept, as height over width.
const TALLEST: u32 = 2;

/// The widest shape kept, as width over height.
const WIDEST: u32 = 4;

/// The pixels of a still of `size` a thumbnail shows: its middle ([`crop`]),
/// else, where a host would show nothing but one flat color there, the part
/// around what the picture does hold. `None` when it does not decode or is
/// transparent all over; a picture of one opaque color is that color.
pub(super) fn still(format: Format, bytes: &[u8], size: [u32; 2]) -> Option<PremulBitmap> {
	let middle = format.shrink(bytes, crop(size))?;
	let seen = shaped([middle.width, middle.height]);
	let at = [(middle.width - seen[0]) / 2, (middle.height - seen[1]) / 2];
	let ground = middle.pixel(middle.width / 2, middle.height / 2);
	if held(&middle, at, seen, ground).is_some() {
		return Some(middle);
	}
	let whole = format.shrink(bytes, Crop::fit(size, SEARCHED))?;
	let all = [whole.width, whole.height];
	match held(&whole, [0, 0], all, ground) {
		Some(found) => {
			// The bounds found, in the picture's own px.
			let own =
				|px: u32, axis: usize| u64::from(px) * u64::from(size[axis]) / u64::from(all[axis]);
			let bounds = [0, 1].map(|axis| {
				let end = own(found[axis].1, axis).max(own(found[axis].0, axis) + 1);
				(own(found[axis].0, axis), end)
			});
			framed(format, bytes, size, bounds, ground)
		},
		None => (ground.0[3] > GROUND_SPREAD).then_some(middle),
	}
}

/// The largest part of a box of `size` in the shape of [`COVERS`], at least
/// 1 px a side.
fn shaped([w, h]: [u32; 2]) -> [u32; 2] {
	let of = |n: u32, axis: usize| {
		let n = u64::from(n) * u64::from(COVERS[axis]) / u64::from(COVERS[1 - axis]);
		u32::try_from(n).unwrap_or(u32::MAX).max(1)
	};
	[w.min(of(h, 0)), h.min(of(w, 1))]
}

/// The bounds, `(start, end)` in px per axis, of what stands out from
/// `ground` within the `size` part of `bitmap` at `at`.
fn held(
	bitmap: &PremulBitmap,
	at: [u32; 2],
	size: [u32; 2],
	ground: PremulRgba8,
) -> Option<[(u32, u32); 2]> {
	let stands_out = |px: &PremulRgba8| {
		px.0
			.iter()
			.zip(ground.0)
			.any(|(&c, g)| c.abs_diff(g) > GROUND_SPREAD)
	};
	let mut bounds: Option<[(u32, u32); 2]> = None;
	let rows = bitmap.pixels.chunks_exact(bitmap.width as usize);
	for (y, row) in (at[1]..at[1] + size[1]).zip(rows.skip(at[1] as usize)) {
		let row = &row[at[0] as usize..(at[0] + size[0]) as usize];
		let Some(first) = row.iter().position(stands_out) else {
			continue;
		};
		let last = row.iter().rposition(stands_out).unwrap_or(first);
		#[expect(clippy::cast_possible_truncation, reason = "indices into a row of u32 width")]
		let (start, end) = (at[0] + first as u32, at[0] + last as u32 + 1);
		let [x, down] = bounds.get_or_insert([(start, end), (y, y + 1)]);
		*x = (x.0.min(start), x.1.max(end));
		down.1 = y + 1;
	}
	bounds
}

/// Draws the part of a picture of `size` around `bounds` in the shape of
/// [`COVERS`], on `ground` where it reaches past the picture. What is small
/// keeps its size, with room around it; what is larger than a host shows
/// starts at its top left.
fn framed(
	format: Format,
	bytes: &[u8],
	size: [u32; 2],
	bounds: [(u64, u64); 2],
	ground: PremulRgba8,
) -> Option<PremulBitmap> {
	// The frame, in the picture's px: at least a tile at 1×, at most the
	// largest part of the picture a host shows.
	let least = COVERS.map(|n| u64::from(n / 2));
	let most = shaped(size).map(u64::from);
	let len = |axis: usize| (bounds[axis].1 - bounds[axis].0) * 5 / 4;
	let (cw, ch) = (u64::from(COVERS[0]), u64::from(COVERS[1]));
	let w = len(0)
		.max((len(1) * cw).div_ceil(ch))
		.min(most[0])
		.max(least[0]);
	let frame = [w, (w * ch).div_ceil(cw)];
	// Where the picture's part starts in the frame and in the picture, and
	// how much of it there is.
	let mut into = [0; 2];
	let mut at = [0; 2];
	let mut part = [0; 2];
	for axis in 0..2 {
		let (start, end) = bounds[axis];
		let room = frame[axis].saturating_sub(end - start) / 2;
		into[axis] = room.saturating_sub(start);
		at[axis] = start.saturating_sub(room);
		part[axis] = (u64::from(size[axis]) - at[axis]).min(frame[axis] - into[axis]);
	}
	// Drawn at most at a tile's 2×.
	let drawn = |n: u64| -> u32 {
		let n = if w > cw { n * cw / w } else { n };
		u32::try_from(n).unwrap_or(u32::MAX)
	};
	let px = |n: u64| u32::try_from(n).ok();
	let part = format.shrink(bytes, Crop {
		at:   [px(at[0])?, px(at[1])?],
		size: [px(part[0])?, px(part[1])?],
		to:   part.map(|n| drawn(n).max(1)),
	})?;
	let [width, height] = frame.map(|n| drawn(n).max(1));
	let [left, top] = into.map(drawn);
	let mut pixels = vec![ground; width as usize * height as usize];
	let rows = pixels.chunks_exact_mut(width as usize).skip(top as usize);
	for (from, to) in part.pixels.chunks_exact(part.width as usize).zip(rows) {
		for (to, &px) in to.iter_mut().skip(left as usize).zip(from) {
			*to = px;
		}
	}
	Some(PremulBitmap { width, height, pixels })
}

/// The part of an image of `size` a thumbnail decodes: its middle, no
/// longer than any host shows, covering [`COVERS`] and never upscaled.
fn crop([w, h]: [u32; 2]) -> Crop {
	let size = [w.min(h.saturating_mul(WIDEST)), h.min(w.saturating_mul(TALLEST))];
	let at = [(w - size[0]) / 2, (h - size[1]) / 2];
	// `side` is the one that needs the larger scale to cover the box.
	let by_width =
		u64::from(COVERS[0]) * u64::from(size[1]) >= u64::from(COVERS[1]) * u64::from(size[0]);
	let side = usize::from(!by_width);
	let to = if size[side] <= COVERS[side] {
		size
	} else {
		let long = u64::from(size[0].max(size[1])) * u64::from(COVERS[side]);
		let long = long.div_ceil(u64::from(size[side]));
		Crop::fit(size, u32::try_from(long).unwrap_or(u32::MAX)).to
	};
	Crop { at, size, to }
}

/// One mounted thumbnail.
pub struct Host {
	/// The element it draws into.
	el:     NodeId,
	/// The blob id.
	blob:   String,
	/// Corner radius of the painted frame (px).
	radius: f32,
	/// The mounted frame.
	img:    Option<NodeId>,
	source: Source,
}

/// Only rasters hold an upload reference; the epoch is set while decoding.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
	Absent,
	Vector,
	Raster(Option<u64>),
}

/// Shows blob `blob` in `host` as thumbnail `key` with `radius` px corners;
/// `None` (or empty) removes it. Unchanged calls do nothing.
pub fn thumb(cx: &mut Cx<'_>, key: &str, host: NodeId, blob: Option<&str>, radius: f32) {
	let blob = blob.filter(|b| !b.is_empty());
	if let Some(h) = cx.st.resources.images.thumbs.get(key)
		&& h.el == host
		&& Some(h.blob.as_str()) == blob
		&& h.radius.to_bits() == radius.to_bits()
		&& (h.source != Source::Absent || cx.env.surfaces.blob(&h.blob).is_none())
	{
		return;
	}
	release(cx.ui, &mut cx.st.resources.images, key);
	let Some(blob) = blob else {
		return;
	};
	let mut h = Host { el: host, blob: blob.to_owned(), radius, img: None, source: Source::Absent };
	match cx.env.surfaces.blob(blob) {
		Some(bytes) if bytes.file_type() == Some(FileType::Svg) => {
			h.source = Source::Vector;
			if let Some((img, pixels)) = mount_svg(cx.ui, host, None, bytes.bytes(), key) {
				cx.ui
					.set_intrinsic(img, Some(natural_size((None, None), pixels)));
				mark(cx.ui, &mut h, img);
				let images = &cx.st.resources.images;
				images
					.plates
					.show(cx.ui, cx.st.regions[0], img, blob, bytes.shared());
			}
		},
		Some(bytes) => {
			h.source = Source::Raster(None);
			let images = &mut cx.st.resources.images;
			images.fit_to(super::decode_side(cx.ui, cx.env.phone));
			let raster = RasterKey::thumb(blob);
			match images.acquire(&raster, key, bytes.shared()) {
				Acquired::Ready(upload) => show(cx.ui, &mut h, &upload),
				Acquired::Loading { epoch, start } => {
					h.source = Source::Raster(Some(epoch));
					if start {
						poll_image(cx.ui, cx.st.regions[0], Rc::downgrade(cx.rc), raster, epoch);
					}
				},
				Acquired::Missing(_) => {},
			}
		},
		None => {},
	}
	flag(cx.ui, &h);
	cx.st.resources.images.thumbs.insert(key.to_owned(), h);
}

/// The original behind a thumbnail whose full image may be folded away.
pub(super) fn blob(cache: &ImageCache, host: NodeId) -> Option<&str> {
	cache
		.thumbs
		.values()
		.find(|h| h.el == host)
		.map(|h| h.blob.as_str())
}

/// Removes thumbnail `key` and lets go of its upload (a node unmounting).
pub fn thumb_release(ui: &mut Document, st: &mut State, key: &str) {
	release(ui, &mut st.resources.images, key);
}

/// Removes thumbnail `key`'s frame and cache reference.
fn release(ui: &mut Document, cache: &mut ImageCache, key: &str) {
	let Some(h) = cache.thumbs.remove(key) else {
		return;
	};
	if let Some(img) = h.img
		&& ui.contains(img)
	{
		ui.remove(img);
	}
	if ui.contains(h.el) {
		ui.remove_class(h.el, "sf-thumb-ready");
		ui.remove_class(h.el, "sf-thumb-failed");
	}
	if matches!(h.source, Source::Raster(_)) {
		cache.release(ui, &RasterKey::thumb(&h.blob), key);
	}
}

/// Says on `h`'s host whether its picture shows or cannot be drawn; neither
/// while it loads or its blob is absent.
fn flag(ui: &mut Document, h: &Host) {
	let settled = matches!(h.source, Source::Vector | Source::Raster(None));
	ui.toggle_class(h.el, "sf-thumb-ready", h.img.is_some());
	ui.toggle_class(h.el, "sf-thumb-failed", settled && h.img.is_none());
}

/// Mounts `upload`'s frame into `h`'s host.
fn show(ui: &mut Document, h: &mut Host, upload: &Upload) {
	let img = painted(ui, Rc::clone(&upload.frames), upload.pixels, h.radius);
	ui.append(h.el, img);
	mark(ui, h, img);
}

fn mark(ui: &mut Document, h: &mut Host, img: NodeId) {
	ui.add_class(img, "sf-thumb");
	ui.set_attr(img, "aria-hidden", "true");
	h.img = Some(img);
}

/// Lands decode `epoch` of `id` on subscriber `key` if it is a thumbnail;
/// returns whether it was.
pub(super) fn land(
	ui: &mut Document,
	st: &mut State,
	id: &RasterKey,
	epoch: u64,
	result: &Result<Upload, Missing>,
	key: &str,
) -> bool {
	let cache = &mut st.resources.images;
	let Some(h) = cache.thumbs.get_mut(key) else {
		return false;
	};
	if h.blob != id.blob || h.source != Source::Raster(Some(epoch)) || !ui.contains(h.el) {
		if h.blob != id.blob {
			cache.release(ui, id, key);
		}
		return true;
	}
	h.source = Source::Raster(None);
	if let Ok(upload) = result {
		show(ui, h, upload);
	}
	if matches!(result, Err(Missing::Absent)) {
		h.source = Source::Absent;
	}
	flag(ui, h);
	if h.source == Source::Absent {
		cache.release(ui, id, key);
	}
	st.dirty = true;
	true
}

/// Draws again the thumbnails whose blob was absent and is in the store
/// now; returns whether any did.
pub(super) fn arrived(cx: &mut Cx<'_>) -> bool {
	let surfaces = cx.env.surfaces;
	let waiting: Vec<(String, NodeId, String, f32)> = cx
		.st
		.resources
		.images
		.thumbs
		.iter()
		.filter(|(_, h)| h.source == Source::Absent && surfaces.blob(&h.blob).is_some())
		.map(|(key, h)| (key.clone(), h.el, h.blob.clone(), h.radius))
		.collect();
	for (key, el, blob, radius) in &waiting {
		thumb(cx, key, *el, Some(blob), *radius);
	}
	!waiting.is_empty()
}

#[cfg(test)]
mod tests {
	use stencil_ui::color::Rgba8;

	use super::*;

	const CLEAR: Rgba8 = Rgba8::TRANSPARENT;
	const INK: Rgba8 = Rgba8::new(10, 10, 10, 255);

	/// A PNG of `size` in `ground`, with a block of `INK` over `ink`
	/// (`[x, y, w, h]`).
	fn png(size: [u32; 2], ground: Rgba8, ink: [u32; 4]) -> Vec<u8> {
		let [x, y, w, h] = ink;
		let pixels: Vec<Rgba8> = (0..size[1])
			.flat_map(|py| (0..size[0]).map(move |px| (px, py)))
			.map(|(px, py)| {
				let inside = (x..x + w).contains(&px) && (y..y + h).contains(&py);
				if inside { INK } else { ground }
			})
			.collect();
		let mut bytes = Vec::new();
		stencil_image::encode_png(size[0], size[1], &pixels, &mut bytes).expect("PNG");
		bytes
	}

	/// Whether `INK` shows in the part of `bitmap` a tile covers itself with.
	fn shows(bitmap: &PremulBitmap) -> bool {
		let seen = shaped([bitmap.width, bitmap.height]);
		let at = [(bitmap.width - seen[0]) / 2, (bitmap.height - seen[1]) / 2];
		(at[1]..at[1] + seen[1])
			.flat_map(|y| (at[0]..at[0] + seen[0]).map(move |x| (x, y)))
			.any(|(x, y)| bitmap.pixel(x, y).0 == INK.premultiply().0)
	}

	#[test]
	fn a_picture_with_a_bare_middle_shows_what_it_holds_elsewhere() {
		let white = Rgba8::new(255, 255, 255, 255);
		for (size, ground, ink) in [
			// A menu bar's strip, padded and not; text at the far end.
			([1568, 200], CLEAR, [10, 95, 100, 10]),
			([460, 5], CLEAR, [3, 0, 30, 5]),
			([1568, 200], CLEAR, [1500, 95, 60, 10]),
			// A page empty past its header, and one with only a footer.
			([1200, 2400], white, [0, 0, 1200, 120]),
			([1200, 5440], white, [300, 5300, 600, 100]),
			// More than a host shows, all of it off the middle.
			([1200, 5440], white, [0, 3600, 1200, 1840]),
		] {
			let bytes = png(size, ground, ink);
			let bitmap = still(Format::Png, &bytes, size).expect("a PNG");
			assert!(shows(&bitmap), "{size:?} {ink:?}");
			assert!(bitmap.width <= COVERS[0] && bitmap.height <= COVERS[1], "{size:?} {ink:?}");
		}
	}

	#[test]
	fn dark_text_on_nothing_reads_on_a_light_plate() {
		let bytes = png([1568, 200], CLEAR, [10, 95, 100, 10]);
		let bitmap = still(Format::Png, &bytes, [1568, 200]).expect("a PNG");
		assert_eq!(Backdrop::of(&bitmap, identity), Backdrop::Light);
	}

	#[test]
	fn a_picture_of_nothing_is_not_drawn_and_one_of_a_color_is() {
		let size = [300, 200];
		assert!(still(Format::Png, &png(size, CLEAR, [0; 4]), size).is_none());
		let red = Rgba8::new(200, 30, 30, 255);
		let bitmap = still(Format::Png, &png(size, red, [0; 4]), size).expect("a color");
		assert_eq!([bitmap.width, bitmap.height], size);
	}
}
