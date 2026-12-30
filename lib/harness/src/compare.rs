//! `compare NAME REFERENCE`: a shot diffed against a reference image in one
//! step, for whoever matches a design pixel for pixel (an agent rebuilding a
//! browser-rendered screen).
//!
//! [`diff`] measures the frame (largest and mean channel difference, pixels
//! over [`THRESHOLD`]) and groups the differing pixels into regions:
//! connected components after a 2 px dilation, largest first. A region is an
//! *edge* when it is at most 2 px thick (no 3×3 block differs whole) and
//! both images put the same ink (coverage against the window's commonest
//! reference color, ±3 %) in the 2 px window around it: the same shape,
//! antialiased differently. [`name_regions`] names each region by the
//! deepest element whose box holds it ([`dump::outline`]), merging those one
//! element holds, and [`zoom`] crops
//! reference, shot and difference side by side around the largest regions
//! (at most [`ZOOM_WIDTH`] px wide) for one look. [`report`] prints it
//! compactly: a summary line with the [`Verdict`], a line per region, the
//! zoomed image's path.

use std::{
	cmp::Reverse,
	collections::HashMap,
	fmt::{self, Write as _},
	path::Path,
};

use serde_json::{Value, json};
use stencil_ui::{color::Rgba8, gfx};

use crate::{dump, session::write_shot};

/// Channel difference (0–255) above which a pixel differs.
pub const THRESHOLD: u8 = 24;
/// Differing pixels at most this far apart (Chebyshev, px) join one region:
/// each dilated by 2 px.
const JOIN: usize = 4;
/// Regions listed per frame; one line sums the rest.
const LISTED: usize = 8;
/// Widest zoomed image, px.
pub const ZOOM_WIDTH: u32 = 1280;
/// Tallest zoomed image, px.
const ZOOM_HEIGHT: u32 = 800;
/// Gap between the zoomed panels, px.
const GAP: u32 = 8;
/// Largest zoom.
const MAX_ZOOM: u32 = 8;
/// Context around the regions in the crop, px.
const PAD: u32 = 6;
/// Smallest crop side, px.
const MIN_CROP: u32 = 40;
/// How far (CSS px) a region may reach past an element's box and still be
/// held by it: an antialiased edge straddles the box.
const SLACK: f32 = 2.0;
/// Ink window margin around a region, px.
const INK_MARGIN: u32 = 2;
/// Relative ink difference an edge may have.
const INK_TOLERANCE: f64 = 0.03;

/// Straight-alpha pixels, rows top to bottom.
#[derive(Clone, Copy, Debug)]
pub struct Pixels<'a> {
	/// Width in px.
	pub width:  u32,
	/// Height in px.
	pub height: u32,
	/// `width × height` pixels.
	pub pixels: &'a [Rgba8],
}

impl Pixels<'_> {
	/// The pixel at `(x, y)`.
	const fn at(&self, x: u32, y: u32) -> Rgba8 {
		self.pixels[(y * self.width + x) as usize]
	}
}

/// A pixel rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
	/// Left, px.
	pub x: u32,
	/// Top, px.
	pub y: u32,
	/// Width, px.
	pub w: u32,
	/// Height, px.
	pub h: u32,
}

impl Area {
	/// The smallest area holding both.
	fn union(self, other: Self) -> Self {
		let (x, y) = (self.x.min(other.x), self.y.min(other.y));
		let right = (self.x + self.w).max(other.x + other.w);
		let bottom = (self.y + self.h).max(other.y + other.h);
		Self { x, y, w: right - x, h: bottom - y }
	}

	/// Grown by `by` on every side, clamped to a `width × height` image.
	fn grow(self, by: u32, width: u32, height: u32) -> Self {
		let (x, y) = (self.x.saturating_sub(by), self.y.saturating_sub(by));
		let right = (self.x + self.w + by).min(width);
		let bottom = (self.y + self.h + by).min(height);
		Self { x, y, w: right - x, h: bottom - y }
	}

	/// Grown to at least `side` × `side` around its center, clamped to a
	/// `width × height` image.
	fn at_least(self, side: u32, width: u32, height: u32) -> Self {
		let fit = |start: u32, len: u32, max: u32| {
			let len2 = len.max(side).min(max);
			let start = start
				.saturating_sub((len2 - len.min(len2)) / 2)
				.min(max - len2);
			(start, len2)
		};
		let (x, w) = fit(self.x, self.w, width);
		let (y, h) = fit(self.y, self.h, height);
		Self { x, y, w, h }
	}
}

