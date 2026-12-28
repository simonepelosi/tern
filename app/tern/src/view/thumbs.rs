//! Retained tab frames shared by Peek and Mission Control.
//!
//! Cards contain only chrome and an image painter: a tab's whole image
//! ([`Thumbs::painter`]) or one block's place in it
//! ([`Thumbs::pane_painter`]). A tab's image is a still
//! of the stage whenever one can be had: as a tab leaves the stage, and for
//! the shown tab as the overlay opens, [`take`] keeps its panes painted one
//! more frame, out of sight (`.still`), and the next paint records each
//! pane's fragment as it showed; cards draw them at their places. The
//! panes stay laid out until a frame draws anyway ([`retire`]), so a
//! switch still settles in one drawn frame. A still lasts until the
//! stage's size, the settings, the appearance or the tab's layout change:
//! output arriving out of sight does not redraw it. A tab with pictures in
//! picture, a browser page or sheets on a Workplane, or without a fresh
//! still, goes to the darkroom.
//!
//! The darkroom draws a tab out of sight. At rest, one dirty tab
//! starts per 100 ms; a fair round prioritizes the selection, then visible
//! missing cards, visible dirty cards, and older offscreen frames. A single
//! darkroom scene owns mirrors/copies and native stills until their actual
//! virtualized windows are ready and the scene's fragment is recorded. What
//! lies on a Workplane ([`super::workplane::cards`]) is laid out there at
//! its own size and scaled as the plane's camera shows it.
//! Motion cancels this work. Closing tears it down and thaws pages, but
//! retains up to 48 successful images.
//!
//! Every image is a recorded fragment (a pane's kept as a still copy,
//! [`keep`]), never an offscreen render: cards reference it and the
//! renderer rasterizes it at the scale the card draws it.
//!
//! Capture tokens guard every completion and timer. The committed stamp is
//! taken with the content prepared for that capture, not in its callback;
//! output arriving in flight therefore remains dirty. No timer runs once
//! every eligible frame is clean. Cold opens use the same bounded queue.

use std::{
	fmt::Write as _,
	hash::{Hash, Hasher},
	rc::Rc,
	sync::Arc,
};

use stencil_math::{Size, Vec2};
use stencil_ui::{
	AttrValue, InlineStyle, NodeId, NodeKind, PaintCx, Painted, Retention,
	css::{Length, Property as P, Transform},
	gfx,
	snapshot::SnapshotError,
	ui,
};

use super::{Tern, peek, surface};
use crate::{layout::Rect, settings::Settings};

/// Maximum retained tab frames; an in-flight replacement is transient.
pub const MAX_FRAMES: usize = 48;
/// Minimum spacing between starts, independent of how many panes a tab has.
pub const THUMB_MS: f64 = 100.0;
/// Native page snapshot timeout; hosts without capture draw their page card.
pub const PAGE_STILL_MS: f64 = 300.0;

/// A retained frame and the source layout it represents.
struct Frame {
	tab:             u64,
	panes:           Vec<(u64, Rect)>,
	focus:           u64,
	/// Its panes that float over the others: pictures in picture, and
	/// what lies on a Workplane.
	pips:            Vec<u64>,
	/// Its panes that show scaled (what lies on a Workplane): each one's
	/// zoom and layout size (px).
	zoomed:          Vec<(u64, f32, Size)>,
	shape:           u64,
	/// Its native panes' content stamp ([`sync_native`]), current only while
	/// the overlay is open.
	native:          u64,
	native_revision: u64,
	/// Driven documents whose stills this image actually contains. Never
	/// use the old image in place of a different page's failed capture.
	preview:         Option<u64>,
	image:           Option<Image>,
	/// What the image shows ([`fresh`]).
	stamp:           u64,
	/// The darkroom geometry its image was captured at.
	geometry:        u64,
	taken:           f64,
	shown:           f64,
}

/// A tab's retained image, shared by its cards' painters.
#[derive(Clone)]
enum Image {
	/// The darkroom's recording of the whole tab.
	Scene(Rc<Capture>),
	/// Its panes as the stage last showed them ([`take`]).
	Still(Rc<Still>),
}

impl Image {
	/// Draws it scaled into `rect`, a card's content box.
	fn draw(&self, scene: &mut gfx::Scene, rect: gfx::Rect) {
		match self {
			Self::Scene(capture) => scene.fragment(rect, &capture.fragment),
			Self::Still(still) => still.draw(scene, rect),
		}
	}

	/// The stage's size it shows (px).
	fn size(&self) -> Size {
		match self {
			Self::Scene(capture) => capture.size,
			Self::Still(still) => still.size,
		}
	}

	/// Where pane `pane` shows in it (fractions of the stage), if it does.
	fn place(&self, pane: u64) -> Option<Rect> {
		match self {
			Self::Scene(capture) => capture.panes.iter().find(|p| p.0 == pane).map(|p| p.1),
			Self::Still(still) => still.panes.iter().find(|p| p.0 == pane).map(|&(_, r, _)| {
				Rect::from_origin_size(r.origin() / Vec2::from(still.size), r.size() / still.size)
			}),
		}
	}

	/// Draws its `place` (fractions of the stage) into `rect`, scaled to
	/// `rect`'s width and clipped to it.
	fn draw_place(&self, scene: &mut gfx::Scene, place: Rect, rect: gfx::Rect) {
		let Size { w, h } = self.size();
		if place.w <= 0.0 || w <= 0.0 {
			return;
		}
		let k = rect.w / (place.w * w);
		let whole = Rect::from_origin_size(
			rect.origin() - place.origin() * Vec2::new(w, h) * k,
			Size::new(w, h) * k,
		);
		scene.push_clip(rect, gfx::Radii::ZERO);
		self.draw(scene, whole);
		scene.pop_clip();
	}
}

/// The darkroom's recording of a tab.
struct Capture {
	/// The darkroom scene's fragment: the whole stage.
	fragment: Arc<gfx::Fragment>,
	/// The stage's size it was drawn at (px).
	size:     Size,
	/// Each pane's place in it (fractions of the stage).
	panes:    Vec<(u64, Rect)>,
}

/// A tab's panes recorded from the stage.
struct Still {
	/// The stage's size (px).
	size:  Size,
	/// Each pane, its box on the stage (px) and its recording ([`keep`]).
	panes: Vec<(u64, gfx::Rect, Arc<gfx::Fragment>)>,
}

impl Still {
	/// Draws each pane at its place on the stage scaled into `rect`,
	/// clipped to its box.
	fn draw(&self, scene: &mut gfx::Scene, rect: gfx::Rect) {
		let k = Vec2::new(rect.w / self.size.w, rect.h / self.size.h);
		for (_, place, fragment) in &self.panes {
			let at = rect.origin() + place.origin() * k;
			let Size { w, h } = fragment.size;
			scene
				.push_clip(Rect::from_origin_size(at, place.size() * Size::from(k)), gfx::Radii::ZERO);
			scene.fragment(
				Rect::from_origin_size(at + fragment.origin * k, Size::new(w, h) * Size::from(k)),
				fragment,
			);
			scene.pop_clip();
		}
	}
}

/// A pane's recording as it arrived.
type Recorded = Result<Arc<gfx::Fragment>, SnapshotError>;

