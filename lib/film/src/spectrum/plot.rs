//! A sampled power image in an ordinary offscreen document. Geometry,
//! annotations, palette and frequency scale belong to the calling script.

use std::path::Path;

use mlua::{Error, Lua, LuaSerdeExt, Result, Value};
use serde::Deserialize;
use stencil_color::Rgba;
use stencil_gfx as gfx;
use stencil_ui::{Document, ImageKey, PaintCx, Painted, Tag};

use super::{RATE, Signal};

#[derive(Deserialize)]
struct Chart {
	width:    u32,
	height:   u32,
	columns:  usize,
	size:     usize,
	hop:      usize,
	edges:    Vec<f64>,
	depth:    f64,
	palette:  Vec<u32>,
	css:      String,
	plot:     String,
	elements: Vec<Element>,
}

#[derive(Deserialize)]
struct Element {
	style: String,
	text:  Option<String>,
}

struct Spectrogram(ImageKey);

impl Painted for Spectrogram {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		if let Some(image) = cx.image(self.0) {
			cx.scene
				.image(cx.content.raw(), gfx::Radii::ZERO, image, 1., gfx::Sampling::Linear);
		}
	}
}

fn color(palette: &[u32], fraction: f64) -> [u8; 4] {
	let x = fraction.clamp(0., 1.) * (palette.len() - 1) as f64;
	let i = (x as usize).min(palette.len() - 2);
	let a = palette[i].to_be_bytes();
	let b = palette[i + 1].to_be_bytes();
	let mix = |i: usize, t: f64| (f64::from(a[i]) * (1. - t) + f64::from(b[i]) * t).round() as u8;
	let t = x - i as f64;
	[mix(1, t), mix(2, t), mix(3, t), 255]
}

fn heatmap(s: &Signal, chart: &Chart) -> Result<gfx::ImageData> {
	let size = chart.size.min(s.left.len());
	if size < 2
		|| chart.hop == 0
		|| chart.edges.len() < 2
		|| chart.palette.len() < 2
		|| chart.columns == 0
		|| chart.depth <= 0.
	{
		return Err(Error::runtime("invalid spectrogram parameters"));
	}
	let frames = 1 + (s.left.len() - size) / chart.hop;
	let cols = frames.min(chart.columns);
	let rows = chart.edges.len() - 1;
	// Treat each FFT bin as a unit-wide cell centred on its frequency. A
	// fractional endpoint integrates only the covered part of its cell.
	let mut edges = Vec::with_capacity(rows + 1);
	for &hz in &chart.edges {
		if !(0.0..=RATE as f64 / 2.).contains(&hz) {
			return Err(Error::runtime("frequency outside the Nyquist interval"));
		}
		let p = hz * size as f64 / RATE as f64 + 0.5;
		edges.push((p as usize, p.fract()));
	}
	let mut cumulative = vec![0.; size / 2 + 2];
	let mut levels = vec![0.; rows * cols];
	let mut peak = f64::NEG_INFINITY;
	s.periodograms(size, chart.hop, 0.25, |frame, psd| {
		for (i, p) in psd.iter().enumerate() {
			cumulative[i + 1] = cumulative[i] + p;
		}
		// Area-average in time when more than one frame lands in a pixel.
		// Keep the full-resolution peak as the colour scale's reference.
		let start = frame * cols;
		let end = start + cols;
		let x = start / frames;
		let overlap = end.saturating_sub((x + 1) * frames);
		let a = (cols - overlap) as f64 / frames as f64;
		let b = overlap as f64 / frames as f64;
		let integral = |(i, part): (usize, f64)| {
			if part == 0. {
				cumulative[i]
			} else {
				cumulative[i] + part * psd[i]
			}
		};
		let mut previous = integral(edges[0]);
		for (index, &edge) in edges[1..].iter().enumerate() {
			let sum = integral(edge);
			let power = 10. * ((sum - previous).max(0.) + 1e-14).log10();
			previous = sum;
			peak = peak.max(power);
			let i = (rows - 1 - index) * cols + x;
			levels[i] += power * a;
			if overlap != 0 {
				levels[i + 1] += power * b;
			}
		}
	});
	let mut bytes = Vec::with_capacity(levels.len() * 4);
	for db in levels {
		bytes.extend_from_slice(&color(&chart.palette, 1. + (db - peak) / chart.depth));
	}
	Ok(gfx::ImageData {
		width: cols as u32,
		height: rows as u32,
		format: gfx::ImageFormat::Rgba8Premul,
		bytes,
	})
}

pub(super) fn save(lua: &Lua, s: &Signal, (path, spec): (String, Value)) -> Result<()> {
	let chart: Chart = lua.from_value(spec)?;
	let mut doc = Document::new();
	doc.fonts
		.add_face_data("Geist", stencil_fonts_geist::GEIST.as_slice(), (100., 900.), false)
		.map_err(|e| Error::runtime(e.to_string()))?;
	doc.set_viewport(chart.width as f32, chart.height as f32, 1.);
	let errors = doc.add_sheet("spectrum.css", &chart.css);
	if !errors.is_empty() {
		return Err(Error::runtime(format!("spectrum CSS: {errors:?}")));
	}
	let image = doc.create(Tag::Div);
	doc.append(doc.body(), image);
	let key = doc.add_image_for(image, heatmap(s, &chart)?);
	doc.set_painted(image, Spectrogram(key));
	doc.set_style(image, chart.plot);
	for item in chart.elements {
		let node = doc.create(Tag::Div);
		doc.set_style(node, item.style);
		if let Some(text) = item.text {
			doc.append_text(node, &text);
		}
		doc.append(doc.body(), node);
	}
	doc.update(0.);
	let gpu = gfx::Gpu::new().map_err(|e| Error::runtime(format!("spectrum GPU: {e}")))?;
	let mut renderer = gfx::Renderer::new(&gpu);
	let (scene, glyphs) = doc.frame(&gpu, &mut renderer);
	let frame =
		renderer.render_to_image(&gpu, scene, glyphs, chart.width, chart.height, 1., Rgba::WHITE);
	crate::output::still(Path::new(&path), &frame).map_err(Error::runtime)
}
