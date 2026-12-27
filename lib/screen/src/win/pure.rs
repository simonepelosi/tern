//! The Windows backend's arithmetic, free of Win32 so it tests anywhere:
//! output rotation, wide color pixels, pointer shapes, absolute input
//! coordinates and wheel deltas.

use stencil_color::linear_to_srgb;
use stencil_image::half;

use crate::{Rect, proto::Cursor};

/// How an output's desktop image is turned relative to its desktop
/// (`DXGI_MODE_ROTATION`): duplication hands the image as the panel scans
/// it, which a rotated output shows turned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rotation {
	/// Upright (`DXGI_MODE_ROTATION_IDENTITY`, `_UNSPECIFIED`).
	#[default]
	Identity,
	/// A quarter turn (`_ROTATE90`): image (x, y) shows at desktop
	/// (W − 1 − y, x), W the desktop's width (the image's height).
	Rotate90,
	/// Half a turn (`_ROTATE180`).
	Rotate180,
	/// Three quarter turns (`_ROTATE270`).
	Rotate270,
}

impl Rotation {
	/// The rotation `DXGI_MODE_ROTATION` value `value` names (unknown values:
	/// upright).
	#[cfg(windows)]
	pub const fn from_dxgi(value: i32) -> Self {
		match value {
			2 => Self::Rotate90,
			3 => Self::Rotate180,
			4 => Self::Rotate270,
			_ => Self::Identity,
		}
	}

	/// Whether width and height trade places.
	pub const fn swaps(self) -> bool {
		matches!(self, Self::Rotate90 | Self::Rotate270)
	}

	/// The upright size of a `width` × `height` image.
	pub const fn upright(self, width: u32, height: u32) -> (u32, u32) {
		if self.swaps() {
			(height, width)
		} else {
			(width, height)
		}
	}

	/// Where `rect` of a `width` × `height` image lands upright (the
	/// mapping of Microsoft's desktop duplication sample). `rect` must lie
	/// within the image.
	pub const fn rect(self, rect: Rect, width: u32, height: u32) -> Rect {
		let Rect { x, y, width: w, height: h } = rect;
		match self {
			Self::Identity => rect,
			Self::Rotate90 => Rect { x: height - (y + h), y: x, width: h, height: w },
			Self::Rotate180 => {
				Rect { x: width - (x + w), y: height - (y + h), width: w, height: h }
			},
			Self::Rotate270 => Rect { x: y, y: width - (x + w), width: h, height: w },
		}
	}
}

/// Clips the rectangle from (`left`, `top`) to (`right`, `bottom`) to a
/// `width` × `height` image; `None` when nothing of it is inside.
pub fn clip(left: i32, top: i32, right: i32, bottom: i32, width: u32, height: u32) -> Option<Rect> {
	let clamp = |v: i32, max: u32| u32::try_from(v.max(0)).unwrap_or(0).min(max);
	let (x0, y0) = (clamp(left, width), clamp(top, height));
	let (x1, y1) = (clamp(right, width), clamp(bottom, height));
	(x1 > x0 && y1 > y0).then(|| Rect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 })
}

/// Copies `rect` of an image into its upright copy.
///
/// The image (`src`, rows `src_stride` apart) is `width` × `height` pixels
/// of 4 bytes; `dst` (rows `dst_stride` apart) holds it turned upright by
/// `rotation`. `rect` must lie within the image.
#[allow(clippy::too_many_arguments, reason = "two images and what to copy")]
pub fn rotate(
	src: &[u8],
	src_stride: usize,
	width: u32,
	height: u32,
	rotation: Rotation,
	rect: Rect,
	dst: &mut [u8],
	dst_stride: usize,
) {
	let (w, h) = (width as usize, height as usize);
	for y in rect.y as usize..(rect.y + rect.height) as usize {
		let row = &src[y * src_stride..];
		for x in rect.x as usize..(rect.x + rect.width) as usize {
			let (ux, uy) = match rotation {
				Rotation::Identity => (x, y),
				Rotation::Rotate90 => (h - 1 - y, x),
				Rotation::Rotate180 => (w - 1 - x, h - 1 - y),
				Rotation::Rotate270 => (y, w - 1 - x),
			};
			let at = uy * dst_stride + ux * 4;
			dst[at..at + 4].copy_from_slice(&row[x * 4..x * 4 + 4]);
		}
	}
}