/// A still the next paint records ([`take`], [`develop`]).
struct Take {
	tab:   u64,
	token: u64,
	/// The frame's stamp once developed ([`still_stamp`]).
	stamp: u64,
	/// The stage's size (px).
	size:  Size,
	/// Each pane's `.tn-pane`, id, box on the stage (px) and recording,
	/// once it came.
	panes: Vec<(NodeId, u64, gfx::Rect, Option<Recorded>)>,
}

/// The bounded cache; owned by Tern, not by an overlay card.
#[derive(Default)]
pub struct Thumbs {
	room:       NodeId,
	frames:     Vec<Frame>,
	job:        Option<Job>,
	epoch:      u64,
	geometry:   u64,
	settings:   Option<Settings>,
	appearance: Option<(bool, u32)>,
	/// Bumped as the settings or the appearance change: stills taken
	/// before look stale.
	look:       u64,
	/// Stills in flight, at most one per tab.
	takes:      Vec<Take>,
	/// `.tn-pane`s developed stills left laid out ([`retire`]).
	spent:      Vec<NodeId>,
	/// The last [`Take::token`].
	taking:     u64,
	wake:       Option<(u64, f64)>,
	last_start: Option<f64>,
	round:      Round,
	frozen:     Vec<Frozen>,
	completed:  u64,
}

/// A round admits each dirty tab at most once before returning to selection.
#[derive(Default)]
struct Round {
	served: Vec<u64>,
}

#[derive(Clone, Copy)]
struct Candidate {
	tab:     u64,
	visible: bool,
	missing: bool,
	taken:   f64,
}

impl Round {
	fn pick(&mut self, dirty: &[Candidate], selected: Option<u64>) -> Option<u64> {
		if dirty.is_empty() {
			return None;
		}
		if dirty.iter().all(|c| self.served.contains(&c.tab)) {
			self.served.clear();
		}
		let best = dirty
			.iter()
			.filter(|c| !self.served.contains(&c.tab))
			.min_by(|a, b| {
				let rank = |c: &Candidate| {
					(c.tab != selected.unwrap_or(u64::MAX), !c.visible, !(c.visible && c.missing))
				};
				rank(a)
					.cmp(&rank(b))
					.then_with(|| a.taken.total_cmp(&b.taken))
			});
		let tab = best?.tab;
		self.served.push(tab);
		Some(tab)
	}
}

struct Frozen {
	pane:    u64,
	asked:   f64,
	waiting: bool,
}

/// Where a native body's recording for the darkroom stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shot {
	/// Not asked for yet.
	Unasked,
	/// Recorded at the next paint.
	Pending,
	/// Drawn in its place in the scene.
	Ready,
	/// Recorded nothing.
	Failed,
}

struct Native {
	pane:    u64,
	body:    NodeId,
	shot:    Shot,
	waiting: bool,
	asked:   f64,
}

/// The sole live work scene. Recordings in flight answer by its token, so
/// they are ignored once it ends.
struct Job {
	tab:          u64,
	token:        u64,
	scene:        NodeId,
	mirrors:      Vec<(u64, NodeId)>,
	natives:      Vec<Native>,
	hidden:       Vec<(u64, NodeId, Option<Box<InlineStyle>>, bool)>,
	/// The scene's recording is under way.
	recording:    bool,
	stamp:        u64,
	geometry:     u64,
	native:       (u64, u64),
	native_stale: bool,
	/// The driven documents at the start of this job.
	preview:      Option<u64>,
	/// The stage's size the scene is drawn at (px).
	size:         Size,
	/// Each pane's place in the scene (fractions of the stage).
	panes:        Vec<(u64, Rect)>,
}

impl Thumbs {
	/// Draws tab `tab`'s last successful image into a card's content box,
	/// even while its replacement is pending.
	pub fn painter(&self, tab: u64) -> Option<Thumb> {
		let image = self.frames.iter().find(|f| f.tab == tab)?.image.clone()?;
		Some(Thumb { image, place: None })
	}

	/// Draws pane `pane`'s place in tab `tab`'s last successful image into
	/// a block's content box, scaled to its width; `None` while no image
	/// shows that pane (a zoomed tab's others, a pane split off since).
	pub fn pane_painter(&self, tab: u64, pane: u64) -> Option<Thumb> {
		let image = self.frames.iter().find(|f| f.tab == tab)?.image.clone()?;
		let place = image.place(pane)?;
		Some(Thumb { image, place: Some(place) })
	}
}

/// A tab's image (or one pane's place in it) drawn into a node's content box.
#[derive(Clone)]
pub struct Thumb {
	image: Image,
	place: Option<Rect>,
}

impl Painted for Thumb {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		match self.place {
			Some(place) => self.image.draw_place(cx.scene, place, cx.content.raw()),
			None => self.image.draw(cx.scene, cx.content.raw()),
		}
	}
}

/// Whether tab `tab`'s image is current: a darkroom image of the current
/// geometry (dirty content does not block readiness) or a fresh still.
pub fn ready(app: &Tern, tab: u64) -> bool {
	app.thumbs.frames.iter().any(|f| {
		f.tab == tab
			&& match &f.image {
				Some(Image::Scene(_)) => f.geometry == app.thumbs.geometry,
				Some(Image::Still(_)) => fresh(app, f),
				None => false,
			}
	})
}

/// Registers the undisplayed work host mounted by peek.
pub const fn mount(app: &mut Tern, room: NodeId) {
	app.thumbs.room = room;
}

/// A still copy of `fragment` under an id of its own: a preview draws it
/// from a canvas of its own, rasterized at the scale it shows, which the
/// live pane's later recordings never replace.
pub fn keep(fragment: &gfx::Fragment) -> Arc<gfx::Fragment> {
	Arc::new(gfx::Fragment {
		id:      gfx::FragmentId::next(),
		version: 1,
		size:    fragment.size,
		origin:  fragment.origin,
		scene:   fragment.scene.clone(),
	})
}

/// Draws a native body's recording at its recorded layout size inside the
/// scene.
struct NativeThumb(Arc<gfx::Fragment>);

impl Painted for NativeThumb {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let Size { w, h } = self.0.size;
		let o = self.0.origin;
		cx.scene
			.fragment(gfx::Rect::new(cx.origin[0] + o.x, cx.origin[1] + o.y, w, h), &self.0);
	}

	/// The recording keeps its own size, which may exceed the box.
	fn ink(
		&self,
		_border_box: stencil_ui::PxRect<stencil_ui::LocalPx>,
	) -> Option<stencil_ui::PxRect<stencil_ui::LocalPx>> {
		None
	}
}

/// Hashes native DOM content on structural renders while the overlay is open
/// ([`sync_native`]), not every output batch.
/// CSS clock values and dirty bits are deliberately excluded: animation is
/// not a content signal and must not turn a static native card into a loop.
fn native_stamp(app: &Tern, node: NodeId, hash: &mut stencil_hash::ContentHasher) {
	struct Sink<'a>(&'a mut stencil_hash::ContentHasher);
	impl std::fmt::Write for Sink<'_> {
		fn write_str(&mut self, s: &str) -> std::fmt::Result {
			self.0.write(s.as_bytes());
			Ok(())
		}
	}
	let n = app.ui.node(node);
	match &n.kind {
		NodeKind::Element(tag) => tag.hash(hash),
		NodeKind::Text(text) => text.hash(hash),
	}
	n.classes.hash(hash);
	n.attrs.len().hash(hash);
	for (name, value) in &n.attrs {
		name.hash(hash);
		std::mem::discriminant(value).hash(hash);
		match value {
			AttrValue::Str(s) => s.hash(hash),
			AttrValue::Bool(b) => b.hash(hash),
			AttrValue::Num(v) => v.to_bits().hash(hash),
		}
	}
	// `InlineStyle` has no `Hash`: its debug text stands in.
	if let Some(inline) = &n.inline {
		let _ = write!(Sink(hash), "{inline:?}");
	}
	for v in n.scroll.to_array() {
		v.to_bits().hash(hash);
	}
	n.children.len().hash(hash);
	for &child in &n.children {
		native_stamp(app, child, hash);
	}
}

