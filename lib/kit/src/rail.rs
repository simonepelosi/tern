//! The overview rail: a scrollbar mapping the whole content onto its track.
//!
//! The viewport is the thumb; marks show where things lie (a file's
//! changes, find hits, a chat's prompts) and a press on one jumps there.
//!
//! [`Rail`] is the track element's [`Painted`] content, so a scroll frame
//! repaints the rail alone. A host installs it ([`install`]), feeds it the
//! geometry ([`set_view`]) and the marks ([`set_marks`]) as they change, and
//! routes the track's pointer events through [`press`], [`drag`],
//! [`release`] and [`hover`], acting on what they report. Positions are in
//! one content unit of the host's choosing (px, rows, lines); the thumb is
//! [`crate::scrollbar`]'s.
//!
//! A press on a mark outside the thumb jumps at once ([`Hit::Mark`]); on
//! one the thumb covers, it holds the thumb and jumps only if it lets go
//! without dragging ([`release`]), so the thumb stays grabbable over dense
//! marks.
//!
//! CSS sizes, places and fades the element and colors the paint through
//! inherited `<color>` longhands kit registers ([`crate::Kit`]), defaulted by
//! kit's base sheet. They transition like
//! any color, so `transition: -stencil-rail-thumb .35s` fades the thumb:
//!
//! | property | paints |
//! |---|---|
//! | `-stencil-rail-thumb` | the viewport |
//! | `-stencil-rail-edge` | the viewport's top and bottom edges |
//! | `-stencil-rail-add`, `-stencil-rail-del`, `-stencil-rail-mod` | change bands |
//! | `-stencil-rail-find`, `-stencil-rail-occur` | find hits, the selection's occurrences |
//! | `-stencil-rail-mark` | landmarks (a chat's prompts) |
//! | `-stencil-rail-lit` | lit marks: the current change's stripe, the turn being read |
//! | `-stencil-rail-hover` | the landmark under the pointer |
//!
//! A mark eases between its looks itself over [`EASE_MS`]: lit and unlit
//! (a landmark's dash lengthens and takes the lit color, a band's stripe
//! fades in), and under the pointer and off it.
//!
//! Lanes across the content box (`w` wide): change bands fill the middle
//! (`4..w-3`) and a lit one gets a stripe at the left edge; find hits and
//! occurrences sit at the right edge, 3 px wide; landmarks are dashes ending
//! 2 px short of the right edge that lengthen when lit and under the
//! pointer. The track is the content box: the rail paints into it, and
//! presses and the pointer map through it ([`track_rect`]), so a host's
//! padding can set the track in from the element's ends.
//!
//! The element has `.marked` while it has marks, `.drag` while a press holds
//! it and `.at-mark` while the pointer is over a mark (whose label, if any,
//! is its `title` then).
//!
//! ```ignore
//! rail::install(ui, el, Some("Changes — click to jump"));
//! rail::set_view(ui, el, rows_visible, rows, top_row);
//! rail::set_marks(ui, el, hunks.iter().map(|h| Mark::new(h.row, h.rows, Tone::Added)));
//! // pointerdown:
//! match rail::press(ui, el, ev) {
//! 	Some(Hit::Mark(i)) => jump_to(i),
//! 	Some(Hit::Track(at)) => page_toward(at),
//! 	Some(Hit::Thumb) | None => {},
//! }
//! ```

use std::{rc::Rc, sync::LazyLock};

use stencil_ui::{
	ComputedStyle, Document, Event, NodeId, PaintCx, Painted,
	color::Rgba,
	css::{Invalidation, Property, PropertyDesc, Syntax, register_property},
	gfx,
};

use crate::{motion, scrollbar};

/// How far from a mark a press or the pointer still reaches it (px).
const REACH: f32 = 4.0;
/// How far a press on a mark under the thumb may move before it drags the
/// thumb instead (px).
const SLOP: f32 = 3.0;
/// How long a mark eases into and out of its lit and hovered looks (ms).
pub const EASE_MS: f64 = 180.0;
/// Shortest band and point drawn (px).
const MIN_MARK: f32 = 2.0;
/// Width of the right lane find hits and occurrences take (px).
const POINT_W: f32 = 3.0;
/// A landmark dash's length: plain, lit, under the pointer (px).
const DASH: [f32; 3] = [6.0, 9.0, 12.0];

