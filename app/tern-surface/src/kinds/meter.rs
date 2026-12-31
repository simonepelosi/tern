//! `meter` (`docs/src/elements/motion.md`): a value, or stacked parts,
//! drawn as a bar, a ring, a block grid or a wave — the context segment,
//! usage windows, agent context bars, omp's call panel.
//!
//! The level ([`level`]) comes from `thresholds` (`warn`, `bad`) and tints
//! the fill unless the node sets its own `tone`. `marks` are ticks on the
//! track (the auto-compaction threshold); a bar mark with an `icon` carries
//! it on the track, which breaks for it (a mask on the rail and fills, half
//! `--sf-mt-gap` either side, [`gap_mask`]); a mark with an `act` sends it
//! when clicked, in place of the meter's own click. `parts` replace the single
//! fill and take the color a span of their token draws in
//! ([`tokens::fill_color`]). `label` reads the value, `total` the whole (a
//! context window's `200K`). On first show the fill grows from zero
//! (`meter-fill`, .6s); later values ease (.4s, CSS). A block grid with `steps`
//! is one row of that many cells (`data-steps`: the effort meter omp sends
//! terminals without the `effort` kind, `▮▮▮▯`), else 10 columns by the size's
//! rows. A wave is a row of bars painted in its own fragment ([`Wave`]): they
//! swing with the level on the document clock.
//!
//! DOM: `div.sf-meter[data-style][data-size][data-level](role=meter) >
//! [div.sf-mt-track[.gapped] > [div.sf-mt-rail], (div.sf-mt-fill |
//! div.sf-mt-part…), div.sf-mt-mark[.icon][.sf-act]…]
//! | svg.sf-mt-ring > [circle.track, circle.arc…, line.mark…]
//! | div.sf-mt-blocks > i…
//! | span.sf-mt-wave` then `span.sf-mt-lbl`, `span.sf-mt-total`.

use std::{f32::consts::PI, fmt::Write as _};

use serde_json::Value;
use stencil_kit::components::meter::{
	self as geometry, MeterSize, block_cells, block_counts, gap_mask, ring_mark,
};
use stencil_term::Node;
use stencil_ui::{
	Document, EventKind, NodeId, PaintCx, Painted, Retention, SvgElement, Tag,
	anim::{Keyframe, Timing},
	css::{CssList, Length, Property, Value as CssValue},
	gfx,
};
use tern_icons::Icon;

use crate::{
	icons,
	kinds::chips,
	props::Props,
	text::{self, Span},
	tokens,
	view::{Cx, Mounted, Pass, State, run_action},
};

/// Duration of the first fill, in ms (`meter-fill`).
const FILL_MS: f64 = 600.0;
/// Ring radius in the 16-unit view box (stroke 2 stays inside).
const RING_R: f64 = 6.5;
/// Most cells a stepped block grid takes.
const MAX_STEPS: usize = 20;
/// One step of a wave's swing, ms: the frame of the terminal's call
/// spectrum (omp's `omp.app.live` look), so both move alike.
const WAVE_FRAME_MS: f64 = 80.0;
/// How fast a wave's drawn level follows the sent one (time constant, ms).
const WAVE_EASE_MS: f64 = 90.0;
/// Swinging waves wake on the same grid as paced repaints.
const WAVE_REPAINT_HZ: f64 = 30.0;
/// A drawn level at or below this is silence: dots, and no more frames.
const WAVE_REST: f32 = 0.002;
/// Maximum static waveform peaks accepted on a `wave` meter.
const MAX_WAVE_PEAKS: usize = 512;

/// How a meter is drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Style {
	/// A 4/6/10px track.
	#[default]
	Bar,
	/// A 12/16/24px ring.
	Ring,
	/// A grid of 8px squares.
	Blocks,
	/// Painted bars swinging with the level, 16/28/44px tall ([`Wave`]).
	Wave,
}

impl Style {
	fn parse(s: Option<&str>) -> Self {
		match s {
			Some("ring") => Self::Ring,
			Some("blocks") => Self::Blocks,
			Some("wave") => Self::Wave,
			_ => Self::Bar,
		}
	}

	const fn name(self) -> &'static str {
		match self {
			Self::Bar => "bar",
			Self::Ring => "ring",
			Self::Blocks => "blocks",
			Self::Wave => "wave",
		}
	}
}

/// One stacked part.
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
	/// Share of the whole, 0–1.
	pub value: f64,
	/// omp theme token for its color.
	pub token: String,
	/// Tooltip label.
	pub label: String,
	/// Cross-hatched (reserved, estimated).
	pub hatch: bool,
}

/// One tick on the track.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
	/// Position, 0–1.
	pub at:    f64,
	/// Tone name.
	pub tone:  String,
	/// Tooltip.
	pub title: String,
	/// Drawn on a bar's track, which breaks for it.
	pub icon:  Option<Icon>,
	/// Sent on a click on a bar's mark, in place of the meter's own click.
	pub act:   Option<String>,
}