/// Structural invalidation and pruning, including while the overlay is closed;
/// native content is stamped only while it is open ([`sync_native`]).
pub fn sync(app: &mut Tern) {
	let appearance = (app.session.surface_env().dark, app.ui.scale.to_bits());
	if app.thumbs.settings.as_ref() != Some(&app.session.settings)
		|| app.thumbs.appearance != Some(appearance)
	{
		app.thumbs.settings = Some(app.session.settings.clone());
		app.thumbs.appearance = Some(appearance);
		app.thumbs.look = app.thumbs.look.wrapping_add(1);
		geometry_changed(app);
	}
	if app
		.thumbs
		.job
		.as_ref()
		.is_some_and(|job| !app.session.tabs.iter().any(|t| t.id == job.tab))
	{
		cancel(app);
	}
	app.thumbs
		.frames
		.retain(|f| app.session.tabs.iter().any(|t| t.id == f.tab));
	let size = peek::stage_size(app);
	let mut cancel_job = false;
	for tab in &app.session.tabs {
		let mut panes = if tab.zoomed {
			vec![(tab.focused_leaf(), crate::layout::FULL)]
		} else {
			tab.root.layout(crate::layout::FULL).0
		};
		panes.extend(super::pip::thumbs(tab, size));
		let cards = super::workplane::cards(&app.stage, &app.session, tab, size);
		panes.extend(cards.iter().map(|c| (c.pane, c.rect)));
		let pips: Vec<_> = tab
			.pips
			.iter()
			.map(|p| p.pane)
			.chain(cards.iter().map(|c| c.pane))
			.collect();
		let zoomed: Vec<_> = cards.iter().map(|c| (c.pane, c.zoom, c.size)).collect();
		let mut hash = stencil_hash::hasher();
		tab.focus.hash(&mut hash);
		pips.hash(&mut hash);
		for &(id, r) in &panes {
			id.hash(&mut hash);
			for v in [r.x, r.y, r.w, r.h] {
				v.to_bits().hash(&mut hash);
			}
		}
		for &(_, zoom, size) in &zoomed {
			[zoom, size.w, size.h].map(f32::to_bits).hash(&mut hash);
		}
		let shape = hash.finish();
		if let Some(f) = app.thumbs.frames.iter_mut().find(|f| f.tab == tab.id) {
			if f.shape != shape {
				cancel_job |= app.thumbs.job.as_ref().is_some_and(|j| j.tab == tab.id);
				f.panes = panes;
				f.pips = pips;
				f.zoomed = zoomed;
				f.focus = tab.focus;
				f.shape = shape;
			}
		} else {
			app.thumbs.frames.push(Frame {
				tab: tab.id,
				panes,
				focus: tab.focus,
				pips,
				zoomed,
				shape,
				native: 0,
				native_revision: 0,
				preview: None,
				image: None,
				stamp: 0,
				geometry: 0,
				taken: f64::NEG_INFINITY,
				shown: f64::NEG_INFINITY,
			});
		}
	}
	if peek::is_open(app) {
		sync_native(app);
	}
	if cancel_job {
		cancel(app);
	}
}

/// Stamps each frame's native panes ([`native_stamp`]) as they show now.
/// Only an open overlay compares the stamps ([`fresh`], [`start`]), so a
/// closed one skips the walk and [`open`] takes it afresh.
fn sync_native(app: &mut Tern) {
	for at in 0..app.thumbs.frames.len() {
		let mut hash = stencil_hash::hasher();
		for &(id, _) in &app.thumbs.frames[at].panes {
			if let Some((_, body)) = app.stage.native_body(id) {
				native_stamp(app, body, &mut hash);
			}
		}
		app.thumbs.frames[at].native = hash.finish();
	}
}

/// Whether `f`'s image shows the tab as it is now: a darkroom image follows
/// its content, a still only the stage's size, the look and the layout.
fn fresh(app: &Tern, f: &Frame) -> bool {
	match &f.image {
		Some(Image::Scene(_)) => f.stamp == stamp(app, f),
		Some(Image::Still(_)) => {
			f.stamp == still_stamp(app.thumbs.look, peek::stage_size(app), f.shape)
		},
		None => false,
	}
}

/// What a still of a `size` px stage taken with look `look` showing layout
/// `shape` is stamped with.
fn still_stamp(look: u64, size: Size, shape: u64) -> u64 {
	let mut hash = stencil_hash::hasher();
	look.hash(&mut hash);
	[size.w, size.h].map(f32::to_bits).hash(&mut hash);
	shape.hash(&mut hash);
	hash.finish()
}

/// Current source content, without constructing cards or walking transcripts.
fn stamp(app: &Tern, f: &Frame) -> u64 {
	stamp_native(app, f, (f.native, f.native_revision))
}

fn stamp_native(app: &Tern, f: &Frame, native: (u64, u64)) -> u64 {
	let mut hash = stencil_hash::hasher();
	app.thumbs.geometry.hash(&mut hash);
	f.shape.hash(&mut hash);
	native.hash(&mut hash);
	for &(id, _) in &f.panes {
		id.hash(&mut hash);
		let Some(pane) = app.session.pane(id) else {
			continue;
		};
		let Some(term) = pane.term.as_ref().or(pane.ended.as_ref()) else {
			continue;
		};
		let screen = term.screen();
		screen.version().hash(&mut hash);
		screen.graphics_generation().hash(&mut hash);
		screen.display_offset().hash(&mut hash);
		for s in screen.surfaces().iter() {
			s.key().hash(&mut hash);
			s.seq().hash(&mut hash);
			s.sheets_version().hash(&mut hash);
			if let Some(grid) = app.stage.grid(&app.ui, id) {
				if let Some((top, bottom)) = grid.block_view(s.key()) {
					top.to_bits().hash(&mut hash);
					bottom.to_bits().hash(&mut hash);
				}
				for &main in app.ui.children(grid.cover()) {
					for v in app.ui.node(main).scroll.to_array() {
						v.to_bits().hash(&mut hash);
					}
				}
			}
		}
	}
	hash.finish()
}

/// Invalidates geometry/font/theme without blanking already drawn cards.
pub fn geometry_changed(app: &mut Tern) {
	cancel(app);
	app.thumbs.geometry = app.thumbs.geometry.wrapping_add(1);
	app.thumbs.round.served.clear();
}

/// A driven page can change entirely without a change to the browser's
/// chrome. Ask once per opening, through the same bounded queue. Keep the
/// existing thumbnail while a refresh of those same documents is pending
/// or failed; a successful still dirties it through `page_still`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Preview {
	Ask,
	Waiting,
	Ready,
}