/// What a mark shows: its lane and color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
	/// Added lines: a band, `--rail-add`.
	Added,
	/// Deleted lines: a band, `--rail-del`.
	Deleted,
	/// Modified lines: a band, `--rail-mod`.
	Changed,
	/// A find hit: a point at the right edge, `--rail-find`.
	Found,
	/// An occurrence of the selection: a point at the right edge,
	/// `--rail-occur`.
	Occurrence,
	/// A landmark (a chat's prompt): a dash, `--rail-mark`.
	Landmark,
	/// A diagnostic error: a point at the right edge, `-stencil-rail-error`.
	Error,
	/// A diagnostic warning: a point at the right edge, `-stencil-rail-warn`.
	Warning,
}

impl Tone {
	/// Whether marks of this tone are change bands.
	const fn band(self) -> bool {
		matches!(self, Self::Added | Self::Deleted | Self::Changed)
	}
}

/// One place on the rail.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
	/// Where it starts (content units).
	pub at:    f64,
	/// How far it runs (content units; 0: a point).
	pub len:   f64,
	/// Its lane and color.
	pub tone:  Tone,
	/// Emphasized: the current change, the current find hit, the turn
	/// being read.
	pub lit:   bool,
	/// Its tooltip while the pointer is over it.
	pub label: Option<Rc<str>>,
}

impl Mark {
	/// A plain mark from `at` running `len` (content units).
	#[must_use]
	pub const fn new(at: f64, len: f64, tone: Tone) -> Self {
		Self { at, len, tone, lit: false, label: None }
	}

	/// Lit when `lit`.
	#[must_use]
	pub const fn lit(mut self, lit: bool) -> Self {
		self.lit = lit;
		self
	}

	/// Named `label` in its tooltip.
	#[must_use]
	pub fn label(mut self, label: Rc<str>) -> Self {
		self.label = Some(label);
		self
	}
}

/// What a press on the rail landed on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hit {
	/// Mark `i` (in [`set_marks`]'s order), outside the thumb.
	Mark(usize),
	/// The thumb, now held: [`drag`] moves it.
	Thumb,
	/// The bare track at this content position, now held: [`drag`] follows
	/// the pointer along it.
	Track(f64),
}

/// Where a held press has moved to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Drag {
	/// The scroll offset the dragged thumb puts the view at.
	Thumb(f64),
	/// The content position under the pointer (a press on the track held).
	Track(f64),
}

/// The thumb and marks as last laid out, in viewport px ([`geometry`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Geometry {
	/// The thumb's top and length.
	pub thumb: Option<(f32, f32)>,
	/// Each mark's top and length, in [`set_marks`]'s order.
	pub marks: Vec<(f32, f32)>,
}

/// What a press holds.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
	/// The thumb, grabbed this far below its top (px); `mark`: the press
	/// landed on a mark under it at viewport y `from`, a click on it until
	/// the pointer moves past [`SLOP`].
	Thumb { grab: f32, mark: Option<(usize, f32)> },
	/// The bare track.
	Track,
}

/// The color longhands the rail paints with ([`register`]).
struct Props {
	/// `-stencil-rail-thumb`.
	thumb: Property,
	/// `-stencil-rail-edge`.
	edge:  Property,
	/// `-stencil-rail-add`.
	add:   Property,
	/// `-stencil-rail-del`.
	del:   Property,
	/// `-stencil-rail-mod`.
	chg:   Property,
	/// `-stencil-rail-find`.
	find:  Property,
	/// `-stencil-rail-occur`.
	occur: Property,
	/// `-stencil-rail-mark`.
	mark:  Property,
	/// `-stencil-rail-lit`.
	lit:   Property,
	/// `-stencil-rail-hover`.
	hover: Property,
	/// `-stencil-rail-error`.
	error: Property,
	/// `-stencil-rail-warn`.
	warn:  Property,
}

/// The rail's longhands, registered on first use.
static PROPS: LazyLock<Props> = LazyLock::new(|| {
	let color = |name, initial| {
		register_property(PropertyDesc {
			name,
			syntax: Syntax::Color,
			initial,
			inherited: true,
			animatable: true,
			invalidation: Invalidation::Paint,
		})
	};
	let plain = "rgb(128 128 128 / 50%)";
	Props {
		thumb: color("-stencil-rail-thumb", plain),
		edge:  color("-stencil-rail-edge", "transparent"),
		add:   color("-stencil-rail-add", plain),
		del:   color("-stencil-rail-del", plain),
		chg:   color("-stencil-rail-mod", plain),
		find:  color("-stencil-rail-find", plain),
		occur: color("-stencil-rail-occur", plain),
		mark:  color("-stencil-rail-mark", plain),
		lit:   color("-stencil-rail-lit", plain),
		hover: color("-stencil-rail-hover", plain),
		error: color("-stencil-rail-error", "rgb(239 68 68 / 92%)"),
		warn:  color("-stencil-rail-warn", "rgb(245 158 11 / 88%)"),
	}
});