impl fmt::Display for Area {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{},{} {}×{}", self.x, self.y, self.w, self.h)
	}
}

/// One region of differing pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
	/// Bounding box of its differing pixels.
	pub area:    Area,
	/// Largest channel difference in it.
	pub max:     u8,
	/// Differing pixels in it.
	pub pixels:  usize,
	/// At most 2 px thick with the same ink in both images: antialiasing.
	pub edge:    bool,
	/// Path of the deepest element holding it ([`name_regions`]).
	pub element: Option<String>,
}

/// How a frame compares ([`Diff::verdict`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
	/// No pixel differs by more than [`THRESHOLD`].
	Same,
	/// Every region is an edge: the same shapes, antialiased differently.
	Antialiasing,
	/// Some region differs in shape, place or color.
	Differs,
}

/// A frame against its reference ([`diff`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Diff {
	/// Largest channel difference.
	pub max:     u8,
	/// Mean RGB channel difference over the frame.
	pub mean:    f64,
	/// Pixels differing by more than [`THRESHOLD`].
	pub over:    usize,
	/// The differing regions, largest first.
	pub regions: Vec<Region>,
}

impl Diff {
	/// The frame's verdict.
	pub fn verdict(&self) -> Verdict {
		if self.regions.is_empty() {
			Verdict::Same
		} else if self.regions.iter().all(|r| r.edge) {
			Verdict::Antialiasing
		} else {
			Verdict::Differs
		}
	}
}

/// The largest channel difference between two pixels.
fn delta(a: Rgba8, b: Rgba8) -> u8 {
	let (a, b) = (a.0, b.0);
	(0..4).map(|c| a[c].abs_diff(b[c])).max().unwrap_or(0)
}

/// Compares `shot` with `reference`, which must be the same size.
///
/// # Panics
/// The sizes differ.
pub fn diff(reference: &Pixels<'_>, shot: &Pixels<'_>) -> Diff {
	assert_eq!((reference.width, reference.height), (shot.width, shot.height), "same size");
	let (w, h) = (shot.width as usize, shot.height as usize);
	let mut deltas = vec![0_u8; w * h];
	let (mut sum, mut max, mut over) = (0_u64, 0_u8, 0);
	for (i, (a, b)) in reference.pixels.iter().zip(shot.pixels).enumerate() {
		for c in 0..3 {
			sum += u64::from(a.0[c].abs_diff(b.0[c]));
		}
		let d = delta(*a, *b);
		deltas[i] = d;
		max = max.max(d);
		over += usize::from(d > THRESHOLD);
	}
	let differs = |i: usize| deltas[i] > THRESHOLD;
	let mut seen = vec![false; w * h];
	let mut queue = Vec::new();
	let mut regions = Vec::new();
	for start in 0..w * h {
		if !differs(start) || seen[start] {
			continue;
		}
		seen[start] = true;
		queue.push(start);
		let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
		let (mut region_max, mut pixels, mut thick) = (0, 0, false);
		while let Some(i) = queue.pop() {
			let (x, y) = (i % w, i / w);
			(x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
			region_max = region_max.max(deltas[i]);
			pixels += 1;
			thick |= x + 2 < w
				&& y + 2 < h
				&& (0..3).all(|dy| (0..3).all(|dx| differs((y + dy) * w + x + dx)));
			for ny in y.saturating_sub(JOIN)..=(y + JOIN).min(h - 1) {
				for nx in x.saturating_sub(JOIN)..=(x + JOIN).min(w - 1) {
					let j = ny * w + nx;
					if differs(j) && !seen[j] {
						seen[j] = true;
						queue.push(j);
					}
				}
			}
		}
		let area =
			Area { x: x0 as u32, y: y0 as u32, w: (x1 - x0 + 1) as u32, h: (y1 - y0 + 1) as u32 };
		let edge = !thick && same_ink(reference, shot, area);
		regions.push(Region { area, max: region_max, pixels, edge, element: None });
	}
	sort(&mut regions);
	let mean = if w * h == 0 {
		0.0
	} else {
		sum as f64 / (3 * w * h) as f64
	};
	Diff { max, mean, over, regions }
}

/// Whether both images put the same ink in the window [`INK_MARGIN`] around
/// `area`: coverage against the window's commonest reference color, summed.
fn same_ink(reference: &Pixels<'_>, shot: &Pixels<'_>, area: Area) -> bool {
	let win = area.grow(INK_MARGIN, shot.width, shot.height);
	let mut counts: HashMap<[u8; 3], u32> = HashMap::new();
	for y in win.y..win.y + win.h {
		for x in win.x..win.x + win.w {
			let [r, g, b, _] = reference.at(x, y).0;
			*counts.entry([r, g, b]).or_default() += 1;
		}
	}
	let Some(bg) = counts
		.into_iter()
		.max_by_key(|&(color, n)| (n, Reverse(color)))
		.map(|(color, _)| color)
	else {
		return true;
	};
	let ink = |px: &Pixels<'_>| {
		let mut sum = 0.0;
		for y in win.y..win.y + win.h {
			for x in win.x..win.x + win.w {
				let p = px.at(x, y).0;
				let d = (0..3).map(|c| p[c].abs_diff(bg[c])).max().unwrap_or(0);
				sum += f64::from(d) / 255.0;
			}
		}
		sum
	};
	let (a, b) = (ink(reference), ink(shot));
	(a - b).abs() <= (a.max(b) * INK_TOLERANCE).max(1.0)
}