fn preview(app: &Tern, frame: &Frame) -> Option<(u64, Preview)> {
	use stencil_webview::WebDocument as _;

	if !cfg!(target_os = "macos") {
		return None;
	}
	let mut hash = stencil_hash::hasher();
	let mut state = None;
	for &(id, _) in &frame.panes {
		let Some(view) = app
			.stage
			.registered::<stencil_kit::browser::Browser>(id)
			.and_then(|web| web.view(&app.ui))
		else {
			continue;
		};
		let node = view.page();
		let slot = app.ui.web_slot(node)?;
		node.hash(&mut hash);
		slot.url.hash(&mut hash);
		if !slot.in_scene || slot.offstage.is_none() || slot.url.is_empty() {
			continue;
		}
		if let Some(page) = app.thumbs.frozen.iter().find(|p| p.pane == id) {
			if state != Some(Preview::Ask) && (page.waiting || slot.still.is_none()) {
				state = Some(Preview::Waiting);
			} else {
				state.get_or_insert(Preview::Ready);
			}
		} else if !view.frozen() {
			state = Some(Preview::Ask);
		}
	}
	let state = state?;
	// A changed layout or terminal beside the browser also needs its
	// own recording. Only the browser still itself may be substituted.
	stamp_native(app, frame, (0, 0)).hash(&mut hash);
	Some((hash.finish(), state))
}

/// A matching image covers a pending page, but not new content beside it.
fn needs_capture(app: &Tern, f: &Frame) -> bool {
	match preview(app, f) {
		Some((_, Preview::Ask)) => true,
		Some((key, Preview::Waiting)) if f.image.is_some() && f.preview == Some(key) => false,
		_ => !fresh(app, f),
	}
}

/// Selects the bounded working set. More than 48 tabs cannot thrash the GPU
/// cache: offscreen evicted frames wait until their cards become visible.
fn dirty(app: &mut Tern) -> (Option<u64>, Vec<Candidate>) {
	let (selected, mut cards) = peek::candidates(app);
	cards.sort_by_key(|&(id, visible)| (!visible, Some(id) != selected));
	cards.truncate(MAX_FRAMES);
	let mut dirty = Vec::new();
	for (id, visible) in cards {
		let Some(at) = app.thumbs.frames.iter().position(|f| f.tab == id) else {
			continue;
		};
		if visible {
			app.thumbs.frames[at].shown = app.ui.now;
		}
		// Its still develops at the next paint.
		if app.thumbs.takes.iter().any(|t| t.tab == id) {
			continue;
		}
		let f = &app.thumbs.frames[at];
		// Its last picture stands until its panes' screens load again
		// ([`super::stage::keep_whole`]).
		let loading = f.panes.iter().any(|&(id, _)| {
			app.session
				.pane(id)
				.is_some_and(crate::session::Pane::outlined)
		});
		if !loading && needs_capture(app, f) {
			dirty.push(Candidate { tab: id, visible, missing: f.image.is_none(), taken: f.taken });
		}
	}
	(selected, dirty)
}

/// Coalesces output into one due timer. A clean cache installs no timer.
pub fn schedule(app: &mut Tern) {
	if !peek::resting(app) || app.thumbs.job.is_some() || app.thumbs.wake.is_some() {
		return;
	}
	super::stage::keep_whole(app);
	let (_, candidates) = dirty(app);
	if candidates.is_empty() {
		return;
	}
	let due = app
		.thumbs
		.last_start
		.map_or(app.ui.now, |last| (last + THUMB_MS).max(app.ui.now));
	let token = app.thumbs.epoch;
	let room = app.thumbs.room;
	app.thumbs.wake = Some((token, due));
	app.ui
		.after_for(room, (due - app.ui.now).max(0.0), move |doc| {
			super::defer(doc, move |app| {
				if app.thumbs.wake != Some((token, due)) {
					return;
				}
				app.thumbs.wake = None;
				if !peek::resting(app) || app.thumbs.job.is_some() {
					return;
				}
				let (selected, dirty) = dirty(app);
				if let Some(tab) = app.thumbs.round.pick(&dirty, selected) {
					start(app, tab);
				}
			});
		});
}

/// Lays out an out-of-sight primary at its true pane box (`place`), never
/// at zero-size display:none geometry. Its existing anchor/ruler stays
/// intact.
fn show_hidden(app: &mut Tern, job: &mut Job, pane: u64, place: InlineStyle) {
	let Some(root) = app.stage.pane_root(pane) else {
		return;
	};
	if !app.ui.has_class(root, "off") {
		return;
	}
	let inline = app.ui.node(root).inline.clone();
	let paused = app.ui.has_class(root, "sf-paused");
	app.ui.set_style(root, place);
	app.ui.add_class(root, "shot");
	app.ui.add_class(root, "sf-paused");
	job.hidden.push((pane, root, inline, paused));
}

/// The box of a pane at `r` (fractions of the stage). One shown scaled
/// (`zoomed`: its zoom and layout size, px) is laid out at that size from
/// `r`'s corner and scaled about it (`.tp-card`), so its grid fits as it
/// does on the stage.
fn place_style(r: Rect, zoomed: Option<(f32, Size)>) -> InlineStyle {
	let at = InlineStyle::new()
		.with(P::Left, Length::Percent(r.x * 100.0))
		.with(P::Top, Length::Percent(r.y * 100.0));
	match zoomed {
		Some((zoom, size)) => at
			.with(P::Width, size.w)
			.with(P::Height, size.h)
			.with(P::Transform, Transform::scale(zoom)),
		None => at
			.with(P::Width, Length::Percent(r.w * 100.0))
			.with(P::Height, Length::Percent(r.h * 100.0)),
	}
}

