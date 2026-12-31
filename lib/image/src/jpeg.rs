//! JPEG beyond the full decode: the embedded EXIF thumbnail, reduced
//! decodes by DCT scaling, and restart-interval strips that let the full
//! decode run on several threads.
//!
//! **Reduced decodes** ([`decode_reduced`]) read the entropy-coded data
//! with their own Huffman decoder and run a reduced inverse DCT on each
//! block's lowest frequencies: 4 × 4 samples per block at ½, 2 × 2 at ¼, the
//! DC term alone at ⅛ (as libjpeg's `scale_num`/`scale_denom` does). No
//! full-size sample is ever produced, so the cost is the entropy decode plus
//! a small fraction of the full decode's IDCT, upsampling and color
//! conversion. Subsampled chroma decodes at a larger IDCT instead of being
//! upsampled (4:2:0 chroma at ¼ uses 4 × 4 per block, landing on the luma
//! grid). Baseline and extended sequential Huffman JPEGs (gray, YCbCr, RGB)
//! decode at the asked scale; progressive ones read their DC scans only and
//! come out at ⅛. Anything else (arithmetic coding, 12-bit, CMYK) reports
//! no reduced decode, and the caller decodes in full.
//!
//! **Restart strips.** A file with restart markers (`DRI`) can be cut where
//! a restart interval starts an MCU row: each band decodes on its own
//! thread. Reduced decodes do this directly; the full decode re-wraps each
//! band as a standalone JPEG ([`strips`]) for zune-jpeg.
//!
//! Every read is bounds-checked: malformed or hostile data fails (or
//! decodes to garbage pixels) without panicking, in time linear in the
//! input.

use std::ops::Range;
#[cfg(native)]
use std::panic::{AssertUnwindSafe, catch_unwind};

use stencil_color::Rgba8;
#[cfg(native)]
use stencil_thread::Qos;

use crate::{Bitmap, Error, Format, Limits, Orientation, exif, malformed, orient};

/// Zigzag order → natural (row-major) order of the 64 coefficients.
pub const ZIGZAG: [u8; 64] = [
	0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
	13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
	52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Bits resolved by one Huffman table lookup.
const FAST: u32 = 11;

/// The largest IDCT a reduced decode runs (subsampled chroma past it is
/// replicated).
const MAX_IDCT: usize = 4;

/// Threads a decode may use: the machine's cores, at most 8 (one where
/// threads are unavailable, as on wasm32).
pub fn threads() -> usize {
	std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
}

/// Runs `band` on each of `jobs` at once: the first on this thread, the
/// others in the user pool (whoever decodes waits for the image). The first
/// error, a band that panicked included.
#[cfg(native)]
pub fn in_bands<J: Send>(
	jobs: Vec<J>,
	band: &(impl Fn(J) -> Result<(), Error> + Sync),
) -> Result<(), Error> {
	let mut jobs = jobs.into_iter();
	let Some(head) = jobs.next() else {
		return Ok(());
	};
	let rest: Vec<J> = jobs.collect();
	let mut results: Vec<Result<(), Error>> = vec![Ok(()); rest.len()];
	let mut first = Ok(());
	stencil_thread::pool(Qos::User).in_place_scope(|scope| {
		for (job, slot) in rest.into_iter().zip(&mut results) {
			scope.spawn(move |_| {
				*slot = catch_unwind(AssertUnwindSafe(|| band(job)))
					.unwrap_or_else(|_| Err(malformed(stencil_i18n::tr!("error.jpeg_band_panicked"))));
			});
		}
		first = band(head);
	});
	results.into_iter().fold(first, Result::and)
}

/// Runs `band` on each of `jobs` in turn (wasm32 has no threads). The first
/// error.
#[cfg(wasm)]
pub fn in_bands<J>(jobs: Vec<J>, band: &impl Fn(J) -> Result<(), Error>) -> Result<(), Error> {
	jobs.into_iter().try_fold((), |(), job| band(job))
}

/// An image decoded at `1 / 2^shift` of its size on each axis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reduced {
	/// Straight RGBA8, upright: `⌈w / 2^shift⌉ × ⌈h / 2^shift⌉` of the
	/// upright `w × h` image.
	pub bitmap: Bitmap,
	/// The reduction reached (a progressive file gives 3 whatever was asked).
	pub shift:  u32,
}

/// Decodes an image at `1 / 2^shift` of its size by DCT scaling, upright.
///
/// `shift` is 1 to 3 (see the module docs). `Ok(None)` when `shift` is out
/// of range, the format is not JPEG or the file's coding has no reduced
/// decode: decode it in full with [`decode`](crate::decode).
///
/// Fails like [`decode`](crate::decode): [`Error::TooLarge`] when the
/// header's size exceeds `limits`, [`Error::Malformed`] for invalid data.
pub fn decode_reduced(
	format: Format,
	bytes: &[u8],
	limits: Limits,
	shift: u32,
) -> Result<Option<Reduced>, Error> {
	if format != Format::Jpeg {
		return Ok(None);
	}
	let _span = tracing::debug_span!("decode_reduced", bytes = bytes.len(), shift).entered();
	reduced(bytes, limits, shift, true)
}

/// [`decode_reduced`] of a JPEG; `ImageIO` first on Apple platforms when
/// `hardware` (tests turn it off to reach the software decoder).
fn reduced(
	bytes: &[u8],
	limits: Limits,
	shift: u32,
	hardware: bool,
) -> Result<Option<Reduced>, Error> {
	if !(1..=3).contains(&shift) {
		return Ok(None);
	}
	let mut walk = Walk::new(bytes)?;
	let first = walk
		.next_scan()?
		.ok_or_else(|| malformed(stencil_i18n::tr!("error.jpeg_without_a_scan")))?;
	reduced_scan(walk, first, limits, shift, hardware)
}

fn reduced_scan(
	mut walk: Walk<'_>,
	first: Scan,
	limits: Limits,
	shift: u32,
	hardware: bool,
) -> Result<Option<Reduced>, Error> {
	let frame = walk
		.frame
		.clone()
		.ok_or_else(|| malformed(stencil_i18n::tr!("error.jpeg_without_a_frame_header")))?;
	if !matches!(frame.marker, 0xc0..=0xc2) || frame.precision != 8 {
		return Ok(None);
	}
	if frame.width == 0 || frame.height == 0 {
		return Err(malformed(stencil_i18n::tr!("error.the_image_has_no_pixels")));
	}
	if !limits.allow(frame.width as u32, frame.height as u32) {
		return Err(Error::TooLarge);
	}
	let rgb = match frame.comps.len() {
		1 => false,
		3 => walk.adobe == Some(0) || frame.comps.iter().map(|c| c.id).eq(*b"RGB"),
		_ => return Ok(None),
	};
	let orientation = walk.orientation();
	#[cfg(target_vendor = "apple")]
	if hardware {
		if let Some(bitmap) = imageio(walk.bytes, &frame, shift) {
			return Ok(Some(Reduced { bitmap: orient(bitmap, orientation), shift }));
		}
		tracing::debug!(shift, "ImageIO cannot decode this JPEG reduced: decoding in software");
	}
	#[cfg(not(target_vendor = "apple"))]
	let _ = hardware;
	let (planes, shift) = if frame.marker == 0xc2 {
		(progressive_dc(&mut walk, &frame, first)?, 3)
	} else {
		(sequential(&mut walk, &frame, first, shift)?, shift)
	};
	let Some(planes) = planes else {
		return Ok(None);
	};
	let bitmap = to_rgba(&frame, &planes, shift, rgb)?;
	Ok(Some(Reduced { bitmap: orient(bitmap, orientation), shift }))
}

/// `ImageIO`'s subsampled decode at `1 / 2^shift` of `frame` (as stored):
/// ¼ halved for ⅛ (`ImageIO` decodes ⅛ in software, ¼ in hardware). `None`
/// when `ImageIO` cannot, or its size is off the reduced grid by more than a
/// pixel (an edge row or column is repeated or dropped to match it).
#[cfg(target_vendor = "apple")]
fn imageio(bytes: &[u8], frame: &Frame, shift: u32) -> Option<Bitmap> {
	let s = shift.min(2);
	let bitmap = crate::apple::subsampled(bytes, 1 << s)?;
	let bitmap = to_size(bitmap, frame.width.div_ceil(1 << s), frame.height.div_ceil(1 << s))?;
	if shift == s {
		return Some(bitmap);
	}
	// 2 × 2 blocks from the top left (the last row and column may be one
	// pixel), on the reduced grid like a DCT-scaled decode.
	let (w, h) = (bitmap.width as usize, bitmap.height as usize);
	let (hw, hh) = (w.div_ceil(2), h.div_ceil(2));
	let mut pixels = Vec::with_capacity(hw * hh);
	for y in 0..hh {
		let rows = [2 * y, (2 * y + 1).min(h - 1)];
		for x in 0..hw {
			let cols = [2 * x, (2 * x + 1).min(w - 1)];
			let mut sum = [0u32; 3];
			for r in rows {
				for c in cols {
					for (s, &v) in sum.iter_mut().zip(&bitmap.pixels[r * w + c].0[..3]) {
						*s += u32::from(v);
					}
				}
			}
			let [r, g, b] = sum.map(|s| ((s + 2) / 4) as u8);
			pixels.push(Rgba8::new(r, g, b, 255));
		}
	}
	Some(Bitmap { width: hw as u32, height: hh as u32, pixels })
}

/// `bitmap` cut or edge-extended to `w × h`, when within a pixel of it.
#[cfg(target_vendor = "apple")]
fn to_size(bitmap: Bitmap, w: usize, h: usize) -> Option<Bitmap> {
	let (bw, bh) = (bitmap.width as usize, bitmap.height as usize);
	if (bw, bh) == (w, h) {
		return Some(bitmap);
	}
	if bw.abs_diff(w) > 1 || bh.abs_diff(h) > 1 {
		return None;
	}
	let pixels = (0..h)
		.flat_map(|y| {
			let row = &bitmap.pixels[y.min(bh - 1) * bw..][..bw];
			(0..w).map(move |x| row[x.min(bw - 1)])
		})
		.collect();
	Some(Bitmap { width: w as u32, height: h as u32, pixels })
}