/// What a meter shows (compared before redrawing).
#[derive(Clone, Debug, Default, PartialEq)]
struct Drawn {
	style: Style,
	size:  String,
	/// Cells of a stepped block grid.
	steps: Option<usize>,
	parts: Vec<Part>,
	marks: Vec<Mark>,
	/// Static normalized 0–1 waveform peaks for `Style::Wave`.
	peaks: Vec<f32>,
	label: Vec<Span>,
	total: Vec<Span>,
}

/// Normalized 0–1 waveform peaks from a `peaks` array prop.
fn wave_peaks(raw: &[Value]) -> Vec<f32> {
	raw.iter()
		.take(MAX_WAVE_PEAKS)
		.filter_map(|v| {
			let n = v.as_f64()?;
			#[expect(clippy::cast_possible_truncation, reason = "clamped 0–1 waveform amplitude")]
			n.is_finite().then_some(n.clamp(0.0, 1.0) as f32)
		})
		.collect()
}

/// A drawn meter.
#[derive(Default)]
struct Meter {
	/// Structure drawn (style, parts count, marks): rebuilt when it changes.
	drawn:     Option<Drawn>,
	/// The fill-bearing elements, one per part (a single fill without parts).
	fills:     Vec<NodeId>,
	/// Label holder.
	label:     Option<NodeId>,
	/// Total holder.
	total:     Option<NodeId>,
	/// Number of block cells drawn.
	cells:     Vec<NodeId>,
	/// A wave's painted bars.
	wave:      Option<NodeId>,
	/// Generation counter for `rebuild`.
	build_seq: u64,
	/// Whether the click handler of acting marks is bound ([`bind_mark_acts`]).
	acts:      bool,
}

/// The threshold level as the surface's `data-level` attribute.
pub fn level(value: Option<f64>, warn: Option<f64>, bad: Option<f64>) -> Option<&'static str> {
	geometry::level(value, warn, bad).map(|level| level.as_str())
}

/// Surface's size attribute as a kit meter size.
fn meter_size(size: &str) -> MeterSize {
	match size {
		"sm" => MeterSize::Small,
		"lg" => MeterSize::Large,
		_ => MeterSize::Medium,
	}
}

/// The parts a meter fills: its `parts` (clamped so they sum to at most 1),
/// else one part of `value`.
pub fn parts(value: Option<f64>, raw: &[Value]) -> Vec<Part> {
	if raw.is_empty() {
		return vec![Part {
			value: value.unwrap_or(0.0).clamp(0.0, 1.0),
			token: String::new(),
			label: String::new(),
			hatch: false,
		}];
	}
	let mut left = 1.0_f64;
	raw.iter()
		.filter_map(Value::as_object)
		.map(|o| {
			let p = Props(o);
			let v = p.num("value").unwrap_or(0.0).clamp(0.0, left);
			left -= v;
			Part {
				value: v,
				token: p.str("token").unwrap_or_default().to_owned(),
				label: p.str("label").unwrap_or_default().to_owned(),
				hatch: p.flag("hatch"),
			}
		})
		.collect()
}

/// The tooltip a meter without a `title` shows: its labeled parts and
/// their shares (`used 42% · cache 8%`), empty when none is labeled.
pub fn tip(parts: &[Part]) -> String {
	let mut tip = String::new();
	for part in parts.iter().filter(|p| !p.label.is_empty()) {
		let _ = write!(
			tip,
			"{}{} {:.0}%",
			if tip.is_empty() { "" } else { " · " },
			part.label,
			part.value * 100.0
		);
	}
	tip
}