fn start(app: &mut Tern, tab: u64) {
	let Some(f) = app.thumbs.frames.iter().find(|f| f.tab == tab) else {
		return;
	};
	let pages = preview(app, f);
	if let Some((key, Preview::Ask)) = pages
		&& f.image.is_some()
		&& f.preview == Some(key)
	{
		// No darkroom job or 300 ms head-of-line wait while a useful
		// preview is already on screen. Other tabs can develop meanwhile.
		app.thumbs.last_start = Some(app.ui.now);
		for (id, _) in f.panes.clone() {
			freeze_page(app, id);
		}
		schedule(app);
		return;
	}
	let (panes, pips, focus, native) =
		(f.panes.clone(), f.pips.clone(), f.focus, (f.native, f.native_revision));
	let zoomed = f.zoomed.clone();
	let size = peek::stage_size(app);
	if size.w <= 0.0 || size.h <= 0.0 {
		return;
	}
	app.thumbs.last_start = Some(app.ui.now);
	app.thumbs.epoch = app.thumbs.epoch.wrapping_add(1);
	let token = app.thumbs.epoch;
	let room = app.thumbs.room;
	let ui = &mut app.ui;
	let scene = ui!(retain ui, room => <div class="tp-scene shoot sf-paused"/>);
	ui.set_style(
		scene,
		InlineStyle::new()
			.with(P::Width, size.w)
			.with(P::Height, size.h),
	);
	let mut job = Job {
		tab,
		token,
		scene,
		mirrors: Vec::new(),
		natives: Vec::new(),
		hidden: Vec::new(),
		recording: false,
		stamp: 0,
		geometry: app.thumbs.geometry,
		native,
		native_stale: false,
		preview: pages.map(|(key, _)| key),
		size,
		panes: Vec::new(),
	};
	let cell = app
		.session
		.focus_id()
		.and_then(|id| app.stage.grid(&app.ui, id))
		.and_then(|grid| grid.cell());
	let multi = panes.iter().filter(|(id, _)| !pips.contains(id)).count() > 1;
	// A plane's cards reach past the stage's edges, which cut them.
	app.ui.toggle_class(scene, "clip", !zoomed.is_empty());
	for &(id, r) in &panes {
		let card = zoomed
			.iter()
			.find(|z| z.0 == id)
			.map(|&(_, zoom, size)| (zoom, size));
		show_hidden(app, &mut job, id, place_style(r, card));
		let ui = &mut app.ui;
		let mut body = NodeId::default();
		let pane_root =
			ui!(retain ui, scene => <div class="tp-pane"><div ref={&mut body} class="tp-body"/></div>);
		ui.set_style(pane_root, place_style(r, card));
		ui.toggle_class(pane_root, "tp-card", card.is_some());
		let pip = pips.contains(&id);
		ui.toggle_class(pane_root, "tp-pip", pip);
		ui.toggle_class(pane_root, "multi", multi && !pip);
		ui.toggle_class(pane_root, "on", multi && !pip && focus == id);
		if let Some(handle) = app.stage.grid_handle(id) {
			let mirror = handle
				.with_grid(&mut app.ui, |grid, ui| {
					if let Some(cell) = cell {
						grid.adopt_cell(ui, cell);
					}
					grid.mirror(ui, body)
				})
				.expect("mounted grid handle");
			job.mirrors.push((id, mirror));
			surface::mirror(app, id, mirror);
		} else if app.stage.native_body(id).is_some() {
			let waiting = freeze_page(app, id);
			job.natives.push(Native {
				pane: id,
				body,
				shot: Shot::Unasked,
				waiting,
				asked: app
					.thumbs
					.frozen
					.iter()
					.find(|p| p.pane == id)
					.map_or(app.ui.now, |p| p.asked),
			});
		}
	}
	job.panes = panes;
	app.thumbs.job = Some(job);
	// A native-only tab must still reach the paid post-layout fit pass.
	let now = app.ui.now;
	app.ui.wake_at(now);
}

/// Opening: takes the shown tab's still from the frame the overlay covers.
///
/// Freezes only the live tab's pages, so a native page cannot sit above the
/// moving overlay. Hidden pages are requested with their one-tab job.
///
/// First stamps native content ([`sync_native`]): the overlay is not open yet
/// as far as [`sync`] can tell.
pub fn open(app: &mut Tern) {
	sync_native(app);
	if let Some((tab, panes)) = app.stage.laid().map(|(tab, panes)| (tab, panes.to_vec())) {
		take(app, tab, &panes);
	}
	let visible = app.session.tab().map_or_default(|t| t.visible());
	for id in visible {
		freeze_page(app, id);
	}
}

/// Takes tab `tab`'s still from the stage as it shows now.
///
/// `panes` are each pane and its place (fractions of the stage). They paint
/// once more, out of sight, and the next paint records each ([`develop`]).
/// The stage calls it as the tab leaves; [`open`] for the tab the overlay
/// covers. A tab with pictures in picture, a browser page or sheets on a
/// Workplane is left to the darkroom, which draws those, and so is one with
/// a screen still loading ([`crate::session::Pane::outlined`]), whose last
/// picture stands; a newer take of the tab replaces one in flight.
pub fn take(app: &mut Tern, tab: u64, panes: &[(u64, Rect)]) {
	let Some(shape) = app
		.thumbs
		.frames
		.iter()
		.find(|f| f.tab == tab)
		.map(|f| f.shape)
	else {
		return;
	};
	let plain = app
		.session
		.tabs
		.iter()
		.any(|t| t.id == tab && t.pips.is_empty() && t.sheets.is_empty());
	if !plain
		|| panes.is_empty()
		|| panes.iter().any(|&(id, _)| {
			app.stage
				.registered::<stencil_kit::browser::Browser>(id)
				.is_some()
				|| app
					.session
					.pane(id)
					.is_some_and(crate::session::Pane::outlined)
		}) {
		return;
	}
	let Some(roots) = panes
		.iter()
		.map(|&(id, r)| app.stage.pane_root(id).map(|root| (root, r)))
		.collect::<Option<Vec<_>>>()
	else {
		return;
	};
	let size = app.ui.box_size(app.stage.root());
	if size.w <= 0.0 || size.h <= 0.0 {
		return;
	}
	// A newer take replaces one in flight: its recordings find no take.
	if let Some(at) = app.thumbs.takes.iter().position(|t| t.tab == tab) {
		let old = app.thumbs.takes.swap_remove(at);
		for (root, ..) in old.panes {
			if app.ui.contains(root) {
				app.ui.remove_class(root, "still");
				super::stage::retime_still(&mut app.ui, root);
			}
		}
	}
	app.thumbs.taking = app.thumbs.taking.wrapping_add(1);
	let token = app.thumbs.taking;
	let mut recordings = Vec::with_capacity(roots.len());
	for (at, ((root, r), &(id, _))) in roots.into_iter().zip(panes).enumerate() {
		app.ui.add_class(root, "still");
		super::stage::retime_still(&mut app.ui, root);
		app.ui.record_fragment_then(root, move |doc, recorded| {
			super::defer(doc, move |app| arrived(app, tab, token, at, recorded));
		});
		let place = Rect::from_origin_size(r.origin() * Vec2::from(size), r.size() * size);
		recordings.push((root, id, place, None));
	}
	let stamp = still_stamp(app.thumbs.look, size, shape);
	app.thumbs
		.takes
		.push(Take { tab, token, stamp, size, panes: recordings });
}

/// Keeps pane number `at`'s recording for take `token` of tab `tab`, and
/// develops the take once every pane's came.
fn arrived(app: &mut Tern, tab: u64, token: u64, at: usize, recorded: Recorded) {
	let Some(take) = app.thumbs.takes.iter_mut().find(|t| t.token == token) else {
		return;
	};
	take.panes[at].3 = Some(recorded);
	if take.panes.iter().all(|p| p.3.is_some()) {
		develop(app, tab, token);
	}
}

/// Installs take `token` of tab `tab` once its paint recorded every pane;
/// any recording failing leaves the tab's image as it was.
fn develop(app: &mut Tern, tab: u64, token: u64) {
	let Some(at) = app.thumbs.takes.iter().position(|t| t.token == token) else {
		return;
	};
	let take = app.thumbs.takes.swap_remove(at);
	app.thumbs
		.spent
		.extend(take.panes.iter().map(|&(root, ..)| root));
	let recorded = take
		.panes
		.into_iter()
		.map(|(_, id, place, recorded)| Some((id, place, recorded?.ok()?)))
		.collect::<Option<Vec<_>>>();
	let Some(recorded) = recorded else {
		tracing::debug!(tab, "stage still failed");
		schedule(app);
		return;
	};
	if let Some(f) = app.thumbs.frames.iter_mut().find(|f| f.tab == tab) {
		let panes = recorded
			.into_iter()
			.map(|(id, place, fragment)| (id, place, keep(&fragment)))
			.collect();
		f.image = Some(Image::Still(Rc::new(Still { size: take.size, panes })));
		f.stamp = take.stamp;
		f.taken = app.ui.now;
		// The darkroom must not replace it with an older drawing.
		if app.thumbs.job.as_ref().is_some_and(|job| job.tab == tab) {
			cancel(app);
		}
		peek::paint_tab(app, tab);
		evict(app);
	}
	schedule(app);
}

