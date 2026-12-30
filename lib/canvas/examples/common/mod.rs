//! A headless canvas: a `stencil-ui` document whose one node paints a
//! canvas through [`Renderer`], rendered offscreen; and synthetic
//! documents to draw.

#![allow(dead_code, reason = "each example uses part of the harness")]

use std::{cell::RefMut, f64::consts::TAU, sync::Arc};

use stencil_canvas::{
	camera::Camera,
	doc::Doc,
	model::{
		Arrow, Asset, AssetId, BoldSpans, Color, Easing, Form, Geo, Head, Heads, Ids, Ink, InkPoint,
		Kind, Label, Pen, Pressure, Route, Shape, Snapshot, Stroke, Swatch, Terminal, Text,
		TextStyle, ZIndex,
	},
	overlay::Overlay,
	render::{Frame, Renderer},
};
use stencil_color::{Rgba, Rgba8};
use stencil_math::DVec2;
use stencil_ui::{Document, NodeId, PaintCx, Painted, Tag, gfx};

/// What the canvas node draws.
pub struct State {
	/// The canvas renderer.
	pub renderer: Renderer,
	/// The document.
	pub doc:      Doc,
	/// The camera.
	pub camera:   Camera,
	/// The overlay.
	pub overlay:  Overlay,
	/// Dark theme.
	pub dark:     bool,
	/// A gesture is zooming.
	pub moving:   bool,
}

impl Painted for State {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let frame = Frame {
			doc:     &self.doc,
			camera:  self.camera,
			overlay: &self.overlay,
			dark:    self.dark,
			moving:  self.moving,
			dots:    false,
		};
		self.renderer.paint(cx, &frame);
	}
}

/// CPU time of one frame, ms.
#[derive(Clone, Copy, Debug, Default)]
pub struct Timing {
	/// `Document::update` + `Document::frame` (the painter's scene build).
	pub build:  f64,
	/// `gfx` planning.
	pub plan:   f64,
	/// `gfx` encoding and submit.
	pub encode: f64,
}

impl Timing {
	/// All CPU work of the frame.
	pub fn total(&self) -> f64 {
		self.build + self.plan + self.encode
	}
}

/// A headless window onto one canvas.
pub struct Harness {
	pub gpu:      gfx::Gpu,
	pub renderer: gfx::Renderer,
	pub ui:       Document,
	pub node:     NodeId,
	pub size:     gfx::Size,
	pub scale:    f32,
	pub now:      f64,
}

impl Harness {
	/// A `width`×`height` CSS px canvas at `scale` showing `doc`; `None`
	/// without a GPU.
	pub fn new(doc: Doc, width: f32, height: f32, scale: f32) -> Option<Self> {
		let gpu = gfx::Gpu::new().ok()?;
		let renderer = gfx::Renderer::new(&gpu);
		let mut ui = Document::new();
		let fonts = stencil_checkout::crate_dir!().join("../text/tests/fixtures");
		for (family, file, weight) in [
			("Geist", "GeistVariable.ttf", (100.0, 900.0)),
			("Ioskeley Mono Term", "IoskeleyMonoTerm-Regular.ttf", (400.0, 400.0)),
			("Ioskeley Mono Term", "IoskeleyMonoTerm-Medium.ttf", (500.0, 600.0)),
			("Excalifont", "Excalifont-Regular.ttf", (400.0, 400.0)),
		] {
			ui.fonts
				.add_face(family, &fonts.join(file), weight, false)
				.expect("fonts parse (`just assets` fetches them)");
		}
		let errors = ui.add_sheet(
			"canvas.css",
			"body{margin:0} .canvas{position:absolute;left:0;top:0;right:0;bottom:0}",
		);
		assert!(errors.is_empty(), "{errors:?}");
		ui.set_viewport(width, height, scale);
		let node = ui.create(Tag::Div);
		ui.add_class(node, "canvas");
		let body = ui.body();
		ui.append(body, node);
		ui.set_painted(node, State {
			renderer: Renderer::new(),
			doc,
			camera: Camera::default(),
			overlay: Overlay::default(),
			dark: false,
			moving: false,
		});
		Some(Self { gpu, renderer, ui, node, size: gfx::Size::new(width, height), scale, now: 0.0 })
	}

