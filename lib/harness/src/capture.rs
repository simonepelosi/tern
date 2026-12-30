//! The offscreen capture every driver's `shot` uses ([`capture`]).

use stencil_ui::{
	Document,
	color::Rgba,
	gfx,
	headless::{Phase, settle},
};
use stencil_window::{Pane, clear_color};

/// Whether [`capture`] draws the focused field's text caret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caret {
	/// Hidden, like Playwright's `caret: "hide"`: a shot does not depend on
	/// the blink's phase.
	Hidden,
	/// As the window shows it (a video's frames).
	Shown,
}

/// Renders `pane` offscreen at its viewport's device size as a window
/// showing it idle would: waits for what worker threads are producing by
/// running the registered settlers ([`stencil_ui::headless`]) phase by phase
/// (ticking the app at `now_ms`, app time, while [`Phase::Tick`] settlers
/// have work to pull), paints again while layers settle, renders again when
/// the glyph atlas ran out of room.
pub fn capture(
	pane: &mut dyn Pane,
	gpu: &gfx::Gpu,
	renderer: &mut gfx::Renderer,
	transparent: bool,
	now_ms: f64,
	caret: Caret,
) -> gfx::Image {
	let mut capture = Capture::begin(pane, gpu, renderer, transparent, now_ms, caret);
	loop {
		let image = capture.render(pane, gpu, renderer, gfx::Renderer::render_to_image);
		if !capture.again(pane, gpu, renderer) {
			capture.end(pane);
			return image;
		}
	}
}

/// How [`Capture::render`] renders: [`gfx::Renderer::render_to_image`] or
/// [`gfx::Renderer::begin_image`].
type Render<T> = fn(
	&mut gfx::Renderer,
	&gfx::Gpu,
	&gfx::Scene,
	&mut dyn gfx::GlyphSource,
	u32,
	u32,
	f32,
	Rgba,
) -> T;

/// A [`capture`] under way, a render at a time, for a driver that does not
/// wait for the GPU between them (a window's `shot`): [`Self::begin`], then
/// [`Self::render`] while [`Self::again`] asks for another, the last one
/// being the image, then [`Self::end`].
#[derive(Debug)]
pub struct Capture {
	clear:  Rgba,
	hide:   bool,
	/// Renders [`Phase::Render`] settlers may still ask for.
	rounds: usize,
	/// The next render is the last.
	last:   bool,
}

impl Capture {
	/// Settles `pane` and paints it ([`capture`]).
	pub fn begin(
		pane: &mut dyn Pane,
		gpu: &gfx::Gpu,
		renderer: &mut gfx::Renderer,
		transparent: bool,
		now_ms: f64,
		caret: Caret,
	) -> Self {
		let clear = clear_color(pane.background(), transparent);
		prepare(pane, gpu, renderer, now_ms, caret);
		pane.doc().frame(gpu, renderer);
		Self { clear, hide: caret == Caret::Hidden, rounds: RENDER_ROUNDS, last: false }
	}

	/// Renders the frame painted last at the viewport's device size.
	pub fn render<T>(
		&self,
		pane: &mut dyn Pane,
		gpu: &gfx::Gpu,
		renderer: &mut gfx::Renderer,
		render: Render<T>,
	) -> T {
		let doc = pane.doc();
		let (scale, gfx::Size { w, h }) = (doc.scale, doc.viewport);
		let px = |v: f32| (v * scale).round() as u32;
		let (scene, glyphs) = doc.last_frame();
		render(renderer, gpu, scene, glyphs, px(w), px(h), scale, self.clear)
	}

	/// Once a render's pixels were read back: whether another has to follow,
	/// which is painted then.
	pub fn again(
		&mut self,
		pane: &mut dyn Pane,
		gpu: &gfx::Gpu,
		renderer: &mut gfx::Renderer,
	) -> bool {
		if self.last {
			return false;
		}
		// What the GPU read back from that render (backdrop senses) restyles
		// the document: update, paint and render again until a render brings
		// nothing new.
		if self.rounds > 0 && settle(Phase::Render) {
			self.rounds -= 1;
			let now = pane.doc().now;
			pane.update(now);
			pane.doc().frame(gpu, renderer);
			return true;
		}
		pane.doc().frame(gpu, renderer);
		// Glyphs the atlas had no room for draw in the next frame, which makes
		// room, and fragment canvases held at a coarse raster scale draw at the
		// exact one; the window renders that frame at once.
		self.last = renderer.missing_glyphs() || renderer.settling();
		self.last
	}

	/// Gives `pane` its caret back, also when the capture is given up.
	pub fn end(self, pane: &mut dyn Pane) {
		if self.hide {
			pane.doc().set_caret_hidden(false);
		}
	}
}

/// Settle the same app update and paint phases before a still or a layered
/// take.
pub(crate) fn prepare(
	pane: &mut dyn Pane,
	gpu: &gfx::Gpu,
	renderer: &mut gfx::Renderer,
	now_ms: f64,
	caret: Caret,
) {
	renderer.set_options(gpu, &pane.render_options());
	for _ in 0..TRACKER_ROUNDS {
		if !settle(Phase::Tick) {
			break;
		}
		pane.tick(now_ms);
		let now = pane.doc().now;
		pane.update(now);
	}
	if settle(Phase::Update) {
		let now = pane.doc().now;
		pane.update(now);
	}
	while settle(Phase::Updates) {
		let now = pane.doc().now;
		pane.update(now);
	}
	let doc = pane.doc();
	if caret == Caret::Hidden {
		doc.set_caret_hidden(true);
	}
	doc.scene(gpu, renderer);
	while settle(Phase::Scene) {
		doc.scene(gpu, renderer);
	}
	if doc.paint().animating {
		doc.scene(gpu, renderer);
	}
}

/// Most renders [`capture`] adds for [`Phase::Render`] settlers (a backdrop
/// sense restyling what it senses: one normally does).
const RENDER_ROUNDS: usize = 3;

/// Most tick rounds [`capture`] spends on [`Phase::Tick`] settlers (tracked
/// highlighting: one normally does; a viewport lexed while it moved takes a
/// second).
const TRACKER_ROUNDS: usize = 4;

/// Frees `renderer`'s copies of `doc`'s images (before the document goes
/// away while the renderer stays).
pub fn release_images(doc: &mut Document, renderer: &mut gfx::Renderer) {
	for entry in doc.images.values_mut() {
		if let Some(id) = entry.uploaded.take() {
			renderer.remove_image(id);
		}
	}
}