/// Registers the rail's color longhands, which must precede the parse of
/// any sheet setting them (a sheet parsed earlier keeps them unknown):
/// [`crate::Kit`]'s registration.
pub(crate) fn register() {
	LazyLock::force(&PROPS);
}

/// The colors the rail paints with this frame, as its style computes
/// them (mid-transition included).
struct Colors {
	/// The viewport.
	thumb: Rgba,
	/// The viewport's top and bottom edges.
	edge:  Rgba,
	/// Added lines.
	add:   Rgba,
	/// Deleted lines.
	del:   Rgba,
	/// Modified lines.
	chg:   Rgba,
	/// Find hits.
	find:  Rgba,
	/// The selection's occurrences.
	occur: Rgba,
	/// Landmarks.
	mark:  Rgba,
	/// Lit marks.
	lit:   Rgba,
	/// The landmark under the pointer.
	hover: Rgba,
	/// Diagnostic errors.
	error: Rgba,
	/// Diagnostic warnings.
	warn:  Rgba,
}

impl Colors {
	/// The colors `style` computes.
	fn of(style: &ComputedStyle) -> Self {
		let p = &*PROPS;
		let get = |prop| style.color(prop);
		Self {
			thumb: get(p.thumb),
			edge:  get(p.edge),
			add:   get(p.add),
			del:   get(p.del),
			chg:   get(p.chg),
			find:  get(p.find),
			occur: get(p.occur),
			mark:  get(p.mark),
			lit:   get(p.lit),
			hover: get(p.hover),
			error: get(p.error),
			warn:  get(p.warn),
		}
	}
}

/// A rail's state and painter, installed on its track element
/// ([`install`]).
#[derive(Default)]
pub struct Rail {
	/// The viewport's extent (content units).
	view:     f64,
	/// The content's extent.
	total:    f64,
	/// The viewport's offset from the content's start.
	offset:   f64,
	/// The marks, in the host's order.
	marks:    Vec<Mark>,
	/// Document time each mark last turned lit or unlit (ms; `-∞`: never
	/// since it appeared).
	lit_at:   Vec<f64>,
	/// What a press holds.
	held:     Option<Held>,
	/// The mark under the pointer.
	hover:    Option<usize>,
	/// The mark the pointer left, easing back.
	left:     Option<usize>,
	/// Document time the hover last changed (ms).
	hover_at: f64,
	/// The element's own tooltip, off the marks.
	title:    Option<Rc<str>>,
}

impl Rail {
	/// The thumb's top and length in a track `h` px tall.
	fn thumb(&self, h: f32) -> Option<(f32, f32)> {
		scrollbar::thumb(h, self.view, self.total, self.offset)
	}

	/// Mark `m`'s top and length in a track `h` px tall: a point centers
	/// on its place; nothing is shorter than [`MIN_MARK`].
	fn span(&self, h: f32, m: &Mark) -> (f32, f32) {
		let px = |v: f64| px(v / self.total * f64::from(h));
		let len = px(m.len).max(MIN_MARK);
		let top = px(m.at);
		if m.len > 0.0 {
			(top, len)
		} else {
			(top - len / 2.0, len)
		}
	}

	/// What lies `y` px down a track `h` px tall: the nearest mark within
	/// [`REACH`] (by its edge, then its middle), else the thumb, else the
	/// track's content position. `None` while there is no content.
	fn hit(&self, h: f32, y: f32) -> Option<Hit> {
		if h <= 0.0 || self.total <= 0.0 {
			return None;
		}
		let thumb = self
			.thumb(h)
			.filter(|&(top, len)| (top..=top + len).contains(&y));
		if thumb.is_none()
			&& let Some(i) = self.mark_at(h, y)
		{
			return Some(Hit::Mark(i));
		}
		if thumb.is_some() {
			return Some(Hit::Thumb);
		}
		Some(Hit::Track((f64::from(y) / f64::from(h)).clamp(0.0, 1.0) * self.total))
	}