/// Hides the panes developed stills left laid out, once a frame draws anyway.
///
/// Out of sight they cost nothing while nothing draws; hiding them as the
/// still develops would draw a frame of its own for no visible change. A
/// pane a newer take paints again keeps its `.still`.
pub fn retire(app: &mut Tern) {
	if app.thumbs.spent.is_empty() || !app.ui.needs_paint() {
		return;
	}
	for root in std::mem::take(&mut app.thumbs.spent) {
		let taking = app
			.thumbs
			.takes
			.iter()
			.any(|t| t.panes.iter().any(|&(r, ..)| r == root));
		if !taking && app.ui.contains(root) {
			app.ui.remove_class(root, "still");
			super::stage::retime_still(&mut app.ui, root);
		}
	}
}

fn freeze_page(app: &mut Tern, id: u64) -> bool {
	use stencil_webview::WebDocument as _;
	if cfg!(wasm) {
		return false;
	}
	if let Some(page) = app.thumbs.frozen.iter().find(|p| p.pane == id) {
		return page.waiting;
	}
	let Tern { ui, stage, thumbs, .. } = app;
	let Some(&web) = stage.registered::<stencil_kit::browser::Browser>(id) else {
		return false;
	};
	let frozen = web.with(ui, |ui, view| {
		let page = view.page();
		let Some(slot) = ui
			.web_slot(page)
			.filter(|s| !s.url.is_empty() && !view.frozen())
		else {
			return false;
		};
		// One that came too late for the last opening may be of a page left
		// since: if this capture fails it must not pass for its result.
		if slot.in_scene {
			ui.release_web_still(page);
		}
		view.prepare(ui);
		view.freeze(ui);
		true
	});
	if frozen != Some(true) {
		return false;
	}
	thumbs
		.frozen
		.push(Frozen { pane: id, asked: ui.now, waiting: true });
	true
}

/// Even a reload at the same address invalidates a retained preview. If
/// the overview shows the page, replace the old document's still or its
/// request.
#[cfg(target_os = "macos")]
pub(super) fn page_committed(app: &mut Tern, id: u64, node: NodeId) {
	use stencil_webview::WebDocument as _;

	for f in &mut app.thumbs.frames {
		if f.panes.iter().any(|&(pane, _)| pane == id) {
			f.preview = None;
			f.native_revision = f.native_revision.wrapping_add(1);
		}
	}
	if let Some(job) = &mut app.thumbs.job
		&& job.natives.iter().any(|n| n.pane == id)
	{
		job.native_stale = true;
	}
	if let Some(page) = app.thumbs.frozen.iter_mut().find(|p| p.pane == id) {
		page.waiting = true;
		page.asked = app.ui.now;
		// A page in a native view has nothing else to show while it is out
		// of sight: its still stays until the next one replaces it.
		if app.ui.web_slot(node).is_some_and(|s| s.in_scene) {
			app.ui.release_web_still(node);
		}
		app.ui.web_snapshot(node);
	}
}

/// Browser still callback. Only the current job can consume the answer;
/// a late still also invalidates the retained native frame for the next job.
pub fn page_still(app: &mut Tern, id: u64) {
	let Some(page) = app.thumbs.frozen.iter_mut().find(|p| p.pane == id) else {
		return;
	};
	page.waiting = false;
	// A driven page still waiting (or one whose capture failed) must not
	// keep the whole tab's old image over the new still of another page,
	// driven or not.
	#[cfg(target_os = "macos")]
	let refreshed = {
		use stencil_webview::WebDocument as _;

		super::browser::web(app, id)
			.and_then(|web| web.page(&app.ui))
			.and_then(|node| app.ui.web_slot(node))
			.is_some_and(|slot| slot.still.is_some())
	};
	for f in &mut app.thumbs.frames {
		if f.panes.iter().any(|(pane, _)| *pane == id) {
			#[cfg(target_os = "macos")]
			if refreshed {
				f.preview = None;
			}
			f.native_revision = f.native_revision.wrapping_add(1);
		}
	}
	if let Some(job) = &mut app.thumbs.job {
		for native in &mut job.natives {
			if native.pane == id {
				native.waiting = false;
				job.native_stale |= native.shot != Shot::Unasked;
			}
		}
		if !job.native_stale
			&& let Some(f) = app.thumbs.frames.iter().find(|f| f.tab == job.tab)
		{
			// The page landed before its body was captured: that still is
			// part of this job, not another reason to recapture the tab.
			job.native.1 = f.native_revision;
		}
	}
	if peek::resting(app) {
		let now = app.ui.now;
		app.ui.wake_at(now);
	}
}

/// Advances one thumbnail job after layout and primary fit.
///
/// This runs every frame while the overview is open (`peek::fit`): a capture
/// reads the frame's layout. First it rebuilds the stills for a new device
/// scale, which the host sets without telling the views.
pub fn fit(app: &mut Tern) {
	if app
		.thumbs
		.appearance
		.is_some_and(|a| a.1 != app.ui.scale.to_bits())
	{
		sync(app);
	}
	if !peek::resting(app) {
		cancel(app);
		return;
	}
	let Some(mut job) = app.thumbs.job.take() else {
		schedule(app);
		return;
	};
	if job.recording {
		app.thumbs.job = Some(job);
		return;
	}
	let Some(frame) = app.thumbs.frames.iter().find(|f| f.tab == job.tab) else {
		cleanup(app, job);
		return;
	};
	let focus = frame.focus;
	let cx = surface::Cx::of(app, false);
	let visible = app.session.tab().map_or_default(|t| t.visible());
	let mut ready = true;
	for &(id, _) in &job.mirrors {
		let Tern { ui, stage, session, .. } = app;
		let (Some(handle), Some(views), Some(pane)) =
			(stage.grid_handle(id), stage.surfaces_only_mut(id), session.pane_mut(id))
		else {
			continue;
		};
		let caption = pane.label();
		// Copies show no Run.
		let me = surface::PaneCx {
			id,
			dir: pane.dir.path.clone(),
			focused: focus == id,
			caption: surface::caption(pane, &caption),
			place: None,
			run_code: false,
			attach: false,
			profile: "",
			pull: None,
			git: None,
			checkout: false,
		};
		let Some(term) = pane.term.as_mut().or(pane.ended.as_mut()) else {
			continue;
		};
		handle.with_grid(ui, |grid, ui| {
			if !visible.contains(&id) {
				ready &= surface::refresh_hidden(ui, grid, views, term, &me, &cx);
			}
			ready &= surface::sync_copies(ui, grid, views, term, &me, &cx);
		});
	}
	let copies_ready = ready;
	for native in &mut job.natives {
		if native.waiting && app.ui.now - native.asked >= PAGE_STILL_MS {
			native.waiting = false;
		}
		if native.waiting {
			ready = false;
			continue;
		}
		if native.shot == Shot::Unasked {
			let Some((_, body)) = app.stage.native_body(native.pane) else {
				continue;
			};
			let (token, id, node) = (job.token, native.pane, native.body);
			app.ui.record_fragment_then(body, move |doc, recorded| {
				super::defer(doc, move |app| {
					native_recorded(app, token, id, body, node, recorded);
				});
			});
			native.shot = Shot::Pending;
		}
		ready &= native.shot == Shot::Ready;
	}
	if job.natives.iter().any(|n| n.shot == Shot::Failed) {
		cleanup(app, job);
		schedule(app);
		return;
	}
	if ready {
		if let Some(f) = app.thumbs.frames.iter().find(|f| f.tab == job.tab) {
			job.stamp = stamp_native(app, f, job.native);
		}
		let token = job.token;
		job.recording = true;
		app.ui
			.record_fragment_then(job.scene, move |doc, recorded| {
				super::defer(doc, move |app| complete(app, token, recorded));
			});
	} else if !copies_ready && app.session.files.headless {
		// Virtual windows prefetch after their first paint. Untimed headless
		// sessions paint only requested recordings, so merely waking another
		// fit would wait forever. This discarded recording advances that
		// paint barrier without publishing placeholders.
		let token = job.token;
		job.recording = true;
		app.ui.record_fragment_then(job.scene, move |doc, _| {
			super::defer(doc, move |app| {
				let Some(job) = app.thumbs.job.as_mut().filter(|job| job.token == token) else {
					return;
				};
				job.recording = false;
				let now = app.ui.now;
				app.ui.wake_at(now);
			});
		});
	}
	app.thumbs.job = Some(job);
	if !ready {
		let now = app.ui.now;
		app.ui.wake_at(now);
	}
}