/// Builds or patches a `meter`.
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, _pass: Pass) {
	let p = Props(node.props());
	let value = p.num("value");
	let th = p.obj("thresholds");
	let lvl = level(value, th.and_then(|t| t.num("warn")), th.and_then(|t| t.num("bad")));
	let next = Drawn {
		style: Style::parse(p.str("style")),
		size:  p
			.str("size")
			.filter(|s| matches!(*s, "sm" | "md" | "lg"))
			.unwrap_or("sm")
			.to_owned(),
		steps: p.count("steps").filter(|n| (1..=MAX_STEPS).contains(n)),
		parts: parts(value, p.arr("parts")),
		marks: p
			.arr("marks")
			.iter()
			.filter_map(Value::as_object)
			.filter_map(|o| {
				let p = Props(o);
				Some(Mark {
					at:    p.num("at")?.clamp(0.0, 1.0),
					tone:  p.tone().unwrap_or_default().to_owned(),
					title: p.str("title").unwrap_or_default().to_owned(),
					icon:  p.str("icon").and_then(icons::named),
					act:   p.str("act").map(str::to_owned),
				})
			})
			.collect(),
		peaks: wave_peaks(p.arr("peaks")),
		label: p.text("label"),
		total: p.text("total"),
	};
	if next.style == Style::Bar && next.marks.iter().any(|mark| mark.act.is_some()) {
		bind_mark_acts(cx, node, m);
	}
	let ui = &mut *cx.ui;
	let el = m.el;
	ui.set_attr(el, "role", "meter");
	ui.set_attr(el, "aria-valuemin", "0");
	ui.set_attr(el, "aria-valuemax", "100");
	let total: f64 = next.parts.iter().map(|p| p.value).sum();
	if let Some(v) = value.or_else(|| (!p.arr("parts").is_empty()).then_some(total)) {
		let pct = (v.clamp(0.0, 1.0) * 100.0).round();
		ui.set_attr(el, "aria-valuenow", format!("{pct}"));
		// The value (0–1) for sheets that redraw the meter (a chat
		// style's bar in place of the ring).
		ui.style(el).var("--sf-meter", v.clamp(0.0, 1.0));
		ui.remove_class(el, "unknown");
	} else {
		ui.remove_attr(el, "aria-valuenow");
		ui.add_class(el, "unknown");
	}
	match lvl {
		Some(l) => ui.set_attr(el, "data-level", l),
		None => ui.remove_attr(el, "data-level"),
	}
	if p.str("title").is_none() {
		let tip = tip(&next.parts);
		if tip.is_empty() {
			ui.remove_attr(el, "title");
		} else {
			ui.set_attr(el, "title", tip);
		}
	}
	let st = m.state::<Meter>();
	let first = st.drawn.is_none();
	let rebuild = st.drawn.as_ref().is_none_or(|d| {
		d.style != next.style
			|| d.size != next.size
			|| d.steps != next.steps
			|| d.marks != next.marks
			|| d.parts.len() != next.parts.len()
			|| d
				.parts
				.iter()
				.zip(&next.parts)
				.any(|(a, b)| a.token != b.token || a.hatch != b.hatch || a.label != b.label)
	});
	if rebuild {
		st.build_seq = st.build_seq.wrapping_add(1);
		let seq = st.build_seq;
		ui.set_attr(el, "data-style", next.style.name());
		ui.set_attr(el, "data-size", next.size.clone());
		match next.steps {
			Some(n) => ui.set_attr(el, "data-steps", n.to_string()),
			None => ui.remove_attr(el, "data-steps"),
		}
		st.cells.clear();
		st.wave = None;
		let staging = ui.create(Tag::Div);
		st.fills = match next.style {
			Style::Bar => build_bar(ui, staging, &next.parts, &next.marks),
			Style::Ring => build_ring(ui, staging, &next),
			Style::Blocks => {
				let grid = ui.create(Tag::Div);
				ui.add_class(grid, "sf-mt-blocks");
				for _ in 0..next
					.steps
					.unwrap_or_else(|| block_cells(meter_size(&next.size)))
				{
					let cell = ui.create(Tag::I);
					ui.append(grid, cell);
					st.cells.push(cell);
				}
				ui.append(staging, grid);
				Vec::new()
			},
			Style::Wave => {
				let wave = ui.create(Tag::Span);
				ui.add_class(wave, "sf-mt-wave");
				ui.set_attr(wave, "aria-hidden", "true");
				ui.set_painted(wave, Wave::default());
				// Its repaint every swing frame records it alone.
				ui.set_retention(wave, Retention::FRAGMENT);
				ui.append(staging, wave);
				st.wave = Some(wave);
				Vec::new()
			},
		};
		let mut children = ui.children(staging).to_vec();
		for &c in &children {
			ui.detach(c);
		}
		ui.remove(staging);
		let label = ui.create(Tag::Span);
		ui.add_class(label, "sf-mt-lbl");
		st.label = Some(label);
		let total = ui.create(Tag::Span);
		ui.add_class(total, "sf-mt-total");
		st.total = Some(total);
		children.extend([label, total]);
		#[derive(Clone, Copy, PartialEq, Eq, Hash)]
		struct MeterPart(u64, usize);
		ui.reconcile_children(
			el,
			children
				.into_iter()
				.enumerate()
				.map(|(i, c)| (el, MeterPart(seq, i), c)),
			|doc, parent, _, &child| {
				doc.append(parent, child);
				child
			},
			|_, _, _, _| {},
		);
	}
	if rebuild
		|| st
			.drawn
			.as_ref()
			.is_none_or(|d| d.parts != next.parts || d.peaks != next.peaks)
	{
		match next.style {
			Style::Bar => {
				fill_bar(ui, &st.fills, &next.parts, first);
				gap_fills(ui, &st.fills, &next.parts, &next.marks);
			},
			Style::Ring => fill_ring(ui, &st.fills, &next.parts, first),
			Style::Blocks => fill_blocks(ui, &st.cells, &next.parts),
			Style::Wave => {
				if let Some(wave) = st.wave {
					#[expect(clippy::cast_possible_truncation, reason = "a level, 0–1")]
					let level = total as f32;
					let now = ui.now;
					let next_peaks = next.peaks.clone();
					ui.update_painted::<Wave, _>(wave, |w| {
						w.set_peaks(next_peaks);
						if w.peaks.is_empty() {
							w.send(level, now);
						}
					});
				}
			},
		}
	}
	if let Some(label) = st.label
		&& st.drawn.as_ref().is_none_or(|d| d.label != next.label)
	{
		text::render(ui, label, &next.label);
		ui.toggle_class(label, "sf-hidden", next.label.is_empty());
	}
	if let Some(total) = st.total
		&& st.drawn.as_ref().is_none_or(|d| d.total != next.total)
	{
		text::render(ui, total, &next.total);
		ui.toggle_class(total, "sf-hidden", next.total.is_empty());
	}
	st.drawn = Some(next);
}