/// Turns scRGB pixels into sRGB ones.
///
/// Windows composes HDR and automatically color managed desktops in scRGB
/// (`DXGI_FORMAT_R16G16B16A16_FLOAT`: linear light, sRGB primaries, a half
/// float per channel). What sRGB cannot show clips: colors outside its
/// gamut, highlights brighter than SDR white.
pub struct ScRgb {
	/// The sRGB byte of every half float, by its bits.
	bytes: Box<[u8]>,
}

impl ScRgb {
	/// Bytes per scRGB pixel.
	const PIXEL: usize = 8;

	/// The conversion for a desktop that shows SDR white as scRGB `white`
	/// (positive; 1 but on HDR displays).
	pub fn new(white: f32) -> Self {
		let bytes = (0..=u16::MAX)
			.map(|bits| (linear_to_srgb((half(bits) / white).clamp(0.0, 1.0)) * 255.0).round() as u8)
			.collect();
		Self { bytes }
	}

	/// Converts `rect` of the scRGB image `src` (rows `src_stride` bytes
	/// apart) into the same place of the BGRA image `dst` (rows `dst_stride`
	/// bytes apart). `rect` must lie within both.
	pub fn convert(
		&self,
		src: &[u8],
		src_stride: usize,
		rect: Rect,
		dst: &mut [u8],
		dst_stride: usize,
	) {
		let (x, width) = (rect.x as usize, rect.width as usize);
		for y in rect.y as usize..(rect.y + rect.height) as usize {
			let from = &src[y * src_stride + x * Self::PIXEL..][..width * Self::PIXEL];
			let to = &mut dst[y * dst_stride + x * 4..][..width * 4];
			let (from, _) = from.as_chunks::<{ Self::PIXEL }>();
			let (to, _) = to.as_chunks_mut::<4>();
			for (&[r0, r1, g0, g1, b0, b1, ..], to) in from.iter().zip(to) {
				let byte = |channel| self.bytes[usize::from(u16::from_le_bytes(channel))];
				*to = [byte([b0, b1]), byte([g0, g1]), byte([r0, r1]), 255];
			}
		}
	}
}

/// What a duplicated pointer shape's bytes are
/// (`DXGI_OUTDUPL_POINTER_SHAPE_TYPE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShapeKind {
	/// One bit per pixel: an AND mask's rows, then as many XOR mask rows
	/// (`_MONOCHROME`; the shape's height counts both).
	Monochrome,
	/// BGRA with straight alpha (`_COLOR`).
	Color,
	/// BGR plus a mask byte: 0 replaces the screen with the color, 0xff
	/// XORs it into the screen (`_MASKED_COLOR`).
	MaskedColor,
}

impl ShapeKind {
	/// The kind `DXGI_OUTDUPL_POINTER_SHAPE_TYPE` value `value` names.
	#[cfg(windows)]
	pub const fn from_dxgi(value: u32) -> Option<Self> {
		match value {
			1 => Some(Self::Monochrome),
			2 => Some(Self::Color),
			4 => Some(Self::MaskedColor),
			_ => None,
		}
	}
}

/// A pixel that inverts the screen beneath it, as a viewer cannot: it shows
/// black, outlined in white where the shape is clear.
const INVERT: [u8; 4] = [0, 0, 0, 255];

