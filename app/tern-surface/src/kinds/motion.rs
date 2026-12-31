//! Motion kinds (`docs/src/elements/motion.md`), clocked by the terminal:
//! `spinner`, `shimmer`, `elapsed`, `progress` and `rate`.
//!
//! Spinners and shimmer are CSS keyframes on the document clock (the Spindle
//! mark a painter on it); they stop under `.sf-paused`, holding a still
//! frame. `elapsed` and `rate` change text, so their clocks live in the view
//! state and [`crate::View::tick`] redraws them.
//!
//! DOM:
//! - `span.sf-spinner[data-tone](role=img) > indicator + span.lbl`, the
//!   indicator by `style`: `dots` (three pulsing dots), `braille` and
//!   `starburst` (a frame strip stepped through a one-line window), `orbit` (a
//!   dot circling a ring). The starburst of a chat's working row (chat part
//!   `working`) is the Stencil mark's Spindle loop instead: `span.sf-spindle`,
//!   painted from frames rasterized once each and replayed every loop, also
//!   while it moves. It repaints at 30 Hz on a grid every spinner shares, so it
//!   paints into a fragment of its own (`Document::set_retention`, its ink
//!   within its box): a frame records it alone, not the pane around it. A
//!   thought's starburst under *Fold tool calls* is `span.sf-brain > svg`, a
//!   breathing brain. The spinner of omp's connection line (role
//!   `omp.assistant.request.spin`) is `svg.sf-burst > path ×3`, the packet
//!   burst: three cascading squares, back to front.
//! - `span.sf-shimmer[.kitt] > span.sf-fx-shimmer > span.sf-t-*`: the
//!   token-styled spans inside one sweep ([`text::effect`]), so a single band
//!   crosses the whole label whatever its length. Where its CSS sets
//!   `--sf-swap` (a time), a new label keeps the old one's spans in a
//!   `span.sf-was` laid over it for that long and flips
//!   `.sf-swap-a`/`.sf-swap-b`, so the CSS plays the old text out and the new
//!   one in (`view::swap_text`). In omp's working row, whose CSS clips it
//!   (`overflow: hidden`), it paints into a fragment of its own, as the Spindle
//!   mark does: its sweep's steps record it alone.
//! - `span.sf-elapsed[.sf-fast]`, `span.sf-rate`: the formatted number;
//!   `.sf-fast` while the timer shows tenths (its text changes ten times a
//!   second), which per-change motion leaves alone. A running fast timer
//!   records those changes in its own fragment.
//! - `div.sf-progress(role=progressbar) > div.track > div.fill + span.lbl`.

use std::{
	cell::Cell,
	hash::{Hash, Hasher},
};

use stencil_i18n::tr;
use stencil_math::Vec2;
use stencil_term::{
	Document as SurfaceDocument, Kind, Node,
	surface::part::{self, Chat},
};
use stencil_ui::{
	Document, NodeId, PaintCx, Painted, Retention, SvgElement, Tag, color::Rgba, css::Property, gfx,
};
use tern_icons::Icon;

use crate::{
	clock::{self, Format, Rate, Timer},
	kinds::chips,
	props::Props,
	text::{self, Span},
	tokens,
	view::{self, Cx, Mounted, Pass},
};