	/// What the canvas node draws, to read or change between frames (each
	/// frame repaints it).
	pub fn state(&self) -> RefMut<'_, State> {
		self
			.ui
			.painted_mut::<State>(self.node)
			.expect("the canvas node paints a State")
	}

	/// Device px of the frame.
	fn px(&self) -> [u32; 2] {
		[(self.size.w * self.scale) as u32, (self.size.h * self.scale) as u32]
	}

	/// The page color behind the canvas.
	fn clear(&self) -> Rgba {
		self.state().renderer.theme().chrome.page
	}

	/// Paints and renders one frame offscreen, `dt` ms after the last.
	pub fn frame(&mut self, dt: f64) -> Timing {
		self.now += dt;
		self.ui.mark_paint(self.node);
		let start = std::time::Instant::now();
		self.ui.update(self.now);
		let [w, h] = self.px();
		let clear = self.clear();
		let (scene, glyphs) = self.ui.frame(&self.gpu, &mut self.renderer);
		let build = start.elapsed().as_secs_f64() * 1e3;
		self
			.renderer
			.render_offscreen(&self.gpu, scene, glyphs, w, h, self.scale, clear);
		let t = self.renderer.frame_timings();
		self.gpu.wait_idle();
		Timing { build, plan: t.plan_ms + t.fragments_ms, encode: t.encode_ms }
	}

	/// Paints frames until a new raster zoom's tiles have all replaced the
	/// old ones, then one more, read back.
	pub fn image(&mut self) -> gfx::Image {
		for _ in 0..64 {
			self.frame(16.0);
			if !self.state().renderer.stats().refreshing {
				break;
			}
		}
		self.now += 16.0;
		self.ui.mark_paint(self.node);
		self.ui.update(self.now);
		let [w, h] = self.px();
		let clear = self.clear();
		let (scene, glyphs) = self.ui.frame(&self.gpu, &mut self.renderer);
		self
			.renderer
			.render_to_image(&self.gpu, scene, glyphs, w, h, self.scale, clear)
	}
}

/// A tiny deterministic random source (xorshift).
pub struct Rng(u64);

impl Rng {
	/// Seeded.
	pub const fn new(seed: u64) -> Self {
		Self(seed | 1)
	}

	/// Uniform in `0..1`.
	pub fn f(&mut self) -> f64 {
		self.0 ^= self.0 << 13;
		self.0 ^= self.0 >> 7;
		self.0 ^= self.0 << 17;
		(self.0 >> 11) as f64 / (1u64 << 53) as f64
	}

	/// Uniform in `lo..hi`.
	pub fn range(&mut self, lo: f64, hi: f64) -> f64 {
		lo + (hi - lo) * self.f()
	}

	/// Uniform integer in `lo..hi`.
	pub fn int(&mut self, lo: usize, hi: usize) -> usize {
		lo + (self.f() * (hi - lo) as f64) as usize
	}
}

/// A pen scribble of `n` points starting at the local origin's
/// neighborhood: a wandering, curling line with varying pressure.
pub fn scribble(rng: &mut Rng, n: usize, extent: f64) -> Vec<InkPoint> {
	let mut p = DVec2::ZERO;
	let mut heading = rng.range(0.0, TAU);
	let step = extent / n as f64 * 3.0;
	let mut points = Vec::with_capacity(n);
	for i in 0..n {
		heading += rng.range(-0.35, 0.35);
		p += DVec2::new(heading.cos(), heading.sin()) * step;
		let t = i as f64 / n as f64;
		let pressure = 0.35 + 0.5 * (t * std::f64::consts::PI).sin() + rng.range(-0.05, 0.05);
		points.push(InkPoint {
			x:        p.x as f32,
			y:        p.y as f32,
			pressure: pressure as f32,
		});
	}
	let (mx, my) = points
		.iter()
		.fold((f32::MAX, f32::MAX), |(x, y), q| (x.min(q.x), y.min(q.y)));
	for q in &mut points {
		q.x -= mx;
		q.y -= my;
	}
	points
}

/// An ink shape.
pub fn ink(points: Vec<InkPoint>, color: Color, size: f32, pen: Pen) -> Kind {
	Kind::Ink(Ink {
		pen,
		color,
		size,
		points: Arc::from(points),
		pressure: if pen == Pen::Ink {
			Pressure::Real
		} else {
			Pressure::Simulated
		},
		thinning: if pen == Pen::Ink { 0.62 } else { 0.0 },
		smoothing: 0.62,
		streamline: 0.28,
		easing: Easing::Pen,
		nib: None,
		closed: false,
		fill: None,
		fill_style: Default::default(),
	})
}

/// A labelled box.
pub fn geo(form: Form, w: f64, h: f64, fill: Option<Color>, text: &str) -> Kind {
	Kind::Geo(Geo {
		form,
		w,
		h,
		stroke: Stroke::default(),
		fill,
		label: Label::new(text.to_owned(), TextStyle::default()),
		fill_style: Default::default(),
		grown: DVec2::ZERO,
	})
}