/// The EXIF thumbnail a JPEG carries (IFD1), upright and aspect-cropped.
///
/// Upright under the image's
/// orientation and cropped to the image's aspect ratio (cameras letterbox
/// 3:2 pictures in 4:3 thumbnails); `None` for other formats, or when there
/// is none or it does not decode.
pub fn thumbnail(format: Format, bytes: &[u8]) -> Option<Bitmap> {
	if format != Format::Jpeg {
		return None;
	}
	let mut walk = Walk::new(bytes).ok()?;
	walk.next_scan().ok()?;
	embedded(&walk, Limits::NONE, 0)
}

/// Take an embedded image when it supplies the requested resolution; otherwise
/// use the coarsest DCT scale that still resolves the preview.
pub(super) fn preview(bytes: &[u8], side: u32, limits: Limits) -> Option<Bitmap> {
	let mut walk = Walk::new(bytes).ok()?;
	let first = walk.next_scan().ok()??;
	let frame = walk.frame.as_ref()?;
	let (w, h) = (frame.width as u32, frame.height as u32);
	if !limits.allow(w, h) || w == 0 || h == 0 {
		return None;
	}
	let long = w.max(h);
	if long > side {
		if let Some(bitmap) = embedded(&walk, limits, side) {
			return Some(bitmap);
		}
		let shift = (long / side).ilog2().min(3);
		if shift > 0
			&& let Some(reduced) = reduced_scan(walk, first, limits, shift, true).ok()?
		{
			return Some(reduced.bitmap);
		}
	}
	crate::decode(Format::Jpeg, bytes, limits).ok()
}

fn embedded(walk: &Walk<'_>, limits: Limits, min_side: u32) -> Option<Bitmap> {
	let frame = walk.frame.as_ref()?;
	let block = walk.exif?;
	let exif = exif::parse(block);
	let thumb = block.get(exif.thumbnail?)?;
	let limits = Limits { side: limits.side.min(2048), pixels: limits.pixels.min(2048 * 2048) };
	if min_side > 0 {
		let mut header = Walk::new(thumb).ok()?;
		header.next_scan().ok()??;
		let frame = header.frame?;
		if frame.width.max(frame.height) < min_side as usize {
			return None;
		}
	}
	let small = crate::decode(Format::Jpeg, thumb, limits)
		.inspect_err(|e| tracing::debug!(error = %e, "cannot decode the EXIF thumbnail"))
		.ok()?;
	let orientation = exif.orientation.unwrap_or_default();
	let small = orient(small, orientation);
	let (w, h) = orientation.display_size(frame.width as u32, frame.height as u32);
	Some(crop_to_aspect(small, w, h))
}

/// The center of `bitmap` with the aspect ratio of `w × h`, when it differs
/// by more than a pixel.
fn crop_to_aspect(bitmap: Bitmap, w: u32, h: u32) -> Bitmap {
	let (bw, bh) = (u64::from(bitmap.width), u64::from(bitmap.height));
	let (w, h) = (u64::from(w.max(1)), u64::from(h.max(1)));
	// Width at the bitmap's height, and height at its width.
	let fit_w = (bh * w + h / 2) / h;
	let fit_h = (bw * h + w / 2) / w;
	let rect = if fit_w + 1 < bw {
		crate::PixelRect::new(((bw - fit_w) / 2) as u32, 0, fit_w.max(1) as u32, bh as u32)
	} else if fit_h + 1 < bh {
		crate::PixelRect::new(0, ((bh - fit_h) / 2) as u32, bw as u32, fit_h.max(1) as u32)
	} else {
		return bitmap;
	};
	bitmap.crop(rect)
}

/// A standalone JPEG per band of MCU rows, for decoding the bands of a
/// baseline file with restart markers in parallel: `(jpeg, first row,
/// rows)` in pixel rows, top to bottom. `None` when the file cannot be cut
/// (no restart markers, several scans, progressive) or `count < 2`.
pub fn strips(bytes: &[u8], count: usize) -> Option<Vec<(Vec<u8>, usize, usize)>> {
	if count < 2 {
		return None;
	}
	let mut walk = Walk::new(bytes).ok()?;
	let scan = walk.next_scan().ok()??;
	let frame = walk.frame.clone()?;
	if !matches!(frame.marker, 0xc0 | 0xc1)
		|| walk.restart == 0
		|| scan.comps.len() != frame.comps.len()
	{
		return None;
	}
	let layout = Layout::of(&frame, &scan);
	let (starts, end) = restarts(bytes, scan.data);
	// One scan only: EOI right after this one.
	if bytes.get(end..end + 2) != Some(&[0xff, 0xd9]) {
		return None;
	}
	let bands = bands(&layout, walk.restart, starts.len(), count)?;
	let row_px = if scan.comps.len() > 1 {
		frame.vmax * 8
	} else {
		8
	};
	let mut out = Vec::with_capacity(bands.len());
	for (i, rows) in bands.iter().enumerate() {
		let from = segment_start(&starts, scan.data, rows.start * layout.mpr / walk.restart)?;
		// Up to the restart marker opening the next band.
		let to = match bands.get(i + 1) {
			Some(next) => {
				segment_start(&starts, scan.data, next.start * layout.mpr / walk.restart)? - 2
			},
			None => end,
		};
		let y = rows.start * row_px;
		let height = (rows.end * row_px).min(frame.height) - y;
		let mut jpeg = Vec::with_capacity(to - from + 1024);
		jpeg.extend_from_slice(&[0xff, 0xd8]);
		for &(marker, ref range) in &walk.segments {
			match marker {
				// Metadata stays out (the whole file's orientation applies).
				0xe1..=0xed | 0xef | 0xfe => {},
				0xc0 | 0xc1 => {
					let mut sof = bytes[range.clone()].to_vec();
					sof[5..7].copy_from_slice(&u16::try_from(height).ok()?.to_be_bytes());
					jpeg.extend_from_slice(&sof);
				},
				_ => jpeg.extend_from_slice(&bytes[range.clone()]),
			}
		}
		jpeg.extend_from_slice(&bytes[scan.header.clone()]);
		jpeg.extend_from_slice(&bytes[from..to]);
		jpeg.extend_from_slice(&[0xff, 0xd9]);
		out.push((jpeg, y, height));
	}
	Some(out)
}

// ------------------------------------------------------------- headers

/// A frame component.
#[derive(Clone, Debug)]
struct Comp {
	/// Its identifier.
	id: u8,
	/// Horizontal sampling factor.
	h:  usize,
	/// Vertical sampling factor.
	v:  usize,
	/// Quantization table.
	tq: usize,
}

/// The frame header.
#[derive(Clone, Debug)]
struct Frame {
	/// Its `SOFn` marker.
	marker:    u8,
	/// Bits per sample.
	precision: u8,
	/// Width in px.
	width:     usize,
	/// Height in px.
	height:    usize,
	/// Components.
	comps:     Vec<Comp>,
	/// Largest horizontal sampling factor.
	hmax:      usize,
	/// Largest vertical sampling factor.
	vmax:      usize,
	/// MCUs per row (interleaved).
	mcux:      usize,
	/// MCU rows (interleaved).
	mcuy:      usize,
}

impl Frame {
	/// Blocks per row and column of component `c` (padded to whole MCUs).
	fn blocks(&self, c: usize) -> (usize, usize) {
		if self.comps.len() == 1 {
			(self.width.div_ceil(8), self.height.div_ceil(8))
		} else {
			(self.mcux * self.comps[c].h, self.mcuy * self.comps[c].v)
		}
	}
}

/// A scan header.
struct Scan {
	/// `(frame component, DC table, AC table)`.
	comps:  Vec<(usize, usize, usize)>,
	/// Spectral selection start.
	ss:     u8,
	/// Successive approximation: high bit.
	ah:     u8,
	/// Successive approximation: low bit.
	al:     u8,
	/// The `SOS` segment (marker included).
	header: Range<usize>,
	/// Where its entropy-coded data starts.
	data:   usize,
}

/// A marker-by-marker walk of a JPEG: tables and parameters as they stand
/// at each scan.
struct Walk<'a> {
	/// The file.
	bytes:    &'a [u8],
	/// Where the walk is.
	at:       usize,
	/// The frame, once seen.
	frame:    Option<Frame>,
	/// Quantization tables, natural order.
	qt:       [[u16; 64]; 4],
	/// DC Huffman tables.
	dc:       [Option<Box<Huff>>; 4],
	/// AC Huffman tables.
	ac:       [Option<Box<Huff>>; 4],
	/// Restart interval in MCUs (0: none).
	restart:  usize,
	/// Adobe's color transform.
	adobe:    Option<u8>,
	/// The EXIF block (`APP1`).
	exif:     Option<&'a [u8]>,
	/// Segments before the first scan: marker and bytes (marker included).
	segments: Vec<(u8, Range<usize>)>,
	/// A scan was reached.
	scanned:  bool,
}

impl<'a> Walk<'a> {
	/// A walk over `bytes`, which must start with `SOI`.
	fn new(bytes: &'a [u8]) -> Result<Self, Error> {
		if !bytes.starts_with(&[0xff, 0xd8]) {
			return Err(malformed(stencil_i18n::tr!("error.not_a_jpeg")));
		}
		Ok(Self {
			bytes,
			at: 2,
			frame: None,
			qt: [[1; 64]; 4],
			dc: [None, None, None, None],
			ac: [None, None, None, None],
			restart: 0,
			adobe: None,
			exif: None,
			segments: Vec::new(),
			scanned: false,
		})
	}

	/// The orientation the EXIF block states.
	fn orientation(&self) -> Orientation {
		self
			.exif
			.and_then(|b| exif::parse(b).orientation)
			.unwrap_or_default()
	}

