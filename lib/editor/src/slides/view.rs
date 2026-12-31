//! [`SlidesView`]: the file view's read-only Slides mode (`Mode::Slides`).
//!
//! Parses `.pptx` bytes on a background worker ([`super::parse`]), decodes
//! embedded slide pictures off the UI thread via [`Pictures`], and renders:
//! - A collapsible left slide navigator (numbered slide list with titles; click
//!   jumps directly to any slide).
//! - An aspect-ratio-preserving slide stage drawing the active slide's
//!   background, basic shapes (CSS boxes and crisp vector SVGs), embedded
//!   pictures, formatted text frames and tables at relative percentage
//!   coordinates. Pinch to zoom, drag or scroll to pan, and change slides to
//!   refit.
//! - A collapsible speaker notes drawer beneath the stage when notes exist or
//!   are toggled on.
//! - Toolbar controls in `.ed-tools` (navigator toggle, prev/next slide
//!   buttons, `"1 / N"` readout, speaker notes toggle) plus keyboard navigation
//!   (`←`/`→`, `PageUp`/`PageDown`, `Home`/`End`, `Space`).

use std::{cell::RefCell, rc::Rc, sync::Arc};

use stencil_code::work;
use stencil_color::{Rgb8, Rgba, Rgba8};
use stencil_hash::HashSet;
use stencil_icons::Icon;
use stencil_kit::{IconButton, motion::fling::VelocityTracker};
use stencil_markdown_view::Picture;
use stencil_math::{Size, Vec2};
use stencil_media::{Look, Svg};
use stencil_thread::Wake;
use stencil_ui::{
	Document, Event, EventKind, ImageKey, Key, NodeId, PaintCx, Painted, PointerButton, ScrollPhase,
	Tag,
	css::{GridLine, Keyword as K, Length, Property as P, TrackSize, Transform, Value},
	gfx, ui,
};

use super::{
	BoxPct, Bullet, Paragraph, PictureElement, Presentation, ShapeElement, ShapeKind, Slide,
	SlideElement, TableElement, TextAlign, TextRun, VerticalAlign, parse,
};
use crate::{
	host::with_state,
	media::camera::{Camera, Pose},
	pictures::Pictures,
};

/// Default body text font size in slide points when runs omit `sz`.
const DEFAULT_BODY_PT: f32 = 16.0;
/// Default title text font size in slide points when title runs omit `sz`.
const DEFAULT_TITLE_PT: f32 = 32.0;
/// Text color of runs that state none (`.ed-slides-page`'s `color`).
const DEFAULT_INK: Rgb8 = Rgb8::from_u32(0x0f_17_2a);
/// WCAG contrast [`DEFAULT_INK`] keeps with a slide or shape fill: near white
/// on a dark one, as slide layouts color it.
const INK_CONTRAST: f64 = 12.0;

/// Painter for a raster or vector embedded slide picture inside
/// `.ed-slides-pic`.
struct SlidePicPaint {
	/// What to draw.
	art: SlidePicArt,
}

/// Decoded picture backing [`SlidePicPaint`].
enum SlidePicArt {
	/// Uploaded premultiplied raster image with natural size.
	Raster(ImageKey, Size),
	/// Parsed vector SVG drawing.
	Vector(Svg),
}

impl Painted for SlidePicPaint {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		match &self.art {
			SlidePicArt::Raster(key, size) => {
				let rect = cx.object_rect(*size).raw();
				if let Some(image) = cx.image(*key) {
					cx.scene
						.image(rect, gfx::Radii::ZERO, image, 1.0, cx.image_sampling());
				}
			},
			SlidePicArt::Vector(svg) => {
				svg.drawing()
					.draw(cx.scene, cx.content.raw(), &Look::default());
			},
		}
	}
}

/// Painter for preset vector shapes (triangle, arrow, diamond, line, star, …).
struct SvgShapePaint {
	/// Parsed standalone SVG scaled to the shape's bounds.
	svg: Svg,
}

impl Painted for SvgShapePaint {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		self
			.svg
			.drawing()
			.draw(cx.scene, cx.content.raw(), &Look::default());
	}
}

/// Handle to a mounted [`SlidesView`], identifying its root [`NodeId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SlidesHandle {
	root: NodeId,
}

impl SlidesHandle {
	/// Wraps the root node of a mounted [`SlidesView`].
	pub const fn from_root(root: NodeId) -> Self {
		Self { root }
	}

	/// The `.ed-slides` root element.
	pub const fn root(self) -> NodeId {
		self.root
	}

	/// Borrows the mounted [`SlidesView`], if still present.
	pub fn get(self, doc: &Document) -> Option<&SlidesView> {
		doc.state::<SlidesView>(self.root)
	}

	/// Mutably accesses the mounted [`SlidesView`], returning `None` if removed.
	pub fn with<R>(
		self,
		doc: &mut Document,
		f: impl FnOnce(&mut Document, &mut SlidesView) -> R,
	) -> Option<R> {
		with_state::<SlidesView, R>(doc, self.root, f)
	}
}

/// Content item mounted directly under `.ed-slides-page`.
#[derive(Clone)]
enum PageChild {
	Element(SlideElement),
	Empty,
	Error(String),
}

/// A presentation shown slide by slide in Slides mode (see the module docs).
pub struct SlidesView {
	/// `div.ed-slides`: focusable root container.
	root:         NodeId,
	/// `.ed-slides-tools`: toolbar controls mounted in `.ed-tools`.
	tools:        NodeId,
	/// Navigator toggle button.
	nav_btn:      NodeId,
	/// Previous slide button.
	prev_btn:     NodeId,
	/// Slide counter readout (`"1 / N"`).
	readout:      NodeId,
	/// Next slide button.
	next_btn:     NodeId,
	/// Speaker notes toggle button.
	notes_btn:    NodeId,
	/// Left slide navigator sidebar (`aside.ed-slides-nav`).
	nav:          NodeId,
	/// Scrollable list of slide buttons inside [`Self::nav`].
	nav_list:     NodeId,
	/// Mounted slide thumbnail buttons, one per slide.
	thumbs:       Vec<NodeId>,
	/// Stage wrapper measuring available room for aspect fitting.
	stage_wrap:   NodeId,
	/// Aspect-fitted slide canvas (`.ed-slides-page`).
	page:         NodeId,
	/// Collapsible speaker notes panel (`.ed-slides-notes`).
	notes_panel:  NodeId,
	/// Body container for the current slide's speaker notes.
	notes_body:   NodeId,
	/// Raw `.pptx` bytes last handed to [`Self::show`].
	bytes:        Option<Arc<[u8]>>,
	/// In-flight background parse task.
	reading:      Option<work::Handle<Result<Presentation, String>>>,
	/// Parsed presentation once ready.
	presentation: Option<Presentation>,
	/// Zero-based active slide index.
	current:      usize,
	/// Whether the slide navigator sidebar is visible.
	nav_open:     bool,
	/// Whether the speaker notes drawer is visible.
	notes_open:   bool,
	/// Whether the user explicitly toggled notes (suppresses auto-open).
	notes_pinned: bool,
	/// Active deck's pan and zoom camera.
	camera:       Option<Camera>,
	/// Recent pan samples for the camera's fling.
	velocity:     VelocityTracker,
	/// CSS px per slide point at Fit, before gesture zoom.
	fitted_scale: f32,
	/// Last camera pose applied to the page at that fitted scale.
	applied_pose: Option<Pose>,
	/// Last font scale factor (`page_w / width_pt`) used when drawing the
	/// current slide.
	drawn_scale:  f32,
	/// Background image decoder shared across slides.
	pictures:     Rc<RefCell<Pictures>>,
	/// Picture sources currently decoding for the active slide.
	pending_pics: HashSet<String>,
	/// Mounted picture nodes on the active slide (`(node, src)`).
	pic_nodes:    Vec<(NodeId, String)>,
	/// Generation keys for `reconcile_children` scopes.
	nav_gen:      u64,
	page_gen:     u64,
	notes_gen:    u64,
}

