//! The picker's `level` (`docs/src/elements/lists.md`): a stepped slider
//! docked at the sheet's foot, the model switcher's thinking effort.
//!
//! One row: the label, then a pill track whose fill runs to the value, the
//! value named in a glass chip in the middle behind the composer's thinking
//! ring ([`effort`]: it fills a rung per level and catches fire at the top),
//! a dim `detail` after it (the switcher: the highlighted model's
//! `provider/id`). The higher the step the hotter the fill:
//! its heat (`data-heat`, 0–5 by the value's place on the ladder) picks the
//! colors and how much moves in the fill's `flux()` shader
//! (`stencil_effects::flux`), from a still gray through drifting energy and
//! filaments with a breathing glow to fire and sparks on the top step
//! (`omp-pickers.css`).
//! A press or drag shows the step under the pointer at once and, released on
//! another step, sends `action {act:"level", value: <step id>}`; the keys stay
//! the program's (its `keys` show in the track's tooltip).
//!
//! DOM: `div.pk-level[.dis][data-heat] > [span.pk-lv-l,
//! div.pk-lv-track(role=slider) > [i.pk-lv-glow, div.pk-lv-fill,
//! div.pk-lv-ticks > i.pk-lv-tick[.lit][.mid]…, span.pk-lv-chip >
//! [span.sf-effort, span.pk-lv-name, span.pk-lv-note]]]`.

use serde_json::{Value, json};
use stencil_i18n::tr;
use stencil_ui::{
	Document, Event, EventKind, NodeId, PointerButton, Tag,
	css::{Length, Property as P},
};

use crate::{
	icons,
	kinds::{
		chips,
		effort::{self, Glyph},
		picker::{disabled, level_of},
	},
	props::Props,
	view::{Cx, State},
};

/// Heat steps above still: the top one is fire.
const HEAT: f32 = 5.0;

/// The thinking ring's level for each heat, for steps not named on its
/// ladder.
const RUNGS: [&str; 6] = ["off", "minimal", "low", "medium", "high", "max"];

/// A mounted level slider.
pub struct Level {
	/// The root, `div.pk-level`.
	el:     NodeId,
	label:  NodeId,
	track:  NodeId,
	glow:   NodeId,
	fill:   NodeId,
	ticks:  NodeId,
	/// The thinking ring in the chip, and what it drew.
	ring:   NodeId,
	glyph:  Glyph,
	/// The value's name in the chip, and the dim note after it (`detail`).
	name:   NodeId,
	note:   NodeId,
	/// The steps' ids and labels, low to high.
	steps:  Vec<(String, String)>,
	/// The step the program set.
	value:  usize,
	/// The step shown: the program's, or the one under a drag.
	shown:  usize,
	/// A press is dragging across the steps.
	drag:   bool,
	/// Drawn but frozen (`disabled`).
	frozen: bool,
}

/// Appends a `<tag class=class>` to `parent`.
fn add(ui: &mut Document, parent: NodeId, tag: Tag, class: &str) -> NodeId {
	let el = ui.create(tag);
	for c in class.split(' ') {
		ui.add_class(el, c);
	}
	ui.append(parent, el);
	el
}