	/// What a tap `y` px down a track `h` px tall lands on: the nearest mark
	/// within [`REACH`] even under the thumb (a tap never drags), else what
	/// [`Self::hit`] says.
	fn tap_at(&self, h: f32, y: f32) -> Option<Hit> {
		if h > 0.0
			&& self.total > 0.0
			&& let Some(i) = self.mark_at(h, y)
		{
			return Some(Hit::Mark(i));
		}
		self.hit(h, y)
	}

	/// The mark nearest `y` px down a track `h` px tall within [`REACH`].
	fn mark_at(&self, h: f32, y: f32) -> Option<usize> {
		let mut best: Option<(usize, f32, f32)> = None;
		for (i, m) in self.marks.iter().enumerate() {
			let (top, len) = self.span(h, m);
			let edge = (top - y).max(y - top - len).max(0.0);
			let middle = (top + len / 2.0 - y).abs();
			if edge <= REACH && best.is_none_or(|(_, e, d)| (edge, middle) < (e, d)) {
				best = Some((i, edge, middle));
			}
		}
		best.map(|(i, ..)| i)
	}

	/// Starts a press `y` px down a track `h` px tall at viewport y `at`
	/// ([`press`]).
	fn press_at(&mut self, h: f32, y: f32, at: f32) -> Option<Hit> {
		let hit = self.hit(h, y)?;
		self.held = match hit {
			Hit::Mark(_) => None,
			Hit::Thumb => {
				let (top, _) = self.thumb(h)?;
				let mark = self.mark_at(h, y).map(|i| (i, at));
				Some(Held::Thumb { grab: y - top, mark })
			},
			Hit::Track(_) => Some(Held::Track),
		};
		Some(hit)
	}

	/// Like [`Self::press_at`], except a press on the bare track centers the
	/// thumb under `y`, holds it there for immediate 1:1 dragging, and returns
	/// the centered scroll offset.
	fn press_jump_at(&mut self, h: f32, y: f32, at: f32) -> Option<(Hit, Option<f64>)> {
		let hit = self.hit(h, y)?;
		match hit {
			Hit::Mark(_) => {
				self.held = None;
				Some((hit, None))
			},
			Hit::Thumb => {
				let (top, _) = self.thumb(h)?;
				let mark = self.mark_at(h, y).map(|i| (i, at));
				self.held = Some(Held::Thumb { grab: y - top, mark });
				Some((hit, None))
			},
			Hit::Track(_) => {
				let (_, len) = self.thumb(h)?;
				let grab = len * 0.5;
				let scrollable = (self.total - self.view).max(0.0);
				let offset = scrollbar::offset_at(h, len, y - grab, scrollable);
				self.held = Some(Held::Thumb { grab, mark: None });
				Some((Hit::Track(offset), Some(offset)))
			},
		}
	}

	/// Follows a held press to `y` px down a track `h` px tall, at viewport
	/// y `at` ([`drag`]).
	fn drag_to(&mut self, h: f32, y: f32, at: f32) -> Option<Drag> {
		let thumb = self.thumb(h);
		let scrollable = (self.total - self.view).max(0.0);
		match self.held.as_mut()? {
			Held::Thumb { grab, mark } => {
				if let Some((_, from)) = *mark {
					if (at - from).abs() <= SLOP {
						return None;
					}
					*mark = None;
				}
				let (_, len) = thumb?;
				Some(Drag::Thumb(scrollbar::offset_at(h, len, y - *grab, scrollable)))
			},
			Held::Track => {
				Some(Drag::Track((f64::from(y) / f64::from(h)).clamp(0.0, 1.0) * self.total))
			},
		}
	}

	/// Ends a press: the mark under the thumb it clicked, if it did.
	fn let_go(&mut self) -> Option<usize> {
		match self.held.take()? {
			Held::Thumb { mark, .. } => mark.map(|(i, _)| i),
			Held::Track => None,
		}
	}

	/// Replaces the marks in place at document time `now` (a mark turning
	/// lit or unlit starts easing); whether anything changed.
	fn replace(&mut self, marks: impl IntoIterator<Item = Mark>, now: f64) -> bool {
		let mut n = 0;
		let mut changed = false;
		for mark in marks {
			match self.marks.get_mut(n) {
				Some(old) if *old == mark => {},
				Some(old) => {
					if old.lit != mark.lit {
						self.lit_at[n] = now;
					}
					*old = mark;
					changed = true;
				},
				None => {
					self.marks.push(mark);
					self.lit_at.push(f64::NEG_INFINITY);
					changed = true;
				},
			}
			n += 1;
		}
		if n < self.marks.len() {
			self.marks.truncate(n);
			self.lit_at.truncate(n);
			changed = true;
		}
		if changed {
			self.hover = self.hover.filter(|&i| i < n);
			self.left = self.left.filter(|&i| i < n);
		}
		changed
	}