/// Braille spinner frames.
const BRAILLE: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Starburst frames (omp's thinking indicator).
const STARBURST: &[&str] = &["·", "✢", "✳", "✶", "✻", "✽", "✻", "✶", "✳", "✢"];
/// The packet burst's squares on a 16-unit grid, back to front: 6.5 wide,
/// 3.25 apart, top-left corner rounded and top-right cut; the two behind
/// keep only what the next one leaves uncovered, less a 1-unit gap.
const BURST: [&str; 3] = [
	"M1.5 2.75A1.25 1.25 0 0 1 2.75 1.5H6L8 3.5V3.75H3.75V8H1.5Z",
	"M4.75 6A1.25 1.25 0 0 1 6 4.75H9.25L11.25 6.75V7H7V11.25H4.75Z",
	"M8 9.25A1.25 1.25 0 0 1 9.25 8H12.5L14.5 10V14.5H8Z",
];
/// The Spindle mark's view box (x, y, width, height), fit into the content
/// box and centered. The pen (x 100, y 30–172) is the axle, the nib sits on
/// top (26), and a turning layer stays inside it.
const SPINDLE_VIEW: gfx::Rect = gfx::Rect::new(42.0, 6.0, 116.0, 176.0);
/// Center heights of the mark's three layers, top first; each layer is a
/// 100×50 (2:1 isometric) diamond.
const LAYER_CY: [f32; 3] = [70.0, 100.0, 130.0];
/// The Spindle loop, ms: every loop each layer turns a quarter about the pen
/// in the plane of its diamond, over the first 80% of its own loop.
const SPINDLE_MS: f64 = 1200.0;
/// How far each layer's loop lags the top one's, ms: each turn starts
/// .12 s after the one above, so the last turn ends as the first starts
/// again and the stack never rests.
const LAYER_LAG_MS: [f64; 3] = [0.0, 120.0, 240.0];
/// Frames per loop, each rasterized once and then replayed: 30 a second,
/// the paced repaint rate ([`stencil_ui::anim::Pace`]), so the mark draws
/// on the frames endless CSS animations draw on.
const SPINDLE_FRAMES: u32 = 36;
const SPINDLE_HZ: f64 = SPINDLE_FRAMES as f64 * 1000.0 / SPINDLE_MS;
const SPINDLE_FRAME_MS: f64 = 1000.0 / SPINDLE_HZ;
/// How long a running mark holds still, ms, before its frames are drawn at
/// its own sub-pixel phase: moves in between (a rubber band, a transition,
/// wheel steps between paints) keep the phase drawn so far.
const REST_MS: f64 = 100.0;
/// A layer's turn, degrees, at each tenth of its turn (a sine ease-in-out).
const TURN_DEG: [f32; 11] = [0.0, 2.2, 8.59, 18.55, 31.09, 45.0, 58.91, 71.45, 81.41, 87.8, 90.0];
/// At angular speed k (sin, 1 mid-turn) a layer shows mix(currentColor,
/// brand, k) at .4 + .6k: its ink (currentColor) at (.4 + .6k)(1 − k) per
/// tenth of the turn…
const INK_OPACITY: [f32; 11] =
	[0.4, 0.405, 0.31, 0.169, 0.048, 0.0, 0.048, 0.169, 0.31, 0.405, 0.4];
/// …over its brand tint, whose opacity makes up the rest.
const TINT_OPACITY: [f32; 11] =
	[0.0, 0.304, 0.641, 0.862, 0.969, 1.0, 0.969, 0.862, 0.641, 0.304, 0.0];
/// The layers' brand tints, top first.
const LAYER_TINT: [[u8; 3]; 3] = [[0x38, 0xbd, 0xf8], [0x81, 0x8c, 0xf8], [0xc0, 0x84, 0xfc]];

/// A drawn spinner or shimmer: what is shown, to skip identical redraws.
#[derive(Default, PartialEq)]
struct Drawn {
	/// Style or mode.
	style: String,
	/// Label or text spans.
	spans: Vec<Span>,
	/// The label element (spinners).
	label: Option<NodeId>,
}

/// Draws `elapsed` node `node` into `el` and keeps its clock: in the format
/// a kind asked for it ([`reformat`]), else the one it was sent with.
fn elapsed(cx: &mut Cx<'_>, node: &Node, el: NodeId) {
	let p = Props(node.props());
	let sent = p.num("age").unwrap_or(0.0);
	// The age advanced by the screen clock since it arrived, so a redraw
	// for another prop keeps the count (and a countdown its end).
	#[expect(clippy::cast_precision_loss, reason = "ms ages far below 2^52")]
	let age = node
		.age_at(cx.env.surfaces.clock())
		.map_or(sent, |a| a as f64);
	let format = cx
		.st
		.clocks
		.formats
		.get(node.id())
		.copied()
		.unwrap_or_else(|| Format::parse(p.str("format")));
	let timer = Timer::new(cx.env.now, age, p.num("stopped"), format);
	let timer = if sent < 0.0 {
		timer.counting_down()
	} else {
		timer
	};
	elapsed_paint(cx.ui, el, &timer, cx.env.now);
	// Binding a new clock can reuse the old agent's element while its
	// ancestors move. Only ticks roll digits, never the previous clock.
	cx.ui.commit_text(el, &timer.text(cx.env.now));
	cx.ui.set_attr(el, "role", "timer");
	// A stopped timer's text never changes: written here, never ticked.
	if timer.stopped.is_some() {
		cx.st.clocks.timers.remove(node.id());
	} else {
		cx.st
			.clocks
			.timers
			.insert(node.id().to_owned(), (el, timer));
	}
}

/// Keeps the fast text mode and its recording boundary in sync when a timer
/// is bound or ticks across the tenths cutoff.
pub(crate) fn elapsed_paint(ui: &mut Document, el: NodeId, timer: &Timer, now: f64) {
	let fast = timer.fast(now);
	ui.toggle_class(el, "sf-fast", fast);
	ui.set_retention(
		el,
		if fast && timer.stopped.is_none() {
			Retention::FRAGMENT
		} else {
			Retention::NONE
		},
	);
}

/// Shows `elapsed` node `id` in `format` in place of the one it was sent
/// with (`None`: as sent again), now and on every redraw until asked
/// otherwise or the node goes: for a kind whose line has no room for the
/// sent form (the tray's tight cards, [`crate::tray`]).
pub(crate) fn reformat(cx: &mut Cx<'_>, id: &str, format: Option<Format>) {
	let was = match format {
		Some(f) => cx.st.clocks.formats.insert(id.to_owned(), f),
		None => cx.st.clocks.formats.remove(id),
	};
	if was == format {
		return;
	}
	let Some(node) = cx.doc().get(id).filter(|n| n.kind() == Kind::Elapsed) else {
		return;
	};
	let Some(el) = cx.st.nodes.get(id).map(|m| m.el) else {
		return;
	};
	elapsed(cx, node, el);
	// A running clock may now change sooner than the view last asked.
	let now = cx.ui.now;
	cx.ui.wake_at(now);
}

/// Builds or patches a motion node.
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	let p = Props(node.props());
	match node.kind() {
		Kind::Spinner => spinner(cx, node, p, m),
		Kind::Shimmer => shimmer(cx, node, p, m),
		Kind::Elapsed => elapsed(cx, node, m.el),
		Kind::Progress => progress(cx.ui, p, m),
		Kind::Rate => {
			let value = p.num("value").unwrap_or(0.0);
			let unit = p.str("unit").unwrap_or_default().to_owned();
			let now = cx.env.now;
			let rate = match cx.st.clocks.rates.get(node.id()) {
				Some((_, rate, ..)) if !pass.first => {
					let mut rate = *rate;
					rate.retarget(value, now);
					rate
				},
				_ => Rate::at(value, now),
			};
			let text = clock::rate_text(rate.value(now), &unit);
			cx.ui.set_frame_text(m.el, &text);
			cx.st
				.clocks
				.rates
				.insert(node.id().to_owned(), (m.el, rate, unit, false));
		},
		_ => {},
	}
}