/// The color of part `part` as a CSS value, when it names a token.
fn part_color(part: &Part) -> Option<&'static str> {
	(!part.token.is_empty() && !part.is_gap())
		.then(|| tokens::fill_color(&part.token))
		.flatten()
}

impl Part {
	/// A `token:"track"` part keeps its share and place but draws as the
	/// empty track (free space before a trailing reserved part).
	fn is_gap(&self) -> bool {
		self.token == "track"
	}
}

/// Builds a bar: the track with one element per part, then the marks (a
/// table's meter cells draw theirs with it too, `kinds::data`).
pub(crate) fn build_bar(
	ui: &mut Document,
	el: NodeId,
	parts: &[Part],
	marks: &[Mark],
) -> Vec<NodeId> {
	let track = ui.create(Tag::Div);
	ui.add_class(track, "sf-mt-track");
	if let Some(mask) = icon_mask(marks, 0.0, 1.0) {
		// The rail draws the track's line so the mask spares the marks.
		ui.add_class(track, "gapped");
		let rail = ui.create(Tag::Div);
		ui.add_class(rail, "sf-mt-rail");
		ui.style(rail).bind(Property::MaskImage, mask);
		ui.append(track, rail);
	}
	let mut fills = Vec::with_capacity(parts.len());
	for (i, part) in parts.iter().enumerate() {
		let f = ui.create(Tag::Div);
		ui.toggle_class(f, "first", i == 0);
		ui.toggle_class(f, "last", i + 1 == parts.len());
		ui.add_class(
			f,
			if parts.len() > 1 || !part.token.is_empty() {
				"sf-mt-part"
			} else {
				"sf-mt-fill"
			},
		);
		ui.toggle_class(f, "hatch", part.hatch);
		ui.toggle_class(f, "gap", part.is_gap());
		if let Some(color) = part_color(part) {
			ui.style(f).text(Property::BackgroundColor, color);
		}
		if !part.label.is_empty() {
			ui.set_attr(f, "title", part.label.clone());
		}
		ui.append(track, f);
		fills.push(f);
	}
	for mark in marks {
		let t = ui.create(Tag::Div);
		ui.add_class(t, "sf-mt-mark");
		#[expect(clippy::cast_possible_truncation, reason = "a CSS percentage")]
		let left = Length::Percent((mark.at * 100.0) as f32);
		ui.style(t).set(Property::Left, left);
		if !mark.tone.is_empty() {
			ui.set_attr(t, "data-tone", mark.tone.clone());
		}
		if !mark.title.is_empty() {
			ui.set_attr(t, "title", mark.title.clone());
		}
		if let Some(icon) = mark.icon {
			ui.add_class(t, "icon");
			chips::append_icon(ui, t, icon);
		}
		if let Some(act) = &mark.act {
			ui.add_class(t, "sf-act");
			ui.set_attr(t, "role", "button");
			ui.set_attr(t, "data-act", act.clone());
		}
		ui.append(track, t);
	}
	ui.append(el, track);
	fills
}

/// Binds meter `m`'s click on a mark carrying an `act` (`data-act`, from
/// [`build_bar`]): it sends that act and skips the meter's own click
/// (omp's queued compaction, which a click on its mark cancels). Bound once,
/// in the capture phase, so it runs before the meter's `actions`.
fn bind_mark_acts(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	let st = m.state::<Meter>();
	if st.acts {
		return;
	}
	st.acts = true;
	let (el, id) = (m.el, node.id().to_owned());
	cx.on_capture(el, EventKind::Click, move |st: &mut State, ui, ev| {
		let Some(act) = std::iter::once(ev.target)
			.chain(ui.ancestors(ev.target))
			.take_while(|&at| at != el)
			.find_map(|at| {
				ui.attr(at, "data-act")
					.and_then(|v| v.text())
					.map(|v| v.into_owned())
			})
		else {
			return;
		};
		ev.stop();
		run_action(st, ui, &id, &act, ev);
	});
}