	/// How far mark `i` has eased into its lit look (0 to 1) at `now`.
	fn lit(&self, i: usize, now: f64) -> f32 {
		let t = eased(self.lit_at[i], now);
		if self.marks[i].lit { t } else { 1.0 - t }
	}

	/// How far mark `i` has eased into its hovered look (0 to 1) at `now`.
	fn hovered(&self, i: usize, now: f64) -> f32 {
		let t = eased(self.hover_at, now);
		if self.hover == Some(i) {
			t
		} else if self.left == Some(i) {
			1.0 - t
		} else {
			0.0
		}
	}
}

impl Painted for Rail {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let c = cx.content.raw();
		if c.h <= 0.0 || c.w <= 0.0 || self.total <= 0.0 {
			return;
		}
		let colors = Colors::of(cx.style);
		let now = cx.now;
		let scale = cx.scale.max(1.0);
		let snap = |v: f32| (v * scale).round() / scale;
		let solid = gfx::Paint::Solid;
		let w = c.w;
		let mut animating = false;
		// Pass 1: quiet change bands tucked to the left edge under the thumb,
		// so dense git changes never obscure where the thumb sits.
		for (i, m) in self.marks.iter().enumerate() {
			if !m.tone.band() {
				continue;
			}
			let (top, len) = self.span(c.h, m);
			let y = c.y + snap(top);
			let len = snap(len).max(1.0 / scale);
			let hover = self.hovered(i, now);
			let lit = self.lit(i, now);
			animating |= (hover > 0.0 && hover < 1.0) || (lit > 0.0 && lit < 1.0);
			let color = match m.tone {
				Tone::Added => colors.add,
				Tone::Deleted => colors.del,
				_ => colors.chg,
			};
			let band_w = (2.0 + hover).min(w);
			let rect = gfx::Rect::new(c.x, y, band_w, len);
			cx.scene.fill(rect, gfx::Radii::all(1.0), &solid(color));
			if lit > 0.0 {
				let stripe = gfx::Rect::new(c.x, y, 2.0f32.min(w), len.max(4.0));
				let paint = solid(colors.lit.with_alpha(colors.lit.a() * lit));
				cx.scene.fill(stripe, gfx::Radii::all(1.0), &paint);
			}
		}
		// Pass 2: viewport thumb, always cleanly legible over change bands.
		if let Some((top, len)) = self.thumb(c.h) {
			let r = gfx::Rect::new(c.x, c.y + top, w, len);
			cx.scene
				.fill(r, gfx::Radii::all((w / 2.0).min(4.0)), &solid(colors.thumb));
			if colors.edge.a() > 0.0 {
				let edge = solid(colors.edge);
				for y in [r.y, r.y + r.h - 1.0] {
					cx.scene
						.fill(gfx::Rect::new(c.x, y, w, 1.0), gfx::Radii::ZERO, &edge);
				}
			}
		}
		// Pass 3: point ticks (find, occurrences, diagnostics) and landmarks
		// over the thumb.
		let mut last: Option<(Tone, f32)> = None;
		for (i, m) in self.marks.iter().enumerate() {
			if m.tone.band() {
				continue;
			}
			let (top, len) = self.span(c.h, m);
			let y = c.y + snap(top);
			let len = snap(len).max(1.0 / scale);
			let hover = self.hovered(i, now);
			let lit = self.lit(i, now);
			animating |= (hover > 0.0 && hover < 1.0) || (lit > 0.0 && lit < 1.0);
			// Points landing on the device pixel of the one before add nothing.
			if lit == 0.0 && hover == 0.0 && last == Some((m.tone, y)) {
				continue;
			}
			last = Some((m.tone, y));
			match m.tone {
				Tone::Found | Tone::Occurrence | Tone::Error | Tone::Warning => {
					let color = match m.tone {
						Tone::Found => colors.find,
						Tone::Occurrence => colors.occur,
						Tone::Error => colors.error,
						_ => colors.warn,
					};
					let lane = POINT_W.min(w);
					let rect = gfx::Rect::new(c.x + w - lane, y, lane, len + lit);
					cx.scene.fill(rect, gfx::Radii::ZERO, &solid(color));
				},
				Tone::Landmark => {
					let base = (DASH[1] - DASH[0]).mul_add(lit, DASH[0]);
					let dash = (DASH[2] - base).mul_add(hover, base);
					let color = mix(mix(colors.mark, colors.hover, hover), colors.lit, lit);
					let rect = gfx::Rect::new(c.x + w - 2.0 - dash, y, dash, len);
					cx.scene.fill(rect, gfx::Radii::all(1.0), &solid(color));
				},
				Tone::Added | Tone::Deleted | Tone::Changed => unreachable!(),
			}
		}
		if animating {
			cx.request_frame();
		}
	}
}