/// Draws a spinner (see the module docs).
fn spinner(cx: &mut Cx<'_>, node: &Node, p: Props<'_>, m: &mut Mounted) {
	let style = indicator_style(cx.doc(), node, p, cx.st.look.fold_work);
	let spans = p.text("label");
	let ui = &mut *cx.ui;
	let el = m.el;
	let d = m.state::<Drawn>();
	if d.style != style || d.label.is_none() {
		ui.reconcile_children(
			el,
			[(el, style.to_owned(), ())],
			|ui, parent, style, _| indicator(ui, parent, style),
			|_, _, _, _| {},
		);
		if d.label.is_none() {
			let label = ui.create(Tag::Span);
			ui.add_class(label, "lbl");
			// Hidden until spans arrive, so an unlabeled spinner adds no gap.
			ui.add_class(label, "sf-hidden");
			ui.append(el, label);
			d.label = Some(label);
		}
		style.clone_into(&mut d.style);
	}
	if d.spans != spans
		&& let Some(label) = d.label
	{
		text::render(ui, label, &spans);
		ui.toggle_class(label, "sf-hidden", spans.is_empty());
		d.spans = spans;
	}
	if p.str("aria").is_none() {
		let name = text::plain(&d.spans);
		ui.set_attr(el, "role", "img");
		ui.set_attr(
			el,
			"aria-label",
			if name.is_empty() {
				tr!("motion.working").into_owned()
			} else {
				name
			},
		);
	}
}

/// The indicator `node` draws: its `style` (`braille` by default), except
/// that the starburst of a chat's working row is the Spindle `mark`, a
/// thought's (role `omp.thinking.spin`) a breathing `brain` under *Fold tool
/// calls* (`fold`), as the fold's thought lines read, and omp's connection
/// line's (role `omp.assistant.request.spin`) the packet `burst`.
fn indicator_style<'a>(doc: &SurfaceDocument, node: &Node, p: Props<'a>, fold: bool) -> &'a str {
	let style = p.str("style").unwrap_or("braille");
	let role = p.str("role");
	if style == "starburst" && in_working_row(doc, node) {
		"mark"
	} else if fold && role == Some("omp.thinking.spin") {
		"brain"
	} else if role == Some("omp.assistant.request.spin") {
		"burst"
	} else {
		style
	}
}

/// Whether `node` sits in a chat's working row (chat part `working`).
fn in_working_row(doc: &SurfaceDocument, node: &Node) -> bool {
	node
		.parent()
		.and_then(|id| doc.get(id))
		.is_some_and(|row| part::chat(row) == Some(Chat::Working))
}