/// Mounts a hidden level slider in `sheet` before `before`, sending its
/// changes as picker `picker`'s.
pub fn mount(cx: &mut Cx<'_>, sheet: NodeId, before: NodeId, picker: &str) -> Level {
	let ui = &mut *cx.ui;
	let el = ui.create(Tag::Div);
	ui.add_class(el, "pk-level");
	ui.add_class(el, "sf-hidden");
	ui.insert_before(sheet, el, Some(before));
	let label = add(ui, el, Tag::Span, "pk-lv-l");
	let track = add(ui, el, Tag::Div, "pk-lv-track");
	ui.set_attr(track, "role", "slider");
	ui.set_attr(track, "aria-orientation", "horizontal");
	ui.set_attr(track, "aria-valuemin", "0");
	let glow = add(ui, track, Tag::I, "pk-lv-glow");
	let fill = add(ui, track, Tag::Div, "pk-lv-fill");
	let ticks = add(ui, track, Tag::Div, "pk-lv-ticks");
	let chip = add(ui, track, Tag::Span, "pk-lv-chip");
	let ring = add(ui, chip, Tag::Span, "sf-effort");
	let name = add(ui, chip, Tag::Span, "pk-lv-name");
	let note = add(ui, chip, Tag::Span, "pk-lv-note");
	for n in [glow, fill, ticks, chip] {
		ui.set_attr(n, "aria-hidden", "true");
	}

	let id = picker.to_owned();
	cx.on(track, EventKind::PointerDown, move |st: &mut State, ui, ev| {
		if ev.button != PointerButton::Primary {
			return;
		}
		ev.keep_focus();
		let enabled = st.host.listens;
		let Some(lv) = level_of(st, &id) else { return };
		if !enabled || lv.frozen || lv.steps.is_empty() {
			return;
		}
		ev.prevent();
		ui.set_pointer_capture(lv.track);
		lv.drag = true;
		ui.add_class(lv.el, "drag");
		let at = lv.step_at(ui, ev);
		lv.show(ui, at);
	});
	let id = picker.to_owned();
	cx.on(track, EventKind::PointerMove, move |st: &mut State, ui, ev| {
		if let Some(lv) = level_of(st, &id).filter(|lv| lv.drag) {
			let at = lv.step_at(ui, ev);
			lv.show(ui, at);
		}
	});
	for kind in [EventKind::PointerUp, EventKind::PointerCancel, EventKind::LostPointerCapture] {
		let id = picker.to_owned();
		cx.on(track, kind, move |st: &mut State, ui, ev| {
			let Some(lv) = level_of(st, &id).filter(|lv| lv.drag) else {
				return;
			};
			lv.drag = false;
			ui.remove_class(lv.el, "drag");
			// A canceled press puts the program's step back.
			if ev.kind == EventKind::PointerCancel || lv.shown == lv.value {
				lv.show(ui, lv.value);
				return;
			}
			// The steps are the program's: never trust the index to fit them.
			let Some(step) = lv.steps.get(lv.shown).map(|(id, _)| id.clone()) else {
				return;
			};
			st.event(json!({ "ev": "action", "id": id, "act": "level", "value": step }));
			st.dirty = true;
		});
	}
	// The picker's click handler acts on tagged elements only; the track
	// sends on release.
	cx.on(track, EventKind::Click, |_: &mut State, _ui, ev| ev.stop());
	Level {
		el,
		label,
		track,
		glow,
		fill,
		ticks,
		ring,
		glyph: Glyph::default(),
		name,
		note,
		steps: Vec::new(),
		value: 0,
		shown: 0,
		drag: false,
		frozen: false,
	}
}

impl Level {
	/// Whether the slider shows: it hides without steps.
	pub const fn shown(&self) -> bool {
		!self.steps.is_empty()
	}

	/// The row's height from the last layout, 0 while it hides.
	pub fn height(&self, ui: &Document) -> f32 {
		if self.shown() {
			ui.box_size(self.el).h
		} else {
			0.0
		}
	}

	/// The last step's index (0 for one step).
	const fn last(&self) -> usize {
		self.steps.len().saturating_sub(1)
	}

	/// The step under pointer event `ev` along the track.
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		clippy::cast_precision_loss,
		reason = "a handful of steps"
	)]
	fn step_at(&self, ui: &mut Document, ev: &Event) -> usize {
		let r = ui.rect(self.track).raw();
		let t = ((ev.x - r.x) / r.w.max(1.0)).clamp(0.0, 1.0);
		(t * self.last() as f32).round() as usize
	}

	/// Shows step `at`: the fill and glow to it, its name and ring in the
	/// chip, the ticks it passed lit and its heat.
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		clippy::cast_precision_loss,
		reason = "a handful of steps"
	)]
	fn show(&mut self, ui: &mut Document, at: usize) {
		let at = at.min(self.last());
		self.shown = at;
		let f = if self.last() == 0 {
			0.0
		} else {
			at as f32 / self.last() as f32
		};
		let pct = f * 100.0;
		ui.style(self.fill).set(P::Width, Length::Percent(pct));
		ui.style(self.glow).set(P::Width, Length::Percent(pct));
		let (id, name) = self
			.steps
			.get(at)
			.map_or(("", ""), |(id, l)| (id.as_str(), l.as_str()));
		if ui.text_content(self.name) != name {
			ui.set_text(self.name, name);
		}
		for (i, &t) in ui.children(self.ticks).to_vec().iter().enumerate() {
			ui.toggle_class(t, "lit", i < at);
		}
		let heat = (f * HEAT).round() as usize;
		ui.set_attr(self.el, "data-heat", heat.to_string());
		// Unrecognized steps take the rung of their heat.
		let rung = if effort::known(id) {
			id
		} else {
			RUNGS[heat.min(RUNGS.len() - 1)]
		};
		effort::paint(ui, self.ring, &mut self.glyph, rung, false);
		ui.set_attr(self.track, "aria-valuenow", at.to_string());
		ui.set_attr(self.track, "aria-valuetext", name.to_owned());
	}
}