/// `a` crossed `t` of the way to `b`, in premultiplied space (as CSS
/// transitions mix colors).
fn mix(a: Rgba, b: Rgba, t: f32) -> Rgba {
	a.premultiply().lerp(b.premultiply(), t).unpremultiply()
}

/// How far an ease begun at document time `since` has come at `now` (0 to
/// 1, [`motion::OUT`] over [`EASE_MS`]).
fn eased(since: f64, now: f64) -> f32 {
	motion::OUT.evaluate(px(((now - since) / EASE_MS).clamp(0.0, 1.0)))
}

/// Installs a rail on `el`, its `title` the tooltip off the marks.
pub fn install(doc: &mut Document, el: NodeId, title: Option<&str>) {
	let title: Option<Rc<str>> = title.map(Rc::from);
	match &title {
		Some(t) => doc.set_attr(el, "title", t.to_string()),
		None => doc.remove_attr(el, "title"),
	}
	doc.set_painted(el, Rail { title, ..Rail::default() });
}

/// Shows a viewport `view` long at `offset` into content `total` long
/// (content units); repaints when it moved.
pub fn set_view(doc: &mut Document, el: NodeId, view: f64, total: f64, offset: f64) {
	let changed = doc.painted_mut::<Rail>(el).is_some_and(|mut rail| {
		let now = (view, total, offset);
		let changed = (rail.view, rail.total, rail.offset) != now;
		(rail.view, rail.total, rail.offset) = now;
		changed
	});
	if changed {
		doc.mark_paint(el);
	}
}

/// Replaces the marks, in the order [`Hit::Mark`] reports them (written in
/// place: unchanged marks neither allocate nor repaint).
pub fn set_marks(doc: &mut Document, el: NodeId, marks: impl IntoIterator<Item = Mark>) {
	let now = doc.now;
	let Some((changed, any)) = doc.painted_mut::<Rail>(el).map(|mut rail| {
		let changed = rail.replace(marks, now);
		(changed, !rail.marks.is_empty())
	}) else {
		return;
	};
	if changed {
		doc.toggle_class(el, "marked", any);
		sync_title(doc, el);
		doc.mark_paint(el);
	}
}

/// The track, `el`'s content box, in viewport px: what the rail paints
/// into and presses map through, and where hosts place what follows it (a
/// scrubber's knob, their ticks).
pub fn track_rect(doc: &Document, el: NodeId) -> gfx::Rect {
	let r = doc.rect_now(el).raw();
	let l = doc.node(el).layout();
	// Layout px to viewport px, through zoom and transforms.
	let k = if l.height > 0.0 { r.h / l.height } else { 1.0 };
	r.inset(&((l.border + l.padding) * k))
}

/// The track's height and viewport y `y` in it.
fn track(doc: &Document, el: NodeId, y: f32) -> (f32, f32) {
	let r = track_rect(doc, el);
	(r.h, y - r.y)
}

/// What a tap at viewport y `y` lands on, without pressing the rail (a
/// finger's tap, decided on its lift): the nearest mark within reach, even
/// under the thumb, else the thumb or the track.
pub fn tap(doc: &Document, el: NodeId, y: f32) -> Option<Hit> {
	let (h, y) = track(doc, el, y);
	doc.painted::<Rail>(el)?.tap_at(h, y)
}

/// A press on the rail: what it landed on. The thumb and the track stay
/// held (`.drag`) until [`release`]; a mark doesn't.
pub fn press(doc: &mut Document, el: NodeId, ev: &Event) -> Option<Hit> {
	let (h, y) = track(doc, el, ev.y);
	let hit = doc.painted_mut::<Rail>(el)?.press_at(h, y, ev.y)?;
	if !matches!(hit, Hit::Mark(_)) {
		doc.set_pointer_capture(el);
		doc.add_class(el, "drag");
	}
	Some(hit)
}