/// Appends the indicator for spinner `style` to `el`.
fn indicator(ui: &mut Document, el: NodeId, style: &str) -> NodeId {
	let frames = match style {
		"dots" => {
			let dots = ui.create(Tag::Span);
			ui.add_class(dots, "sf-dots");
			ui.set_attr(dots, "aria-hidden", "true");
			for _ in 0..3 {
				let dot = ui.create(Tag::I);
				ui.append(dots, dot);
			}
			ui.append(el, dots);
			return dots;
		},
		"orbit" => {
			let ring = ui.create(Tag::Span);
			ui.add_class(ring, "sf-orbit");
			ui.set_attr(ring, "aria-hidden", "true");
			let dot = ui.create(Tag::I);
			ui.append(ring, dot);
			ui.append(el, ring);
			return ring;
		},
		"mark" => return mark(ui, el),
		"brain" => {
			let brain = ui.create(Tag::Span);
			ui.add_class(brain, "sf-brain");
			ui.set_attr(brain, "aria-hidden", "true");
			chips::append_icon(ui, brain, Icon::Brain);
			ui.append(el, brain);
			return brain;
		},
		"burst" => {
			let svg = ui.create(Tag::Svg);
			ui.add_class(svg, "sf-burst");
			ui.set_attr(svg, "viewBox", "0 0 16 16");
			ui.set_attr(svg, "aria-hidden", "true");
			for d in BURST {
				let path = ui.create(Tag::SvgElement(SvgElement::Path));
				ui.set_attr(path, "d", d);
				ui.append(svg, path);
			}
			ui.append(el, svg);
			return svg;
		},
		"starburst" => STARBURST,
		_ => BRAILLE,
	};
	let window = ui.create(Tag::Span);
	ui.add_class(window, "sf-spin");
	ui.add_class(window, style);
	ui.set_attr(window, "aria-hidden", "true");
	let strip = ui.create(Tag::Span);
	ui.add_class(strip, "strip");
	for frame in frames {
		let f = ui.create(Tag::Span);
		ui.append_text(f, frame);
		ui.append(strip, f);
	}
	ui.append(window, strip);
	ui.append(el, window);
	window
}

/// Appends the Spindle mark to `el`: a `span.sf-spindle` drawn by
/// [`paint_spindle`], starting in the current slot of the repaint grid.
fn mark(ui: &mut Document, el: NodeId) -> NodeId {
	let mark = ui.create(Tag::Span);
	ui.add_class(mark, "sf-spindle");
	ui.set_attr(mark, "aria-hidden", "true");
	let first_end = stencil_ui::anim::grid_after(ui.now, SPINDLE_HZ);
	ui.set_painted(mark, Spindle {
		first_end: Cell::new(Some(first_end)),
		placed:    Cell::new(None),
	});
	ui.append(el, mark);
	// Its repaint every loop frame records it alone.
	ui.set_retention(mark, Retention::FRAGMENT);
	mark
}

/// A Spindle mark's paint state.
struct Spindle {
	/// End of the loop's first frame on the document grid, `None` while still.
	first_end: Cell<Option<f64>>,
	/// Where the running mark last painted.
	placed:    Cell<Option<Placed>>,
}

impl Painted for Spindle {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		paint_spindle(self, cx);
	}

	/// Never culled: its antialiasing margin may reach past the box.
	fn ink(
		&self,
		_border_box: stencil_ui::PxRect<stencil_ui::LocalPx>,
	) -> Option<stencil_ui::PxRect<stencil_ui::LocalPx>> {
		None
	}
}

/// Where a running mark last painted, and the sub-pixel phase its frames
/// are drawn at.
#[derive(Clone, Copy)]
struct Placed {
	/// The view box's top-left, device px.
	at:    Vec2,
	/// When `at` last changed, ms.
	moved: f64,
	/// The quarter-pixel phase of its frames, device px.
	phase: Vec2,
}