	/// Reads markers up to the next scan (`None` at the end of the image).
	/// After a scan, the walk continues from [`Walk::at`], which the caller
	/// moves past the scan's data.
	fn next_scan(&mut self) -> Result<Option<Scan>, Error> {
		let bytes = self.bytes;
		loop {
			// Fill bytes (0xFF runs) before a marker are allowed.
			while bytes.get(self.at) == Some(&0xff) && bytes.get(self.at + 1) == Some(&0xff) {
				self.at += 1;
			}
			if bytes.get(self.at) != Some(&0xff) {
				return Ok(None);
			}
			let Some(&marker) = bytes.get(self.at + 1) else {
				return Ok(None);
			};
			let start = self.at;
			self.at += 2;
			match marker {
				0xd8 | 0x01 | 0xd0..=0xd7 => continue,
				0xd9 => return Ok(None),
				_ => {},
			}
			let len = bytes
				.get(self.at..)
				.and_then(<[u8]>::first_chunk)
				.map(|&b| usize::from(u16::from_be_bytes(b)))
				.filter(|&len| len >= 2)
				.ok_or_else(|| malformed(stencil_i18n::tr!("error.truncated_jpeg_segment")))?;
			let seg = bytes
				.get(self.at + 2..self.at + len)
				.ok_or_else(|| malformed(stencil_i18n::tr!("error.truncated_jpeg_segment")))?;
			self.at += len;
			if !self.scanned && marker != 0xda {
				self.segments.push((marker, start..self.at));
			}
			match marker {
				0xc4 => self.dht(seg)?,
				0xdb => self.dqt(seg)?,
				0xdd => {
					let b = seg
						.first_chunk()
						.ok_or_else(|| malformed(stencil_i18n::tr!("error.short_dri")))?;
					self.restart = usize::from(u16::from_be_bytes(*b));
				},
				0xc0..=0xcf if self.frame.is_none() => self.frame = Some(sof(marker, seg)?),
				0xda => {
					let scan = self.sos(seg, start..self.at)?;
					self.scanned = true;
					return Ok(Some(scan));
				},
				0xe1 if self.exif.is_none() && seg.starts_with(b"Exif\0\0") => self.exif = Some(seg),
				0xee if seg.starts_with(b"Adobe") => self.adobe = seg.get(11).copied(),
				_ => {},
			}
		}
	}

	/// Quantization tables.
	fn dqt(&mut self, mut seg: &[u8]) -> Result<(), Error> {
		while let Some((&pt, rest)) = seg.split_first() {
			let (wide, t) = (pt >> 4 != 0, usize::from(pt & 15));
			let size = if wide { 128 } else { 64 };
			let values = rest
				.get(..size)
				.ok_or_else(|| malformed(stencil_i18n::tr!("error.short_dqt")))?;
			let table = self
				.qt
				.get_mut(t)
				.ok_or_else(|| malformed(stencil_i18n::tr!("error.bad_dqt_table")))?;
			for (k, &nat) in ZIGZAG.iter().enumerate() {
				table[usize::from(nat)] = if wide {
					u16::from_be_bytes([values[2 * k], values[2 * k + 1]])
				} else {
					u16::from(values[k])
				};
			}
			seg = &rest[size..];
		}
		Ok(())
	}

	/// Huffman tables.
	fn dht(&mut self, mut seg: &[u8]) -> Result<(), Error> {
		while let Some((&tc, rest)) = seg.split_first() {
			let counts: &[u8; 16] = rest
				.first_chunk()
				.ok_or_else(|| malformed(stencil_i18n::tr!("error.short_dht")))?;
			let total: usize = counts.iter().map(|&c| usize::from(c)).sum();
			let symbols = rest
				.get(16..16 + total)
				.ok_or_else(|| malformed(stencil_i18n::tr!("error.short_dht")))?;
			let table = Some(Box::new(Huff::new(counts, symbols)?));
			let slot = match tc >> 4 {
				0 => self.dc.get_mut(usize::from(tc & 15)),
				_ => self.ac.get_mut(usize::from(tc & 15)),
			};
			*slot.ok_or_else(|| malformed(stencil_i18n::tr!("error.bad_dht_table")))? = table;
			seg = &rest[16 + total..];
		}
		Ok(())
	}

	/// A scan header, checked against the frame and tables.
	fn sos(&self, seg: &[u8], header: Range<usize>) -> Result<Scan, Error> {
		let frame = self
			.frame
			.as_ref()
			.ok_or_else(|| malformed(stencil_i18n::tr!("error.scan_before_the_frame_header")))?;
		let bad = || malformed(stencil_i18n::tr!("error.bad_jpeg_scan_header"));
		let n = usize::from(*seg.first().ok_or_else(bad)?);
		if n == 0 || n > 4 || seg.len() < 1 + 2 * n + 3 {
			return Err(bad());
		}
		let mut comps: Vec<(usize, usize, usize)> = Vec::with_capacity(n);
		for pair in seg[1..=(2 * n)].as_chunks::<2>().0 {
			let c = frame
				.comps
				.iter()
				.position(|c| c.id == pair[0])
				.ok_or_else(bad)?;
			if comps.iter().any(|&(o, ..)| o == c) {
				return Err(bad());
			}
			comps.push((c, usize::from(pair[1] >> 4 & 3), usize::from(pair[1] & 3)));
		}
		let tail = &seg[1 + 2 * n..];
		Ok(Scan {
			comps,
			ss: tail[0],
			ah: tail[2] >> 4,
			al: tail[2] & 15,
			header: header.clone(),
			data: header.end,
		})
	}
}

/// A frame header.
fn sof(marker: u8, seg: &[u8]) -> Result<Frame, Error> {
	let bad = || malformed(stencil_i18n::tr!("error.bad_jpeg_frame_header"));
	let &[precision, h0, h1, w0, w1, n] = seg.get(..6).ok_or_else(bad)? else {
		return Err(bad());
	};
	let (width, height) =
		(usize::from(u16::from_be_bytes([w0, w1])), usize::from(u16::from_be_bytes([h0, h1])));
	let n = usize::from(n);
	let specs = seg.get(6..6 + 3 * n).ok_or_else(bad)?;
	let comps: Vec<Comp> = specs
		.as_chunks::<3>()
		.0
		.iter()
		.map(|&[id, hv, tq]| Comp {
			id,
			h: usize::from(hv >> 4),
			v: usize::from(hv & 15),
			tq: usize::from(tq),
		})
		.collect();
	if comps.is_empty()
		|| comps
			.iter()
			.any(|c| !(1..=4).contains(&c.h) || !(1..=4).contains(&c.v) || c.tq > 3)
	{
		return Err(bad());
	}
	let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1);
	let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1);
	Ok(Frame {
		marker,
		precision,
		width,
		height,
		mcux: width.div_ceil(8 * hmax),
		mcuy: height.div_ceil(8 * vmax),
		comps,
		hmax,
		vmax,
	})
}

/// Offsets just past each restart marker in the entropy-coded data from
/// `from`, and where that data ends (the next other marker, or the end).
fn restarts(bytes: &[u8], from: usize) -> (Vec<usize>, usize) {
	let mut starts = Vec::new();
	let mut at = from;
	while let Some(i) = bytes
		.get(at..)
		.and_then(|rest| rest.iter().position(|&b| b == 0xff))
	{
		let ff = at + i;
		match bytes.get(ff + 1) {
			Some(0 | 0xff) => at = ff + 1,
			Some(0xd0..=0xd7) => {
				starts.push(ff + 2);
				at = ff + 2;
			},
			_ => return (starts, ff),
		}
	}
	(starts, bytes.len())
}

/// Where restart segment `j` starts.
fn segment_start(starts: &[usize], data: usize, j: usize) -> Option<usize> {
	if j == 0 {
		Some(data)
	} else {
		starts.get(j - 1).copied()
	}
}

/// Up to `count` bands of MCU rows that each start with a restart
/// interval; `None` when fewer than two are possible.
fn bands(
	layout: &Layout,
	restart: usize,
	segments: usize,
	count: usize,
) -> Option<Vec<Range<usize>>> {
	if restart == 0 || layout.rows < 2 {
		return None;
	}
	// Rows where a restart interval begins: multiples of `step`.
	let step = restart / gcd(layout.mpr, restart);
	let count = count.min(layout.rows / step.max(1));
	if count < 2 {
		return None;
	}
	let mut edges = vec![0];
	for i in 1..count {
		let ideal = layout.rows * i / count;
		let row = (ideal + step / 2) / step * step;
		if row > *edges.last()? && row < layout.rows && row * layout.mpr / restart <= segments {
			edges.push(row);
		}
	}
	edges.push(layout.rows);
	let bands: Vec<Range<usize>> = edges.array_windows().map(|&[a, b]| a..b).collect();
	(bands.len() >= 2).then_some(bands)
}

/// Greatest common divisor.
const fn gcd(mut a: usize, mut b: usize) -> usize {
	while b != 0 {
		(a, b) = (b, a % b);
	}
	a
}

// ------------------------------------------------------------- huffman

/// A Huffman table with one-lookup decoding of codes up to [`FAST`] bits.
struct Huff {
	/// `len << 8 | symbol` by the next [`FAST`] bits (0: longer code).
	fast:    [u16; 1 << FAST],
	/// AC shortcut by the next [`FAST`] bits, when code and magnitude fit:
	/// `value << 8 | run << 4 | total length` (0: none).
	fast_ac: [i16; 1 << FAST],
	/// Largest code of each length (−1: none).
	maxcode: [i32; 17],
	/// Index into `values` of each length's first code, minus that code.
	offset:  [i32; 17],
	/// Symbols in code order.
	values:  [u8; 256],
}

impl Huff {
	/// The table of `counts` codes per length 1–16 for `symbols`.
	fn new(counts: &[u8; 16], symbols: &[u8]) -> Result<Self, Error> {
		let mut h = Self {
			fast:    [0; 1 << FAST],
			fast_ac: [0; 1 << FAST],
			maxcode: [-1; 17],
			offset:  [0; 17],
			values:  [0; 256],
		};
		if symbols.len() > 256 {
			return Err(malformed(stencil_i18n::tr!("error.bad_huffman_table")));
		}
		h.values[..symbols.len()].copy_from_slice(symbols);
		let (mut code, mut k) = (0i32, 0usize);
		for len in 1..=16usize {
			let n = usize::from(counts[len - 1]);
			h.offset[len] = k as i32 - code;
			for _ in 0..n {
				if code >= 1 << len {
					return Err(malformed(stencil_i18n::tr!("error.bad_huffman_table")));
				}
				if len <= FAST as usize {
					let shift = FAST as usize - len;
					let sym = symbols[k];
					for i in (code as usize) << shift..((code as usize) + 1) << shift {
						h.fast[i] = (len as u16) << 8 | u16::from(sym);
						// Run, size and the magnitude bits within the lookup.
						let (run, size) = (usize::from(sym >> 4), usize::from(sym & 15));
						if size != 0 && len + size <= FAST as usize {
							let bits = (i >> (FAST as usize - len - size)) & ((1 << size) - 1);
							let v = extend(bits as i32, size as u32);
							if (-128..128).contains(&v) {
								h.fast_ac[i] = ((v << 8) | (run << 4) as i32 | (len + size) as i32) as i16;
							}
						}
					}
				}
				code += 1;
				k += 1;
			}
			if n > 0 {
				h.maxcode[len] = code - 1;
			}
			code <<= 1;
		}
		Ok(h)
	}
}