/// Like [`press`], except a press on the bare track immediately centers and
/// grabs the thumb for 1:1 dragging, returning the jumped scroll offset.
pub fn press_jump(doc: &mut Document, el: NodeId, ev: &Event) -> Option<(Hit, Option<f64>)> {
	let (h, y) = track(doc, el, ev.y);
	let result = doc.painted_mut::<Rail>(el)?.press_jump_at(h, y, ev.y)?;
	if !matches!(result.0, Hit::Mark(_)) {
		doc.set_pointer_capture(el);
		doc.add_class(el, "drag");
	}
	Some(result)
}

/// A move of the pointer while a press holds the rail: where it took the
/// thumb or the press; `None` without a hold, and while a press on a mark
/// under the thumb is still a click.
pub fn drag(doc: &mut Document, el: NodeId, ev: &Event) -> Option<Drag> {
	let (h, y) = track(doc, el, ev.y);
	doc.painted_mut::<Rail>(el)?.drag_to(h, y, ev.y)
}

/// Ends the rail's press: the mark under the thumb it clicked, if it did.
pub fn release(doc: &mut Document, el: NodeId) -> Option<usize> {
	let mark = doc.painted_mut::<Rail>(el)?.let_go();
	doc.remove_class(el, "drag");
	mark
}

/// Whether a press holds the rail.
pub fn held(doc: &Document, el: NodeId) -> bool {
	doc.painted::<Rail>(el)
		.is_some_and(|rail| rail.held.is_some())
}

/// Follows the pointer over the rail at viewport y `y` (`None`: it left):
/// the mark under it eases into its hovered look and names itself in the
/// element's tooltip.
pub fn hover(doc: &mut Document, el: NodeId, y: Option<f32>) {
	let (h, y) = match y {
		Some(y) => track(doc, el, y),
		None => (0.0, 0.0),
	};
	let now = doc.now;
	let changed = doc.painted_mut::<Rail>(el).is_some_and(|mut rail| {
		let under = if h > 0.0 && rail.total > 0.0 {
			rail.mark_at(h, y)
		} else {
			None
		};
		if under == rail.hover {
			return false;
		}
		rail.left = rail.hover;
		rail.hover = under;
		rail.hover_at = now;
		true
	});
	if changed {
		sync_title(doc, el);
		doc.mark_paint(el);
	}
}

/// Gives `el` the hovered mark's label as its tooltip, else the rail's own,
/// and `.at-mark` while a mark is under the pointer.
fn sync_title(doc: &mut Document, el: NodeId) {
	let Some((title, at_mark)) = doc.painted::<Rail>(el).map(|rail| {
		let mark = rail.hover.and_then(|i| rail.marks.get(i));
		let title = mark
			.and_then(|m| m.label.clone())
			.or_else(|| rail.title.clone());
		(title, mark.is_some())
	}) else {
		return;
	};
	doc.toggle_class(el, "at-mark", at_mark);
	match title {
		Some(t) => doc.set_attr(el, "title", t.to_string()),
		None => doc.remove_attr(el, "title"),
	}
}

/// The thumb and marks as the rail lays them out now, in viewport px
/// (inspection: hosts' state reports).
pub fn geometry(doc: &Document, el: NodeId) -> Option<Geometry> {
	let r = track_rect(doc, el);
	let rail = doc.painted::<Rail>(el)?;
	if rail.total <= 0.0 || r.h <= 0.0 {
		return Some(Geometry::default());
	}
	Some(Geometry {
		thumb: rail.thumb(r.h).map(|(top, len)| (r.y + top, len)),
		marks: rail
			.marks
			.iter()
			.map(|m| {
				let (top, len) = rail.span(r.h, m);
				(r.y + top, len)
			})
			.collect(),
	})
}