/// Break the rail or a part for the marks carrying icons.
fn icon_mask(marks: &[Mark], from: f64, span: f64) -> Option<impl stencil_ui::css::Binding> {
	let gaps = marks.iter().filter(|m| m.icon.is_some()).map(|m| m.at);
	gap_mask(gaps, from, span, "--sf-mt-gap", Length::Px(14.0))
}

/// Breaks the fills for the icon marks, each in its own coordinates.
fn gap_fills(ui: &mut Document, fills: &[NodeId], parts: &[Part], marks: &[Mark]) {
	if !marks.iter().any(|m| m.icon.is_some()) {
		return;
	}
	let mut at = 0.0;
	for (&f, part) in fills.iter().zip(parts) {
		if let Some(mask) = icon_mask(marks, at, part.value) {
			ui.style(f).bind(Property::MaskImage, mask);
		} else {
			ui.style(f).clear(Property::MaskImage);
		}
		at += part.value;
	}
}

/// Positions the bar's parts side by side (growing from zero on `grow`).
pub(crate) fn fill_bar(ui: &mut Document, fills: &[NodeId], parts: &[Part], grow: bool) {
	let mut at = 0.0;
	for (&f, part) in fills.iter().zip(parts) {
		#[expect(clippy::cast_possible_truncation, reason = "CSS percentages")]
		let (left, width) =
			(Length::Percent((at * 100.0) as f32), Length::Percent((part.value * 100.0) as f32));
		ui.style(f)
			.set(Property::Left, left)
			.set(Property::Width, width.clone());
		if grow {
			ui.animate(
				f,
				vec![
					Keyframe::new().set(Property::Width, Length::Percent(0.0)),
					Keyframe::new().set(Property::Width, width),
				],
				timing(),
			);
		}
		at += part.value;
	}
}

/// Builds a ring: the track circle, one arc per part and the marks as short
/// radial ticks.
fn build_ring(ui: &mut Document, el: NodeId, d: &Drawn) -> Vec<NodeId> {
	let svg = ui.create(Tag::Svg);
	ui.add_class(svg, "sf-mt-ring");
	ui.set_attr(svg, "viewBox", "0 0 16 16");
	ui.set_attr(svg, "aria-hidden", "true");
	let track = circle(ui, "track");
	ui.append(svg, track);
	let mut fills = Vec::with_capacity(d.parts.len());
	for part in &d.parts {
		let arc = circle(ui, "arc");
		ui.set_attr(arc, "pathLength", 1.0);
		ui.set_attr(arc, "transform", "rotate(-90 8 8)");
		ui.toggle_class(arc, "gap", part.is_gap());
		if let Some(color) = part_color(part) {
			ui.style(arc).text(Property::Stroke, color);
		}
		ui.append(svg, arc);
		fills.push(arc);
	}
	for mark in &d.marks {
		let (a, b) = ring_mark(mark.at, 8.0, 8.0, RING_R - 2.2, RING_R + 1.6);
		let (x1, y1) = (a.x, a.y);
		let (x2, y2) = (b.x, b.y);
		let line = ui.create(Tag::SvgElement(SvgElement::Line));
		ui.add_class(line, "mark");
		ui.set_attr(line, "x1", x1);
		ui.set_attr(line, "y1", y1);
		ui.set_attr(line, "x2", x2);
		ui.set_attr(line, "y2", y2);
		if !mark.tone.is_empty() {
			ui.set_attr(line, "data-tone", mark.tone.clone());
		}
		ui.append(svg, line);
	}
	ui.append(el, svg);
	fills
}

/// Appends a lone ring filled to `value` (0–1) to `parent`, for rows that
/// draw a meter inline rather than mounting the kind (an agent row's `done`).
pub(crate) fn inline_ring(ui: &mut Document, parent: NodeId, value: f64) {
	let value = value.clamp(0.0, 1.0);
	let svg = ui.create(Tag::Svg);
	ui.add_class(svg, "sf-mt-ring");
	ui.set_attr(svg, "viewBox", "0 0 16 16");
	ui.set_attr(svg, "aria-hidden", "true");
	let track = circle(ui, "track");
	ui.append(svg, track);
	let arc = circle(ui, "arc");
	ui.set_attr(arc, "pathLength", 1.0);
	ui.set_attr(arc, "transform", "rotate(-90 8 8)");
	#[expect(clippy::cast_possible_truncation, reason = "a dash length")]
	set_arc(ui, arc, value as f32, false);
	ui.toggle_class(arc, "sf-hidden", value <= 0.0);
	ui.append(svg, arc);
	ui.append(parent, svg);
}

/// A ring circle of class `class`.
fn circle(ui: &mut Document, class: &str) -> NodeId {
	let c = ui.create(Tag::SvgElement(SvgElement::Circle));
	ui.add_class(c, class);
	ui.set_attr(c, "cx", 8.0);
	ui.set_attr(c, "cy", 8.0);
	ui.set_attr(c, "r", RING_R);
	c
}

