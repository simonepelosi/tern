//! Images and PDFs of a driven page
//! ([`WebCall::Capture`](crate::WebCall::Capture),
//! [`WebCall::Pdf`](crate::WebCall::Pdf)).
//!
//! WebKitGTK snapshots the viewport or the whole document itself
//! (`webkit_web_view_get_snapshot`), in the page's device px. WPE WebKit
//! has no snapshot: a capture is a frame the page renders at the capture's
//! scale ([`frame_scale`]; a page shown small renders few pixels, and its
//! own frame scaled up would blur the image). The viewport is the page's
//! last frame once it drew (two animation frames; a driven page draws on
//! while hidden) when it was rendered at that scale, else a frame rendered
//! with the page at that scale for the moment; the whole document is a
//! frame rendered with the page laid out at the document's height for the
//! moment too (the frames meanwhile are read, not shown, so the view keeps
//! its last frame; layout that depends on the viewport's height sees the
//! taller one, `devicePixelRatio` the capture's scale). A worker crops and
//! scales the still the rest of the way to the size asked for and encodes
//! it ([`stencil_image`]).
//!
//! The PDF is WebKitGTK's print-to-file output (paginated by the default
//! page setup). WPE WebKit cannot print: its PDF is the whole document's
//! image, a page per 200 inches of height, its text not selectable.

use std::rc::Rc;

use stencil_color::{PremulRgba, Rgba8};

use super::{
	Grabbed, SCALES, Web,
	drive::{Inner, SETTLE},
};
use crate::{
	DRect, DSize, ImageEncoding, WebAnswer, WebViewSnapshot, WebWorld,
	webdrive::{EXTENT, MAX_PIXELS},
};

/// How long a WPE page may take to draw a capture's frame (ms).
const FRAME_PATIENCE: u32 = 3000;
/// The tallest frame WPE renders for a full capture (device px, a GL
/// texture's limit).
const MAX_FRAME: f64 = 16384.0;
/// PDF points per CSS px.
const POINTS: f64 = 0.75;
/// The tallest PDF page (points: 200 inches, the format's usual limit).
const MAX_PAGE: f64 = 14_400.0;
/// The JPEG quality of a WPE PDF's images.
const PDF_QUALITY: u8 = 92;

/// A still of the page and the CSS px it covers from its top left.
struct Still {
	/// The pixels (device px).
	image: WebViewSnapshot,
	/// Device px per CSS px.
	scale: f64,
}

/// Whether the rounded output and `resample`'s output-width × source-height
/// rows fit.
fn capture_fits(width: f64, height: f64, source_height: u32) -> bool {
	// Bound both weights tables, but allow a document at 1× even when
	// WPE draws its frame at the lowest scale.
	const MAX_EDGE: f64 = MAX_FRAME / SCALES.0;
	(1.0..=MAX_EDGE).contains(&width)
		&& (1.0..=MAX_EDGE).contains(&height)
		&& width * height.max(f64::from(source_height)) <= MAX_PIXELS
}

/// Captures `rect` of the page (the viewport for `None`) or its whole
/// document (`full`) at `scale`, answered as call `call`; bad arguments
/// answer at once.
pub fn capture(
	inner: &Rc<Inner>,
	rect: Option<DRect>,
	full: bool,
	scale: f64,
	format: ImageEncoding,
	call: u64,
) -> Option<Result<WebAnswer, String>> {
	let _span = tracing::debug_span!("web_capture", full, scale).entered();
	if !(scale.is_finite() && scale > 0.0) {
		tracing::debug!(scale, "capture refused: the scale is not positive");
		return Some(Err(format!("capture: the scale must be positive, not {scale}")));
	}
	let this = Rc::downgrade(inner);
	still(inner, full, scale, move |still| {
		let Some(inner) = this.upgrade() else {
			return;
		};
		let still = match still {
			Ok(still) => still,
			Err(why) => {
				tracing::warn!(error = %why, full, "web capture failed");
				inner.answer(call, Err(why));
				return;
			},
		};
		let area = match rect.filter(|_| !full) {
			Some(rect) => rect,
			None => DRect {
				x: 0.0,
				y: 0.0,
				w: f64::from(still.image.width) / still.scale,
				h: f64::from(still.image.height) / still.scale,
			},
		};
		let width = (area.w * scale).round();
		let height = (area.h * scale).round();
		if !capture_fits(width, height, still.image.height) {
			tracing::debug!(width, height, "capture refused: the image is out of range");
			inner.answer(call, Err(format!("capture: a {width}×{height} px image is out of range")));
			return;
		}
		let this = Rc::downgrade(&inner);
		inner.glib.off_main(
			move || {
				let _span = tracing::debug_span!(
					"web_capture_encode",
					width = width as u32,
					height = height as u32
				)
				.entered();
				let pixels = resample(&still, area, width as u32, height as u32);
				encode(&pixels, width as u32, height as u32, format)
			},
			move |result| {
				if let Err(e) = &result {
					tracing::warn!(error = %e, "web capture failed");
				}
				if let Some(inner) = this.upgrade() {
					inner.answer(call, result);
				}
			},
		);
	});
	None
}