/// A track-sized value as px.
#[expect(clippy::cast_possible_truncation, reason = "track-sized values")]
const fn px(v: f64) -> f32 {
	v as f32
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A rail over 1000 units with a 100-unit viewport at `offset` and
	/// `marks`.
	fn rail(offset: f64, marks: &[Mark]) -> Rail {
		let mut rail = Rail { view: 100.0, total: 1000.0, offset, ..Rail::default() };
		rail.replace(marks.iter().cloned(), 0.0);
		rail
	}

	#[test]
	fn a_press_takes_the_nearest_mark_off_the_thumb_and_the_thumb_over_marks() {
		// 500 px track: the thumb is 50 px at the top; marks at 300 and 310 px.
		let marks = [
			Mark::new(600.0, 0.0, Tone::Found),
			Mark::new(620.0, 0.0, Tone::Found),
			Mark::new(20.0, 10.0, Tone::Added),
		];
		let r = rail(0.0, &marks);
		assert_eq!(r.hit(500.0, 303.0), Some(Hit::Mark(0)));
		assert_eq!(r.hit(500.0, 308.0), Some(Hit::Mark(1)));
		// Past the reach: the track, at the content position under it.
		assert_eq!(r.hit(500.0, 400.0), Some(Hit::Track(800.0)));
		// The band at 10..15 px lies under the thumb, which keeps it.
		assert_eq!(r.hit(500.0, 12.0), Some(Hit::Thumb));
		assert_eq!(rail(0.0, &[]).hit(500.0, 12.0), Some(Hit::Thumb));
		assert_eq!(Rail::default().hit(500.0, 12.0), None);
	}

	#[test]
	fn a_mark_under_the_thumb_is_clicked_unless_the_press_drags() {
		let marks = [Mark::new(20.0, 10.0, Tone::Changed)];
		let mut r = rail(0.0, &marks);
		assert_eq!(r.press_at(500.0, 12.0, 112.0), Some(Hit::Thumb));
		assert_eq!(r.drag_to(500.0, 14.0, 114.0), None, "within the slop");
		assert_eq!(r.let_go(), Some(0));

		r.press_at(500.0, 12.0, 112.0);
		let Some(Drag::Thumb(offset)) = r.drag_to(500.0, 237.0, 337.0) else {
			panic!("the thumb drags past the slop");
		};
		// The thumb's top moved 225 of 450 px of travel: half of 900 units.
		assert!((offset - 450.0).abs() < 1e-3, "{offset}");
		assert_eq!(r.let_go(), None);
	}

	#[test]
	fn a_held_track_follows_the_pointer_and_unheld_moves_report_nothing() {
		let mut r = rail(0.0, &[]);
		assert_eq!(r.drag_to(500.0, 250.0, 250.0), None);
		assert_eq!(r.press_at(500.0, 400.0, 400.0), Some(Hit::Track(800.0)));
		assert_eq!(r.drag_to(500.0, 600.0, 600.0), Some(Drag::Track(1000.0)));
		assert_eq!(r.let_go(), None);
		assert_eq!(r.drag_to(500.0, 250.0, 250.0), None);
	}

	#[test]
	fn replacing_reports_changes_and_drops_a_hover_past_the_end() {
		let a = Mark::new(10.0, 0.0, Tone::Landmark);
		let b = Mark::new(20.0, 0.0, Tone::Landmark);
		let mut r = rail(0.0, &[a.clone(), b.clone()]);
		r.hover = Some(1);
		assert!(!r.replace([a.clone(), b.clone()], 0.0));
		assert!(r.replace([a.clone(), b.lit(true)], 0.0));
		assert!(r.replace([a], 0.0));
		assert_eq!(r.hover, None);
	}

	#[test]
	fn a_mark_eases_into_and_out_of_its_lit_look_but_appears_as_it_is() {
		let a = Mark::new(10.0, 0.0, Tone::Landmark);
		let mut r = rail(0.0, &[a.clone().lit(true)]);
		assert_eq!(r.lit(0, 0.0), 1.0, "a mark appearing lit shows lit at once");
		r.replace([a.clone()], 1000.0);
		assert_eq!(r.lit(0, 1000.0), 1.0);
		let mid = r.lit(0, 1000.0 + EASE_MS / 2.0);
		assert!(mid > 0.0 && mid < 1.0, "{mid}");
		assert_eq!(r.lit(0, 1000.0 + EASE_MS), 0.0);
		r.replace([a.lit(true)], 2000.0);
		assert_eq!(r.lit(0, 2000.0), 0.0);
		assert_eq!(r.lit(0, 2000.0 + EASE_MS), 1.0);
	}

	#[test]
	fn press_jump_centers_the_thumb_and_drags_from_there() {
		// 500px track, 100/1000 view/total -> 50px thumb, 450px travel over 900
		// scrollable.
		let mut r = rail(0.0, &[]);
		let (hit, jumped) = r.press_jump_at(500.0, 250.0, 250.0).expect("track press");
		assert_eq!(hit, Hit::Track(450.0));
		assert_eq!(jumped, Some(450.0));
		assert_eq!(r.drag_to(500.0, 475.0, 475.0), Some(Drag::Thumb(900.0)));
		assert_eq!(r.drag_to(500.0, 25.0, 25.0), Some(Drag::Thumb(0.0)));
		assert_eq!(r.let_go(), None);
	}
}