/// Draws the `level` prop `p` into `lv`; hides it without one or without
/// steps.
#[expect(clippy::cast_precision_loss, reason = "a handful of steps")]
pub fn draw(ui: &mut Document, lv: &mut Level, p: Option<Props<'_>>) {
	let steps: Vec<(String, String)> = p
		.map_or_default(|p| p.arr("steps"))
		.iter()
		.filter_map(|s| {
			let s = Props(s.as_object()?);
			let id = s.str("id")?;
			Some((id.to_owned(), s.str("label").unwrap_or(id).to_owned()))
		})
		.collect();
	// A drag picks among the steps it started on. Others (the highlight moved
	// to another model under the held pointer) end it, so its release neither
	// sends nor indexes a step of the old ones.
	if lv.drag && steps != lv.steps {
		lv.drag = false;
		ui.remove_class(lv.el, "drag");
		ui.release_pointer_capture();
	}
	let Some(p) = p.filter(|_| !steps.is_empty()) else {
		lv.steps.clear();
		ui.add_class(lv.el, "sf-hidden");
		return;
	};
	ui.remove_class(lv.el, "sf-hidden");
	let label = p.str("label").unwrap_or_default();
	// An icon stands in for the label, which becomes its tooltip.
	if let Some(icon) = p.str("icon").and_then(icons::named) {
		chips::set_icon(ui, lv.label, Some(icon));
		ui.set_attr(lv.label, "title", label.to_owned());
	} else {
		ui.remove_attr(lv.label, "title");
		if ui.has_class(lv.label, "ic") || ui.text_content(lv.label) != label {
			chips::set_icon(ui, lv.label, None);
			ui.set_text(lv.label, label);
		}
	}
	ui.toggle_class(lv.label, "ic", p.str("icon").is_some());
	ui.set_attr(lv.track, "aria-label", label.to_owned());
	ui.set_attr(lv.track, "aria-valuemax", (steps.len() - 1).to_string());
	let note = p.str("detail").unwrap_or_default();
	let text = if note.is_empty() {
		String::new()
	} else {
		format!("· {note}")
	};
	if ui.text_content(lv.note) != text {
		ui.set_text(lv.note, &text);
	}
	ui.toggle_class(lv.note, "sf-hidden", note.is_empty());
	// A tick where the fill's rounded end sits on each step past the first.
	if steps.len() != lv.steps.len() {
		#[derive(Clone, Copy, PartialEq, Eq, Hash)]
		struct TickIdx(usize);
		let last = (steps.len() - 1).max(1) as f32;
		let place = |ui: &mut Document, t: NodeId, i: usize| {
			let pct = i as f32 / last * 100.0;
			ui.style(t).var("--pk-lv-step", Length::Percent(pct));
			// The value's name sits over the middle.
			ui.toggle_class(t, "mid", (pct - 50.0).abs() < 12.0);
		};
		ui.reconcile_children(
			lv.ticks,
			(1..steps.len()).map(|i| (lv.ticks, TickIdx(i), ())),
			|doc, parent, &TickIdx(i), ()| {
				let tick = add(doc, parent, Tag::I, "pk-lv-tick");
				place(doc, tick, i);
				tick
			},
			|doc, tick, &TickIdx(i), ()| place(doc, tick, i),
		);
	}
	lv.value = p
		.str("value")
		.and_then(|v| steps.iter().position(|(id, _)| id == v))
		.unwrap_or(0);
	lv.steps = steps;
	let reason = disabled(p.get("disabled"));
	lv.frozen = reason.is_some();
	ui.toggle_class(lv.el, "dis", lv.frozen);
	ui.set_attr(lv.track, "aria-disabled", if lv.frozen { "true" } else { "false" });
	// The two directions are alternatives, not a chord (←→, not ←+→).
	let title = match reason {
		Some(r) if !r.is_empty() => r,
		Some(_) => tr!("picker.unavailable", label = label),
		None => {
			let keys: String = p
				.arr("keys")
				.iter()
				.filter_map(Value::as_str)
				.map(stencil_kit::keycap)
				.collect();
			if keys.is_empty() {
				label.to_owned()
			} else {
				format!("{label}  {keys}")
			}
		},
	};
	ui.set_attr(lv.track, "title", title);
	if !lv.drag {
		lv.show(ui, lv.value);
	}
}