/// Names each region of `diff` by the element holding it.
///
/// That is the deepest shown element of `outline` whose box (CSS px,
/// `scale` device px each) holds it within [`SLACK`], else the deepest
/// holding its center. The regions one element holds merge into one (the
/// glyphs of a label).
pub fn name_regions(diff: &mut Diff, outline: &[dump::Outlined], scale: f32) {
	for region in &mut diff.regions {
		let a = region.area;
		let (x, y) = (a.x as f32 / scale, a.y as f32 / scale);
		let (right, bottom) = ((a.x + a.w) as f32 / scale, (a.y + a.h) as f32 / scale);
		let (cx, cy) = (f32::midpoint(x, right), f32::midpoint(y, bottom));
		let deepest = |holds: &dyn Fn(&[f32; 4]) -> bool| {
			outline
				.iter()
				.filter(|e| !e.none && holds(&e.rect))
				.max_by(|p, q| {
					p.depth
						.cmp(&q.depth)
						.then((q.rect[2] * q.rect[3]).total_cmp(&(p.rect[2] * p.rect[3])))
				})
				.map(|e| e.path.clone())
		};
		region.element = deepest(&|r| {
			r[0] - SLACK <= x
				&& r[1] - SLACK <= y
				&& right <= r[0] + r[2] + SLACK
				&& bottom <= r[1] + r[3] + SLACK
		})
		.or_else(|| deepest(&|r| r[0] <= cx && r[1] <= cy && cx <= r[0] + r[2] && cy <= r[1] + r[3]));
	}
	let mut merged: Vec<Region> = Vec::with_capacity(diff.regions.len());
	let mut index: HashMap<String, usize> = HashMap::new();
	for region in diff.regions.drain(..) {
		let Some(element) = &region.element else {
			merged.push(region);
			continue;
		};
		if let Some(&i) = index.get(element) {
			let m = &mut merged[i];
			m.area = m.area.union(region.area);
			m.max = m.max.max(region.max);
			m.pixels += region.pixels;
			m.edge &= region.edge;
		} else {
			index.insert(element.clone(), merged.len());
			merged.push(region);
		}
	}
	sort(&mut merged);
	diff.regions = merged;
}

/// Orders regions largest first, then top to bottom, left to right.
fn sort(regions: &mut [Region]) {
	regions.sort_by_key(|r| (Reverse(r.pixels), r.area.y, r.area.x));
}

/// Reference, shot and difference side by side ([`zoom`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Zoom {
	/// Width, px (at most [`ZOOM_WIDTH`]).
	pub width:  u32,
	/// Height, px.
	pub height: u32,
	/// `width × height` pixels.
	pub pixels: Vec<Rgba8>,
	/// The part of the frame each panel shows.
	pub crop:   Area,
	/// Panel px per frame px.
	pub scale:  f64,
}