impl Spindle {
	/// The running frame and the document tick at which to replace it. Use
	/// the same boundary for both: flooring `now` by the period separately
	/// can put the start one frame early at an exact tick (e.g. 1000 ms).
	fn frame(&self, now: f64) -> (u32, f64) {
		let end = stencil_ui::anim::grid_after(now, SPINDLE_HZ);
		let first = self.first_end.get().unwrap_or(end);
		self.first_end.set(Some(first));
		let t = (end - first).rem_euclid(SPINDLE_MS);
		#[expect(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "0..=SPINDLE_FRAMES"
		)]
		let f = (t / SPINDLE_FRAME_MS).round() as u32;
		(f % SPINDLE_FRAMES, end)
	}

	/// The quarter-pixel phase to draw the view box at device px `at` with,
	/// at `now`. A still mark, and a running one at rest for [`REST_MS`],
	/// draws at its own phase; a running one on the move keeps the phase it
	/// drew at, so its loop replays cached frames (landing on the whole
	/// device px nearest) instead of rasterizing a loop per phase it passes.
	fn phase(&self, at: Vec2, now: f64, running: bool) -> Vec2 {
		let own = at.map(quarter);
		if !running {
			self.placed.set(None);
			return own;
		}
		let placed = match self.placed.get() {
			None => Placed { at, moved: f64::NEG_INFINITY, phase: own },
			Some(p) if p.at.to_array().map(f32::to_bits) != at.to_array().map(f32::to_bits) => {
				Placed { at, moved: now, ..p }
			},
			Some(p) if now - p.moved >= REST_MS => Placed { phase: own, ..p },
			Some(p) => p,
		};
		self.placed.set(Some(placed));
		placed.phase
	}
}

/// The quarter-pixel phase of device px `v`: its fraction rounded to a
/// quarter, 0 where that rounds up to the next whole px.
fn quarter(v: f32) -> f32 {
	let q = ((v - v.floor()) * 4.0).round() / 4.0;
	if q >= 1.0 { 0.0 } else { q }
}

/// The raster cache key of loop `frame` in `color` at `k` device px per user
/// unit and sub-pixel `phase`.
fn frame_key(frame: u32, color: Rgba, k: f32, phase: Vec2) -> u64 {
	let mut h = stencil_hash::hasher();
	(
		"sf-spindle",
		frame,
		color.0.map(f32::to_bits),
		k.to_bits(),
		phase.to_array().map(f32::to_bits),
	)
		.hash(&mut h);
	h.finish()
}

/// Paints the Spindle mark into `cx.content` (its view box fit and centered)
/// in `currentColor`: the loop's frame since its start, asking for a repaint
/// when the next one is due, or its resting frame under `--sf-spindle: still`,
/// after which the loop restarts on the frame grid before the next running
/// paint.
///
/// Each of the loop's [`SPINDLE_FRAMES`] frames is rasterized once per
/// color, size and quarter-pixel phase into the paint raster cache; a running
/// mark then only replays them as one image per paint, moving or not
/// ([`Spindle::phase`]).
fn paint_spindle(spindle: &Spindle, cx: &mut PaintCx<'_>) {
	let r = cx.content.raw();
	let s = cx.scale;
	if r.w <= 0.0 || r.h <= 0.0 || s <= 0.0 {
		return;
	}
	let running = cx
		.style
		.var("--sf-spindle")
		.is_none_or(|v| v.trim() != "still");
	let frame = if running {
		let (frame, end) = spindle.frame(cx.now);
		if cx.in_view(cx.content) {
			cx.request_frame_at(end);
		}
		frame
	} else {
		spindle.first_end.set(None);
		0
	};
	let (vw, vh) = (SPINDLE_VIEW.w, SPINDLE_VIEW.h);
	// Device px per user unit.
	let k = (r.w / vw).min(r.h / vh) * s;
	// The view box's top-left in device px: a whole pixel plus a
	// quarter-pixel phase, so a mark keeps hitting the same rasters.
	let at = r
		.origin()
		.mul_add(Vec2::splat(s), Vec2::from(r.size() * s - SPINDLE_VIEW.size() * k) * 0.5);
	let phase = spindle.phase(at, cx.now, running);
	let d = (at - phase).round();
	// A pixel of margin around the view box for antialiasing.
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "small positive sizes"
	)]
	let size = [vw.mul_add(k, phase.x).ceil() as u32 + 2, vh.mul_add(k, phase.y).ceil() as u32 + 2];
	let color = cx.style.color(Property::Color);
	let t = f64::from(frame) * SPINDLE_FRAME_MS;
	let origin = phase + Vec2::ONE;
	let draw = |pix: &mut tiny_skia::PixmapMut<'_>| draw_spindle(pix, t, color, k, origin);
	let Some(image) = cx.raster_image(frame_key(frame, color, k, phase), size, &draw) else {
		return;
	};
	#[expect(clippy::cast_precision_loss, reason = "small pixel sizes")]
	let rect = gfx::Rect::from_origin_size(
		(d - Vec2::ONE) / s,
		gfx::Size::new(size[0] as f32, size[1] as f32) / s,
	);
	cx.scene
		.image(rect, gfx::Radii::ZERO, image, 1.0, gfx::Sampling::Linear);
}

