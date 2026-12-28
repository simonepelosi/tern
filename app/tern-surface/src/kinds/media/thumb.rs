//! Thumbnails: blob pictures a kind draws into an element of its own (an
//! attachment's tile, an avatar, a carousel's strip), sharing the view's
//! [`ImageCache`] with `image` nodes: one small decode and upload per blob,
//! decoded off the UI thread, landing when ready and drawn again when a blob
//! that was absent arrives ([`super::arrived`]).
//!
//! A still keeps only its middle, at a tile's size ([`crop`]): a screenshot
//! of a long page takes a few MB, however many a turn took.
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

use super::*;

/// The box, in px, a thumbnail's pixels cover: a work run's leading tile
/// (326 × 186 CSS px) at 2×, with room for a larger font size.
const COVERS: [u32; 2] = [768, 432];

/// The narrowest shape kept, as height over width.
const TALLEST: u32 = 2;

/// The widest shape kept, as width over height.
const WIDEST: u32 = 4;

/// The part of an image of `size` a thumbnail decodes: its middle, no
/// longer than any host shows, covering [`COVERS`] and never upscaled.
pub(super) fn crop([w, h]: [u32; 2]) -> Crop {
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