/// Reference | shot | difference side by side; `None` when nothing differs.
///
/// Cropped around the largest regions that fit one panel together (the
/// largest alone, shrunk, when it does not) and scaled up by a whole factor
/// with nearest-neighbor sampling. The difference panel shows the shot faded
/// to light gray, differing pixels red.
pub fn zoom(reference: &Pixels<'_>, shot: &Pixels<'_>, diff: &Diff) -> Option<Zoom> {
	let (first, rest) = diff.regions.split_first()?;
	let (iw, ih) = (shot.width, shot.height);
	let panel = (ZOOM_WIDTH - 2 * GAP) / 3;
	let mut crop = first.area;
	for region in rest {
		let joined = crop.union(region.area);
		if joined.w + 2 * PAD <= panel && joined.h + 2 * PAD <= ZOOM_HEIGHT {
			crop = joined;
		}
	}
	let crop = crop.grow(PAD, iw, ih).at_least(MIN_CROP, iw, ih);
	let fit = (f64::from(panel) / f64::from(crop.w)).min(f64::from(ZOOM_HEIGHT) / f64::from(crop.h));
	let scale = if fit >= 1.0 {
		fit.floor().min(f64::from(MAX_ZOOM))
	} else {
		fit
	};
	let pw = ((f64::from(crop.w) * scale).round() as u32).max(1);
	let ph = ((f64::from(crop.h) * scale).round() as u32).max(1);
	let width = 3 * pw + 2 * GAP;
	let mut pixels = vec![Rgba8([128, 128, 128, 255]); (width * ph) as usize];
	let source = |p: u32, start: u32, len: u32| start + ((f64::from(p) / scale) as u32).min(len - 1);
	for py in 0..ph {
		let sy = source(py, crop.y, crop.h);
		for px in 0..pw {
			let sx = source(px, crop.x, crop.w);
			let (r, s) = (reference.at(sx, sy), shot.at(sx, sy));
			let row = (py * width) as usize;
			pixels[row + px as usize] = r;
			pixels[row + (pw + GAP + px) as usize] = s;
			pixels[row + (2 * (pw + GAP) + px) as usize] = difference(r, s);
		}
	}
	Some(Zoom { width, height: ph, pixels, crop, scale })
}

/// The difference panel's pixel: the shot faded to light gray, red over
/// [`THRESHOLD`] (stronger the larger the difference).
fn difference(reference: Rgba8, shot: Rgba8) -> Rgba8 {
	let [r, g, b, _] = shot.0;
	let luma = (u32::from(r) * 3 + u32::from(g) * 6 + u32::from(b)) / 10;
	let faded = (255 - (255 - luma) / 5) as u8;
	let d = delta(reference, shot);
	if d <= THRESHOLD {
		return Rgba8([faded, faded, faded, 255]);
	}
	let t = (f32::from(d) / 128.0).clamp(0.4, 1.0);
	let mix =
		|from: u8, to: u8| (f32::from(from) + (f32::from(to) - f32::from(from)) * t).round() as u8;
	Rgba8([mix(faded, 220), mix(faded, 20), mix(faded, 20), 255])
}

/// The compact text of a compared frame.
///
/// A summary line (`name  maxΔ M  meanΔ m  px>24 N  verdict`), a line per
/// region (at most [`LISTED`]: `x,y w×h  maxΔ M  Npx [aa]  element`) and
/// the zoomed image's line.
pub fn report(name: &str, diff: &Diff, zoom: Option<(&Path, &Zoom)>) -> String {
	let verdict = match diff.verdict() {
		Verdict::Same => stencil_i18n::tr!("compare.same"),
		Verdict::Antialiasing => stencil_i18n::tr!("compare.antialiasing"),
		Verdict::Differs => stencil_i18n::tr!("compare.differs"),
	};
	let mut out = format!(
		"{name}  maxΔ {}  meanΔ {:.2}  px>{THRESHOLD} {}  {verdict}",
		diff.max, diff.mean, diff.over
	);
	for region in diff.regions.iter().take(LISTED) {
		let _ = write!(out, "\n  {}  maxΔ {}  {}px", region.area, region.max, region.pixels);
		if region.edge {
			out.push_str("  aa");
		}
		if let Some(element) = &region.element {
			let _ = write!(out, "  {element}");
		}
	}
	if let Some(rest) = diff.regions.get(LISTED..).filter(|rest| !rest.is_empty()) {
		let pixels: usize = rest.iter().map(|r| r.pixels).sum();
		let _ = write!(
			out,
			"\n  {}",
			stencil_i18n::tr!("compare.more", count = rest.len(), pixels = pixels)
		);
	}
	if let Some((path, zoom)) = zoom {
		let scale = if zoom.scale >= 1.0 {
			format!("{}", zoom.scale)
		} else {
			format!("{:.2}", zoom.scale)
		};
		let _ = write!(
			out,
			"\n  {}",
			stencil_i18n::tr!(
				"compare.image",
				path = path.to_string_lossy(),
				scale = scale,
				crop = zoom.crop.to_string(),
			)
		);
	}
	out
}