/// Layer `i`'s turn (radians), ink and tint opacity `t` ms into the loop:
/// keyframes per tenth of its turn, linear between them, at rest for the last
/// 20% of its loop.
fn layer_at(t: f64, i: usize) -> (f32, f32, f32) {
	let tenth = (t - LAYER_LAG_MS[i]).rem_euclid(SPINDLE_MS) / SPINDLE_MS * 12.5;
	if tenth >= 10.0 {
		return (TURN_DEG[10].to_radians(), INK_OPACITY[10], TINT_OPACITY[10]);
	}
	#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "0..10")]
	let at = tenth as usize;
	#[expect(clippy::cast_possible_truncation, reason = "a fraction")]
	let f = tenth.fract() as f32;
	let lerp = |v: &[f32; 11]| (v[at + 1] - v[at]).mul_add(f, v[at]);
	(lerp(&TURN_DEG).to_radians(), lerp(&INK_OPACITY), lerp(&TINT_OPACITY))
}

/// The corners of the diamond centered at height `cy` turned by `a` radians
/// in its plane (unsquashed to a square, rotated, squashed back), user space.
fn diamond(cy: f32, a: f32) -> [Vec2; 4] {
	let (sin, cos) = a.sin_cos();
	[Vec2::new(50.0, 0.0), Vec2::new(0.0, 25.0), Vec2::new(-50.0, 0.0), Vec2::new(0.0, -25.0)].map(
		|p| {
			let y = 2.0 * p.y;
			Vec2::new(
				p.x.mul_add(cos, -y * sin) + 100.0,
				0.5f32.mul_add(p.x.mul_add(sin, y * cos), cy),
			)
		},
	)
}

/// Rasterizes the mark `t` ms into the loop with `ink` (straight RGBA) as
/// `currentColor`, `k` device px per user unit and the view box's top-left
/// at raster px `origin`.
///
/// Back to front: the pen; each layer's tint and then its ink, both under
/// the layer's unturned mask, so the 26-unit pen gap holds still while the
/// layer turns through it, which also knocks out every layer above, 8 units
/// clear, turned with it; the nib.
fn draw_spindle(pix: &mut tiny_skia::PixmapMut<'_>, t: f64, ink: Rgba, k: f32, origin: Vec2) {
	let px = |p: Vec2| (p - SPINDLE_VIEW.origin()).mul_add(Vec2::splat(k), origin);
	let solid = |[r, g, b]: [f32; 3], a: f32| {
		let mut paint = tiny_skia::Paint::default();
		if let Some(c) = tiny_skia::Color::from_rgba(r, g, b, a.clamp(0.0, 1.0)) {
			paint.set_color(c);
		}
		paint
	};
	let polygon = |pts: [Vec2; 4]| {
		let [first, rest @ ..] = pts.map(px);
		let mut b = tiny_skia::PathBuilder::new();
		b.move_to(first.x, first.y);
		for p in rest {
			b.line_to(p.x, p.y);
		}
		b.close();
		b.finish()
	};
	let id = tiny_skia::Transform::identity();
	let rgb = [ink.0[0], ink.0[1], ink.0[2]];
	let mut pen = tiny_skia::PathBuilder::new();
	let (pen_top, pen_bottom) = (px(Vec2::new(100.0, 30.0)), px(Vec2::new(100.0, 172.0)));
	pen.move_to(pen_top.x, pen_top.y);
	pen.line_to(pen_bottom.x, pen_bottom.y);
	if let Some(pen) = pen.finish() {
		let stroke = tiny_skia::Stroke {
			width: 12.0 * k,
			line_cap: tiny_skia::LineCap::Round,
			..tiny_skia::Stroke::default()
		};
		pix.stroke_path(&pen, &solid(rgb, ink.0[3]), &stroke, id, None);
	}
	let layers: [_; 3] = std::array::from_fn(|i| {
		let (a, ink, tint) = layer_at(t, i);
		(polygon(diamond(LAYER_CY[i], a)), ink, tint)
	});
	let black = solid([0.0; 3], 1.0);
	let knock = tiny_skia::Stroke {
		width: 16.0 * k,
		line_join: tiny_skia::LineJoin::Round,
		..tiny_skia::Stroke::default()
	};
	let (gap_lo, gap_hi) = (px(Vec2::new(87.0, 0.0)), px(Vec2::new(113.0, 200.0)));
	let gap = tiny_skia::Rect::from_ltrb(gap_lo.x, gap_lo.y, gap_hi.x, gap_hi.y)
		.map(tiny_skia::PathBuilder::from_rect);
	for (i, (shape, ink_op, tint_op)) in layers.iter().enumerate() {
		let Some(shape) = shape else {
			continue;
		};
		let Some(mut lum) = tiny_skia::Pixmap::new(pix.width(), pix.height()) else {
			return;
		};
		lum.fill(tiny_skia::Color::WHITE);
		if let Some(gap) = &gap {
			lum.fill_path(gap, &black, tiny_skia::FillRule::Winding, id, None);
		}
		for above in layers[..i].iter().filter_map(|(p, ..)| p.as_ref()) {
			lum.fill_path(above, &black, tiny_skia::FillRule::Winding, id, None);
			lum.stroke_path(above, &black, &knock, id, None);
		}
		let mask = tiny_skia::Mask::from_pixmap(lum.as_ref(), tiny_skia::MaskType::Luminance);
		let tint = LAYER_TINT[i].map(|c| f32::from(c) / 255.0);
		pix.fill_path(shape, &solid(tint, *tint_op), tiny_skia::FillRule::Winding, id, Some(&mask));
		pix.fill_path(
			shape,
			&solid(rgb, ink.0[3] * ink_op),
			tiny_skia::FillRule::Winding,
			id,
			Some(&mask),
		);
	}
	let nib_at = px(Vec2::new(100.0, 26.0));
	if let Some(nib) = tiny_skia::PathBuilder::from_circle(nib_at.x, nib_at.y, 14.0 * k) {
		pix.fill_path(&nib, &solid(rgb, ink.0[3]), tiny_skia::FillRule::Winding, id, None);
	}
}