/// A magnitude category's `size` bits as a signed value (JPEG F.12).
const fn extend(bits: i32, size: u32) -> i32 {
	if size == 0 {
		0
	} else if bits < 1 << (size - 1) {
		bits - (1 << size) + 1
	} else {
		bits
	}
}

/// The entropy-coded bit stream: stuffed zero bytes removed, stopping at
/// markers (past which it reads zeros).
struct Bits<'a> {
	/// The file.
	data: &'a [u8],
	/// The next byte.
	pos:  usize,
	/// Bits, most significant first.
	acc:  u64,
	/// Valid bits in `acc`.
	n:    u32,
}

impl<'a> Bits<'a> {
	const fn new(data: &'a [u8], pos: usize) -> Self {
		Self { data, pos, acc: 0, n: 0 }
	}

	/// Tops the buffer up past 56 bits.
	#[inline]
	fn refill(&mut self) {
		// Eight bytes without a 0xFF go in at once.
		if let Some(&chunk) = self.data.get(self.pos..).and_then(<[u8]>::first_chunk) {
			let x = u64::from_be_bytes(chunk);
			let inv = !x;
			if inv.wrapping_sub(0x0101_0101_0101_0101) & !inv & 0x8080_8080_8080_8080 == 0 {
				let take = (64 - self.n) / 8;
				self.acc |= (x >> (64 - take * 8)) << (64 - self.n - take * 8);
				self.n += take * 8;
				self.pos += take as usize;
				return;
			}
		}
		while self.n <= 56 {
			let b = match self.data.get(self.pos) {
				Some(0xff) if self.data.get(self.pos + 1) == Some(&0) => {
					self.pos += 2;
					0xff
				},
				// A marker (or the end): zeros from here.
				Some(0xff) | None => 0,
				Some(&b) => {
					self.pos += 1;
					b
				},
			};
			self.acc |= u64::from(b) << (56 - self.n);
			self.n += 8;
		}
	}

	#[inline]
	fn ensure(&mut self) {
		if self.n < 32 {
			self.refill();
		}
	}

	#[inline]
	const fn peek(&self, k: u32) -> u32 {
		(self.acc >> (64 - k)) as u32
	}

	#[inline]
	const fn skip(&mut self, k: u32) {
		self.acc <<= k;
		self.n -= k;
	}

	/// `size` bits as a signed value (at most 16; needs [`Bits::ensure`]).
	#[inline]
	const fn receive(&mut self, size: u32) -> i32 {
		if size == 0 {
			return 0;
		}
		let bits = self.peek(size) as i32;
		self.skip(size);
		extend(bits, size)
	}

	/// The next symbol of `h` (needs [`Bits::ensure`]).
	#[inline]
	fn symbol(&mut self, h: &Huff) -> Result<u8, Error> {
		let e = h.fast[self.peek(FAST) as usize];
		if e != 0 {
			self.skip(u32::from(e >> 8));
			return Ok(e as u8);
		}
		let code = self.peek(16) as i32;
		for len in FAST as usize + 1..=16 {
			let c = code >> (16 - len);
			if c <= h.maxcode[len] {
				self.skip(len as u32);
				return h
					.values
					.get((h.offset[len] + c) as usize)
					.copied()
					.ok_or_else(|| malformed(stencil_i18n::tr!("error.bad_huffman_code")));
			}
		}
		Err(malformed(stencil_i18n::tr!("error.bad_huffman_code")))
	}

	/// Skips to just past the next restart marker and clears the buffer.
	fn restart(&mut self) {
		self.acc = 0;
		self.n = 0;
		while let Some(&b) = self.data.get(self.pos) {
			if b == 0xff {
				match self.data.get(self.pos + 1) {
					Some(0xd0..=0xd7) => {
						self.pos += 2;
						return;
					},
					Some(0 | 0xff) => self.pos += 1,
					// Another marker: the data is cut short.
					_ => return,
				}
			} else {
				self.pos += 1;
			}
		}
	}
}

// -------------------------------------------------------- reduced decode

/// One component's samples at the reduced scale.
struct Plane {
	/// Rows of samples.
	pixels: Vec<u8>,
	/// Samples per row.
	stride: usize,
	/// IDCT output width per block.
	nx:     usize,
	/// IDCT output height per block.
	ny:     usize,
	/// Output px per sample, across (the luma grid over this plane's).
	repx:   usize,
	/// Output px per sample, down.
	repy:   usize,
}

impl Plane {
	/// The samples of output row `y`.
	fn row(&self, y: usize) -> &[u8] {
		&self.pixels[(y / self.repy) * self.stride..]
	}
}

/// A scan's block order: MCUs of `units` (component, blocks across, blocks
/// down), `mpr` per row, `rows` rows.
struct Layout {
	/// `(frame component, blocks across, blocks down)` per MCU.
	units: Vec<(usize, usize, usize)>,
	/// MCUs per row.
	mpr:   usize,
	/// MCU rows.
	rows:  usize,
}

impl Layout {
	/// The order of `scan` in `frame` (JPEG A.2): interleaved MCUs, or one
	/// component's blocks row by row.
	fn of(frame: &Frame, scan: &Scan) -> Self {
		if let [(c, ..)] = scan.comps[..] {
			let comp = &frame.comps[c];
			let (w, h) = if frame.comps.len() == 1 {
				(frame.width, frame.height)
			} else {
				(
					(frame.width * comp.h).div_ceil(frame.hmax),
					(frame.height * comp.v).div_ceil(frame.vmax),
				)
			};
			Self { units: vec![(c, 1, 1)], mpr: w.div_ceil(8), rows: h.div_ceil(8) }
		} else {
			let units = scan
				.comps
				.iter()
				.map(|&(c, ..)| (c, frame.comps[c].h, frame.comps[c].v))
				.collect();
			Self { units, mpr: frame.mcux, rows: frame.mcuy }
		}
	}
}

/// The per-component work of a sequential scan.
struct Unit<'a> {
	/// DC table.
	dc:     &'a Huff,
	/// AC table.
	ac:     &'a Huff,
	/// Dequantization, natural order.
	q:      &'a [u16; 64],
	/// IDCT output size.
	nx:     usize,
	/// IDCT output size.
	ny:     usize,
	/// Blocks across and down per MCU.
	bh:     usize,
	/// Blocks down per MCU.
	bv:     usize,
	/// Plane row length.
	stride: usize,
	/// Natural index kept at each zigzag position (64: dropped).
	keep:   [u8; 64],
	/// The last zigzag position kept.
	last:   usize,
}

/// Decodes the sequential scans into planes at `1 / 2^shift`, restart
/// bands in parallel when the file allows. `None` when the sampling cannot
/// map onto the reduced grid.
fn sequential(
	walk: &mut Walk<'_>,
	frame: &Frame,
	first: Scan,
	shift: u32,
) -> Result<Option<Vec<Plane>>, Error> {
	let n = 8 >> shift;
	let mut planes = Vec::with_capacity(frame.comps.len());
	for (c, comp) in frame.comps.iter().enumerate() {
		if !frame.hmax.is_multiple_of(comp.h) || !frame.vmax.is_multiple_of(comp.v) {
			return Ok(None);
		}
		let (sx, sy) = (n * frame.hmax / comp.h, n * frame.vmax / comp.v);
		// The supported IDCT sizes (1, 2, 4) are the divisors of MAX_IDCT.
		// Use the largest that tiles each span exactly: 6 px need 2 samples
		// repeated 3 times, not 4 samples.
		let (nx, ny) = (gcd(sx, MAX_IDCT), gcd(sy, MAX_IDCT));
		let (bw, bh) = frame.blocks(c);
		planes.push(Plane {
			pixels: vec![0; bw * nx * bh * ny],
			stride: bw * nx,
			nx,
			ny,
			repx: sx / nx,
			repy: sy / ny,
		});
	}
	let mut scan = Some(first);
	let mut seen = 0usize;
	while let Some(s) = scan.take() {
		let layout = Layout::of(frame, &s);
		let (starts, end) = restarts(walk.bytes, s.data);
		let units: Vec<Unit<'_>> = layout
			.units
			.iter()
			.zip(&s.comps)
			.map(|(&(c, bh, bv), &(_, td, ta))| {
				let p = &planes[c];
				let dc = walk.dc[td]
					.as_deref()
					.ok_or_else(|| malformed(stencil_i18n::tr!("error.missing_dc_table")))?;
				let ac = walk.ac[ta]
					.as_deref()
					.ok_or_else(|| malformed(stencil_i18n::tr!("error.missing_ac_table")))?;
				let mut keep = [64u8; 64];
				let mut last = 0;
				for (k, &nat) in ZIGZAG.iter().enumerate() {
					if usize::from(nat / 8) < p.ny && usize::from(nat % 8) < p.nx {
						keep[k] = nat;
						last = k;
					}
				}
				Ok(Unit {
					dc,
					ac,
					q: &walk.qt[frame.comps[c].tq],
					nx: p.nx,
					ny: p.ny,
					bh,
					bv,
					stride: p.stride,
					keep,
					last,
				})
			})
			.collect::<Result<_, Error>>()?;
		// Each unit's plane cut into the bands' rows.
		let bands = bands(&layout, walk.restart, starts.len(), threads())
			.unwrap_or_else(|| std::iter::once(0..layout.rows).collect());
		let mut cuts: Vec<Vec<&mut [u8]>> = bands.iter().map(|_| Vec::new()).collect();
		let mut by_comp: Vec<Option<&mut Plane>> = planes.iter_mut().map(Some).collect();
		for &(c, _, bv) in &layout.units {
			let p = by_comp[c]
				.take()
				.ok_or_else(|| malformed(stencil_i18n::tr!("error.bad_jpeg_scan_header")))?;
			let row = bv * p.ny * p.stride;
			let mut rest = p.pixels.as_mut_slice();
			for (cut, band) in cuts.iter_mut().zip(&bands) {
				let take = (band.len() * row).min(rest.len());
				let (head, tail) = rest.split_at_mut(take);
				cut.push(head);
				rest = tail;
			}
		}
		let bytes = walk.bytes;
		let restart = walk.restart;
		let run = |(band, mut out): (Range<usize>, Vec<&mut [u8]>)| -> Result<(), Error> {
			let from = segment_start(&starts, s.data, band.start * layout.mpr / restart.max(1))
				.unwrap_or(s.data);
			decode_band(bytes, from, &layout, &units, restart, band, &mut out)
		};
		let jobs: Vec<(Range<usize>, Vec<&mut [u8]>)> = bands.into_iter().zip(cuts).collect();
		in_bands(jobs, &run)?;
		for &(c, ..) in &s.comps {
			seen |= 1 << c;
		}
		walk.at = end;
		if seen.count_ones() as usize == frame.comps.len() {
			break;
		}
		scan = walk.next_scan()?;
	}
	Ok(Some(planes))
}