/// Reveal a fraction of a unit-length path, optionally sweeping in from zero.
pub(crate) fn set_arc(ui: &mut Document, arc: NodeId, fraction: f32, grow: bool) {
	const EMPTY: &[Length] = &[Length::ZERO, Length::Px(1.0)];
	let dash = || CssValue::Dashes([Length::Px(fraction), Length::Px(1.0)].into());
	ui.style(arc).set(Property::StrokeDasharray, dash());
	if grow {
		let empty = CssValue::Dashes(CssList::Static(EMPTY));
		ui.animate(
			arc,
			vec![
				Keyframe::new().set(Property::StrokeDasharray, empty),
				Keyframe::new().set(Property::StrokeDasharray, dash()),
			],
			timing(),
		);
	}
}

/// Sets the ring's arcs end to end (sweeping from zero on `grow`).
fn fill_ring(ui: &mut Document, arcs: &[NodeId], parts: &[Part], grow: bool) {
	let mut at = 0.0;
	for (&arc, part) in arcs.iter().zip(parts) {
		#[expect(clippy::cast_possible_truncation, reason = "a dash length")]
		set_arc(ui, arc, part.value as f32, grow);
		ui.style(arc).set(Property::StrokeDashoffset, -at);
		ui.toggle_class(arc, "sf-hidden", part.value <= 0.0);
		at += part.value;
	}
}

/// Colors the block grid's cells part by part; the rest stay empty.
fn fill_blocks(ui: &mut Document, cells: &[NodeId], parts: &[Part]) {
	let counts = block_counts(parts, cells.len(), |part| part.value);
	let mut it = cells.iter();
	for (part, n) in parts.iter().zip(counts) {
		let color = part_color(part);
		for &cell in it.by_ref().take(n) {
			ui.toggle_class(cell, "on", !part.is_gap());
			ui.toggle_class(cell, "hatch", part.hatch && !part.is_gap());
			let mut style = ui.style(cell);
			match color {
				Some(c) => style.text(Property::BackgroundColor, c),
				None => style.clear(Property::BackgroundColor),
			};
			if part.label.is_empty() {
				ui.remove_attr(cell, "title");
			} else {
				ui.set_attr(cell, "title", part.label.clone());
			}
		}
	}
	for &cell in it {
		ui.remove_class(cell, "on");
		ui.remove_class(cell, "hatch");
		ui.style(cell).clear(Property::BackgroundColor);
		ui.remove_attr(cell, "title");
	}
}

/// Default waveform silhouette used when an audio attachment carries no decoded
/// peaks yet.
const FALLBACK_PEAKS: [f32; 16] =
	[0.18, 0.34, 0.56, 0.42, 0.78, 0.94, 0.62, 0.38, 0.72, 0.88, 0.54, 0.32, 0.64, 0.48, 0.28, 0.16];

/// A `wave` meter's bars ([`Style::Wave`]), painted in `currentColor`: a
/// row of round bars mirrored about the middle whose heights swing with the
/// level (used by `/live`), or draw static normalized `peaks` for an audio
/// waveform.
///
/// Two waves cross the row on the document clock (the carrier and shimmer of
/// the terminal's call spectrum, omp's `omp.app.live` look) under an envelope
/// that tapers its ends; silence draws a row of dots and asks for no frames.
/// The drawn level eases toward the sent one from when it arrived
/// ([`Wave::at`]); `--sf-wave: still` (hidden or covered) holds the swing at
/// rest and draws the level at once.
#[derive(Default)]
pub struct Wave {
	/// The level sent, 0–1.
	level: f32,
	/// The level drawn when `level` arrived.
	from:  f32,
	/// When `level` arrived, ms.
	since: f64,
	/// Static normalized 0–1 peaks (when non-empty, paints a still audio
	/// waveform instead of swinging).
	peaks: Vec<f32>,
}

impl Painted for Wave {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let r = cx.content.raw();
		let Some(row) = WaveRow::fit(r, cx.scale) else {
			return;
		};
		let color = cx.style.color(Property::Color);
		let mid = r.y + r.h / 2.0;
		let radii = gfx::Radii::all(row.bar / 2.0);
		if !self.peaks.is_empty() {
			for i in 0..row.bars {
				let amp = sample_peak(&self.peaks, i, row.bars).clamp(0.0, 1.0);
				let h = (amp * r.h * 0.92).max(row.bar);
				#[expect(clippy::cast_precision_loss, reason = "a few hundred bars")]
				let x = (i as f32).mul_add(row.pitch, row.x);
				let paint = gfx::Paint::Solid(color.fade(0.58f32.mul_add(amp, 0.42)));
				cx.scene
					.fill(gfx::Rect::new(x, mid - h / 2.0, row.bar, h), radii, &paint);
			}
			return;
		}
		let running = cx
			.style
			.var("--sf-wave")
			.is_none_or(|v| v.trim() != "still");
		let shown = if running { self.at(cx.now) } else { self.level };
		let t = if running { cx.now / WAVE_FRAME_MS } else { 0.0 };
		for i in 0..row.bars {
			let (share, envelope) = swing(i, row.bars, t, shown);
			let h = (share * r.h).max(row.bar);
			#[expect(clippy::cast_precision_loss, reason = "a few hundred bars")]
			let x = (i as f32).mul_add(row.pitch, row.x);
			let paint = gfx::Paint::Solid(color.fade(0.55f32.mul_add(envelope, 0.45)));
			cx.scene
				.fill(gfx::Rect::new(x, mid - h / 2.0, row.bar, h), radii, &paint);
		}
		if running && (self.level > 0.0 || shown > WAVE_REST) && cx.in_view(cx.content) {
			cx.request_frame_at(stencil_ui::anim::grid_after(cx.now, WAVE_REPAINT_HZ));
		}
	}
}