/// Reads a reference PNG.
///
/// # Errors
/// The file cannot be read or is no PNG.
fn read_reference(path: &Path) -> Result<stencil_image::Bitmap, String> {
	let failed = |error: String| {
		stencil_i18n::tr!("compare.read", path = path.to_string_lossy(), error = error)
	};
	let bytes = std::fs::read(path).map_err(|e| failed(e.to_string()))?;
	stencil_image::decode(stencil_image::Format::Png, &bytes, stencil_image::Limits::NONE)
		.map_err(|e| failed(e.to_string()))
}

/// `compare NAME REFERENCE` for every driver.
///
/// Writes the rendered frame as `shot` does ([`write_shot`]), diffs it
/// against the PNG at `reference`, names the regions by the elements of
/// `outline` ([`dump::outline`], taken with `layout` as the frame rendered)
/// and writes the zoomed image to
/// `<out_dir>/<name>.compare.png` when something differs. Returns the shot's
/// JSON (with `verdict` and `report`) and the [`report`] text.
///
/// # Errors
/// The reference cannot be read or differs in size, or a file cannot be
/// written.
pub fn shoot(
	layout: &dump::Layout<'_>,
	outline: &[dump::Outlined],
	image: &gfx::Image,
	reference: &Path,
	out_dir: &Path,
) -> Result<(Value, String), String> {
	let bitmap = read_reference(reference)?;
	if (bitmap.width, bitmap.height) != (image.width, image.height) {
		return Err(stencil_i18n::tr!(
			"compare.size",
			path = reference.to_string_lossy(),
			width = bitmap.width,
			height = bitmap.height,
			shot_width = image.width,
			shot_height = image.height,
		));
	}
	let mut shot = write_shot(layout, image, out_dir)?;
	let reference_px =
		Pixels { width: bitmap.width, height: bitmap.height, pixels: &bitmap.pixels };
	let shot_px = Pixels { width: image.width, height: image.height, pixels: &image.pixels };
	let mut diff = diff(&reference_px, &shot_px);
	let width = layout.header.viewport.width;
	let scale = if width > 0.0 {
		image.width as f32 / width
	} else {
		1.0
	};
	name_regions(&mut diff, outline, scale);
	let zoomed = zoom(&reference_px, &shot_px, &diff);
	let name = &layout.header.shot;
	let path = out_dir.join(format!("{name}.compare.png"));
	if let Some(zoom) = &zoomed {
		stencil_image::write_png(&path, zoom.width, zoom.height, &zoom.pixels).map_err(|err| {
			stencil_i18n::tr!(
				"session.write_failed",
				path = path.to_string_lossy(),
				error = err.to_string(),
			)
		})?;
	}
	let text = report(name, &diff, zoomed.as_ref().map(|zoom| (path.as_path(), zoom)));
	let verdict = match diff.verdict() {
		Verdict::Same => "same",
		Verdict::Antialiasing => "antialiasing",
		Verdict::Differs => "differs",
	};
	if let Some(map) = shot.as_object_mut() {
		map.insert(String::from("verdict"), json!(verdict));
		if zoomed.is_some() {
			map.insert(String::from("compare"), json!(path));
		}
		map.insert(String::from("report"), json!(text));
	}
	Ok((shot, text))
}

#[cfg(test)]
mod tests {
	use stencil_ui::NodeId;

	use super::*;

	const WHITE: Rgba8 = Rgba8([255, 255, 255, 255]);
	const BLACK: Rgba8 = Rgba8([0, 0, 0, 255]);