/// Turns a duplicated pointer shape (`buffer`, rows `pitch` bytes apart, as
/// `GetFramePointerShape` hands it) into straight RGBA; `None` for a shape
/// too small for its size.
pub fn cursor(
	kind: ShapeKind,
	width: u32,
	height: u32,
	pitch: usize,
	hotspot: [i32; 2],
	buffer: &[u8],
) -> Option<Cursor> {
	let height = if kind == ShapeKind::Monochrome {
		height / 2
	} else {
		height
	};
	let (w, h) = (width as usize, height as usize);
	let rows = if kind == ShapeKind::Monochrome {
		h * 2
	} else {
		h
	};
	let row_bytes = if kind == ShapeKind::Monochrome {
		w.div_ceil(8)
	} else {
		w * 4
	};
	if w == 0 || h == 0 || pitch < row_bytes || buffer.len() < (rows - 1) * pitch + row_bytes {
		return None;
	}
	let mut rgba = vec![0; w * h * 4];
	let mut inverted = vec![false; w * h];
	for y in 0..h {
		for x in 0..w {
			let i = y * w + x;
			let pixel = match kind {
				ShapeKind::Monochrome => {
					let bit = |row: usize| buffer[row * pitch + x / 8] & (0x80 >> (x % 8)) != 0;
					match (bit(y), bit(y + h)) {
						(false, false) => [0, 0, 0, 255],
						(false, true) => [255, 255, 255, 255],
						(true, false) => [0; 4],
						(true, true) => {
							inverted[i] = true;
							INVERT
						},
					}
				},
				ShapeKind::Color => {
					let p = &buffer[y * pitch + x * 4..][..4];
					[p[2], p[1], p[0], p[3]]
				},
				ShapeKind::MaskedColor => {
					let p = &buffer[y * pitch + x * 4..][..4];
					match (p[3], [p[2], p[1], p[0]]) {
						(0, rgb) => [rgb[0], rgb[1], rgb[2], 255],
						(_, [0, 0, 0]) => [0; 4],
						_ => {
							inverted[i] = true;
							INVERT
						},
					}
				},
			};
			rgba[i * 4..i * 4 + 4].copy_from_slice(&pixel);
		}
	}
	for y in 0..h {
		for x in 0..w {
			let i = y * w + x;
			let clear = rgba[i * 4 + 3] == 0;
			let beside = (x > 0 && inverted[i - 1])
				|| (x + 1 < w && inverted[i + 1])
				|| (y > 0 && inverted[i - w])
				|| (y + 1 < h && inverted[i + w]);
			if clear && beside {
				rgba[i * 4..i * 4 + 4].copy_from_slice(&[255; 4]);
			}
		}
	}
	let spot = |v: i32, max: u32| u32::try_from(v).unwrap_or(0).min(max.saturating_sub(1));
	Some(Cursor {
		width,
		height,
		hotspot: [spot(hotspot[0], width), spot(hotspot[1], height)],
		rgba,
	})
}

/// A rectangle of the virtual desktop, in desktop px.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Area {
	/// Left edge.
	pub left:   i32,
	/// Top edge.
	pub top:    i32,
	/// Width.
	pub width:  i32,
	/// Height.
	pub height: i32,
}

/// Where display px (`x`, `y`) of the output at `output` is, for
/// `SendInput`.
///
/// The coordinates are normalized, 0–65535 across the virtual desktop
/// `screen` (`MOUSEEVENTF_VIRTUALDESK`), and name the middle of the desktop
/// pixel the point falls in, kept on the output.
pub fn absolute(x: f32, y: f32, output: Area, screen: Area) -> (i32, i32) {
	let axis = |v: f32, start: i32, size: i32, screen_start: i32, screen_size: i32| {
		let size = size.max(1);
		// Float casts saturate and take NaN to 0; the clamp keeps the rest on
		// the output.
		let px = (v.floor() as i32).clamp(0, size - 1);
		let at = i64::from(start + px - screen_start);
		let span = i64::from(screen_size.max(1));
		let n = ((2 * at + 1) * 65536) / (2 * span);
		i32::try_from(n.clamp(0, 65535)).unwrap_or(0)
	};
	(
		axis(x, output.left, output.width, screen.left, screen.width),
		axis(y, output.top, output.height, screen.top, screen.height),
	)
}

/// One wheel notch (`WHEEL_DELTA`).
const NOTCH: f32 = 120.0;
/// Pixels of a scroll a notch stands for (what browsers scroll per notch).
const NOTCH_PIXELS: f32 = 100.0;
/// Most wheel units one scroll adds, and one send takes: the same limit for
/// both, so that a huge scroll leaves nothing whole behind for later ones.
const MAX_WHEEL_UNITS: f32 = 1e6;

/// Turns a viewer's scrolls into wheel deltas, carrying what is too small
/// to send to the next scroll.
#[derive(Clone, Copy, Debug, Default)]
pub struct Wheel {
	/// Horizontal delta not sent yet.
	x: f32,
	/// Vertical delta not sent yet.
	y: f32,
}