impl Wave {
	/// The level drawn at `now`: easing from where it was when the level
	/// arrived toward it, whenever paints happen.
	fn at(&self, now: f64) -> f32 {
		#[expect(clippy::cast_possible_truncation, reason = "a fraction")]
		let left = (-(now - self.since).max(0.0) / WAVE_EASE_MS).exp() as f32;
		(self.from - self.level).mul_add(left, self.level)
	}

	/// Takes `level` arriving at `now`, easing from the level drawn then.
	fn send(&mut self, level: f32, now: f64) {
		self.from = self.at(now);
		self.since = now;
		self.level = level;
	}

	/// Replaces the static waveform peaks (empty restores the live swinging
	/// wave).
	fn set_peaks(&mut self, peaks: Vec<f32>) {
		self.peaks = peaks;
	}

	/// A static waveform painted from quantized `0..=255` peaks (falling back to
	/// a neutral acoustic silhouette when `peaks` is empty).
	#[must_use]
	pub fn from_u8_peaks(peaks: &[u8]) -> Self {
		let peaks = if peaks.is_empty() {
			FALLBACK_PEAKS.to_vec()
		} else {
			peaks.iter().map(|&p| f32::from(p) / 255.0).collect()
		};
		Self { peaks, ..Self::default() }
	}
}

/// Resamples `peaks` onto bar `i` of `bars`: max-pooling when shrinking (so
/// transients survive into compact chips) and linear interpolation when
/// expanding.
fn sample_peak(peaks: &[f32], i: usize, bars: usize) -> f32 {
	if peaks.is_empty() || bars == 0 {
		return 0.0;
	}
	if peaks.len() == 1 || bars == 1 {
		return peaks.iter().copied().fold(0.0_f32, f32::max);
	}
	if bars < peaks.len() {
		let start = i * peaks.len() / bars;
		let end = ((i + 1) * peaks.len() / bars)
			.max(start + 1)
			.min(peaks.len());
		return peaks[start..end].iter().copied().fold(0.0_f32, f32::max);
	}
	#[expect(clippy::cast_precision_loss, reason = "a few hundred bars")]
	let pos = (i as f32) * ((peaks.len() - 1) as f32) / ((bars - 1) as f32);
	#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "bounded index")]
	let lo = (pos.floor() as usize).min(peaks.len() - 1);
	let hi = (lo + 1).min(peaks.len() - 1);
	#[expect(clippy::cast_precision_loss, reason = "bounded index")]
	let frac = pos - (lo as f32);
	peaks[lo].mul_add(1.0 - frac, peaks[hi] * frac)
}

/// Where a wave's bars sit in its content box: as many as fit, centered,
/// each bar and the gap after it whole device px.
#[derive(Clone, Copy, Debug, PartialEq)]
struct WaveRow {
	/// The first bar's left edge, CSS px.
	x:     f32,
	/// A bar's width, and the gap after it, CSS px.
	bar:   f32,
	/// One bar's left edge to the next one's, CSS px.
	pitch: f32,
	/// How many bars.
	bars:  usize,
}

impl WaveRow {
	/// The row filling `r` at `scale` device px per CSS px, bars about a
	/// fourteenth of its height wide (2–4px: 2 at `sm` and `md`, 3 at `lg`);
	/// `None` when not one fits.
	fn fit(r: gfx::Rect, scale: f32) -> Option<Self> {
		if r.w <= 0.0 || r.h <= 0.0 || scale <= 0.0 {
			return None;
		}
		let bar = ((r.h / 14.0).round().clamp(2.0, 4.0) * scale)
			.round()
			.max(1.0);
		let pitch = 2.0 * bar;
		let width = r.w * scale;
		// A device px to spare, so placing the row on whole px keeps it inside.
		let bars = ((width - 1.0 + bar) / pitch).floor();
		if bars < 1.0 {
			return None;
		}
		let used = bars.mul_add(pitch, -bar);
		let x = r.x.mul_add(scale, (width - used) / 2.0).round() / scale;
		#[expect(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "a positive whole bar count"
		)]
		let bars = bars as usize;
		Some(Self { x, bar: bar / scale, pitch: pitch / scale, bars })
	}
}