/// The whole document as a PDF, answered as call `call`.
pub fn pdf(inner: &Rc<Inner>, call: u64) -> Option<Result<WebAnswer, String>> {
	let _span = tracing::debug_span!("web_pdf").entered();
	let gone = || {
		tracing::debug!("pdf refused: the page is gone");
		Some(Err(String::from("pdf: the page is gone")))
	};
	let Some(web) = inner.web.upgrade() else {
		return gone();
	};
	let page = web.page.borrow();
	let Some(page) = page.as_ref() else {
		return gone();
	};
	let this = Rc::downgrade(inner);
	if page.is_wpe() {
		// Its images at the page's own scale, at least a device px per CSS px.
		let scale = web.layout.get().2.max(1.0);
		still(inner, true, scale, move |still| {
			let Some(inner) = this.upgrade() else {
				return;
			};
			match still {
				Ok(still) => {
					let this = Rc::downgrade(&inner);
					inner.glib.off_main(
						move || {
							let _span = tracing::debug_span!("web_pdf_raster").entered();
							raster_pdf(&still)
						},
						move |result| {
							if let Err(e) = &result {
								tracing::warn!(error = %e, "web pdf failed");
							}
							if let Some(inner) = this.upgrade() {
								inner.answer(call, result);
							}
						},
					);
				},
				Err(why) => {
					tracing::warn!(error = %why, "web pdf failed");
					inner.answer(call, Err(why.replacen("capture", "pdf", 1)));
				},
			}
		});
		return None;
	}
	static PRINTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
	let n = PRINTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
	let path = std::env::temp_dir().join(format!("stencil-print-{}-{n}.pdf", std::process::id()));
	let file = path.clone();
	page.print_pdf(&path, move |result| {
		let result = result.and_then(|()| {
			let data = std::fs::read(&file).map_err(|e| format!("pdf: {e}"));
			if let Err(e) = std::fs::remove_file(&file) {
				tracing::debug!(error = %e, "cannot remove the printed pdf");
			}
			data.map(WebAnswer::Pdf)
		});
		if let Err(e) = &result {
			tracing::warn!(error = %e, "web pdf failed");
		}
		if let Some(inner) = this.upgrade() {
			inner.answer(call, result);
		}
	});
	None
}

/// A still of the viewport, or of the whole document (`full`), a WPE
/// page's rendered at `scale` device px per CSS px ([`frame_scale`]),
/// handed to `then`.
fn still(
	inner: &Rc<Inner>,
	full: bool,
	scale: f64,
	then: impl FnOnce(Result<Still, String>) + 'static,
) {
	let this = Rc::downgrade(inner);
	// The page draws what was just done to it, then is measured.
	inner.run_patiently(SETTLE, WebWorld::Isolated, 500, move || {
		let Some(inner) = this.upgrade() else {
			return;
		};
		let geometry = format!("return [innerWidth, innerHeight, {EXTENT}].join();");
		inner.run(&geometry, None, WebWorld::Isolated, move |geometry| {
			let parts: Option<Vec<f64>> = geometry
				.ok()
				.flatten()
				.and_then(|t| t.split(',').map(|p| p.parse().ok()).collect());
			let Some(&[iw, ih, dw, dh]) = parts.as_deref() else {
				then(Err(String::from("capture: the page's size is unknown")));
				return;
			};
			still_of(
				&this,
				full,
				scale,
				DSize::new(iw.max(1.0), ih.max(1.0)),
				DSize::new(dw.max(iw), dh.max(ih)),
				then,
			);
		});
	});
}