/// Installs native body `body`'s recording for job `token`'s pane `pane`
/// in its place `node` in the darkroom scene. The body was a fragment root
/// for this recording alone: it paints inline in its pane again.
fn native_recorded(
	app: &mut Tern,
	token: u64,
	pane: u64,
	body: NodeId,
	node: NodeId,
	recorded: Recorded,
) {
	if app.ui.contains(body) {
		app.ui.set_retention(body, Retention::NONE);
	}
	let Some(native) = app
		.thumbs
		.job
		.as_mut()
		.filter(|job| job.token == token)
		.and_then(|job| job.natives.iter_mut().find(|n| n.pane == pane))
	else {
		return;
	};
	match recorded {
		Ok(fragment) if app.ui.contains(node) => {
			native.shot = Shot::Ready;
			app.ui.set_painted(node, NativeThumb(keep(&fragment)));
		},
		recorded => {
			native.shot = Shot::Failed;
			tracing::debug!(pane, error = ?recorded.err(), "native thumbnail recording failed");
		},
	}
	let now = app.ui.now;
	app.ui.wake_at(now);
}

/// Installs job `token`'s recording of its scene as its tab's image.
fn complete(app: &mut Tern, token: u64, recorded: Recorded) {
	if app.thumbs.job.as_ref().is_none_or(|j| j.token != token) {
		return;
	}
	let mut job = app.thumbs.job.take().expect("matched capture job");
	let tab = job.tab;
	let captured = job.preview.filter(|&key| {
		!job.native_stale
			&& app
				.thumbs
				.frames
				.iter()
				.find(|f| f.tab == tab)
				.and_then(|f| preview(app, f))
				== Some((key, Preview::Ready))
	});
	if let Ok(fragment) = recorded
		&& peek::resting(app)
		&& job.geometry == app.thumbs.geometry
		&& let Some(f) = app.thumbs.frames.iter_mut().find(|f| f.tab == tab)
	{
		let panes = std::mem::take(&mut job.panes);
		f.image = Some(Image::Scene(Rc::new(Capture { fragment, size: job.size, panes })));
		f.preview = captured;
		f.stamp = job.stamp;
		f.geometry = job.geometry;
		f.taken = app.ui.now;
		app.thumbs.completed += 1;
		peek::paint_tab(app, tab);
	}
	cleanup(app, job);
	evict(app);
	schedule(app);
}

fn evict(app: &mut Tern) {
	while app
		.thumbs
		.frames
		.iter()
		.filter(|f| f.image.is_some())
		.count()
		> MAX_FRAMES
	{
		let at = app
			.thumbs
			.frames
			.iter()
			.enumerate()
			.filter(|(_, f)| f.image.is_some())
			.min_by(|(_, a), (_, b)| {
				a.shown
					.total_cmp(&b.shown)
					.then_with(|| a.taken.total_cmp(&b.taken))
			})
			.map(|(at, _)| at);
		let Some(at) = at else { break };
		let f = &mut app.thumbs.frames[at];
		f.image = None;
		let tab = f.tab;
		peek::paint_tab(app, tab);
	}
}

fn cleanup(app: &mut Tern, job: Job) {
	for (id, mirror) in job.mirrors {
		surface::unmirror(app, id, mirror);
		if let Some(handle) = app.stage.grid_handle(id) {
			handle.with_grid(&mut app.ui, |grid, ui| grid.unmirror(ui, mirror));
		}
	}
	app.ui.remove(job.scene);
	for (_, root, inline, paused) in job.hidden {
		if !app.ui.contains(root) {
			continue;
		}
		app.ui.remove_class(root, "shot");
		if !paused {
			app.ui.remove_class(root, "sf-paused");
		}
		// A pane activated in flight has already received its live geometry.
		if app.ui.has_class(root, "off") {
			app.ui
				.set_style(root, inline.map_or_else(InlineStyle::new, |s| *s));
		}
	}
}

fn cancel(app: &mut Tern) {
	app.thumbs.epoch = app.thumbs.epoch.wrapping_add(1);
	app.thumbs.wake = None;
	if let Some(job) = app.thumbs.job.take() {
		cleanup(app, job);
	}
}

/// Releases work and browser freezes, but retains ready tab images.
pub fn close(app: &mut Tern) {
	cancel(app);
	app.thumbs.round.served.clear();
	let Tern { ui, stage, thumbs, .. } = app;
	for page in thumbs.frozen.drain(..) {
		if let Some(&web) = stage.registered::<stencil_kit::browser::Browser>(page.pane) {
			web.with(ui, |ui, view| view.thaw(ui));
		}
	}
}