/// Decodes MCU rows `band` (starting at a restart interval, at byte
/// `from`) into `out`: each unit's plane rows of the band.
fn decode_band(
	bytes: &[u8],
	from: usize,
	layout: &Layout,
	units: &[Unit<'_>],
	restart: usize,
	band: Range<usize>,
	out: &mut [&mut [u8]],
) -> Result<(), Error> {
	let mut bits = Bits::new(bytes, from);
	let mut preds = [0i32; 4];
	let mut coef = [0i32; 64];
	let mut done = 0usize;
	for row in 0..band.len() {
		for m in 0..layout.mpr {
			if restart > 0 && done > 0 && done.is_multiple_of(restart) {
				bits.restart();
				preds = [0; 4];
			}
			done += 1;
			for (i, u) in units.iter().enumerate() {
				for v in 0..u.bv {
					for h in 0..u.bh {
						let ac = block(&mut bits, u, &mut preds[i], &mut coef)?;
						let (x, y) = ((m * u.bh + h) * u.nx, (row * u.bv + v) * u.ny);
						idct(u, &mut coef, ac, &mut out[i][y * u.stride + x..]);
					}
				}
			}
		}
	}
	Ok(())
}

/// Decodes one block's coefficients, keeping the unit's low frequencies
/// (dequantized, natural order) in `coef`; true when a kept AC term is
/// non-zero.
#[inline]
fn block(
	bits: &mut Bits<'_>,
	u: &Unit<'_>,
	pred: &mut i32,
	coef: &mut [i32; 64],
) -> Result<bool, Error> {
	bits.ensure();
	let size = u32::from(bits.symbol(u.dc)?);
	if size > 16 {
		return Err(malformed(stencil_i18n::tr!("error.bad_dc_coefficient")));
	}
	*pred = pred.wrapping_add(bits.receive(size));
	coef[0] = pred.wrapping_mul(i32::from(u.q[0]));
	let mut ac = false;
	let mut k = 1;
	while k < 64 {
		bits.ensure();
		let f = u.ac.fast_ac[bits.peek(FAST) as usize];
		let (run, value) = if f != 0 {
			bits.skip((f & 15) as u32);
			(((f >> 4) & 15) as usize, i32::from(f >> 8))
		} else {
			let rs = bits.symbol(u.ac)?;
			let (run, size) = (usize::from(rs >> 4), u32::from(rs & 15));
			if size == 0 {
				if run == 15 {
					k += 16;
					continue;
				}
				break;
			}
			(run, bits.receive(size))
		};
		k += run;
		if k <= u.last
			&& let Some(&nat) = u.keep.get(k)
			&& nat < 64
		{
			coef[usize::from(nat)] = value.wrapping_mul(i32::from(u.q[usize::from(nat)]));
			ac = true;
		}
		k += 1;
	}
	Ok(ac)
}

/// The `n`-point IDCT (`n` 1, 2 or 4) of `f` with the 8-point IDCT's
/// normalization, `0.5 · C(u) · cos((2x + 1)uπ / 2n)`, so a block keeps its
/// mean. Butterflies: 6 multiplies for 4 points.
#[inline]
fn idct_1d(n: usize, f: [f32; 4]) -> [f32; 4] {
	/// `0.5 / √2`.
	const K: f32 = 0.353_553_4;
	/// `0.5 · cos(π / 8)`.
	const A: f32 = 0.461_939_77;
	/// `0.5 · cos(3π / 8)`.
	const B: f32 = 0.191_341_72;
	match n {
		1 => [K * f[0], 0.0, 0.0, 0.0],
		2 => [K * (f[0] + f[1]), K * (f[0] - f[1]), 0.0, 0.0],
		_ => {
			let (e0, e1) = (K * (f[0] + f[2]), K * (f[0] - f[2]));
			let (o0, o1) = (A.mul_add(f[1], B * f[3]), B.mul_add(f[1], -A * f[3]));
			[e0 + o0, e1 + o1, e1 - o1, e0 - o0]
		},
	}
}

/// The reduced IDCT of the kept coefficients into `out` (rows `stride`
/// apart), clearing them for the next block.
#[inline]
fn idct(u: &Unit<'_>, coef: &mut [i32; 64], ac: bool, out: &mut [u8]) {
	let (nx, ny) = (u.nx, u.ny);
	if !ac {
		// Flat: the DC term alone (F / 8).
		let v = clamp((coef[0] as f32).mul_add(0.125, 128.0));
		coef[0] = 0;
		for row in out.chunks_mut(u.stride).take(ny) {
			row[..nx].fill(v);
		}
		return;
	}
	// Rows, then columns (coefficients past `nx`, `ny` are zero).
	let mut rows = [[0.0f32; 4]; 4];
	for (v, r) in rows.iter_mut().enumerate().take(ny) {
		let f = &mut coef[v * 8..v * 8 + 4];
		*r = idct_1d(nx, [f[0] as f32, f[1] as f32, f[2] as f32, f[3] as f32]);
		f.fill(0);
	}
	let mut cols = [[0.0f32; 4]; 4];
	for (x, c) in cols.iter_mut().enumerate().take(nx) {
		*c = idct_1d(ny, [rows[0][x], rows[1][x], rows[2][x], rows[3][x]]);
	}
	for (y, row) in out.chunks_mut(u.stride).enumerate().take(ny) {
		for (x, px) in row[..nx].iter_mut().enumerate() {
			*px = clamp(cols[x][y] + 128.0);
		}
	}
}

/// A sample rounded and clamped to `0..=255`.
#[inline]
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0..=255")]
fn clamp(v: f32) -> u8 {
	(v + 0.5).clamp(0.0, 255.0) as u8
}

/// A progressive file's DC scans into planes at ⅛ (one sample per block),
/// skipping every AC scan.
fn progressive_dc(
	walk: &mut Walk<'_>,
	frame: &Frame,
	first: Scan,
) -> Result<Option<Vec<Plane>>, Error> {
	if frame
		.comps
		.iter()
		.any(|c| !frame.hmax.is_multiple_of(c.h) || !frame.vmax.is_multiple_of(c.v))
	{
		return Ok(None);
	}
	let mut dcs: Vec<Vec<i32>> = (0..frame.comps.len())
		.map(|c| {
			let (bw, bh) = frame.blocks(c);
			vec![0; bw * bh]
		})
		.collect();
	// Tables as they stood at the first scan (a later DQT is not allowed to
	// change a table in use).
	let qt = walk.qt;
	let mut scan = Some(first);
	while let Some(s) = scan.take() {
		let (_, end) = restarts(walk.bytes, s.data);
		if s.ss == 0 {
			dc_scan(walk, frame, &s, &mut dcs)?;
		}
		walk.at = end;
		scan = walk.next_scan()?;
	}
	let planes = frame
		.comps
		.iter()
		.zip(dcs)
		.enumerate()
		.map(|(c, (comp, dc))| {
			let (bw, _) = frame.blocks(c);
			let q = i32::from(qt[comp.tq][0]);
			Plane {
				pixels: dc
					.iter()
					.map(|&d| clamp((d.wrapping_mul(q) as f32).mul_add(0.125, 128.0)))
					.collect(),
				stride: bw,
				nx:     1,
				ny:     1,
				repx:   frame.hmax / comp.h,
				repy:   frame.vmax / comp.v,
			}
		})
		.collect();
	Ok(Some(planes))
}

/// One DC scan of a progressive file: first (`ah` 0) or refining.
fn dc_scan(walk: &Walk<'_>, frame: &Frame, s: &Scan, dcs: &mut [Vec<i32>]) -> Result<(), Error> {
	let layout = Layout::of(frame, s);
	let mut bits = Bits::new(walk.bytes, s.data);
	let mut preds = [0i32; 4];
	let tables = s
		.comps
		.iter()
		.map(|&(_, td, _)| walk.dc[td].as_deref())
		.collect::<Option<Vec<&Huff>>>();
	if s.ah == 0 && tables.is_none() {
		return Err(malformed(stencil_i18n::tr!("error.missing_dc_table")));
	}
	let mut done = 0usize;
	for row in 0..layout.rows {
		for m in 0..layout.mpr {
			if walk.restart > 0 && done > 0 && done.is_multiple_of(walk.restart) {
				bits.restart();
				preds = [0; 4];
			}
			done += 1;
			for (i, &(c, bh, bv)) in layout.units.iter().enumerate() {
				let (bw, _) = frame.blocks(c);
				for v in 0..bv {
					for h in 0..bh {
						let at = (row * bv + v) * bw + m * bh + h;
						bits.ensure();
						let dc = if s.ah == 0 {
							let table = tables
								.as_ref()
								.map(|t| t[i])
								.ok_or_else(|| malformed(stencil_i18n::tr!("error.missing_dc_table")))?;
							let size = u32::from(bits.symbol(table)?);
							if size > 16 {
								return Err(malformed(stencil_i18n::tr!("error.bad_dc_coefficient")));
							}
							preds[i] = preds[i].wrapping_add(bits.receive(size));
							preds[i].wrapping_shl(u32::from(s.al))
						} else {
							let bit = bits.peek(1) as i32;
							bits.skip(1);
							dcs[c].get(at).copied().unwrap_or(0) | bit.wrapping_shl(u32::from(s.al))
						};
						if let Some(slot) = dcs[c].get_mut(at) {
							*slot = dc;
						}
					}
				}
			}
		}
	}
	Ok(())
}

/// The planes as RGBA at the reduced size (bands of rows in the user pool
/// when large; in turn on wasm32). Fails only when a band panicked.
fn to_rgba(frame: &Frame, planes: &[Plane], shift: u32, rgb: bool) -> Result<Bitmap, Error> {
	let (w, h) = (frame.width.div_ceil(1 << shift), frame.height.div_ceil(1 << shift));
	let mut pixels = vec![Rgba8::TRANSPARENT; w * h];
	let threads = if w * h >= 1 << 20 { threads() } else { 1 };
	let band = h.div_ceil(threads) * w;
	let jobs: Vec<(usize, &mut [Rgba8])> = pixels
		.chunks_mut(band)
		.enumerate()
		.map(|(i, out)| (i * (band / w), out))
		.collect();
	in_bands(jobs, &|(y0, out): (usize, &mut [Rgba8])| {
		convert(planes, rgb, w, y0, out);
		Ok(())
	})?;
	Ok(Bitmap { width: w as u32, height: h as u32, pixels })
}

/// Output rows from `y0` into `out` (`w` px each).
fn convert(planes: &[Plane], rgb: bool, w: usize, y0: usize, out: &mut [Rgba8]) {
	// Rows of planes coarser than the output, widened.
	let mut wide: [Vec<u8>; 3] = [Vec::new(), Vec::new(), Vec::new()];
	for (dy, row) in out.chunks_exact_mut(w).enumerate() {
		let y = y0 + dy;
		for (p, wide) in planes.iter().zip(&mut wide) {
			if p.repx > 1 {
				wide.clear();
				wide.extend(
					p.row(y)
						.iter()
						.flat_map(|&s| std::iter::repeat_n(s, p.repx))
						.take(w),
				);
			}
		}
		let src = |i: usize| -> &[u8] {
			let p = &planes[i];
			if p.repx > 1 { &wide[i] } else { &p.row(y)[..w] }
		};
		match planes.len() {
			1 => {
				for (px, &l) in row.iter_mut().zip(src(0)) {
					*px = Rgba8::new(l, l, l, 255);
				}
			},
			_ if rgb => {
				for (px, ((&r, &g), &b)) in row.iter_mut().zip(src(0).iter().zip(src(1)).zip(src(2))) {
					*px = Rgba8::new(r, g, b, 255);
				}
			},
			_ => {
				for (px, ((&l, &cb), &cr)) in row.iter_mut().zip(src(0).iter().zip(src(1)).zip(src(2)))
				{
					*px = ycc(l, cb, cr);
				}
			},
		}
	}
}

/// JFIF YCbCr → RGB in 16-bit fixed point (libjpeg's constants).
#[inline]
fn ycc(y: u8, cb: u8, cr: u8) -> Rgba8 {
	let (y, cb, cr) = (i32::from(y), i32::from(cb) - 128, i32::from(cr) - 128);
	let c = |v: i32| v.clamp(0, 255) as u8;
	Rgba8::new(
		c(y + ((91_881 * cr + 32_768) >> 16)),
		c(y + ((-22_554 * cb - 46_802 * cr + 32_768) >> 16)),
		c(y + ((116_130 * cb + 32_768) >> 16)),
		255,
	)
}

#[cfg(test)]
pub mod tests {
	use super::*;

	/// How [`encode`] writes a JPEG.
	#[derive(Clone, Copy, Debug)]
	pub struct Enc {
		/// One component (gray) instead of YCbCr.
		pub gray:        bool,
		/// Luma sampling factors (chroma is 1 × 1).
		pub sampling:    (u8, u8),
		/// Restart interval in MCUs (0: none).
		pub restart:     u16,
		/// Progressive: a DC scan (point transform `al`, refined when not 0),
		/// then one AC scan per component.
		pub progressive: Option<u8>,
	}

	impl Enc {
		pub const fn ycc(h: u8, v: u8) -> Self {
			Self { gray: false, sampling: (h, v), restart: 0, progressive: None }
		}
	}

	/// Smooth gradients with a fine texture, like a photo.
	pub fn photo(w: usize, h: usize) -> Vec<[u8; 3]> {
		(0..w * h)
			.map(|i| {
				let (x, y) = ((i % w) as f32, (i / w) as f32);
				let t = (x * 0.37).sin() * (y * 0.23).cos() * 18.0;
				[
					40.0 + 180.0 * x / w as f32 + t,
					220.0 - 160.0 * y / h as f32 + t,
					90.0 + 60.0 * ((x + y) * 0.05).sin() - t,
				]
				.map(|v| v.round().clamp(0.0, 255.0) as u8)
			})
			.collect()
	}

	/// Appends `value`'s `len` low bits, stuffing a zero after each 0xFF.
	struct Writer {
		out:  Vec<u8>,
		acc:  u32,
		bits: u32,
	}

	impl Writer {
		fn put(&mut self, value: u32, len: u32) {
			for i in (0..len).rev() {
				self.acc = self.acc << 1 | (value >> i & 1);
				self.bits += 1;
				if self.bits == 8 {
					let b = self.acc as u8;
					self.out.push(b);
					if b == 0xff {
						self.out.push(0);
					}
					(self.acc, self.bits) = (0, 0);
				}
			}
		}

		/// Pads the last byte with ones.
		fn flush(&mut self) {
			if self.bits > 0 {
				self.put(0xff, 8 - self.bits);
			}
		}
	}

	/// Code lengths: DC symbols 0–11 at 4 bits; AC symbols (EOB, run/size
	/// pairs, ZRL) at 8 bits, the rarest 34 at 12 (past the one-lookup
	/// width, so the slow path runs too).
	fn tables() -> ([u8; 16], Vec<u8>, [u8; 16], Vec<u8>) {
		let mut dc_counts = [0; 16];
		dc_counts[3] = 12;
		let mut ac: Vec<u8> = vec![0x00];
		for run in 0..16u8 {
			for size in 1..=10u8 {
				ac.push(run << 4 | size);
			}
		}
		ac.push(0xf0);
		let mut ac_counts = [0; 16];
		(ac_counts[7], ac_counts[11]) = (128, 34);
		(dc_counts, (0..12).collect(), ac_counts, ac)
	}

	/// Canonical codes of `counts` × `symbols`: symbol → (code, length).
	fn codes(counts: &[u8; 16], symbols: &[u8]) -> Vec<(u32, u32)> {
		let mut out = vec![(0, 0); 256];
		let (mut code, mut k) = (0u32, 0);
		for len in 1..=16 {
			for _ in 0..counts[len - 1] {
				out[usize::from(symbols[k])] = (code, len as u32);
				code += 1;
				k += 1;
			}
			code <<= 1;
		}
		out
	}

	/// Magnitude category and bits of `v`.
	fn category(v: i32) -> (u32, u32) {
		let size = v.unsigned_abs().bit_width();
		let bits = if v < 0 {
			(v - 1) as u32 & ((1 << size) - 1)
		} else {
			v as u32
		};
		(size, bits)
	}

	/// A baseline (or progressive) Huffman JPEG of `rgb` with `app`
	/// segments after SOI.
	pub fn encode(w: usize, h: usize, rgb: &[[u8; 3]], enc: Enc, app: &[(u8, Vec<u8>)]) -> Vec<u8> {
		let q: [u16; 64] = std::array::from_fn(|k| 2 + (k as u16) / 6);
		let comps: Vec<(usize, usize)> = if enc.gray {
			vec![(1, 1)]
		} else {
			vec![(usize::from(enc.sampling.0), usize::from(enc.sampling.1)), (1, 1), (1, 1)]
		};
		let (hmax, vmax) = (comps[0].0, comps[0].1);
		let (mcux, mcuy) = (w.div_ceil(8 * hmax), h.div_ceil(8 * vmax));
		// Every component's blocks (MCU-padded grid), quantized, zigzag.
		let blocks: Vec<(usize, usize, Vec<[i32; 64]>)> = comps
			.iter()
			.enumerate()
			.map(|(c, &(ch, cv))| {
				let (sx, sy) = (hmax / ch, vmax / cv);
				let (cw, chh) = ((w * ch).div_ceil(hmax), (h * cv).div_ceil(vmax));
				let sample = |x: usize, y: usize| -> f32 {
					let (x, y) = (x.min(cw - 1), y.min(chh - 1));
					let mut sum = 0.0;
					let mut n = 0.0;
					for yy in y * sy..(y * sy + sy).min(h) {
						for xx in x * sx..(x * sx + sx).min(w) {
							let [r, g, b] = rgb[yy * w + xx].map(f32::from);
							sum += match (enc.gray, c) {
								(true, _) | (_, 0) => 0.299 * r + 0.587 * g + 0.114 * b,
								(_, 1) => 128.0 - 0.168_736 * r - 0.331_264 * g + 0.5 * b,
								_ => 128.0 + 0.5 * r - 0.418_688 * g - 0.081_312 * b,
							};
							n += 1.0;
						}
					}
					sum / n
				};
				let (bw, bh) = if comps.len() == 1 {
					(w.div_ceil(8), h.div_ceil(8))
				} else {
					(mcux * ch, mcuy * cv)
				};
				let mut out = Vec::with_capacity(bw * bh);
				for by in 0..bh {
					for bx in 0..bw {
						let f: [f32; 64] =
							std::array::from_fn(|i| sample(bx * 8 + i % 8, by * 8 + i / 8) - 128.0);
						let mut block = [0i32; 64];
						for (k, &nat) in ZIGZAG.iter().enumerate() {
							let (v, u) = (usize::from(nat / 8), usize::from(nat % 8));
							let cu = if u == 0 {
								std::f32::consts::FRAC_1_SQRT_2
							} else {
								1.0
							};
							let cv = if v == 0 {
								std::f32::consts::FRAC_1_SQRT_2
							} else {
								1.0
							};
							let mut s = 0.0;
							for y in 0..8 {
								for x in 0..8 {
									s += f[y * 8 + x]
										* ((2 * x + 1) as f32 * u as f32 * std::f32::consts::PI / 16.0).cos()
										* ((2 * y + 1) as f32 * v as f32 * std::f32::consts::PI / 16.0).cos();
								}
							}
							block[k] =
								(0.25 * cu * cv * s / f32::from(q[usize::from(nat)])).round() as i32;
						}
						out.push(block);
					}
				}
				(bw, bh, out)
			})
			.collect();
		let (dc_counts, dc_syms, ac_counts, ac_syms) = tables();
		let (dc_codes, ac_codes) = (codes(&dc_counts, &dc_syms), codes(&ac_counts, &ac_syms));
		let mut out = vec![0xff, 0xd8];
		let segment = |out: &mut Vec<u8>, marker: u8, body: &[u8]| {
			out.extend_from_slice(&[0xff, marker]);
			out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
			out.extend_from_slice(body);
		};
		for (marker, body) in app {
			segment(&mut out, *marker, body);
		}
		let mut dqt = vec![0];
		dqt.extend(ZIGZAG.iter().map(|&nat| q[usize::from(nat)] as u8));
		segment(&mut out, 0xdb, &dqt);
		let mut sof = vec![8];
		sof.extend_from_slice(&(h as u16).to_be_bytes());
		sof.extend_from_slice(&(w as u16).to_be_bytes());
		sof.push(comps.len() as u8);
		for (i, &(ch, cv)) in comps.iter().enumerate() {
			sof.extend_from_slice(&[i as u8 + 1, (ch as u8) << 4 | cv as u8, 0]);
		}
		segment(
			&mut out,
			if enc.progressive.is_some() {
				0xc2
			} else {
				0xc0
			},
			&sof,
		);
		for (class, counts, syms) in [(0x00, dc_counts, &dc_syms), (0x10, ac_counts, &ac_syms)] {
			let mut dht = vec![class];
			dht.extend_from_slice(&counts);
			dht.extend_from_slice(syms);
			segment(&mut out, 0xc4, &dht);
		}
		if enc.restart > 0 {
			segment(&mut out, 0xdd, &enc.restart.to_be_bytes());
		}
		let dc = |wr: &mut Writer, diff: i32| {
			let (size, bits) = category(diff);
			let (code, len) = dc_codes[size as usize];
			wr.put(code, len);
			wr.put(bits, size);
		};
		let ac = |wr: &mut Writer, block: &[i32; 64]| {
			let mut run = 0;
			for &v in &block[1..] {
				if v == 0 {
					run += 1;
					continue;
				}
				while run >= 16 {
					let (code, len) = ac_codes[0xf0];
					wr.put(code, len);
					run -= 16;
				}
				let (size, bits) = category(v);
				let (code, len) = ac_codes[(run << 4 | size) as usize];
				wr.put(code, len);
				wr.put(bits, size);
				run = 0;
			}
			if run > 0 {
				let (code, len) = ac_codes[0];
				wr.put(code, len);
			}
		};
		type ScanBody<'a> = dyn FnMut(&mut Writer, usize, &[i32; 64], &mut i32) + 'a;
		// A scan over `units` (component list) in MCU order when several,
		// else the component's own block grid.
		let scan = |out: &mut Vec<u8>,
		            units: &[usize],
		            ss: u8,
		            se: u8,
		            ah: u8,
		            al: u8,
		            f: &mut ScanBody<'_>| {
			let mut sos = vec![units.len() as u8];
			for &c in units {
				sos.extend_from_slice(&[c as u8 + 1, 0x00]);
			}
			sos.extend_from_slice(&[ss, se, ah << 4 | al]);
			segment(out, 0xda, &sos);
			let mut wr = Writer { out: Vec::new(), acc: 0, bits: 0 };
			let mut preds = [0i32; 3];
			let (mut count, mut rst) = (0usize, 0u8);
			let mut restart = |wr: &mut Writer, preds: &mut [i32; 3]| {
				if enc.restart > 0 && count > 0 && count.is_multiple_of(usize::from(enc.restart)) {
					wr.flush();
					wr.out.extend_from_slice(&[0xff, 0xd0 + rst % 8]);
					rst += 1;
					*preds = [0; 3];
				}
				count += 1;
			};
			if let [c] = units[..] {
				let (bw, _, list) = &blocks[c];
				let (ch, cv) = comps[c];
				let cw = if comps.len() == 1 {
					w.div_ceil(8)
				} else {
					(w * ch).div_ceil(hmax).div_ceil(8)
				};
				let chh = if comps.len() == 1 {
					h.div_ceil(8)
				} else {
					(h * cv).div_ceil(vmax).div_ceil(8)
				};
				for by in 0..chh {
					for bx in 0..cw {
						restart(&mut wr, &mut preds);
						f(&mut wr, c, &list[by * bw + bx], &mut preds[c]);
					}
				}
			} else {
				for my in 0..mcuy {
					for mx in 0..mcux {
						restart(&mut wr, &mut preds);
						for &c in units {
							let (ch, cv) = comps[c];
							let (bw, _, list) = &blocks[c];
							for v in 0..cv {
								for hh in 0..ch {
									f(&mut wr, c, &list[(my * cv + v) * bw + mx * ch + hh], &mut preds[c]);
								}
							}
						}
					}
				}
			}
			wr.flush();
			out.extend_from_slice(&wr.out);
		};
		let all: Vec<usize> = (0..comps.len()).collect();
		match enc.progressive {
			None => scan(&mut out, &all, 0, 63, 0, 0, &mut |wr, _, b, pred| {
				dc(wr, b[0] - *pred);
				*pred = b[0];
				ac(wr, b);
			}),
			Some(al) => {
				scan(&mut out, &all, 0, 0, 0, al, &mut |wr, _, b, pred| {
					dc(wr, (b[0] >> al) - *pred);
					*pred = b[0] >> al;
				});
				for bit in (0..al).rev() {
					scan(&mut out, &all, 0, 0, bit + 1, bit, &mut |wr, _, b, _| {
						wr.put((b[0] >> bit) as u32 & 1, 1);
					});
				}
				for c in 0..comps.len() {
					scan(&mut out, &[c], 1, 63, 0, 0, &mut |wr, _, b, _| ac(wr, b));
				}
			},
		}
		out.extend_from_slice(&[0xff, 0xd9]);
		out
	}

	/// `full` box-filtered by `2^shift`, like the pyramid's levels.
	fn boxed(full: &Bitmap, shift: u32) -> Vec<[i32; 3]> {
		let f = 1usize << shift;
		let (w, h) = (full.width as usize, full.height as usize);
		let mut out = Vec::new();
		for y in 0..h.div_ceil(f) {
			for x in 0..w.div_ceil(f) {
				let (mut sum, mut n) = ([0i32; 3], 0);
				for yy in y * f..(y * f + f).min(h) {
					for xx in x * f..(x * f + f).min(w) {
						for (s, &c) in sum.iter_mut().zip(&full.pixels[yy * w + xx].0[..3]) {
							*s += i32::from(c);
						}
						n += 1;
					}
				}
				out.push(sum.map(|s| (s + n / 2) / n));
			}
		}
		out
	}

	/// Mean and largest channel difference of `reduced` from `full`
	/// box-filtered to its size.
	fn distance(reduced: &Bitmap, full: &Bitmap, shift: u32) -> (f64, i32) {
		let want = boxed(full, shift);
		assert_eq!(want.len(), reduced.pixels.len());
		let (mut sum, mut max) = (0i64, 0);
		for (w, got) in want.iter().zip(&reduced.pixels) {
			assert_eq!(got.0[3], 255);
			for c in 0..3 {
				let d = (w[c] - i32::from(got.0[c])).abs();
				sum += i64::from(d);
				max = max.max(d);
			}
		}
		(sum as f64 / (want.len() * 3) as f64, max)
	}

	fn software(bytes: &[u8], shift: u32) -> Reduced {
		reduced(bytes, Limits::NONE, shift, false).unwrap().unwrap()
	}

	#[test]
	fn reduced_decodes_match_the_full_decode_scaled_down() {
		// Odd sizes leave partial blocks and MCUs at the right and bottom.
		let (w, h) = (75, 43);
		let rgb = photo(w, h);
		let cases = [
			("gray", Enc { gray: true, ..Enc::ycc(1, 1) }),
			("4:4:4", Enc::ycc(1, 1)),
			("4:2:2", Enc::ycc(2, 1)),
			("4:2:0", Enc::ycc(2, 2)),
			("4:4:0", Enc::ycc(1, 2)),
		];
		for (name, enc) in cases {
			let jpeg = encode(w, h, &rgb, enc, &[]);
			let full = crate::decode(Format::Jpeg, &jpeg, Limits::NONE).unwrap();
			for shift in 1..=3 {
				let r = software(&jpeg, shift);
				assert_eq!(r.shift, shift);
				assert_eq!(
					(r.bitmap.width, r.bitmap.height),
					(w.div_ceil(1 << shift) as u32, h.div_ceil(1 << shift) as u32)
				);
				// A misplaced block, a wrong IDCT or swapped channels is off by
				// tens; subsampled chroma past the 4-point IDCT is replicated
				// (at ½), which costs a few levels on colored texture.
				let (mean, max) = distance(&r.bitmap, &full, shift);
				let bound = if enc.gray || enc.sampling == (1, 1) {
					1.5
				} else {
					4.0
				};
				assert!(
					mean < bound && max <= 24,
					"{name} 1/{}: mean {mean:.2}, max {max}",
					1 << shift
				);
			}
		}
	}

	#[test]
	fn three_to_one_subsampling_keeps_chroma_on_the_reduced_grid() {
		// The first chroma block has two equal-luma stripes that average
		// to gray. The partial block after it is green.
		let color = |pos| match pos {
			0..12 => [224, 92, 64],
			12..24 => [32, 164, 192],
			_ => [0, 255, 0],
		};
		for (w, h, enc) in [(41, 9, Enc::ycc(3, 1)), (9, 41, Enc::ycc(1, 3))] {
			let pos = |i: usize, stride: usize| if w > h { i % stride } else { i / stride };
			let rgb: Vec<_> = (0..w * h).map(|i| color(pos(i, w))).collect();
			let jpeg = encode(w, h, &rgb, enc, &[]);
			for shift in 1..=3 {
				let r = software(&jpeg, shift);
				let (rw, rh) = (w.div_ceil(1 << shift), h.div_ceil(1 << shift));
				assert_eq!((r.shift, r.bitmap.width, r.bitmap.height), (shift, rw as u32, rh as u32));
				for (i, px) in r.bitmap.pixels.iter().enumerate() {
					let at = pos(i, rw) << shift;
					let want = if shift == 3 && at < 24 {
						[128; 3]
					} else {
						color(at)
					};
					let [red, green, blue, alpha] = px.0;
					assert_eq!(alpha, 255);
					for (got, expected) in [red, green, blue].into_iter().zip(want) {
						assert!(got.abs_diff(expected) <= 20, "{enc:?} shift {shift} at {at}: {px:?}");
					}
				}
				if shift == 3 {
					// At ⅛ both scans give one sample per chroma block.
					let prog = encode(w, h, &rgb, Enc { progressive: Some(1), ..enc }, &[]);
					assert_eq!(software(&prog, 2), r);
				}
			}
		}
	}

	#[test]
	fn progressive_files_reduce_from_their_dc_scans() {
		let (w, h) = (70, 50);
		let rgb = photo(w, h);
		// Point transforms 0 and 2 (the DC refined twice); 4:4:4, as DC
		// terms alone give 4:2:0 chroma only every 16 px.
		for al in [0, 2] {
			let enc = Enc { progressive: Some(al), ..Enc::ycc(1, 1) };
			let jpeg = encode(w, h, &rgb, enc, &[]);
			let full = crate::decode(Format::Jpeg, &jpeg, Limits::NONE).unwrap();
			// Whatever was asked, the DC terms give ⅛.
			let r = software(&jpeg, 1);
			assert_eq!((r.shift, r.bitmap.width, r.bitmap.height), (3, 9, 7));
			let (mean, max) = distance(&r.bitmap, &full, 3);
			assert!(mean < 1.5 && max <= 24, "al {al}: mean {mean:.2}, max {max}");
		}
		// Subsampled: the same picture as the baseline file's ⅛ but for
		// chroma detail.
		let prog =
			software(&encode(w, h, &rgb, Enc { progressive: Some(1), ..Enc::ycc(2, 2) }, &[]), 3);
		let base = software(&encode(w, h, &rgb, Enc::ycc(2, 2), &[]), 3);
		let (mean, _) =
			distance(&prog.bitmap, &Bitmap { width: 9, height: 7, pixels: base.bitmap.pixels }, 0);
		assert!(mean < 10.0, "mean {mean:.2}");
	}

	#[test]
	fn restart_intervals_decode_like_the_plain_file() {
		// 23 MCUs per row: intervals on row starts (bands on threads), across
		// rows, and every MCU.
		let (w, h) = (360, 150);
		let rgb = photo(w, h);
		let plain = software(&encode(w, h, &rgb, Enc::ycc(2, 2), &[]), 2);
		for restart in [23, 46, 5, 1] {
			let jpeg = encode(w, h, &rgb, Enc { restart, ..Enc::ycc(2, 2) }, &[]);
			assert_eq!(software(&jpeg, 2), plain, "restart {restart}");
		}
	}

	#[test]
	fn strips_cut_where_restart_intervals_start_rows() {
		let (w, h) = (100, 90);
		let rgb = photo(w, h);
		// 7 MCUs per row, 6 rows of 16 px; an interval of 14 MCUs starts
		// every other row.
		let jpeg = encode(w, h, &rgb, Enc { restart: 14, ..Enc::ycc(2, 2) }, &[]);
		let bands = strips(&jpeg, 3).unwrap();
		let rows: Vec<(usize, usize)> = bands.iter().map(|&(_, y, n)| (y, n)).collect();
		assert_eq!(rows, [(0, 32), (32, 32), (64, 26)]);
		for (strip, _, n) in &bands {
			let band = crate::decode(Format::Jpeg, strip, Limits::NONE).unwrap();
			assert_eq!((band.width, band.height), (w as u32, *n as u32));
		}
		assert!(strips(&encode(w, h, &rgb, Enc::ycc(2, 2), &[]), 3).is_none(), "no restart markers");
		assert!(strips(&jpeg, 1).is_none());
		let odd = encode(w, h, &rgb, Enc { restart: 3, ..Enc::ycc(2, 2) }, &[]);
		// 3 ∤ 7: rows start an interval every third row only.
		let rows: Vec<usize> = strips(&odd, 6)
			.unwrap()
			.iter()
			.map(|&(_, y, _)| y)
			.collect();
		assert_eq!(rows, [0, 48]);
	}

	/// An `APP1` EXIF segment with `orientation` and a JPEG thumbnail.
	pub fn exif_app1(orientation: u16, thumb: &[u8]) -> (u8, Vec<u8>) {
		// Big-endian TIFF: IFD0 (orientation) at 8, IFD1 after it, then the
		// thumbnail.
		let mut tiff = b"MM\0*\0\0\0\x08".to_vec();
		tiff.extend_from_slice(&1u16.to_be_bytes());
		tiff.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1]);
		tiff.extend_from_slice(&orientation.to_be_bytes());
		tiff.extend_from_slice(&[0, 0]);
		let ifd1 = tiff.len() as u32 + 4;
		tiff.extend_from_slice(&ifd1.to_be_bytes());
		let at = ifd1 + 2 + 3 * 12 + 4;
		tiff.extend_from_slice(&3u16.to_be_bytes());
		tiff.extend_from_slice(&[0x01, 0x03, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0]);
		tiff.extend_from_slice(&[0x02, 0x01, 0, 4, 0, 0, 0, 1]);
		tiff.extend_from_slice(&at.to_be_bytes());
		tiff.extend_from_slice(&[0x02, 0x02, 0, 4, 0, 0, 0, 1]);
		tiff.extend_from_slice(&(thumb.len() as u32).to_be_bytes());
		tiff.extend_from_slice(&[0; 4]);
		tiff.extend_from_slice(thumb);
		(0xe1, [b"Exif\0\0".as_slice(), &tiff].concat())
	}

	#[test]
	fn the_exif_thumbnail_comes_upright_without_letterbox_bars() {
		// A 64 × 48 thumbnail of a 2:1 picture: black bars over and under
		// the 64 × 32 red band, as cameras letterbox 3:2 in 4:3.
		let band: Vec<[u8; 3]> = (0..64 * 48)
			.map(|i| {
				if (8..40).contains(&(i / 64)) {
					[220, 30, 30]
				} else {
					[0; 3]
				}
			})
			.collect();
		let thumb = encode(64, 48, &band, Enc::ycc(1, 1), &[]);
		let (w, h) = (64, 32);
		let photo = photo(w, h);
		let jpeg = encode(w, h, &photo, Enc::ycc(2, 2), &[exif_app1(1, &thumb)]);
		let t = thumbnail(Format::Jpeg, &jpeg).unwrap();
		assert_eq!((t.width, t.height), (64, 32));
		assert!(t.pixels.iter().all(|p| p.0[0] > 150), "no bar left");
		// Rotated 90°: an upright portrait, the image's aspect.
		let jpeg = encode(w, h, &photo, Enc::ycc(2, 2), &[exif_app1(6, &thumb)]);
		let t = thumbnail(Format::Jpeg, &jpeg).unwrap();
		assert_eq!((t.width, t.height), (32, 64));
		assert!(t.pixels.iter().all(|p| p.0[0] > 150), "no bar left");
		let r = software(&jpeg, 1);
		assert_eq!((r.bitmap.width, r.bitmap.height), (16, 32), "the reduced decode is upright too");
		let p = crate::preview(&jpeg, 30, Limits::EMBEDDED).unwrap();
		assert_eq!((p.width, p.height), (15, 30));
		assert!(p.pixels.iter().all(|p| p.0[0] > 150), "upright, cropped embedded preview");
		assert!(crate::preview(&jpeg, 30, Limits { side: 32, pixels: 1024 }).is_none());
		assert!(thumbnail(Format::Jpeg, &encode(w, h, &photo, Enc::ycc(1, 1), &[])).is_none());
		assert!(thumbnail(Format::Png, &jpeg).is_none());
	}

	#[test]
	fn unsupported_codings_and_scales_ask_for_the_full_decode() {
		let jpeg = encode(16, 16, &photo(16, 16), Enc::ycc(1, 1), &[]);
		assert_eq!(decode_reduced(Format::Jpeg, &jpeg, Limits::NONE, 0), Ok(None));
		assert_eq!(decode_reduced(Format::Jpeg, &jpeg, Limits::NONE, 4), Ok(None));
		assert_eq!(decode_reduced(Format::Png, &jpeg, Limits::NONE, 1), Ok(None));
		// Arithmetic coding (SOF9).
		let mut arith = jpeg.clone();
		let sof = arith
			.array_windows()
			.position(|&w| w == [0xff, 0xc0])
			.unwrap();
		arith[sof + 1] = 0xc9;
		assert_eq!(decode_reduced(Format::Jpeg, &arith, Limits::NONE, 1), Ok(None));
		assert_eq!(
			decode_reduced(Format::Jpeg, &jpeg, Limits { side: 15, ..Limits::NONE }, 1),
			Err(Error::TooLarge)
		);
	}

	#[test]
	fn broken_files_fail_without_panicking() {
		let rgb = photo(40, 24);
		let seeds = [
			encode(40, 24, &rgb, Enc { restart: 2, ..Enc::ycc(2, 2) }, &[exif_app1(
				3,
				&encode(8, 8, &rgb[..64], Enc::ycc(1, 1), &[]),
			)]),
			encode(40, 24, &rgb, Enc { progressive: Some(1), ..Enc::ycc(2, 1) }, &[]),
		];
		let mut state = 0x9e37_79b9_u32;
		let mut next = || {
			state ^= state << 13;
			state ^= state >> 17;
			state ^= state << 5;
			state
		};
		for seed in &seeds {
			for len in (0..seed.len()).step_by(7) {
				let _ = reduced(&seed[..len], Limits::NONE, 2, false);
			}
			for _ in 0..300 {
				let mut bytes = seed.clone();
				for _ in 0..4 {
					let at = next() as usize % bytes.len();
					bytes[at] = next() as u8;
				}
				for shift in 1..=3 {
					let _ = reduced(&bytes, Limits::NONE, shift, false);
				}
				let _ = thumbnail(Format::Jpeg, &bytes);
				let _ = strips(&bytes, 4);
			}
		}
	}

	#[cfg(target_vendor = "apple")]
	#[test]
	fn imageio_reductions_match_the_full_decode_scaled_down() {
		let (w, h) = (75, 43);
		let rgb = photo(w, h);
		let jpeg = encode(w, h, &rgb, Enc::ycc(2, 2), &[]);
		let full = crate::decode(Format::Jpeg, &jpeg, Limits::NONE).unwrap();
		let frame = {
			let mut walk = Walk::new(&jpeg).unwrap();
			walk.next_scan().unwrap();
			walk.frame.unwrap()
		};
		for shift in 1..=3 {
			let hw = imageio(&jpeg, &frame, shift).expect("ImageIO decodes it");
			assert_eq!(
				(hw.width, hw.height),
				(w.div_ceil(1 << shift) as u32, h.div_ceil(1 << shift) as u32)
			);
			let r = decode_reduced(Format::Jpeg, &jpeg, Limits::NONE, shift)
				.unwrap()
				.unwrap();
			assert_eq!(r.bitmap, hw);
			let (mean, max) = distance(&r.bitmap, &full, shift);
			assert!(mean < 4.0 && max <= 32, "1/{}: mean {mean:.2}, max {max}", 1 << shift);
		}
	}
}