/// The scale (device px per CSS px) a WPE capture at `scale` renders its
/// frame of `size` CSS px at: `scale` within [`SCALES`], lowered to fit
/// [`MAX_FRAME`] while that stays within them.
fn frame_scale(scale: f64, size: DSize) -> f64 {
	scale
		.min(MAX_FRAME / size.w.max(size.h))
		.clamp(SCALES.0, SCALES.1)
}

/// Whether `image` is a frame of the page laid out at `layout` (CSS px,
/// and device px per CSS px), to the engine's rounding (2 px).
fn fits(image: &WebViewSnapshot, (width, height, scale): (u32, u32, f64)) -> bool {
	(f64::from(image.width) - f64::from(width) * scale).abs() <= 2.0
		&& (f64::from(image.height) - f64::from(height) * scale).abs() <= 2.0
}

/// [`still`] of a page whose viewport is `view` CSS px and document `doc`.
/// Its scale is the image's own over the CSS px it covers (WebKitGTK may
/// round the device scale).
fn still_of(
	inner: &std::rc::Weak<Inner>,
	full: bool,
	scale: f64,
	view: DSize,
	doc: DSize,
	then: impl FnOnce(Result<Still, String>) + 'static,
) {
	let Some(web) = inner.upgrade().and_then(|inner| inner.web.upgrade()) else {
		then(Err(String::from("capture: the page is gone")));
		return;
	};
	let size = if full { doc } else { view };
	let (width, height) = (size.w, size.h);
	let wpe = web
		.page
		.borrow()
		.as_ref()
		.is_some_and(super::engine::Page::is_wpe);
	if !wpe {
		web.with_page(|page| {
			page.snapshot(full, move |image| {
				then(image.map(|image| Still { scale: f64::from(image.width) / width, image }));
			});
		});
		return;
	}
	let scale = frame_scale(scale, size);
	if width * scale > MAX_FRAME || height * scale > MAX_FRAME {
		then(Err(format!(
			"capture: WPE WebKit renders at most {MAX_FRAME} px a side; the document is \
			 {width}×{height} CSS px at {scale} px each"
		)));
		return;
	}
	let layout = (width.round() as u32, height.round() as u32, scale);
	// The page's last frame (a driven page draws on while hidden), when it
	// shows the viewport at that scale.
	let last = (!full)
		.then(|| web.present.borrow().snapshot())
		.flatten()
		.filter(|image| fits(image, layout));
	match last {
		Some(image) => then(Ok(Still { scale: f64::from(image.width) / width, image })),
		None => grab(inner, size, layout, then),
	}
}

/// Waits for (and reads) the next frame of the page laid out at `layout`
/// (CSS px, and device px per CSS px), which shows `area` CSS px; lays the
/// page out so meanwhile, then as its view has it.
fn grab(
	inner: &std::rc::Weak<Inner>,
	area: DSize,
	layout: (u32, u32, f64),
	then: impl FnOnce(Result<Still, String>) + 'static,
) {
	let Some(inner) = inner.upgrade() else {
		return;
	};
	let Some(web) = inner.web.upgrade() else {
		then(Err(String::from("capture: the page is gone")));
		return;
	};
	let relaid = web.layout.get() != layout;
	let restore = {
		let web = Rc::downgrade(&web);
		move || {
			let Some(web) = web.upgrade() else {
				return;
			};
			web.present.borrow_mut().grab(None);
			web.grabbing.take();
			if relaid {
				// The view's layout, which may have changed meanwhile.
				let (width, height, scale) = web.layout.get();
				web.with_page(|page| page.resize(width, height, scale));
			}
		}
	};
	let then =
		Rc::new(std::cell::Cell::new(Some(Box::new(then) as Box<dyn FnOnce(Result<Still, String>)>)));
	let glib = inner.glib;
	let timeout = {
		let then = Rc::clone(&then);
		let restore = restore.clone();
		glib.after(FRAME_PATIENCE, move || {
			restore();
			if let Some(then) = then.take() {
				then(Err(String::from("capture: the page drew no frame")));
			}
		})
	};
	take_frame(
		&web,
		layout,
		Box::new(move |image| {
			glib.cancel(timeout);
			// Out of the engine's frame callback before the page is resized.
			glib.after(0, move || {
				restore();
				if let Some(then) = then.take() {
					then(Ok(Still { scale: f64::from(image.width) / area.w, image }));
				}
			});
		}),
	);
	web.present
		.borrow_mut()
		.grab(Some(f64::from(layout.0) / f64::from(layout.1)));
	if relaid {
		web.with_page(|page| page.resize(layout.0, layout.1, layout.2));
	}
}