/// Compact deterministic diagnostics for scenarios and bounded-work tests.
pub fn state(app: &Tern) -> serde_json::Value {
	let stills = app
		.thumbs
		.frames
		.iter()
		.filter(|f| matches!(f.image, Some(Image::Still(_))))
		.count();
	serde_json::json!({
		"cached": app.thumbs.frames.iter().filter(|f| f.image.is_some()).count(),
		"stills": stills,
		"inFlight": app.thumbs.job.as_ref().map(|job| job.tab),
		"completed": app.thumbs.completed,
		"ready": app.thumbs.frames.iter().filter(|f| ready(app, f.tab)).map(|f| f.tab).collect::<Vec<_>>(),
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[cfg(target_os = "macos")]
	#[test]
	fn a_pending_or_failed_refresh_can_only_reuse_the_same_documents_preview() {
		use stencil_webview::{WebDocument as _, WebEvent, deliver};

		use crate::session::{Session, file::Where};

		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let id = app.session.new_browser("https://example.com/", Where::Tab);
		app.render();
		sync(&mut app);
		let node = super::super::browser::web(&app, id)
			.unwrap()
			.page(&app.ui)
			.unwrap();
		app.ui.set_web_in_scene(node, true);
		app.ui.set_web_offstage(node, Some(Size::new(640.0, 480.0)));
		let current = |app: &Tern| {
			let frame = app
				.thumbs
				.frames
				.iter()
				.find(|f| f.panes.iter().any(|&(pane, _)| pane == id))
				.unwrap();
			preview(app, frame).unwrap()
		};
		let (first, state) = current(&app);
		assert_eq!(state, Preview::Ask);
		assert!(freeze_page(&mut app, id));
		assert_eq!(current(&app), (first, Preview::Waiting));
		deliver(&mut app.ui, node, WebEvent::SnapshotFailed);
		app.ui.update(0.0);
		app.drain_deferred();
		assert!(!freeze_page(&mut app, id), "no timeout wait after a capture error");
		assert_eq!(current(&app), (first, Preview::Waiting));
		app.ui.take_web_requests(node);
		page_committed(&mut app, id, node);
		assert!(
			app.ui.take_web_requests(node).snapshot,
			"even a same-address reload needs a new still"
		);
		app.ui.embed_web(node, "https://example.org/");
		assert_ne!(current(&app).0, first);
		close(&mut app);
		assert_eq!(current(&app).1, Preview::Ask, "a later opening can retry");
	}

	/// A still of web page `node` arrives.
	#[cfg(target_os = "macos")]
	fn still(app: &mut Tern, node: NodeId) {
		use stencil_webview::{WebEvent, deliver};

		let image = app.ui.add_image_for(node, gfx::ImageData {
			width:  1,
			height: 1,
			format: gfx::ImageFormat::Rgba8Premul,
			bytes:  vec![255; 4],
		});
		deliver(&mut app.ui, node, WebEvent::Snapshot { key: image, size: [1, 1] });
		app.ui.update(0.0);
		app.drain_deferred();
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_navigation_drops_only_an_in_scene_still_that_is_asked_for_again() {
		use stencil_webview::WebDocument as _;

		use crate::session::{Session, file::Where};

		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let id = app.session.new_browser("https://example.com/", Where::Tab);
		app.render();
		sync(&mut app);
		let node = super::super::browser::web(&app, id)
			.unwrap()
			.page(&app.ui)
			.unwrap();
		let shown = |app: &Tern| app.ui.web_slot(node).unwrap().still;

		// A menu covers the page in its native view, which draws its still.
		app.ui.set_web_covered(node, true);
		still(&mut app, node);
		let covering = shown(&app);
		assert!(covering.is_some());
		app.ui.take_web_requests(node);
		page_committed(&mut app, id, node);
		assert_eq!(shown(&app), covering);
		assert!(!app.ui.take_web_requests(node).snapshot);

		assert!(freeze_page(&mut app, id));
		app.ui.take_web_requests(node);
		page_committed(&mut app, id, node);
		assert_eq!(shown(&app), covering, "until the one asked for replaces it");
		assert!(app.ui.take_web_requests(node).snapshot);

		app.ui.set_web_in_scene(node, true);
		page_committed(&mut app, id, node);
		assert_eq!(shown(&app), None);
		assert!(app.ui.take_web_requests(node).snapshot);

		// The capture lands after the overview closed.
		close(&mut app);
		still(&mut app, node);
		let late = shown(&app);
		assert!(late.is_some());
		app.ui.take_web_requests(node);
		page_committed(&mut app, id, node);
		assert_eq!(shown(&app), late, "nothing asks for another");
		assert!(freeze_page(&mut app, id));
		assert_eq!(shown(&app), None, "the page left is no preview of this one");
		assert!(app.ui.take_web_requests(node).snapshot);
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_waiting_driven_page_does_not_hold_back_its_neighbors_still() {
		refresh_beside_a_driven_page(false, false);
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_waiting_or_failed_driven_page_does_not_hold_back_another_driven_one() {
		refresh_beside_a_driven_page(true, false);
		refresh_beside_a_driven_page(true, true);
	}

	/// A still of one page reaches its tab's image while the driven page
	/// beside it waits for its own, or (`failed`) got none. `both`: the
	/// refreshed page is driven too.
	#[cfg(target_os = "macos")]
	fn refresh_beside_a_driven_page(both: bool, failed: bool) {
		use stencil_webview::{WebDocument as _, WebEvent, deliver};

		use crate::session::{Session, file::Where};

		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let driven = app.session.new_browser("https://example.com/", Where::Tab);
		let normal = app
			.session
			.new_browser("https://example.org/", Where::Beside);
		app.render();
		sync(&mut app);
		let [page, neighbor] = [driven, normal].map(|id| {
			super::super::browser::web(&app, id)
				.unwrap()
				.page(&app.ui)
				.unwrap()
		});
		for node in [Some(page), both.then_some(neighbor)].into_iter().flatten() {
			app.ui.set_web_in_scene(node, true);
			app.ui.set_web_offstage(node, Some(Size::new(640.0, 480.0)));
		}
		let at = app
			.thumbs
			.frames
			.iter()
			.position(|f| f.panes.iter().any(|&(id, _)| id == driven))
			.unwrap();
		let current = |app: &Tern| preview(app, &app.thumbs.frames[at]).unwrap();
		let (key, state) = current(&app);
		assert_eq!(state, Preview::Ask);
		let size = Size::new(1280.0, 480.0);
		let previous = stamp(&app, &app.thumbs.frames[at]);
		let frame = &mut app.thumbs.frames[at];
		frame.stamp = previous;
		frame.preview = Some(key);
		frame.image = Some(Image::Scene(Rc::new(Capture {
			fragment: Arc::new(gfx::Fragment {
				id: gfx::FragmentId::next(),
				version: 1,
				size,
				origin: Vec2::ZERO,
				scene: gfx::Scene::new(stencil_color::Rgba8::TRANSPARENT),
			}),
			size,
			panes: frame.panes.clone(),
		})));
		assert!(freeze_page(&mut app, driven));
		assert!(freeze_page(&mut app, normal));
		assert_eq!(current(&app), (key, Preview::Waiting));
		if failed {
			deliver(&mut app.ui, page, WebEvent::SnapshotFailed);
			app.ui.update(0.0);
			app.drain_deferred();
			assert_eq!(current(&app), (key, Preview::Waiting));
		}
		assert!(!needs_capture(&app, &app.thumbs.frames[at]));

		still(&mut app, neighbor);
		assert!(!freeze_page(&mut app, normal));
		assert_eq!(current(&app), (key, Preview::Waiting));
		assert!(needs_capture(&app, &app.thumbs.frames[at]), "the tab must develop again");
		still(&mut app, page);
		assert_eq!(current(&app), (key, Preview::Ready));
		app.ui.embed_web(neighbor, "https://example.net/");
		assert_ne!(current(&app).0, key);
	}

	#[test]
	fn selected_priority_and_visible_first_are_bounded_by_a_fair_round() {
		let dirty: Vec<_> = (0..8)
			.map(|tab| Candidate { tab, visible: tab < 4, missing: true, taken: 0.0 })
			.collect();
		let mut round = Round::default();
		for _ in 0..3 {
			let picked: Vec<_> = (0..8)
				.map(|_| round.pick(&dirty, Some(2)).unwrap())
				.collect();
			assert_eq!(picked[0], 2);
			assert!(picked[..4].iter().all(|id| *id < 4));
			let mut sorted = picked;
			sorted.sort_unstable();
			assert_eq!(sorted, (0..8).collect::<Vec<_>>());
		}
		assert_eq!(round.pick(&[], Some(2)), None);
	}
}