/// Draws a shimmer label: its token spans inside one sweep, the palette as
/// `--sh-lo`/`--sh-mid`/`--sh-hi`; in omp's working row, into a fragment of
/// its own (see the module docs).
fn shimmer(cx: &mut Cx<'_>, node: &Node, p: Props<'_>, m: &mut Mounted) {
	let spans = p.spans_or_text();
	let mode = if p.str("mode") == Some("kitt") {
		"kitt"
	} else {
		"classic"
	};
	let working = in_working_row(cx.doc(), node);
	let ui = &mut *cx.ui;
	let el = m.el;
	let retention = if working {
		Retention::FRAGMENT
	} else {
		Retention::NONE
	};
	ui.set_retention(el, retention);
	ui.toggle_class(el, "kitt", mode == "kitt");
	if let Some(palette) = p.obj("palette") {
		for (key, var) in [("low", "--sh-lo"), ("mid", "--sh-mid"), ("high", "--sh-hi")] {
			// The first span token, when it names a color (`strong` doesn't).
			let text = palette
				.str(key)
				.and_then(|t| tokens::span_classes(t).first().copied())
				.and_then(tokens::fill_color)
				.unwrap_or("initial");
			ui.style(el).var(var, text);
		}
	}
	let d = m.state::<Drawn>();
	if d.spans == spans && d.style == mode {
		return;
	}
	// A new label where the CSS asks for a swap (omp's working intent): the
	// old text stays over the new while it leaves.
	let swapped = !d.spans.is_empty() && d.style == mode && view::swap_text(ui, el);
	if !swapped {
		for c in ui.children(el).to_vec() {
			if ui.node(c).pseudo.is_none() {
				ui.remove(c);
			}
		}
	}
	let sweep = ui.create(Tag::Span);
	text::effect(ui, sweep, "shimmer");
	for span in &spans {
		let holder = ui.create(Tag::Span);
		for class in tokens::span_classes(&span.s) {
			ui.add_class(holder, tokens::class(class));
		}
		ui.append_text(holder, &span.t);
		ui.append(sweep, holder);
	}
	ui.append(el, sweep);
	ui.set_attr(el, "aria-label", text::plain(&spans));
	d.spans = spans;
	mode.clone_into(&mut d.style);
}

/// Draws a progress bar.
fn progress(ui: &mut Document, p: Props<'_>, m: &mut Mounted) {
	let el = m.el;
	let d = m.state::<Progress>();
	let (fill, label) = if let (Some(fill), Some(label)) = (d.fill, d.label) {
		(fill, label)
	} else {
		let track = ui.create(Tag::Div);
		ui.add_class(track, "track");
		let fill = ui.create(Tag::Div);
		ui.add_class(fill, "fill");
		ui.append(track, fill);
		ui.append(el, track);
		let label = ui.create(Tag::Span);
		ui.add_class(label, "lbl");
		ui.append(el, label);
		ui.set_attr(el, "role", "progressbar");
		ui.set_attr(el, "aria-valuemin", "0");
		ui.set_attr(el, "aria-valuemax", "100");
		d.fill = Some(fill);
		d.label = Some(label);
		(fill, label)
	};
	if let Some(v) = p.num("value") {
		let pct = (v.clamp(0.0, 1.0) * 100.0).round();
		ui.remove_class(el, "indeterminate");
		ui.style(fill).var("--v", pct / 100.0);
		ui.set_attr(el, "aria-valuenow", format!("{pct}"));
	} else {
		ui.add_class(el, "indeterminate");
		ui.remove_attr(el, "aria-valuenow");
	}
	let spans = p.text("label");
	text::render(ui, label, &spans);
	ui.toggle_class(label, "sf-hidden", spans.is_empty());
}