/// Hands the next frame `web`'s presenter grabs of the page laid out at
/// `layout` to `take`, passing over frames of another size (of the layout
/// before, still coming).
fn take_frame(web: &Rc<Web>, layout: (u32, u32, f64), take: Grabbed) {
	let this = Rc::downgrade(web);
	web.grabbing.replace(Some(Box::new(move |image| {
		if fits(&image, layout) {
			take(image);
		} else if let Some(web) = this.upgrade() {
			take_frame(&web, layout, take);
		}
	})));
}

/// The CSS px `area` of `still` at `width` × `height` px: box-filtered
/// down, bilinear up, transparent past the still; premultiplied RGBA.
fn resample(still: &Still, area: DRect, width: u32, height: u32) -> Vec<PremulRgba> {
	let image = &still.image;
	let (sw, sh) = (image.width as usize, image.height as usize);
	let (ow, oh) = (width as usize, height as usize);
	// Source px per output px, and where output px 0 starts in the source.
	let fx = area.w * still.scale / width as f64;
	let fy = area.h * still.scale / height as f64;
	let (x0, y0) = (area.x * still.scale, area.y * still.scale);
	let weights = |out: usize, from: f64, step: f64, size: usize| -> Vec<Vec<(usize, f32)>> {
		(0..out)
			.map(|i| {
				let (lo, hi) = (from + i as f64 * step, from + (i + 1) as f64 * step);
				if step > 1.0 {
					let first = lo.floor().max(0.0) as usize;
					let last = (hi.ceil().max(0.0) as usize).min(size);
					(first..last)
						.filter_map(|s| {
							let cover = (hi.min(s as f64 + 1.0) - lo.max(s as f64)).max(0.0);
							(cover > 0.0).then_some((s, (cover / step) as f32))
						})
						.collect()
				} else {
					let center = f64::midpoint(lo, hi) - 0.5;
					let base = center.floor();
					let t = (center - base) as f32;
					[(base, 1.0 - t), (base + 1.0, t)]
						.into_iter()
						.filter_map(|(s, w)| {
							let s = s.clamp(0.0, size as f64 - 1.0);
							let inside = lo < size as f64 && hi > 0.0;
							(inside && w > 0.0).then_some((s as usize, w))
						})
						.collect()
				}
			})
			.collect()
	};
	let wx = weights(ow, x0, fx, sw);
	let wy = weights(oh, y0, fy, sh);
	let px = |x: usize, y: usize| -> PremulRgba {
		let at = (y * sw + x) * 4;
		let p = &image.rgba[at..at + 4];
		PremulRgba([f32::from(p[0]), f32::from(p[1]), f32::from(p[2]), f32::from(p[3])])
	};
	let mut rows = vec![PremulRgba([0.0; 4]); ow * sh];
	for y in 0..sh {
		for (x, taps) in wx.iter().enumerate() {
			let mut sum = [0.0f32; 4];
			for &(s, w) in taps {
				let p = px(s, y).0;
				for c in 0..4 {
					sum[c] += p[c] * w;
				}
			}
			rows[y * ow + x] = PremulRgba(sum);
		}
	}
	let mut out = vec![PremulRgba([0.0; 4]); ow * oh];
	for (y, taps) in wy.iter().enumerate() {
		for x in 0..ow {
			let mut sum = [0.0f32; 4];
			for &(s, w) in taps {
				let p = rows[s * ow + x].0;
				for c in 0..4 {
					sum[c] += p[c] * w;
				}
			}
			out[y * ow + x] = PremulRgba(sum);
		}
	}
	out
}