impl Wheel {
	/// Adds a scroll (positive `dy` down, `dx` right; lines, else pixels)
	/// and returns the deltas to send: horizontal (`MOUSEEVENTF_HWHEEL`,
	/// positive right) and vertical (`MOUSEEVENTF_WHEEL`, positive up).
	pub fn add(&mut self, dx: f32, dy: f32, lines: bool) -> (i32, i32) {
		let unit = if lines { NOTCH } else { NOTCH / NOTCH_PIXELS };
		let take = |acc: &mut f32, amount: f32| {
			// Bounded before it is added: a huge scroll would overflow the
			// carry to infinity, and every later scroll would stay there.
			let delta = if amount.is_finite() {
				(amount * unit).clamp(-MAX_WHEEL_UNITS, MAX_WHEEL_UNITS)
			} else {
				0.0
			};
			// Send a capped delta directly: adding it to the carry can
			// round a fraction up to a whole unit.
			if delta.abs() == MAX_WHEEL_UNITS {
				return delta as i32;
			}
			*acc += delta;
			let whole = acc.trunc();
			*acc -= whole;
			whole as i32
		};
		let h = take(&mut self.x, dx);
		let v = take(&mut self.y, dy);
		(h, -v)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A `w` × `h` image whose pixel (x, y) is [x, y, 0, 0].
	fn image(w: u8, h: u8) -> Vec<u8> {
		(0..h)
			.flat_map(|y| (0..w).flat_map(move |x| [x, y, 0, 0]))
			.collect()
	}

	fn pixel(img: &[u8], stride: usize, x: usize, y: usize) -> [u8; 2] {
		[img[y * stride + x * 4], img[y * stride + x * 4 + 1]]
	}

	#[test]
	fn rotation_turns_pixels_and_rects_alike() {
		// A 4 × 3 image (as scanned); every rotation must agree with where
		// its rect mapping puts each pixel.
		let (w, h) = (4, 3);
		let src = image(4, 3);
		for rotation in
			[Rotation::Identity, Rotation::Rotate90, Rotation::Rotate180, Rotation::Rotate270]
		{
			let (uw, uh) = rotation.upright(w, h);
			let mut dst = vec![0xee; (uw * uh * 4) as usize];
			let all = Rect { x: 0, y: 0, width: w, height: h };
			rotate(&src, w as usize * 4, w, h, rotation, all, &mut dst, uw as usize * 4);
			for y in 0..h {
				for x in 0..w {
					let one = rotation.rect(Rect { x, y, width: 1, height: 1 }, w, h);
					assert_eq!((one.width, one.height), (1, 1));
					assert_eq!(
						pixel(&dst, uw as usize * 4, one.x as usize, one.y as usize),
						[x as u8, y as u8],
						"{rotation:?} ({x}, {y})"
					);
				}
			}
		}
	}

	#[test]
	fn quarter_turns_follow_dxgi() {
		// ROTATE90: image (0, 0) is the desktop's top right; ROTATE270: its
		// bottom left (an image 4 wide, 3 tall → a desktop 3 wide, 4 tall).
		let r = |rotation: Rotation| rotation.rect(Rect { x: 0, y: 0, width: 1, height: 1 }, 4, 3);
		assert_eq!((r(Rotation::Rotate90).x, r(Rotation::Rotate90).y), (2, 0));
		assert_eq!((r(Rotation::Rotate270).x, r(Rotation::Rotate270).y), (0, 3));
		assert_eq!((r(Rotation::Rotate180).x, r(Rotation::Rotate180).y), (3, 2));
		let wide = Rect { x: 1, y: 0, width: 3, height: 2 };
		assert_eq!(Rotation::Rotate90.rect(wide, 4, 3), Rect {
			x:      1,
			y:      1,
			width:  2,
			height: 3,
		});
	}

	#[test]
	fn partial_rotation_touches_only_its_rect() {
		let (w, h) = (4, 3);
		let src = image(4, 3);
		let mut dst = vec![0xee; 48];
		let rect = Rect { x: 1, y: 1, width: 2, height: 1 };
		rotate(&src, 16, w, h, Rotation::Rotate90, rect, &mut dst, 12);
		let changed = dst.chunks(4).filter(|p| p[2] != 0xee).count();
		assert_eq!(changed, 2);
	}

	/// scRGB pixels as duplication lays them out, from half float bits.
	fn scrgb(pixels: &[[u16; 4]]) -> Vec<u8> {
		pixels
			.iter()
			.flatten()
			.flat_map(|bits| bits.to_le_bytes())
			.collect()
	}

	#[test]
	fn scrgb_becomes_bgra() {
		// Half floats: 1 = 0x3c00, 0.5 = 0x3800, 2.5 = 0x4100, −1 = 0xbc00.
		let src = scrgb(&[
			[0x3c00, 0x3800, 0, 0x3c00], // orange: channels swap, light encodes
			[0x4100, 0xbc00, 0x7e00, 0], // too bright, out of gamut, NaN
		]);
		let all = Rect { x: 0, y: 0, width: 2, height: 1 };
		let mut dst = [0; 8];
		ScRgb::new(1.0).convert(&src, 16, all, &mut dst, 8);
		assert_eq!(dst, [0, 188, 255, 255, 0, 0, 255, 255]);
	}

	#[test]
	fn hdr_desktops_keep_sdr_white_white() {
		// SDR white at 200 nits is scRGB 2.5; half its light is 1.25 (0x3d00).
		let src = scrgb(&[[0x4100; 4], [0x3d00; 4]]);
		let all = Rect { x: 0, y: 0, width: 2, height: 1 };
		let mut dst = [0; 8];
		ScRgb::new(2.5).convert(&src, 16, all, &mut dst, 8);
		assert_eq!(dst, [255, 255, 255, 255, 188, 188, 188, 255]);
	}

	#[test]
	fn scrgb_converts_only_its_rect_across_padded_rows() {
		// A 3 × 2 white image, 8 bytes of padding after each row.
		let src = scrgb(&[[0x3c00; 4]; 8]);
		let mut dst = [0xee; 24];
		let rect = Rect { x: 1, y: 1, width: 2, height: 1 };
		ScRgb::new(1.0).convert(&src, 32, rect, &mut dst, 12);
		assert_eq!(dst[..16], [0xee; 16]);
		assert_eq!(dst[16..], [255; 8]);
	}

	#[test]
	fn clip_keeps_rects_inside() {
		assert_eq!(clip(-5, 2, 3, 50, 10, 10), Some(Rect { x: 0, y: 2, width: 3, height: 8 }));
		assert_eq!(clip(10, 0, 20, 5, 10, 10), None);
		assert_eq!(clip(3, 3, 3, 9, 10, 10), None);
	}

	#[test]
	fn monochrome_masks() {
		// 2 × 1 shape from four mask combinations over a 4-wide row: AND
		// row then XOR row, one byte each (pitch 1, height counts both).
		let and = 0b0011_0000;
		let xor = 0b0101_0000;
		let shape = cursor(ShapeKind::Monochrome, 4, 2, 1, [1, 0], &[and, xor]).expect("shape");
		assert_eq!((shape.width, shape.height, shape.hotspot), (4, 1, [1, 0]));
		let px: Vec<&[u8]> = shape.rgba.chunks(4).collect();
		assert_eq!(px[0], [0, 0, 0, 255], "AND 0 XOR 0: black");
		assert_eq!(px[1], [255, 255, 255, 255], "AND 0 XOR 1: white");
		// AND 1 XOR 0 is clear, but it borders the inverted pixel: outline.
		assert_eq!(px[2], [255, 255, 255, 255]);
		assert_eq!(px[3], INVERT, "AND 1 XOR 1: inverts");
	}

	#[test]
	fn clear_pixels_away_from_inversion_stay_clear() {
		// 3 × 1: clear, clear, inverted.
		let shape = cursor(ShapeKind::Monochrome, 3, 2, 1, [0, 0], &[0b1110_0000, 0b0010_0000])
			.expect("shape");
		assert_eq!(&shape.rgba[0..4], [0; 4]);
		assert_eq!(&shape.rgba[4..8], [255; 4]);
	}

	#[test]
	fn color_shapes_swap_to_rgba() {
		// 1 × 2, pitch 8 (padding after each pixel).
		let buffer = [10, 20, 30, 128, 0, 0, 0, 0, 1, 2, 3, 255, 0, 0, 0, 0];
		let shape = cursor(ShapeKind::Color, 1, 2, 8, [5, -1], &buffer).expect("shape");
		assert_eq!(shape.rgba, [30, 20, 10, 128, 3, 2, 1, 255]);
		assert_eq!(shape.hotspot, [0, 0], "clamped into the shape");
	}

	#[test]
	fn masked_color_shapes() {
		let buffer = [
			10, 20, 30, 0, // replaces the screen
			0, 0, 0, 255, // XOR black: clear
			9, 9, 9, 255, // XOR a color: inverts
		];
		let shape = cursor(ShapeKind::MaskedColor, 3, 1, 12, [0, 0], &buffer).expect("shape");
		assert_eq!(&shape.rgba[0..4], [30, 20, 10, 255]);
		assert_eq!(&shape.rgba[4..8], [255; 4], "outline beside the inverted pixel");
		assert_eq!(&shape.rgba[8..12], INVERT);
	}

	#[test]
	fn short_shape_buffers_are_refused() {
		assert!(cursor(ShapeKind::Color, 2, 2, 8, [0, 0], &[0; 15]).is_none());
		assert!(cursor(ShapeKind::Color, 2, 2, 4, [0, 0], &[0; 32]).is_none(), "pitch < row");
		assert!(cursor(ShapeKind::Monochrome, 8, 1, 1, [0, 0], &[0; 2]).is_none(), "no rows");
	}

	#[test]
	fn absolute_hits_the_pixel() {
		// Two outputs side by side, 1920 + 1280 wide; the second starts at
		// x = 1920. Windows maps n back to the pixel ⌊n × width / 65536⌋.
		let screen = Area { left: 0, top: -200, width: 3200, height: 1280 };
		let output = Area { left: 1920, top: -200, width: 1280, height: 1024 };
		for ((x, y), pixel) in
			[((0.0, 0.0), (1920, 0)), ((639.5, 511.9), (2559, 511)), ((1279.9, 1023.0), (3199, 1023))]
		{
			let (nx, ny) = absolute(x, y, output, screen);
			let back = ((i64::from(nx) * 3200) >> 16, (i64::from(ny) * 1280) >> 16);
			assert_eq!(back, pixel, "({x}, {y})");
		}
	}

	#[test]
	fn absolute_stays_on_the_output() {
		let screen = Area { left: -1920, top: 0, width: 3840, height: 1080 };
		let output = Area { left: -1920, top: 0, width: 1920, height: 1080 };
		let (nx, ny) = absolute(-50.0, f32::NAN, output, screen);
		assert_eq!(((i64::from(nx) * 3840) >> 16, (i64::from(ny) * 1080) >> 16), (0, 0));
		let (nx, ny) = absolute(5000.0, 5000.0, output, screen);
		assert_eq!(((i64::from(nx) * 3840) >> 16, (i64::from(ny) * 1080) >> 16), (1919, 1079));
	}

	#[test]
	fn huge_scroll_leaves_the_next_ones_alone() {
		let mut wheel = Wheel::default();
		for huge in [f32::MAX, -f32::MAX] {
			let sent = 1_000_000 * huge.signum() as i32;
			assert_eq!(wheel.add(huge, huge, true), (sent, -sent));
			assert_eq!(wheel.add(0.0, 0.0, true), (0, 0));
			assert_eq!(wheel.add(1.0, -1.0, true), (120, 120));
		}
	}

	#[test]
	fn huge_scroll_keeps_the_fraction_of_a_pixel() {
		let mut wheel = Wheel::default();
		assert_eq!(wheel.add(0.82, -0.82, false), (0, 0));
		assert_eq!(wheel.add(f32::MAX, -f32::MAX, false), (1_000_000, 1_000_000));
		assert_eq!(wheel.add(0.0, 0.0, false), (0, 0));
		assert_eq!(wheel.add(0.02, -0.02, false), (1, 1));
	}

	#[test]
	fn wheel_lines_are_notches_and_down_is_negative() {
		let mut wheel = Wheel::default();
		assert_eq!(wheel.add(0.0, 1.0, true), (0, -120));
		assert_eq!(wheel.add(-2.0, -1.0, true), (-240, 120));
	}

	#[test]
	fn wheel_pixels_accumulate() {
		let mut wheel = Wheel::default();
		// 0.5 px is 0.6 units: nothing until a whole unit adds up.
		assert_eq!(wheel.add(0.0, 0.5, false), (0, 0));
		assert_eq!(wheel.add(0.0, 0.5, false), (0, -1));
		// The remainder carries: 0.2 + 120 units.
		assert_eq!(wheel.add(0.0, 100.0, false), (0, -120));
		assert_eq!(wheel.add(0.0, -0.1, false), (0, 0), "0.2 − 0.12 left");
		assert_eq!(wheel.add(100.0, 0.0, false), (120, 0));
		assert_eq!(wheel.add(f32::NAN, f32::INFINITY, false), (0, 0));
	}
}