impl SlidesView {
	/// Mounts a Slides viewer into `parent` and its toolbar controls into
	/// `tools`.
	pub fn mount(ui: &mut Document, parent: NodeId, tools: NodeId, waker: &Wake) -> SlidesHandle {
		let (mut nav, mut nav_list, mut stage_wrap, mut page, mut notes_panel, mut notes_body) = (
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
		);
		let root = ui!(retain ui, parent =>
			<div class="ed-slides" tabindex="0" role="document" aria-label={stencil_i18n::tr!("data_slides.presentation")}>
				<div class="ed-slides-shell">
					<aside ref={&mut nav} class="ed-slides-nav" aria-label={stencil_i18n::tr!("data_slides.slides")}>
						<div class="ed-slides-nav-head">
							<span class="ed-slides-nav-title">{stencil_i18n::tr!("data_slides.slides")}</span>
						</div>
						<div ref={&mut nav_list} class="ed-slides-nav-list" role="listbox"/>
					</aside>
					<div class="ed-slides-main">
						<div ref={&mut stage_wrap} class="ed-slides-stage-wrap">
							<div ref={&mut page} class="ed-slides-page"/>
						</div>
						<section ref={&mut notes_panel} class="ed-slides-notes ed-off" aria-label={stencil_i18n::tr!("data_slides.speaker_notes")}>
							<div class="ed-slides-notes-head">
								<span class="ed-slides-notes-title">{stencil_i18n::tr!("data_slides.speaker_notes")}</span>
							</div>
							<div ref={&mut notes_body} class="ed-slides-notes-body"/>
						</section>
					</div>
				</div>
			</div>
		);

		let (mut nav_slot, mut prev_slot, mut readout, mut next_slot, mut notes_slot) = (
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
		);
		let tools_root = ui!(retain ui, tools =>
			<span class="ed-slides-tools">
				<span ref={&mut nav_slot}/>
				<span class="ed-slides-sep" aria-hidden="true"/>
				<span ref={&mut prev_slot}/>
				<span ref={&mut readout} class="ed-slides-count">"—"</span>
				<span ref={&mut next_slot}/>
				<span class="ed-slides-sep" aria-hidden="true"/>
				<span ref={&mut notes_slot}/>
			</span>
		);

		let nav_btn = IconButton::default()
			.icon(Icon::Sidebar)
			.title(stencil_i18n::tr!("data_slides.toggle_slides"))
			.mount_in(ui, nav_slot);
		ui.add_class(nav_btn, "ed-slides-btn");
		ui.add_class(nav_btn, "on");
		ui.set_attr(nav_btn, "aria-pressed", "true");
		ui.on_event(nav_btn, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(nav_btn, EventKind::Click, move |ui, _| {
			SlidesHandle::from_root(root).with(ui, |ui, view| {
				view.toggle_nav(ui);
			});
		});

		let prev_btn = IconButton::default()
			.icon(Icon::Back)
			.title(stencil_i18n::tr!("data_slides.previous_slide"))
			.mount_in(ui, prev_slot);
		ui.add_class(prev_btn, "ed-slides-btn");
		ui.set_attr(prev_btn, "disabled", true);
		ui.on_event(prev_btn, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(prev_btn, EventKind::Click, move |ui, _| {
			SlidesHandle::from_root(root).with(ui, |ui, view| {
				view.prev_slide(ui);
			});
		});

		let next_btn = IconButton::default()
			.icon(Icon::ChevR)
			.title(stencil_i18n::tr!("data_slides.next_slide"))
			.mount_in(ui, next_slot);
		ui.add_class(next_btn, "ed-slides-btn");
		ui.set_attr(next_btn, "disabled", true);
		ui.on_event(next_btn, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(next_btn, EventKind::Click, move |ui, _| {
			SlidesHandle::from_root(root).with(ui, |ui, view| {
				view.next_slide(ui);
			});
		});

		let notes_btn = IconButton::default()
			.icon(Icon::StickyNote)
			.title(stencil_i18n::tr!("data_slides.toggle_notes"))
			.mount_in(ui, notes_slot);
		ui.add_class(notes_btn, "ed-slides-btn");
		ui.set_attr(notes_btn, "aria-pressed", "false");
		ui.on_event(notes_btn, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(notes_btn, EventKind::Click, move |ui, _| {
			SlidesHandle::from_root(root).with(ui, |ui, view| {
				view.toggle_notes(ui);
			});
		});

		ui.on_event(root, EventKind::KeyDown, move |ui, ev| keydown(ui, root, ev));
		for kind in [
			EventKind::Magnify,
			EventKind::Wheel,
			EventKind::PointerDown,
			EventKind::PointerMove,
			EventKind::PointerUp,
			EventKind::PointerCancel,
			EventKind::LostPointerCapture,
		] {
			ui.on_event(stage_wrap, kind, move |ui, ev| {
				SlidesHandle::from_root(root).with(ui, |ui, view| view.stage_input(ui, ev));
			});
		}

		let view = Self {
			root,
			tools: tools_root,
			nav_btn,
			prev_btn,
			readout,
			next_btn,
			notes_btn,
			nav,
			nav_list,
			thumbs: Vec::new(),
			stage_wrap,
			page,
			notes_panel,
			notes_body,
			bytes: None,
			reading: None,
			presentation: None,
			current: 0,
			nav_open: true,
			notes_open: false,
			notes_pinned: false,
			camera: None,
			velocity: VelocityTracker::default(),
			fitted_scale: 0.0,
			applied_pose: None,
			drawn_scale: 1.0,
			pictures: Rc::new(RefCell::new(Pictures::new(root, waker.clone(), &mut ui.fonts))),
			pending_pics: HashSet::default(),
			pic_nodes: Vec::new(),
			nav_gen: 0,
			page_gen: 0,
			notes_gen: 0,
		};
		ui.set_state(root, view);
		SlidesHandle::from_root(root)
	}

	/// `.ed-slides` root node.
	pub const fn root(&self) -> NodeId {
		self.root
	}

	/// `.ed-slides-tools` toolbar node mounted in `.ed-tools`.
	pub const fn tools(&self) -> NodeId {
		self.tools
	}

	/// Gives the slides view keyboard focus.
	pub fn focus(&self, ui: &mut Document) {
		ui.focus(self.root);
	}

	/// Starts parsing `bytes` on a background worker; cheap when `bytes` is
	/// already shown (`Arc::ptr_eq`).
	pub fn show(&mut self, ui: &mut Document, bytes: &Arc<[u8]>, waker: &Wake) {
		if self.bytes.as_ref().is_some_and(|b| Arc::ptr_eq(b, bytes)) {
			return;
		}
		self.clear(ui);
		self.bytes = Some(Arc::clone(bytes));
		self.reading = Some(work::spawn(
			ReadTask {
				bytes:  Arc::clone(bytes),
				locale: stencil_i18n::active_locale(),
				done:   false,
			},
			waker.clone(),
		));
		ui.add_class(self.root, "loading");
	}

	/// Whether background parsing and embedded slide picture decodes have all
	/// finished.
	pub fn settled(&self) -> bool {
		self.reading.is_none() && self.pending_pics.is_empty()
	}

	/// Number of slides in the loaded presentation (`0` before load or on
	/// error).
	pub fn slide_count(&self) -> usize {
		self.presentation.as_ref().map_or(0, |p| p.slides.len())
	}

	/// Zero-based index of the currently shown slide.
	pub const fn current_slide(&self) -> usize {
		self.current
	}

	/// Loaded [`Presentation`], once parsed.
	pub const fn presentation(&self) -> Option<&Presentation> {
		self.presentation.as_ref()
	}

	/// Whether the slide navigator sidebar is currently shown.
	pub const fn nav_open(&self) -> bool {
		self.nav_open
	}

	/// Whether the speaker notes panel is currently shown.
	pub const fn notes_open(&self) -> bool {
		self.notes_open
	}

	/// Short status summary for the toolbar's facts slot (`"1 / 12"`).
	pub fn summary(&self) -> String {
		let total = self.slide_count();
		if total == 0 {
			String::new()
		} else {
			format!("{} / {total}", self.current + 1)
		}
	}

	/// Jumps to zero-based slide `index` (clamped to the deck's range).
	pub fn go_to_slide(&mut self, ui: &mut Document, index: usize) {
		let total = self.slide_count();
		if total == 0 {
			return;
		}
		let next = index.min(total - 1);
		if next == self.current && !ui.children(self.page).is_empty() {
			return;
		}
		self.current = next;
		if let Some(camera) = &mut self.camera {
			camera.fit(true);
			self.apply_pose(ui);
		}
		self.render_current_slide(ui);
	}

	/// Advances to the next slide, if any.
	pub fn next_slide(&mut self, ui: &mut Document) {
		let total = self.slide_count();
		if self.current + 1 < total {
			self.go_to_slide(ui, self.current + 1);
		}
	}

	/// Moves to the previous slide, if any.
	pub fn prev_slide(&mut self, ui: &mut Document) {
		if self.current > 0 {
			self.go_to_slide(ui, self.current - 1);
		}
	}

	/// Toggles the slide navigator sidebar.
	pub fn toggle_nav(&mut self, ui: &mut Document) {
		self.nav_open = !self.nav_open;
		ui.toggle_class(self.nav, "ed-off", !self.nav_open);
		ui.toggle_class(self.nav_btn, "on", self.nav_open);
		ui.set_attr(self.nav_btn, "aria-pressed", if self.nav_open { "true" } else { "false" });
	}

	/// Toggles the speaker notes drawer.
	pub fn toggle_notes(&mut self, ui: &mut Document) {
		self.notes_pinned = true;
		self.notes_open = !self.notes_open;
		self.sync_notes_visibility(ui);
	}

	/// Lands background results and advances slide camera motion.
	/// Returns `true` while more frames are needed.
	pub fn tick(&mut self, ui: &mut Document) -> bool {
		let mut busy = false;
		if let Some(reading) = &self.reading {
			let mut out = None;
			let done = reading.drain(|item| out = Some(item));
			match out {
				Some(Ok(pres)) => {
					self.reading = None;
					self.apply_presentation(ui, pres);
				},
				Some(Err(err)) => {
					self.reading = None;
					self.fail(ui, &err);
				},
				None if done => {
					self.reading = None;
					self.fail(ui, &stencil_i18n::tr!("data_slides.read_stopped"));
				},
				None => {
					#[cfg(wasm)]
					work::drive(ui);
					busy = true;
				},
			}
		}

		let requests = self.pictures.borrow_mut().take_requests();
		busy |= !requests.is_empty();
		for src in requests {
			let bytes = self
				.presentation
				.as_ref()
				.and_then(|p| p.media.get(&src))
				.cloned()
				.ok_or_else(|| stencil_i18n::tr!("data_slides.picture_missing").into_owned());
			self.pictures.borrow_mut().answer(&src, bytes);
		}
		busy |= self.pictures.borrow_mut().land(ui);
		let landed = self.pictures.borrow_mut().take_landed();
		if !landed.is_empty() {
			for src in &landed {
				self.pending_pics.remove(src);
			}
			self.refresh_pictures(ui, &landed);
		}
		if let Some(camera) = &mut self.camera {
			camera.set_elastic(ui.host_config().prefs.rubber_band);
			if camera.moving() {
				busy |= camera.tick(ui.now);
				self.apply_pose(ui);
			}
		}
		busy
	}

	/// Updates the camera and fitted page dimensions after layout.
	pub fn fit(&mut self, ui: &mut Document) {
		let Some(camera) = &mut self.camera else {
			return;
		};
		let zoom = ui.node(self.stage_wrap).style().computed.zoom();
		let view = ui.box_size(self.stage_wrap) / zoom;
		if view.w <= 0.0 || view.h <= 0.0 || view == camera.view() {
			return;
		}
		camera.set_view(view);
		let fit = camera.fit_k();
		if fit != self.fitted_scale {
			let size = camera.size() * fit;
			self.fitted_scale = fit;
			self.applied_pose = None;
			ui.add_class(self.page, "placed");
			ui.style(self.page)
				.set(P::Width, size.w)
				.set(P::Height, size.h);
			let scale = fit.clamp(0.05, 4.0);
			if (scale / self.drawn_scale - 1.0).abs() > 0.04 {
				self.drawn_scale = scale;
				self.render_current_slide(ui);
			}
		}
		self.apply_pose(ui);
	}

	/// Lays out the retained slide at the current zoom without rebuilding its
	/// contents. Translation lengths are themselves scaled by CSS zoom.
	fn apply_pose(&mut self, ui: &mut Document) {
		let Some(camera) = self.camera.as_ref().filter(|_| self.fitted_scale > 0.0) else {
			return;
		};
		let pose = camera.pose();
		let zoom = pose.k / self.fitted_scale;
		let mut style = ui.style(self.page);
		if self.applied_pose.is_none_or(|old| old.k != pose.k) {
			style.set(P::Zoom, zoom);
		}
		if self.applied_pose != Some(pose) {
			let at = pose.origin / zoom;
			style.set(P::Translate, Transform::translate(at.x, at.y));
			self.applied_pose = Some(pose);
		}
	}

	/// Routes stage gestures through the camera, leaving the navigator and
	/// notes outside the gesture target.
	fn stage_input(&mut self, ui: &mut Document, ev: &mut Event) {
		let Some(camera) = self.camera.as_mut().filter(|_| self.fitted_scale > 0.0) else {
			return;
		};
		let at = || {
			let zoom = ui.node(self.stage_wrap).style().computed.zoom();
			ui.to_local(self.stage_wrap, ev.x, ev.y).map(|p| p / zoom)
		};
		match ev.kind {
			EventKind::Magnify => {
				let Some(at) = at() else { return };
				match ev.phase {
					ScrollPhase::Began => camera.pinch(ev.scale, at),
					ScrollPhase::Changed if camera.pinching() => camera.pinch(ev.scale, at),
					ScrollPhase::Ended | ScrollPhase::Canceled if camera.pinching() => {
						camera.pinch_end(at, false);
					},
					ScrollPhase::None => {
						camera.pinch(ev.scale, at);
						camera.pinch_end(at, true);
					},
					_ => return,
				}
			},
			EventKind::PointerDown if ev.button == PointerButton::Primary && camera.pannable() => {
				let Some(at) = at() else { return };
				camera.drag_start(at);
				self.velocity.reset();
				self.velocity.add(ev.time, f64::from(at.x), f64::from(at.y));
				ui.set_pointer_capture(self.stage_wrap);
				// The claimed press skips its default focus, which the slide keys
				// need.
				ui.focus(self.root);
			},
			EventKind::PointerMove if camera.dragging() => {
				let Some(at) = at() else { return };
				camera.drag_to(at);
				self.velocity.add(ev.time, f64::from(at.x), f64::from(at.y));
			},
			EventKind::PointerUp if camera.dragging() => {
				camera.drag_end(self.velocity.velocity(ev.time).as_vec2());
			},
			EventKind::PointerCancel | EventKind::LostPointerCapture if camera.dragging() => {
				camera.drag_end(Vec2::ZERO);
			},
			EventKind::Wheel if camera.pannable() && !(ev.mods.primary || ev.mods.secondary) => {
				let delta = if ev.mods.shift && !ev.precise {
					Vec2::new(ev.delta.y, ev.delta.x)
				} else {
					ev.delta
				};
				camera.wheel(delta, ev.time);
			},
			_ => return,
		}
		ev.prevent();
		self.apply_pose(ui);
	}

	/// Releases uploaded GPU picture textures before unmounting.
	pub fn release(&mut self, ui: &mut Document) {
		self.pictures.borrow_mut().release(ui);
		self.pending_pics.clear();
		self.pic_nodes.clear();
	}

	/// Resets DOM and state before loading new bytes.
	fn clear(&mut self, ui: &mut Document) {
		self.release(ui);
		self.reading = None;
		self.presentation = None;
		self.current = 0;
		self.notes_open = false;
		self.notes_pinned = false;
		self.camera = None;
		self.fitted_scale = 0.0;
		self.applied_pose = None;
		self.drawn_scale = 1.0;
		ui.remove_class(self.page, "placed");
		ui.style(self.page)
			.clear(P::Width)
			.clear(P::Height)
			.clear(P::Zoom)
			.clear(P::Translate);
		self.thumbs.clear();
		clear_nav(ui, self.nav_list);
		clear_page(ui, self.page);
		clear_notes(ui, self.notes_body);
		ui.remove_class(self.root, "loading");
		ui.remove_class(self.root, "failed");
		ui.remove_class(self.root, "empty");
		ui.set_text(self.readout, "—");
		ui.set_attr(self.prev_btn, "disabled", true);
		ui.set_attr(self.next_btn, "disabled", true);
		self.sync_notes_visibility(ui);
	}

	/// Installs a parsed [`Presentation`], builds the slide navigator and draws
	/// slide 0.
	fn apply_presentation(&mut self, ui: &mut Document, pres: Presentation) {
		ui.remove_class(self.root, "loading");
		let total = pres.slides.len();
		if total == 0 {
			self.presentation = Some(pres);
			ui.add_class(self.root, "empty");
			self.page_gen = self.page_gen.wrapping_add(1);
			let g = self.page_gen;
			let page = self.page;
			ui.reconcile_children(
				page,
				std::iter::once((page, (g, 0usize), PageChild::Empty)),
				|ui, parent, _, _| {
					let empty = ui.create(Tag::Div);
					ui.append(parent, empty);
					ui!(patch ui, empty =>
						<div class="ed-slides-empty" role="status">
							{stencil_i18n::tr!("data_slides.no_slides")}
						</div>
					);
					empty
				},
				|_, _, _, _| {},
			);
			self.sync_toolbar(ui);
			return;
		}
		self.build_navigator(ui, &pres);
		self.camera = Some(Camera::for_page(Size::new(pres.width_pt, pres.height_pt)));
		self.presentation = Some(pres);
		self.current = 0;
		self.render_current_slide(ui);
	}

	/// Populates the left slide navigator thumbnails.
	fn build_navigator(&mut self, ui: &mut Document, pres: &Presentation) {
		self.nav_gen = self.nav_gen.wrapping_add(1);
		let g = self.nav_gen;
		let nav_list = self.nav_list;
		let root = self.root;
		self.thumbs.clear();
		let mut thumbs = Vec::with_capacity(pres.slides.len());
		ui.reconcile_children(
			nav_list,
			pres
				.slides
				.iter()
				.enumerate()
				.map(|(idx, slide)| (nav_list, (g, idx), (idx, slide.title.clone(), slide.background))),
			|ui, parent, _, (idx, title, background)| {
				let idx = *idx;
				let num = (idx + 1).to_string();
				let preview = title.clone();
				let mut card = NodeId::default();
				let btn = ui.create(Tag::Button);
				ui.append(parent, btn);
				ui!(patch ui, btn =>
					<button class="ed-slides-thumb" role="option" aria-selected="false"
						on:pointerdown={|_, ev| ev.stop()}
						on:click={move |ui, _| {
							SlidesHandle::from_root(root).with(ui, |ui, view| {
								view.go_to_slide(ui, idx);
							});
						}}>
						<span class="ed-slides-thumb-num">{num}</span>
						<div ref={&mut card} class="ed-slides-thumb-card">
							<span class="ed-slides-thumb-preview">{preview}</span>
						</div>
						<span class="ed-slides-thumb-title">{title.clone()}</span>
					</button>
				);
				if let Some(bg) = background {
					ui.style(card)
						.set(P::BackgroundColor, Rgba::from(*bg))
						.set(P::Color, ink_on(*bg));
				}
				thumbs.push(btn);
				btn
			},
			|_, _, _, _| {},
		);
		self.thumbs = thumbs;
	}

	/// Renders the active slide into [`Self::page`], updates speaker notes,
	/// active thumbnail highlight and toolbar controls.
	fn render_current_slide(&mut self, ui: &mut Document) {
		self.pic_nodes.clear();
		self.pending_pics.clear();

		let Some(slide) = self
			.presentation
			.as_ref()
			.and_then(|pres| pres.slides.get(self.current))
			.cloned()
		else {
			clear_page(ui, self.page);
			return;
		};

		if let Some(bg) = slide.background {
			ui.style(self.page).set(P::BackgroundColor, Rgba::from(bg));
		} else {
			ui.style(self.page).clear(P::BackgroundColor);
		}

		self.page_gen = self.page_gen.wrapping_add(1);
		let g = self.page_gen;
		let page = self.page;
		let scale = self.drawn_scale;
		let pictures = Rc::clone(&self.pictures);
		let mut pending_pics = HashSet::default();
		let mut pic_nodes = Vec::new();
		ui.reconcile_children(
			page,
			slide
				.elements
				.iter()
				.cloned()
				.enumerate()
				.map(|(i, el)| (page, (g, i), PageChild::Element(el))),
			|ui, parent, &(_, i), item| match item {
				PageChild::Element(SlideElement::Shape(shape)) => {
					let ground = ground_of(&slide, i, shape);
					mount_shape(ui, parent, shape, ground, scale)
				},
				PageChild::Element(SlideElement::Picture(pic)) => {
					let node = mount_picture(ui, parent, pic, &pictures, &mut pending_pics);
					pic_nodes.push((node, pic.src.clone()));
					node
				},
				PageChild::Element(SlideElement::Table(tbl)) => mount_table(ui, parent, tbl, scale),
				PageChild::Empty | PageChild::Error(_) => unreachable!(),
			},
			|_, _, _, _| {},
		);
		self.pending_pics = pending_pics;
		self.pic_nodes = pic_nodes;

		self.render_notes(ui, &slide);
		self.sync_toolbar(ui);
		self.sync_active_thumb(ui);
	}

	/// Refreshes any mounted picture nodes whose sources just finished decoding.
	fn refresh_pictures(&self, ui: &mut Document, landed: &HashSet<String>) {
		for (node, src) in &self.pic_nodes {
			if landed.contains(src) && ui.contains(*node) {
				let state = self.pictures.borrow_mut().picture(src);
				apply_picture_state(ui, *node, state);
			}
		}
	}

	/// Updates the speaker notes drawer for `slide`.
	fn render_notes(&mut self, ui: &mut Document, slide: &Slide) {
		let has_notes = !slide.notes.is_empty();
		if !self.notes_pinned {
			self.notes_open = has_notes;
		}
		self.notes_gen = self.notes_gen.wrapping_add(1);
		let g = self.notes_gen;
		let notes_body = self.notes_body;
		if has_notes {
			ui.reconcile_children(
				notes_body,
				slide
					.notes
					.iter()
					.cloned()
					.enumerate()
					.map(|(i, line)| (notes_body, (g, i), (true, line))),
				|ui, parent, _, (_, line)| {
					let p = ui.create(Tag::P);
					ui.append(parent, p);
					ui!(patch ui, p => <p class="ed-slides-note-p">{line.clone()}</p>);
					p
				},
				|_, _, _, _| {},
			);
		} else {
			ui.reconcile_children(
				notes_body,
				std::iter::once((
					notes_body,
					(g, 0usize),
					(false, stencil_i18n::tr!("data_slides.no_notes").into_owned()),
				)),
				|ui, parent, _, (_, empty)| {
					let p = ui.create(Tag::P);
					ui.append(parent, p);
					ui!(patch ui, p => <p class="ed-slides-note-empty">{empty.clone()}</p>);
					p
				},
				|_, _, _, _| {},
			);
		}
		self.sync_notes_visibility(ui);
	}

	/// Applies [`Self::notes_open`] visibility to the notes panel and button.
	fn sync_notes_visibility(&self, ui: &mut Document) {
		ui.toggle_class(self.notes_panel, "ed-off", !self.notes_open);
		ui.toggle_class(self.notes_btn, "on", self.notes_open);
		ui.set_attr(self.notes_btn, "aria-pressed", if self.notes_open { "true" } else { "false" });
	}

	/// Updates the `"1 / N"` indicator and prev/next button disabled state.
	fn sync_toolbar(&self, ui: &mut Document) {
		let total = self.slide_count();
		if total == 0 {
			ui.set_text(self.readout, "—");
			ui.set_attr(self.prev_btn, "disabled", true);
			ui.set_attr(self.next_btn, "disabled", true);
		} else {
			let label = format!("{} / {total}", self.current + 1);
			ui.set_text(self.readout, &label);
			ui.set_attr(self.prev_btn, "disabled", self.current == 0);
			ui.set_attr(self.next_btn, "disabled", self.current + 1 >= total);
		}
	}

	/// Highlights the active thumbnail in [`Self::thumbs`].
	fn sync_active_thumb(&self, ui: &mut Document) {
		for (i, &thumb) in self.thumbs.iter().enumerate() {
			let active = i == self.current;
			ui.toggle_class(thumb, "active", active);
			ui.set_attr(thumb, "aria-selected", if active { "true" } else { "false" });
		}
	}

	/// Shows a read failure card inside `.ed-slides-page`.
	fn fail(&mut self, ui: &mut Document, why: &str) {
		tracing::warn!(error = why, "cannot read a presentation");
		ui.remove_class(self.root, "loading");
		ui.add_class(self.root, "failed");
		self.page_gen = self.page_gen.wrapping_add(1);
		let g = self.page_gen;
		let page = self.page;
		ui.reconcile_children(
			page,
			std::iter::once((page, (g, 0usize), PageChild::Error(why.to_owned()))),
			|ui, parent, _, child| match child {
				PageChild::Error(why) => {
					let err = ui.create(Tag::Div);
					ui.append(parent, err);
					ui!(patch ui, err =>
						<div class="ed-err" role="status">
							<span class="ed-err-ic"><i:layers/></span>
							<div class="ed-err-t">{stencil_i18n::tr!("data_slides.read_failed")}</div>
							<div class="ed-err-s">{why.clone()}</div>
						</div>
					);
					err
				},
				_ => unreachable!(),
			},
			|_, _, _, _| {},
		);
		self.sync_toolbar(ui);
	}
}

/// Clears all thumbnails in `.ed-slides-nav-list`.
fn clear_nav(ui: &mut Document, nav_list: NodeId) {
	ui.reconcile_children(
		nav_list,
		std::iter::empty::<(NodeId, (u64, usize), (usize, String, Option<Rgba8>))>(),
		|_, _, _, _| unreachable!(),
		|_, _, _, _| {},
	);
}

/// Clears all children in `.ed-slides-page`.
fn clear_page(ui: &mut Document, page: NodeId) {
	ui.reconcile_children(
		page,
		std::iter::empty::<(NodeId, (u64, usize), PageChild)>(),
		|_, _, _, _| unreachable!(),
		|_, _, _, _| {},
	);
}

/// Clears all note paragraphs in `.ed-slides-notes-body`.
fn clear_notes(ui: &mut Document, notes_body: NodeId) {
	ui.reconcile_children(
		notes_body,
		std::iter::empty::<(NodeId, (u64, usize), (bool, String))>(),
		|_, _, _, _| unreachable!(),
		|_, _, _, _| {},
	);
}

/// [`DEFAULT_INK`], relit where needed to read on `ground`.
fn ink_on(ground: Rgba8) -> Rgba {
	Rgba::from(DEFAULT_INK.with_contrast(ground.rgb(), INK_CONTRAST))
}

/// Whether `fill` hides what is under it from the text on top.
const fn is_ground(fill: Rgba8) -> bool {
	fill.0[3] >= 128
}

/// Color behind the text of `shape`, the slide's element `index`: its own
/// fill, else that of the topmost shape it lies on, else the slide's.
fn ground_of(slide: &Slide, index: usize, shape: &ShapeElement) -> Option<Rgba8> {
	let below = || {
		slide.elements[..index]
			.iter()
			.rev()
			.find_map(|el| match el {
				SlideElement::Shape(under) if under.bounds.contains(shape.bounds) => {
					under.fill.filter(|&fill| is_ground(fill))
				},
				_ => None,
			})
	};
	shape
		.fill
		.filter(|&fill| is_ground(fill))
		.or_else(below)
		.or(slide.background)
}

/// Mounts one [`ShapeElement`] onto `parent`, its text to read on `ground`.
fn mount_shape(
	ui: &mut Document,
	parent: NodeId,
	shape: &ShapeElement,
	ground: Option<Rgba8>,
	scale: f32,
) -> NodeId {
	let shape_el = ui.create(Tag::Div);
	ui.append(parent, shape_el);
	ui!(patch ui, shape_el => <div class="ed-slides-shape"/>);
	place_box(ui, shape_el, shape.bounds);
	if let Some(ground) = ground {
		ui.style(shape_el).set(P::Color, ink_on(ground));
	}

	let is_vector_shape =
		!matches!(shape.kind, ShapeKind::Rect | ShapeKind::RoundRect | ShapeKind::Ellipse);
	if is_vector_shape {
		if let Some(svg) = build_shape_svg(shape) {
			let bg = ui.create(Tag::Div);
			ui.append(shape_el, bg);
			ui!(patch ui, bg => <div class="ed-slides-shape-svg"/>);
			ui.set_painted(bg, SvgShapePaint { svg });
		}
	} else {
		if let Some(fill) = shape.fill {
			ui.style(shape_el).set(P::BackgroundColor, Rgba::from(fill));
		}
		if let Some(stroke) = shape.stroke {
			let w = (stroke.width_pt * scale).clamp(1.0, 12.0);
			let w = (w * 10.0).round_ties_even() / 10.0;
			let color = Rgba::from(stroke.color);
			let mut style = ui.style(shape_el);
			for (width, line, ink) in [
				(P::BorderTopWidth, P::BorderTopStyle, P::BorderTopColor),
				(P::BorderRightWidth, P::BorderRightStyle, P::BorderRightColor),
				(P::BorderBottomWidth, P::BorderBottomStyle, P::BorderBottomColor),
				(P::BorderLeftWidth, P::BorderLeftStyle, P::BorderLeftColor),
			] {
				style.set(width, w).set(line, K::Solid).set(ink, color);
			}
		}
		match shape.kind {
			ShapeKind::RoundRect => {
				let rad = (8.0 * scale).clamp(3.0, 20.0);
				let rad = (rad * 10.0).round_ties_even() / 10.0;
				ui.style(shape_el)
					.set(P::BorderTopLeftRadius, rad)
					.set(P::BorderTopRightRadius, rad)
					.set(P::BorderBottomLeftRadius, rad)
					.set(P::BorderBottomRightRadius, rad);
			},
			ShapeKind::Ellipse => {
				ui.style(shape_el).text(P::BorderRadius, "50%");
			},
			_ => {},
		}
	}

	let has_text = shape
		.text
		.iter()
		.any(|p| p.runs.iter().any(|run| !run.text.is_empty()));
	if !has_text {
		return shape_el;
	}
	let body = ui.create(Tag::Div);
	ui.append(shape_el, body);
	ui!(patch ui, body => <div class="ed-slides-txbody"/>);
	let justify = match shape.v_align {
		VerticalAlign::Top => K::FlexStart,
		VerticalAlign::Middle => K::Center,
		VerticalAlign::Bottom => K::FlexEnd,
	};
	// The format's default insets, which leave room for text at any size.
	let (block, inline) = (3.6 * scale, 7.2 * scale);
	ui.style(body)
		.set(P::JustifyContent, justify)
		.set(P::PaddingTop, block)
		.set(P::PaddingRight, inline)
		.set(P::PaddingBottom, block)
		.set(P::PaddingLeft, inline);
	let default_pt = if shape.is_title {
		DEFAULT_TITLE_PT
	} else {
		DEFAULT_BODY_PT
	};
	for para in &shape.text {
		mount_paragraph(ui, body, para, default_pt, scale);
	}
	shape_el
}

/// Mounts one [`PictureElement`] onto `parent` and requests async decode
/// through `pictures`.
fn mount_picture(
	ui: &mut Document,
	parent: NodeId,
	pic: &PictureElement,
	pictures: &Rc<RefCell<Pictures>>,
	pending_pics: &mut HashSet<String>,
) -> NodeId {
	let pic_el = ui.create(Tag::Div);
	ui.append(parent, pic_el);
	ui!(patch ui, pic_el => <div class="ed-slides-pic" role="img"/>);
	place_box(ui, pic_el, pic.bounds);
	if !pic.alt.is_empty() {
		ui.set_attr(pic_el, "aria-label", pic.alt.clone());
		ui.set_attr(pic_el, "title", pic.alt.clone());
	}
	let state = pictures.borrow_mut().picture(&pic.src);
	let loading = matches!(state, Picture::Loading { .. } | Picture::Queued);
	apply_picture_state(ui, pic_el, state);
	if loading {
		pending_pics.insert(pic.src.clone());
	}
	pic_el
}

/// Mounts one [`TableElement`] onto `parent` using CSS Grid. A row is at least
/// its stated height and grows with its text, and the table with its rows.
fn mount_table(ui: &mut Document, parent: NodeId, tbl: &TableElement, scale: f32) -> NodeId {
	let tbl_el = ui.create(Tag::Div);
	ui.append(parent, tbl_el);
	ui!(patch ui, tbl_el => <div class="ed-slides-tbl" role="table"/>);
	place_box(ui, tbl_el, tbl.bounds);

	let tracks: Vec<_> = tbl
		.col_widths
		.iter()
		.map(|&w| TrackSize::Fr(w.max(0.1)))
		.collect();
	// Sized by its cells alone: an `auto` track stops growing at the page's end.
	let rows = vec![TrackSize::MaxContent; tbl.rows.len()];
	ui.style(tbl_el)
		.set(P::GridTemplateColumns, Value::GridTracks(tracks.into()))
		.set(P::GridTemplateRows, Value::GridTracks(rows.into()))
		.set(P::Height, K::Auto)
		.set(P::MinHeight, Length::Percent(tbl.bounds.h));

	for row in &tbl.rows {
		for cell in &row.cells {
			if cell.h_merge {
				continue;
			}
			let cell_el = ui.create(Tag::Div);
			ui.append(tbl_el, cell_el);
			ui!(patch ui, cell_el => <div class="ed-slides-cell" role="cell"/>);
			if cell.grid_span > 1
				&& let Ok(span) = u16::try_from(cell.grid_span)
			{
				ui.style(cell_el)
					.set(P::GridColumn, Value::GridPlacement(GridLine::Span(span), GridLine::Auto));
			}
			if let Some(fill) = cell.fill {
				ui.style(cell_el).set(P::BackgroundColor, Rgba::from(fill));
				if is_ground(fill) {
					ui.style(cell_el).set(P::Color, ink_on(fill));
				}
			}
			let [top, right, bottom, left] = cell.margins_pt.map(|pt| pt * scale);
			ui.style(cell_el)
				.set(P::PaddingTop, top)
				.set(P::PaddingRight, right)
				.set(P::PaddingBottom, bottom)
				.set(P::PaddingLeft, left)
				.set(P::MinHeight, row.height_pt * scale);
			// The cell merged into shows its own text; this one's stays hidden.
			if cell.v_merge {
				continue;
			}
			for para in &cell.paragraphs {
				mount_paragraph(ui, cell_el, para, 13.0, scale);
			}
		}
	}
	tbl_el
}

/// Applies percentage coordinates from `bounds` onto an absolutely positioned
/// slide child element.
fn place_box(ui: &mut Document, node: NodeId, bounds: BoxPct) {
	ui.style(node)
		.set(P::Left, Length::Percent(bounds.x))
		.set(P::Top, Length::Percent(bounds.y))
		.set(P::Width, Length::Percent(bounds.w))
		.set(P::Height, Length::Percent(bounds.h));
}

/// Font size of `pt` slide points in px. Text keeps to the slide's scale even
/// on a phone: held at a legible size, it would outgrow the shapes around it.
fn text_px(pt: f32, scale: f32) -> f32 {
	(pt * scale).clamp(1.0, 120.0)
}

/// Mounts one [`Paragraph`] inside a text body or table cell.
fn mount_paragraph(
	ui: &mut Document,
	parent: NodeId,
	para: &Paragraph,
	default_pt: f32,
	scale: f32,
) {
	let p = ui.create(Tag::Div);
	ui.append(parent, p);
	ui!(patch ui, p => <div class="ed-slides-p"/>);
	let align = match para.align {
		TextAlign::Left => K::Left,
		TextAlign::Center => K::Center,
		TextAlign::Right => K::Right,
		TextAlign::Justify => K::Justify,
	};
	ui.style(p).set(P::TextAlign, align);
	if para.level > 0 {
		let indent = f32::from(para.level) * 16.0 * scale;
		ui.style(p).set(P::PaddingLeft, indent);
	}
	if let Some(bullet) = &para.bullet {
		let marker = match bullet {
			Bullet::Char(ch) => format!("{ch} "),
			Bullet::Number(n) => format!("{n}. "),
		};
		let b_el = ui.create(Tag::Span);
		ui.append(p, b_el);
		ui!(patch ui, b_el => <span class="ed-slides-bullet">{marker}</span>);
		let px = text_px(default_pt, scale);
		ui.style(b_el).set(P::FontSize, px);
	}
	if para.runs.is_empty() {
		let sp = ui.create(Tag::Span);
		ui.append(p, sp);
		ui!(patch ui, sp => <span class="ed-slides-run">"\u{a0}"</span>);
		let px = text_px(para.end_pt.unwrap_or(default_pt), scale);
		ui.style(p).set(P::FontSize, px);
		return;
	}
	let size = |run: &TextRun| text_px(run.font_size_pt.unwrap_or(default_pt), scale);
	// Lines are spaced for the runs on them, not for the page's own font size.
	let least = para.runs.iter().map(size).fold(f32::INFINITY, f32::min);
	ui.style(p).set(P::FontSize, least);
	for run in &para.runs {
		let span = ui.create(Tag::Span);
		ui.append(p, span);
		ui!(patch ui, span => <span class="ed-slides-run">{run.text.clone()}</span>);
		let mut st = ui.style(span);
		st.set(P::FontSize, size(run));
		if run.bold {
			st.set(P::FontWeight, 700.0_f32);
		}
		if run.italic {
			st.set(P::FontStyle, K::Italic);
		}
		if let Some(color) = run.color {
			st.set(P::Color, Rgba::from(color));
		}
		match (run.underline, run.strike) {
			(true, true) => {
				st.text(P::TextDecorationLine, "underline line-through");
			},
			(true, false) => {
				st.text(P::TextDecorationLine, "underline");
			},
			(false, true) => {
				st.text(P::TextDecorationLine, "line-through");
			},
			(false, false) => {},
		}
	}
}

/// Applies a [`Picture`] decode state to a mounted `.ed-slides-pic` node.
fn apply_picture_state(ui: &mut Document, node: NodeId, state: Picture) {
	match state {
		Picture::Ready { key, size } => {
			ui.remove_class(node, "loading");
			ui.remove_class(node, "missing");
			ui.set_painted(node, SlidePicPaint { art: SlidePicArt::Raster(key, size) });
		},
		Picture::Vector { svg } => {
			ui.remove_class(node, "loading");
			ui.remove_class(node, "missing");
			ui.set_painted(node, SlidePicPaint { art: SlidePicArt::Vector(svg) });
		},
		Picture::Loading { .. } | Picture::Queued => {
			ui.toggle_class(node, "loading", state != Picture::Queued);
			ui.remove_class(node, "missing");
		},
		Picture::Missing => {
			ui.remove_class(node, "loading");
			ui.add_class(node, "missing");
		},
	}
}

/// Generates an inline vector [`Svg`] for non-rectangular preset shapes.
fn build_shape_svg(shape: &ShapeElement) -> Option<Svg> {
	let fill = shape
		.fill
		.map_or_else(|| String::from("none"), rgba_svg_hex);
	let (stroke, sw) = shape.stroke.map_or_else(
		|| (String::from("none"), 0.0_f32),
		|s| (rgba_svg_hex(s.color), (s.width_pt * 1.2).clamp(1.0, 10.0)),
	);
	let body = match shape.kind {
		ShapeKind::Triangle => format!(
			r#"<polygon points="50,2 98,98 2,98" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"/>"#
		),
		ShapeKind::Diamond => format!(
			r#"<polygon points="50,2 98,50 50,98 2,50" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"/>"#
		),
		ShapeKind::RightArrow => format!(
			r#"<polygon points="2,28 62,28 62,6 98,50 62,94 62,72 2,72" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"/>"#
		),
		ShapeKind::LeftArrow => format!(
			r#"<polygon points="98,28 38,28 38,6 2,50 38,94 38,72 98,72" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"/>"#
		),
		ShapeKind::UpArrow => format!(
			r#"<polygon points="28,98 28,38 6,38 50,2 94,38 72,38 72,98" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"/>"#
		),
		ShapeKind::DownArrow => format!(
			r#"<polygon points="28,2 28,62 6,62 50,98 94,62 72,62 72,2" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"/>"#
		),
		ShapeKind::Pentagon => format!(
			r#"<polygon points="50,2 98,38 80,98 20,98 2,38" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"/>"#
		),
		ShapeKind::Hexagon => format!(
			r#"<polygon points="25,4 75,4 98,50 75,96 25,96 2,50" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"/>"#
		),
		ShapeKind::Star => format!(
			r#"<polygon points="50,2 63,36 98,38 70,60 80,96 50,75 20,96 30,60 2,38 37,36" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"/>"#
		),
		ShapeKind::Line => {
			let line_stroke = if stroke == "none" {
				if fill == "none" {
					String::from("#334155")
				} else {
					fill
				}
			} else {
				stroke
			};
			let line_w = sw.max(2.0);
			let (x1, y1, x2, y2) = match (shape.flip_h, shape.flip_v) {
				(false, false) => (2, 50, 98, 50),
				(true, false) => (98, 50, 2, 50),
				(false, true) => (2, 98, 98, 2),
				(true, true) => (98, 98, 2, 2),
			};
			format!(
				r#"<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" stroke="{line_stroke}" stroke-width="{line_w}" stroke-linecap="round"/>"#
			)
		},
		ShapeKind::Rect | ShapeKind::RoundRect | ShapeKind::Ellipse => return None,
	};
	let svg_doc = format!(
		r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100" width="100" height="100" preserveAspectRatio="none">{body}</svg>"#
	);
	Svg::parse(svg_doc.as_bytes(), None).ok()
}

/// Formats `color` as an SVG-compatible `#rrggbb` or `#rrggbbaa` string.
fn rgba_svg_hex(color: Rgba8) -> String {
	if color.a() == 255 {
		color.rgb().to_string()
	} else {
		color.to_string()
	}
}

/// Handles slide keyboard navigation on `.ed-slides`.
fn keydown(ui: &mut Document, root: NodeId, ev: &mut Event) {
	if ev.mods.primary || ev.mods.secondary || ev.mods.alt {
		return;
	}
	let Some(key) = ev.key else {
		return;
	};
	let handled = SlidesHandle::from_root(root)
		.with(ui, |ui, view| match key {
			Key::Right | Key::PageDown | Key::Char(' ') => {
				view.next_slide(ui);
				true
			},
			Key::Left | Key::PageUp => {
				view.prev_slide(ui);
				true
			},
			Key::Home => {
				view.go_to_slide(ui, 0);
				true
			},
			Key::End => {
				let last = view.slide_count().saturating_sub(1);
				view.go_to_slide(ui, last);
				true
			},
			_ => false,
		})
		.unwrap_or(false);
	if handled {
		ev.stop();
		ev.prevent();
	}
}

/// Background worker task parsing `.pptx` bytes into a [`Presentation`].
struct ReadTask {
	bytes:  Arc<[u8]>,
	locale: stencil_i18n::Locale,
	done:   bool,
}

impl work::Task for ReadTask {
	type Out = Result<Presentation, String>;

	fn run(&mut self, _budget: &work::Budget, out: &mut Vec<Self::Out>) -> bool {
		if !self.done {
			self.done = true;
			let res = stencil_i18n::with_locale(self.locale.clone(), || {
				parse(&self.bytes).map_err(|e| e.to_string())
			});
			out.push(res);
		}
		true
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use stencil_code::{Kind, Mode};
	use stencil_ui::{InputEvent, Modifiers, Pointer, PointerType};

	use super::{
		super::tests::{one_slide_pptx, solid_bg, synthetic_pptx, table_frame},
		*,
	};
	use crate::{EditorSource, FileHandle, FileView};

	struct Harness {
		doc:  Document,
		file: FileHandle,
	}

	impl Harness {
		fn slides(&self) -> Option<SlidesHandle> {
			self.file.view(&self.doc)?.slides()
		}
	}

	fn mount_slides(bytes: Arc<[u8]>) -> Harness {
		mount_slides_at(1000.0, bytes)
	}

	fn mount_slides_at(width: f32, bytes: Arc<[u8]>) -> Harness {
		let mut doc = Document::new();
		stencil_kit::install(&mut doc, &[&stencil_theme_geist::GEIST]);
		stencil_kit::add_sheets(&mut doc, crate::SHEETS);
		doc.set_viewport(width, 700.0, 1.0);
		let body = doc.body();
		doc.style(body)
			.set(P::Display, K::Flex)
			.set(P::Height, 700.0);
		let source: EditorSource = Rc::new(RefCell::new(None));
		let file = FileView::mount(&mut doc, body, Kind::Slides, Mode::Slides, false, source);
		file.with_view(&mut doc, |doc, view| view.show_bytes(doc, &bytes));
		let mut app = Harness { doc, file };
		settle(&mut app);
		app
	}

	fn settle(app: &mut Harness) {
		let base = app.doc.now;
		for step in 0..400 {
			let now = base + f64::from(step) * 16.0;
			app.doc.set_time(now);
			app.doc.run_callbacks();
			let busy = app.file.tick(&mut app.doc, now, true);
			app.doc.begin_layout_batch();
			app.doc.update(now);
			app.doc.finish_layout(|doc| {
				app.file
					.with(doc, |doc, view, data| view.fit(doc, data.as_deref()));
			});
			let settled = app
				.file
				.view(&app.doc)
				.is_some_and(|v| v.media_settled(&app.doc));
			if settled && !busy {
				return;
			}
			std::thread::sleep(Duration::from_millis(5));
		}
		panic!("SlidesView did not settle within timeout");
	}

	#[test]
	fn slides_view_renders_navigates_and_toggles_notes() {
		let bytes: Arc<[u8]> = Arc::from(synthetic_pptx());
		let mut app = mount_slides(bytes);
		{
			let file = app.file.view(&app.doc).expect("file");
			assert!(file.media_settled(&app.doc));
			assert_eq!(file.summary(&app.doc), "1 / 3");
		}
		let slides_h = app.slides().expect("slides view");
		{
			let slides = slides_h.get(&app.doc).unwrap();
			assert_eq!(slides.slide_count(), 3);
			assert_eq!(slides.current_slide(), 0);
			// Slide 1 has speaker notes so the drawer auto-opens.
			assert!(slides.notes_open());
			assert!(slides.nav_open());
		}

		// Next slide advances to slide 2 (no notes -> auto-hides).
		slides_h.with(&mut app.doc, |doc, slides| {
			slides.next_slide(doc);
			assert_eq!(slides.current_slide(), 1);
			assert!(!slides.notes_open());
		});
		assert_eq!(app.file.view(&app.doc).unwrap().summary(&app.doc), "2 / 3");

		// Jump to last slide (slide 3) and back via prev_slide.
		slides_h.with(&mut app.doc, |doc, slides| {
			slides.go_to_slide(doc, 2);
			assert_eq!(slides.current_slide(), 2);
			// Past end stays clamped.
			slides.next_slide(doc);
			assert_eq!(slides.current_slide(), 2);
			slides.prev_slide(doc);
			assert_eq!(slides.current_slide(), 1);
			slides.go_to_slide(doc, 0);
			assert_eq!(slides.current_slide(), 0);
			// Before start stays clamped.
			slides.prev_slide(doc);
			assert_eq!(slides.current_slide(), 0);
		});

		// Manual notes & navigator toggles.
		slides_h.with(&mut app.doc, |doc, slides| {
			slides.toggle_notes(doc);
			assert!(!slides.notes_open());
			slides.toggle_notes(doc);
			assert!(slides.notes_open());
			slides.toggle_nav(doc);
			assert!(!slides.nav_open());
		});
	}

	#[test]
	fn table_rows_keep_their_height_and_grow_with_their_text() {
		// Twelve 36 pt rows, then one stated 1 pt tall whose text runs the table
		// past the slide's end, all in a 72 pt frame.
		let long = "Total ".repeat(120);
		let mut rows = vec![(457_200, "Region"); 12];
		rows.push((12_700, &long));
		let deck = one_slide_pptx(&table_frame(&rows), "", "");
		// A window, and about the width a phone gives a slide.
		for width in [1000.0, 560.0] {
			let mut app = mount_slides_at(width, Arc::from(deck.clone()));
			let page = app.doc.query_all(".ed-slides-page").unwrap()[0];
			let scale = app.doc.rect(page).raw().h / 540.0;
			let cells = app.doc.query_all(".ed-slides-cell").unwrap();
			assert_eq!(cells.len(), 13);
			let mut bottom = f32::MIN;
			for (i, cell) in cells.into_iter().enumerate() {
				let row = app.doc.rect(cell).raw();
				let text = app.doc.children(cell)[0];
				let text = app.doc.rect(text).raw();
				let (row_pt, text_pt) = (row.h / scale, text.h / scale);
				assert!(
					row.y >= bottom - 0.5,
					"{width}: row {i} starts above the end of the one before"
				);
				assert!(text.y + text.h <= row.y + row.h + 0.5, "{width}: row {i} cuts its text");
				if i < 12 {
					// The drawn scale may trail the fitted page's by 4%.
					assert!((row_pt - 36.0).abs() < 2.0, "{width}: row {i} is {row_pt} pt");
					assert!((text_pt - 15.0).abs() < 1.5, "{width}: row {i} has a {text_pt} pt line");
				}
				bottom = row.y + row.h;
			}
		}
	}

	#[test]
	fn blank_lines_take_the_size_the_file_gives_them() {
		// 4 pt text in 16 pt rows, beside a blank cell, one merged into the cell
		// above, and one with a line break, whose two lines need 17.2 pt. At the
		// default size any of them would take its row past 23 pt.
		let cell = |attrs: &str, text: &str| {
			format!("<a:tc{attrs}><a:txBody><a:p>{text}</a:p></a:txBody></a:tc>")
		};
		let run = r#"<a:r><a:rPr sz="400"/><a:t>Region</a:t></a:r>"#;
		let blank = cell("", r#"<a:endParaRPr sz="400"/>"#);
		let merged = cell(r#" vMerge="1""#, "");
		let broken = cell("", &format!(r#"{run}<a:br><a:rPr sz="400"/></a:br>{run}"#));
		let rows: String = [&blank, &merged, &broken]
			.map(|other| format!(r#"<a:tr h="203200">{}{other}</a:tr>"#, cell("", run)))
			.concat();
		let tree = format!(
			r#"<p:graphicFrame><p:xfrm><a:off x="0" y="0"/><a:ext cx="6096000" cy="609600"/></p:xfrm><a:graphic><a:graphicData><a:tbl><a:tblGrid><a:gridCol w="3048000"/><a:gridCol w="3048000"/></a:tblGrid>{rows}</a:tbl></a:graphicData></a:graphic></p:graphicFrame>"#
		);
		let deck = one_slide_pptx(&tree, "", "");
		for width in [1000.0, 560.0] {
			let mut app = mount_slides_at(width, Arc::from(deck.clone()));
			let page = app.doc.query_all(".ed-slides-page").unwrap()[0];
			let scale = app.doc.rect(page).raw().h / 540.0;
			let cells = app.doc.query_all(".ed-slides-cell").unwrap();
			assert_eq!(cells.len(), 6);
			for row in 0..3 {
				let row_pt = app.doc.rect(cells[row * 2]).raw().h / scale;
				assert!((15.0..19.0).contains(&row_pt), "{width}: row {row} is {row_pt} pt");
			}
		}
	}

	#[test]
	fn text_without_a_color_reads_on_what_is_behind_it() {
		let shape = |y: u32, fill: &str| {
			format!(
				r#"<p:sp><p:spPr><a:xfrm><a:off x="0" y="{y}"/><a:ext cx="6096000" cy="914400"/></a:xfrm>{fill}</p:spPr><p:txBody><a:p><a:r><a:t>Text</a:t></a:r></a:p></p:txBody></p:sp>"#
			)
		};
		let light = r#"<a:solidFill><a:srgbClr val="F1F5F9"/></a:solidFill>"#;
		// The last text box has no fill, but lies on the light shape before it.
		let boxes = shape(0, "") + &shape(1_828_800, light) + &shape(1_828_800, "");
		let table = table_frame(&[(457_200, "a")]).replace(
			r#"<a:tcPr marT="12700"/>"#,
			r#"<a:tcPr><a:solidFill><a:srgbClr val="1B2A49"/></a:solidFill></a:tcPr>"#,
		);
		let tree = boxes + &table;
		let app = mount_slides(Arc::from(one_slide_pptx(&tree, &solid_bg("1B2A49"), "")));
		let runs = app.doc.query_all(".ed-slides-run").unwrap();
		let thumb = app.doc.query_all(".ed-slides-thumb-preview").unwrap()[0];
		for (node, ground) in [
			(runs[0], 0x1b_2a_49),
			(runs[1], 0xf1_f5_f9),
			(runs[2], 0xf1_f5_f9),
			(runs[3], 0x1b_2a_49),
			(thumb, 0x1b_2a_49),
		] {
			let ink = app
				.doc
				.node(node)
				.style()
				.computed
				.color(P::Color)
				.to_rgba8()
				.rgb();
			let ratio = ink.contrast(Rgb8::from_u32(ground));
			assert!(ratio >= 7.0, "{ink:?} on {ground:06x} has contrast {ratio}");
		}
	}

	#[test]
	fn slides_pinch_at_phone_width_enlarges_text_and_pans_then_navigation_refits() {
		let mut app = mount_slides(Arc::from(synthetic_pptx()));
		app.doc.set_viewport(390.0, 844.0, 3.0);
		let body = app.doc.body();
		app.doc.style(body).set(P::Height, 844.0);
		let slides = app.slides().unwrap();
		slides.with(&mut app.doc, |ui, view| view.toggle_notes(ui));
		settle(&mut app);
		let view = slides.get(&app.doc).unwrap();
		let (page, stage) = (view.page, view.stage_wrap);
		let text = app.doc.query_all(".ed-slides-run").unwrap()[0];
		let font_size = |doc: &Document| doc.node(text).style().computed.font_size();
		let fitted = app.doc.rect_now(page).raw();
		let stage_rect = app.doc.rect_now(stage).raw();
		let fitted_font = font_size(&app.doc);
		let center = fitted.center() + Vec2::new(8.0, 0.0);
		let touch = |app: &mut Harness, kind, id, x| {
			let y = center.y;
			let pointer = Pointer { kind: PointerType::Touch, id, ..Pointer::MOUSE };
			let button = PointerButton::Primary;
			let mods = Modifiers::default();
			let event = match kind {
				EventKind::PointerDown => {
					InputEvent::PointerDown { x, y, pointer, button, mods, clicks: 1 }
				},
				EventKind::PointerMove => InputEvent::PointerMove { x, y, pointer, mods },
				EventKind::PointerUp => InputEvent::PointerUp { x, y, pointer, button, mods },
				_ => unreachable!(),
			};
			app.doc.handle_input(event);
		};
		let pinch = |app: &mut Harness, from, to| {
			touch(app, EventKind::PointerDown, 1, center.x - from);
			touch(app, EventKind::PointerDown, 2, center.x + from);
			touch(app, EventKind::PointerMove, 1, center.x - to);
			touch(app, EventKind::PointerMove, 2, center.x + to);
			touch(app, EventKind::PointerUp, 2, center.x + to);
			touch(app, EventKind::PointerUp, 1, center.x - to);
			settle(app);
		};

		pinch(&mut app, 20.0, 60.0);
		let enlarged = app.doc.rect_now(page).raw();
		assert!((enlarged.w / fitted.w - 3.0).abs() < 0.02);
		assert!((font_size(&app.doc) / fitted_font - 3.0).abs() < 0.02);
		assert!(enlarged.x < fitted.x && enlarged.right() > fitted.right());

		touch(&mut app, EventKind::PointerDown, 1, center.x);
		touch(&mut app, EventKind::PointerMove, 1, center.x - 30.0);
		settle(&mut app);
		let panned = app.doc.rect_now(page).raw();
		assert!((panned.x - enlarged.x + 30.0).abs() < 1.0);
		assert_eq!(panned.w, enlarged.w);
		assert_eq!(app.doc.rect_now(stage).raw(), stage_rect);
		touch(&mut app, EventKind::PointerUp, 1, center.x - 30.0);

		pinch(&mut app, 60.0, 10.0);
		let refitted = app.doc.rect_now(page).raw();
		assert!((refitted.w - fitted.w).abs() < 1.0);
		assert!((refitted.x - fitted.x).abs() < 1.0);

		pinch(&mut app, 5.0, 70.0);
		assert!((app.doc.rect_now(page).raw().w / fitted.w - 8.0).abs() < 0.02);
		slides.with(&mut app.doc, |ui, view| view.next_slide(ui));
		settle(&mut app);
		let next = app.doc.rect_now(page).raw();
		assert_eq!(app.file.view(&app.doc).unwrap().summary(&app.doc), "2 / 3");
		assert!((next.w - fitted.w).abs() < 1.0);
		assert!((next.x - fitted.x).abs() < 1.0);
	}

	#[test]
	fn slides_view_handles_corrupt_bytes_gracefully() {
		let bytes: Arc<[u8]> = Arc::from(b"PK\x03\x04not-a-valid-pptx".as_slice());
		let app = mount_slides(bytes);
		let file = app.file.view(&app.doc).expect("file");
		assert!(file.media_settled(&app.doc));
		let slides = file.slides().expect("slides view").get(&app.doc).unwrap();
		assert_eq!(slides.slide_count(), 0);
		assert!(app.doc.has_class(slides.root(), "failed"));
	}
}