/// Bar `i` of `n`'s height as a share of the wave's at `level` (0–1) and
/// `t` swing frames, with its envelope (1 mid-row, .35 at the ends).
fn swing(i: usize, n: usize, t: f64, level: f32) -> (f32, f32) {
	#[expect(clippy::cast_precision_loss, reason = "a few hundred bars")]
	let (col, at) = (i as f64, (i as f32 + 0.5) / n as f32);
	let carrier = 0.5f64.mul_add(t.mul_add(0.43, col * 0.71).sin(), 0.5);
	let shimmer = 0.5f64.mul_add(t.mul_add(0.19, -col * 1.17).sin(), 0.5);
	#[expect(clippy::cast_possible_truncation, reason = "a fraction")]
	let swing = shimmer.mul_add(0.2, carrier.mul_add(0.5, 0.3)) as f32;
	let envelope = 0.65f32.mul_add((PI * at).sin(), 0.35);
	(level * envelope * swing, envelope)
}

/// The `meter-fill` timing.
fn timing() -> Timing {
	Timing { duration: FILL_MS, easing: stencil_kit::motion::OUT, ..Timing::default() }
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;

	#[test]
	fn thresholds_raise_the_level_at_or_above_each_bound() {
		assert_eq!(level(Some(0.69), Some(0.7), Some(0.9)), None);
		assert_eq!(level(Some(0.7), Some(0.7), Some(0.9)), Some("warn"));
		assert_eq!(level(Some(0.95), Some(0.7), Some(0.9)), Some("bad"));
		assert_eq!(level(None, Some(0.7), Some(0.9)), None);
		assert_eq!(level(Some(0.95), None, None), None);
	}

	#[test]
	fn parts_are_clamped_so_they_never_overfill() {
		let raw = json!([{"value": 0.6, "token": "a"}, {"value": 0.7, "token": "b"}, {"value": 0.2}]);
		let ps = parts(None, raw.as_array().unwrap());
		let values: Vec<f64> = ps.iter().map(|p| p.value).collect();
		assert!((values[0] - 0.6).abs() < 1e-9);
		assert!((values[1] - 0.4).abs() < 1e-9);
		assert!(values[2].abs() < 1e-9);
		assert!((parts(Some(1.4), &[])[0].value - 1.0).abs() < 1e-9);
	}

	#[test]
	fn wave_bars_fit_their_box_centered_on_whole_device_px() {
		for (w, h, scale) in [(640.0, 44.0, 2.0), (61.5, 16.0, 1.0), (300.25, 28.0, 1.5)] {
			let r = gfx::Rect::new(10.5, 4.0, w, h);
			let row = WaveRow::fit(r, scale).unwrap();
			#[expect(clippy::cast_precision_loss, reason = "a few hundred bars")]
			let right = (row.bars as f32 - 1.0).mul_add(row.pitch, row.x + row.bar);
			assert!(row.x >= r.x && right <= r.right() + 1e-3, "{row:?} overflows {r:?}");
			assert!(((row.x - r.x) - (r.right() - right)).abs() <= 1.0 / scale + 1e-3);
			let device = row.x * scale;
			assert!((device - device.round()).abs() < 1e-3, "{row:?} off the pixel grid");
		}
		assert_eq!(WaveRow::fit(gfx::Rect::new(0.0, 0.0, 1.0, 44.0), 1.0), None);
	}

	#[test]
	fn wave_peaks_preserve_spikes_when_shrunk_and_interpolate_when_widened() {
		let peaks = [0.1, 0.9, 0.2, 0.0];
		assert!((sample_peak(&peaks, 0, 2) - 0.9).abs() < 1e-6);
		assert!((sample_peak(&peaks, 1, 2) - 0.2).abs() < 1e-6);
		assert!((sample_peak(&[0.0, 1.0], 1, 3) - 0.5).abs() < 1e-6);
		assert_eq!(wave_peaks(&[json!(1.5), json!(-0.2), json!(0.4), json!("bad")]), vec![
			1.0, 0.0, 0.4
		]);
	}

	#[test]
	fn block_counts_match_the_rounded_total() {
		let p = |v| Part { value: v, token: String::new(), label: String::new(), hatch: false };
		let counts = block_counts(&[p(0.333), p(0.333), p(0.334)], 50, |p| p.value);
		assert_eq!(counts.iter().sum::<usize>(), 50);
		let counts = block_counts(&[p(0.014), p(0.014)], 50, |p| p.value);
		assert_eq!(counts.iter().sum::<usize>(), 1);
		assert_eq!(block_counts(&[p(0.0)], 20, |p| p.value), vec![0]);
	}
}