/// Premultiplied `pixels` encoded as `format`.
fn encode(
	pixels: &[PremulRgba],
	width: u32,
	height: u32,
	format: ImageEncoding,
) -> Result<WebAnswer, String> {
	let channel = |v: f32| v.round().clamp(0.0, 255.0) as u8;
	let mut data = Vec::new();
	let written = match format {
		ImageEncoding::Png => {
			let straight: Vec<Rgba8> = pixels
				.iter()
				.map(|p| {
					let [r, g, b, a] = p.0;
					if a <= 0.0 {
						Rgba8::TRANSPARENT
					} else {
						let k = 255.0 / a;
						Rgba8::new(channel(r * k), channel(g * k), channel(b * k), channel(a))
					}
				})
				.collect();
			stencil_image::encode_png(width, height, &straight, &mut data)
		},
		ImageEncoding::Jpeg(quality) => {
			// JPEG has no alpha: transparency shows white, as in a browser.
			let opaque: Vec<Rgba8> = pixels
				.iter()
				.map(|p| {
					let [r, g, b, a] = p.0;
					let white = 255.0 - a;
					Rgba8::new(channel(r + white), channel(g + white), channel(b + white), 255)
				})
				.collect();
			stencil_image::encode_jpeg(width, height, &opaque, quality, &mut data)
		},
	};
	written.map_err(|e| format!("capture: the image could not be encoded ({e})"))?;
	Ok(WebAnswer::Image { data, mime: format.file_type().mime(), width, height })
}