/// A free arrow from the local origin to `to`.
pub fn arrow(to: DVec2, label: &str, route: Route) -> Kind {
	Kind::Arrow(Arrow {
		start: Terminal { point: DVec2::ZERO, bind: None },
		end: Terminal { point: to, bind: None },
		route,
		bend: None,
		waypoints: Vec::new(),
		stroke: Stroke::default(),
		heads: Heads { end: Head::Filled, ..Heads::default() },
		label: label.to_owned(),
		label_at: 0.5,
	})
}

/// A text box.
pub fn text(text: &str, w: f64, size: f32) -> Kind {
	Kind::Text(Text {
		text: text.to_owned(),
		w,
		h: f64::from(size) * 1.2,
		style: TextStyle { size, align: stencil_canvas::model::Align::Start, ..TextStyle::default() },
		autosize: true,
		bold: BoldSpans::NONE,
	})
}

/// A 160×120 picture asset: a soft gradient with a ring.
pub fn picture() -> Asset {
	let (w, h) = (160u32, 120u32);
	let mut pixels = Vec::with_capacity((w * h) as usize);
	for y in 0..h {
		for x in 0..w {
			let (fx, fy) = (x as f32 / w as f32, y as f32 / h as f32);
			let d = ((fx - 0.5).powi(2) + (fy - 0.5).powi(2)).sqrt();
			let ring = if (d - 0.3).abs() < 0.03 { 0xff } else { 0 };
			pixels.push(Rgba8([
				(255.0 * fx) as u8 | ring,
				(180.0 * fy) as u8 | ring,
				0xc8_u8 | ring,
				255,
			]));
		}
	}
	let mut bytes = Vec::new();
	stencil_image::encode_png(w, h, &pixels, &mut bytes).expect("png encodes");
	Asset {
		id:     AssetId::of(&bytes),
		mime:   "image/png".to_owned(),
		width:  w,
		height: h,
		bytes:  Arc::from(bytes),
	}
}

/// Shapes placed at `(x, y)` in order, back to front.
pub fn place(kinds: Vec<(DVec2, f64, Kind)>, seed: u64) -> Vec<Shape> {
	let mut ids = Ids::new(seed);
	let keys = ZIndex::n_between(None, None, kinds.len());
	kinds
		.into_iter()
		.zip(keys)
		.map(|((at, rotation, kind), index)| {
			let mut s = Shape::new(ids.mint(), index, kind);
			s.x = at.x;
			s.y = at.y;
			s.rotation = rotation;
			s
		})
		.collect()
}

/// A board of `cols`×`rows` cells of `cell` page units: per cell one
/// shape, half of them pen strokes of 100–400 points, the rest labelled
/// boxes, arrows and text.
pub fn board(cols: usize, rows: usize, cell: f64) -> Snapshot {
	let mut rng = Rng::new(0x5eed);
	let colors = [Swatch::INK, Swatch::BLUE, Swatch::RED, Swatch::GREEN, Swatch::VIOLET];
	let mut kinds = Vec::with_capacity(cols * rows);
	for r in 0..rows {
		for c in 0..cols {
			let at = DVec2::new(c as f64 * cell, r as f64 * cell);
			let jitter = DVec2::new(rng.range(0.0, cell * 0.2), rng.range(0.0, cell * 0.2));
			let color = Color::Swatch(colors[rng.int(0, colors.len())]);
			let kind = match (r * cols + c) % 10 {
				0..=4 => {
					let n = rng.int(100, 401);
					ink(scribble(&mut rng, n, cell * 0.6), color, rng.range(3.0, 9.0) as f32, Pen::Ink)
				},
				5 | 6 => {
					let form = [Form::Rect, Form::Ellipse, Form::Diamond][rng.int(0, 3)];
					let fill = (rng.f() < 0.5).then_some(Color::Swatch(Swatch::PALE));
					geo(
						form,
						rng.range(100.0, 170.0),
						rng.range(60.0, 120.0),
						fill,
						&format!("Node {r}·{c}"),
					)
				},
				7 | 8 => {
					let to = DVec2::new(rng.range(60.0, cell * 0.8), rng.range(-40.0, cell * 0.6));
					let label = if rng.f() < 0.3 { "calls" } else { "" };
					arrow(to, label, Route::Straight)
				},
				_ => text(&format!("Note {r}-{c}: remember this"), 160.0, 16.0),
			};
			kinds.push((at + jitter, 0.0, kind));
		}
	}
	Snapshot { shapes: place(kinds, 7), ..Snapshot::default() }
}