	/// A white `w × h` image with black boxes `[x, y, w, h]`.
	fn image(w: u32, h: u32, boxes: &[[u32; 4]]) -> Vec<Rgba8> {
		let mut px = vec![WHITE; (w * h) as usize];
		for b in boxes {
			for y in b[1]..b[1] + b[3] {
				for x in b[0]..b[0] + b[2] {
					px[(y * w + x) as usize] = BLACK;
				}
			}
		}
		px
	}

	fn pixels(w: u32, h: u32, px: &[Rgba8]) -> Pixels<'_> {
		Pixels { width: w, height: h, pixels: px }
	}

	fn outlined(path: &str, depth: usize, rect: [f32; 4]) -> dump::Outlined {
		dump::Outlined {
			node: NodeId::default(),
			path: path.to_owned(),
			name_at: path.rfind('>').map_or(0, |i| i + 1),
			depth,
			rect,
			none: false,
		}
	}

	#[test]
	fn identical_frames_are_the_same() {
		let a = image(64, 48, &[[10, 10, 20, 20]]);
		let d = diff(&pixels(64, 48, &a), &pixels(64, 48, &a));
		assert_eq!((d.max, d.over, d.verdict()), (0, 0, Verdict::Same));
		assert!(zoom(&pixels(64, 48, &a), &pixels(64, 48, &a), &d).is_none());
	}

	#[test]
	fn a_one_pixel_antialiased_edge_is_antialiasing_only() {
		// The box's right edge, crisp at x = 30 in the reference, falls half
		// a pixel either side of it in the shot: same ink, softer edge.
		let reference = image(64, 48, &[[10, 10, 20, 20]]);
		let mut shot = reference.clone();
		for y in 10..30 {
			shot[y * 64 + 29] = Rgba8([128, 128, 128, 255]);
			shot[y * 64 + 30] = Rgba8([127, 127, 127, 255]);
		}
		let d = diff(&pixels(64, 48, &reference), &pixels(64, 48, &shot));
		assert_eq!(d.regions.len(), 1);
		assert_eq!(d.regions[0].area, Area { x: 29, y: 10, w: 2, h: 20 });
		assert_eq!(d.verdict(), Verdict::Antialiasing);
	}

	#[test]
	fn an_edge_moved_a_whole_pixel_differs() {
		let reference = image(64, 48, &[[10, 10, 20, 20]]);
		let shot = image(64, 48, &[[10, 10, 21, 20]]);
		let d = diff(&pixels(64, 48, &reference), &pixels(64, 48, &shot));
		assert_eq!(d.verdict(), Verdict::Differs);
	}

	#[test]
	fn a_moved_box_is_named_by_the_element_holding_it() {
		let reference = image(120, 80, &[[10, 10, 20, 20]]);
		let shot = image(120, 80, &[[60, 40, 20, 20]]);
		let (r, s) = (pixels(120, 80, &reference), pixels(120, 80, &shot));
		let mut d = diff(&r, &s);
		assert_eq!(d.verdict(), Verdict::Differs);
		assert_eq!(d.regions.len(), 2);
		let outline = [
			outlined("div.page", 0, [0.0, 0.0, 120.0, 80.0]),
			outlined("div.page>div.row", 1, [0.0, 40.0, 120.0, 20.0]),
			outlined("div.page>div.row>div.box", 2, [60.0, 40.0, 20.0, 20.0]),
		];
		name_regions(&mut d, &outline, 1.0);
		let named: Vec<(Area, Option<&str>)> = d
			.regions
			.iter()
			.map(|r| (r.area, r.element.as_deref()))
			.collect();
		assert_eq!(named, [
			(Area { x: 10, y: 10, w: 20, h: 20 }, Some("div.page")),
			(Area { x: 60, y: 40, w: 20, h: 20 }, Some("div.page>div.row>div.box")),
		]);
		let zoomed = zoom(&r, &s, &d).expect("a zoom");
		// Both regions in one crop, zoomed as far as the width allows.
		assert_eq!((zoomed.crop, zoomed.scale), (Area { x: 4, y: 4, w: 82, h: 62 }, 5.0));
		assert!(zoomed.width <= ZOOM_WIDTH);
		let text = report("160ms", &d, None);
		assert!(text.starts_with("160ms  maxΔ 255"), "{text}");
		assert!(
			text.contains("\n  60,40 20×20  maxΔ 255  400px  div.page>div.row>div.box"),
			"{text}"
		);
	}
}