/// The whole document's still as a PDF of JPEG images, a page per
/// [`MAX_PAGE`] points of height.
fn raster_pdf(still: &Still) -> Result<WebAnswer, String> {
	let image = &still.image;
	let (width, height) = (image.width as usize, image.height as usize);
	let px_per_point = still.scale / POINTS;
	let slice = ((MAX_PAGE * px_per_point).floor() as usize).max(1);
	let mut pages = Vec::new();
	for top in (0..height).step_by(slice) {
		let rows = slice.min(height - top);
		let opaque: Vec<Rgba8> = image.rgba[top * width * 4..(top + rows) * width * 4]
			.as_chunks::<4>()
			.0
			.iter()
			.map(|&[r, g, b, a]| {
				let white = 255 - a;
				Rgba8::new(
					r.saturating_add(white),
					g.saturating_add(white),
					b.saturating_add(white),
					255,
				)
			})
			.collect();
		let mut jpeg = Vec::new();
		stencil_image::encode_jpeg(image.width, rows as u32, &opaque, PDF_QUALITY, &mut jpeg)
			.map_err(|e| format!("pdf: {e}"))?;
		pages.push((rows, jpeg));
	}
	let points = |px: usize| px as f64 / px_per_point;
	let mut out = b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n".to_vec();
	let mut offsets = Vec::new();
	let mut object = |out: &mut Vec<u8>, body: &[u8]| {
		offsets.push(out.len());
		out.extend_from_slice(format!("{} 0 obj\n", offsets.len()).as_bytes());
		out.extend_from_slice(body);
		out.extend_from_slice(b"\nendobj\n");
	};
	let kids: Vec<String> = (0..pages.len())
		.map(|i| format!("{} 0 R", 3 + i * 3))
		.collect();
	object(&mut out, b"<< /Type /Catalog /Pages 2 0 R >>");
	object(
		&mut out,
		format!("<< /Type /Pages /Kids [{}] /Count {} >>", kids.join(" "), pages.len()).as_bytes(),
	);
	for (i, (rows, jpeg)) in pages.iter().enumerate() {
		let (w, h) = (points(width), points(*rows));
		let first = 3 + i * 3;
		object(
			&mut out,
			format!(
				"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w:.2} {h:.2}] /Resources << /XObject << \
				 /Im {} 0 R >> >> /Contents {} 0 R >>",
				first + 1,
				first + 2
			)
			.as_bytes(),
		);
		let mut stream = format!(
			"<< /Type /XObject /Subtype /Image /Width {width} /Height {rows} /ColorSpace /DeviceRGB \
			 /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
			jpeg.len()
		)
		.into_bytes();
		stream.extend_from_slice(jpeg);
		stream.extend_from_slice(b"\nendstream");
		object(&mut out, &stream);
		let draw = format!("q {w:.2} 0 0 {h:.2} 0 0 cm /Im Do Q");
		object(
			&mut out,
			format!("<< /Length {} >>\nstream\n{draw}\nendstream", draw.len()).as_bytes(),
		);
	}
	let xref = out.len();
	out.extend_from_slice(
		format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes(),
	);
	for offset in &offsets {
		out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
	}
	out.extend_from_slice(
		format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offsets.len() + 1)
			.as_bytes(),
	);
	Ok(WebAnswer::Pdf(out))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A `width` × `height` still at `scale` filled with `rgba`.
	fn still(width: u32, height: u32, scale: f64, rgba: [u8; 4]) -> Still {
		let rgba = rgba.repeat(width as usize * height as usize);
		Still { image: WebViewSnapshot { width, height, rgba }, scale }
	}

	#[test]
	fn resampling_keeps_flat_color_and_halves_by_area() {
		let flat = still(8, 6, 2.0, [200, 100, 50, 255]);
		let area = DRect { x: 0.0, y: 0.0, w: 4.0, h: 3.0 };
		for (w, h) in [(2, 1), (4, 3), (13, 9)] {
			let out = resample(&flat, area, w, h);
			assert!(out.iter().all(|p| {
				p.0.iter()
					.zip([200.0, 100.0, 50.0, 255.0])
					.all(|(a, b)| (a - b).abs() < 0.5)
			}));
		}
		// Left half white, right half black: halved, the boundary pixel mixes.
		let mut split = still(4, 1, 1.0, [0, 0, 0, 255]);
		split.image.rgba[..8].copy_from_slice(&[255, 255, 255, 255, 255, 255, 255, 255]);
		let out = resample(&split, DRect { x: 0.0, y: 0.0, w: 4.0, h: 1.0 }, 2, 1);
		assert!((out[0].0[0] - 255.0).abs() < 0.5 && out[1].0[0].abs() < 0.5);
	}

	#[test]
	fn capture_limits_cover_skinny_images_and_resampling_rows() {
		for edge in [MAX_PIXELS, f64::NAN, f64::INFINITY, 0.0] {
			assert!(!capture_fits(edge, 1.0, 1));
			assert!(!capture_fits(1.0, edge, 1));
		}
		assert!(capture_fits(16_384.0, 16_384.0, 16_384));
		assert!(!capture_fits(16_384.0, 16_385.0, 1));
		assert!(!capture_fits(16_384.0, 1.0, 16_385));
		assert!(capture_fits(2500.0, 40_000.0, 16_384), "a tall document at 2×");
	}

	#[test]
	fn frames_render_at_the_capture_scale_within_the_engines_limits() {
		let view = DSize::new(1600.0, 900.0);
		assert_eq!(frame_scale(2.0, view), 2.0, "the scale asked for");
		assert_eq!(frame_scale(0.1, view), 0.25, "no lower than the engine draws");
		assert_eq!(frame_scale(20.0, view), 8.0, "no higher either");
		let tall = DSize::new(1000.0, 20_000.0);
		assert!((frame_scale(2.0, tall) - 16_384.0 / 20_000.0).abs() < 1e-9, "lowered to fit");
		let huge = DSize::new(1000.0, 100_000.0);
		assert_eq!(frame_scale(2.0, huge), 0.25, "not below the engine's scales: too large");
	}

	#[test]
	fn areas_past_the_still_are_transparent() {
		let flat = still(4, 4, 1.0, [10, 20, 30, 255]);
		let out = resample(&flat, DRect { x: 8.0, y: 0.0, w: 2.0, h: 2.0 }, 2, 2);
		assert!(out.iter().all(|p| p.0[3] == 0.0));
	}

	#[test]
	fn tall_documents_print_a_page_per_200_inches() {
		let tall = still(10, 25_000, 1.0, [255, 255, 255, 255]);
		let Ok(WebAnswer::Pdf(pdf)) = raster_pdf(&tall) else {
			panic!("a PDF");
		};
		assert!(pdf.starts_with(b"%PDF-1.4"));
		let text = String::from_utf8_lossy(&pdf);
		assert!(text.contains("/Count 2"), "25000 px at 0.75 pt is 18750 pt: two pages");
		assert!(text.trim_end().ends_with("%%EOF"));
	}
}