/// A drawn progress bar's parts.
#[derive(Default)]
struct Progress {
	/// The fill.
	fill:  Option<NodeId>,
	/// The label.
	label: Option<NodeId>,
}

#[cfg(test)]
mod tests {
	use std::cell::Cell;

	use stencil_hash::HashSet;
	use stencil_math::Vec2;
	use stencil_ui::color::Rgba;

	use super::{REST_MS, SPINDLE_FRAMES, SPINDLE_MS, Spindle, frame_key, quarter};

	#[test]
	fn spindle_starting_on_a_tick_shows_frame_zero_and_keeps_the_grid() {
		let spindle = Spindle { first_end: Cell::new(None), placed: Cell::new(None) };
		assert_eq!(spindle.frame(1000.0), (0, 31_000.0 / 30.0));
		assert_eq!(spindle.frame(1042.0), (1, 16_000.0 / 15.0));
		assert_eq!(spindle.frame(2200.0), (0, 67_000.0 / 30.0));
	}

	/// A running mark moving by fractions of a device px (a rubber band
	/// following wheel steps at half the paint rate) rasterizes one loop's
	/// frames and replays them from the cache in the next loop; at rest it
	/// draws at its own quarter-pixel phase again.
	#[test]
	fn a_moving_spindle_replays_its_first_loop() {
		let spindle = Spindle { first_end: Cell::new(None), placed: Cell::new(None) };
		let (color, k) = (Rgba([0.9, 0.9, 0.9, 1.0]), 0.25);
		let x = 40.25;
		let mut y = 300.5_f32;
		let mut keys = HashSet::default();
		let mut misses = (0, 0);
		let mut now = 0.0;
		for i in 0..2 * SPINDLE_FRAMES {
			now = f64::from(i) * SPINDLE_MS / f64::from(SPINDLE_FRAMES);
			if i % 2 == 1 {
				y += 0.37;
			}
			let phase = spindle.phase(Vec2::new(x, y), now, true);
			if keys.insert(frame_key(spindle.frame(now).0, color, k, phase)) {
				if i < SPINDLE_FRAMES {
					misses.0 += 1;
				} else {
					misses.1 += 1;
				}
			}
		}
		assert_eq!(misses, (SPINDLE_FRAMES, 0), "one loop of rasters, then replays");
		assert_eq!(
			spindle.phase(Vec2::new(x, y), now + 1.0, true),
			Vec2::new(0.25, 0.5),
			"moving keeps its phase"
		);
		assert_eq!(
			spindle.phase(Vec2::new(x, y), now + REST_MS + 1.0, true),
			Vec2::new(quarter(x), quarter(y)),
			"at rest, its own phase"
		);
	}

	/// A running Spindle scrolled outside its clipping viewport stops asking
	/// for 30 Hz paint wakes, and resumes immediately once scrolled back in.
	#[test]
	fn clipped_spindle_stops_requesting_wakes_and_resumes_when_in_view() {
		use stencil_ui::{Document, Tag, gfx};

		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut ui = Document::new();
		let errors = ui.add_sheet(
			"spindle.css",
			"body{margin:0}
			.clip{position:relative;width:80px;height:40px;overflow:hidden}
			.mark{position:absolute;left:8px;top:200px;width:16px;height:16px;color:#fff}",
		);
		assert!(errors.is_empty(), "{errors:?}");
		ui.set_viewport(120.0, 120.0, 1.0);
		let body = ui.body();
		let clip = ui.create(Tag::Div);
		ui.add_class(clip, "clip");
		ui.append(body, clip);
		let mark = ui.create(Tag::Span);
		ui.add_class(mark, "mark");
		ui.append(clip, mark);
		ui.set_painted(mark, Spindle { first_end: Cell::new(None), placed: Cell::new(None) });

		// Off-screen inside the overflow:hidden clip: no frame wake requested.
		ui.update(0.0);
		ui.scene(&gpu, &mut renderer);
		assert_eq!(
			ui.next_timer_due(),
			None,
			"clipped running spindle must not schedule 30 Hz paint wakes"
		);

		// Scrolling / moving it into view resumes spindle wakes immediately.
		ui.style(mark).text(stencil_ui::css::Property::Top, "8px");
		ui.update(100.0);
		ui.scene(&gpu, &mut renderer);
		assert!(
			ui.next_timer_due().is_some(),
			"spindle scrolled back into view must resume requesting wakes"
		);
	}
}
