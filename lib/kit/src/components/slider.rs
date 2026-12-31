//! A discrete horizontal slider (`.sld`): a thin bar with a knob over a
//! fixed list of steps, the current step's text beside it. Small enough for
//! a menu's control row ([`super::MenuItem::row`]).
//!
//! Keys on the focused slider: ←/→ move one step, Home/End go to the ends;
//! every other key (↑/↓, Esc, ⏎) goes on to what holds it, such as the menu.
//! A press on the track sets the step under the pointer and a drag follows
//! it (pointer capture). Clicks stop at the slider, so using one inside a
//! menu leaves the menu open.

mod range;

use std::marker::PhantomData;

pub use range::{RangeFormat, RangeSlider, RangeSpec, slider_decimals, slider_default_step};
use stencil_ui::{
	Document, Event, EventKind, Handle, Key, NodeId, PointerButton, Props, RetainedComponent, Sheet,
	Tag,
	css::{Length, Property as P},
	sheet,
};

/// The slider family's component sheet (`:host`/`::part`): the discrete and
/// continuous sliders' shared `.sld` visuals and their exposed parts.
pub const SLIDER_SHEET: Sheet = sheet!("kit-slider.css", "../../styles/slider.css");

/// What a retained [`Slider`] bubbles ([`Document::emit`]): each new step
/// while it moves, and the step a gesture or key ended on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SliderAction {
	/// A step the slider moved to.
	Input(usize),
	/// The step a press/drag or key ended on.
	Commit(usize),
}

/// A discrete slider over a fixed list of steps.
///
/// `<span class="sld"><span class="sld-track" role="slider" tabindex="0"
/// aria-valuemin="0" aria-valuemax aria-valuenow aria-valuetext><span
/// class="sld-bar"><span class="sld-fill"></span><span
/// class="sld-thumb"></span></span></span><span class="sld-v"
/// aria-hidden="true" data-steps>…</span></span>`: `data-steps` lists every
/// step's text, a line each, so that the sheet holds the widest one's room and
/// nothing moves as the step changes.
#[derive(Props)]
pub struct Slider<A: 'static = ()> {
	/// Accessible name.
	#[prop(skip)]
	label:    String,
	/// Each step's text, low to high (shown beside the track and spoken as
	/// `aria-valuetext`).
	#[prop(skip)]
	steps:    Vec<String>,
	/// Optional numeric scale for accessibility, one number per step instead of
	/// the index.
	values:   Vec<String>,
	/// Sets the current step (clamped to the last).
	value:    usize,
	/// Sets the tooltip (`title`).
	#[prop(into)]
	title:    Option<String>,
	/// Disables the slider (`.dis`, `aria-disabled`): dimmed, out of the Tab
	/// order, ignoring the pointer and the keys.
	disabled: bool,
	#[prop(skip)]
	_marker:  PhantomData<fn() -> A>,
}

impl<A: 'static> Slider<A> {
	/// A slider named `label` over `steps` (each step's text, low to high),
	/// on the first step.
	pub fn new(label: impl Into<String>, steps: Vec<String>) -> Self {
		Self { label: label.into(), steps, ..Self::default() }
	}

	/// A continuous slider over the inclusive interval `min..=max`.
	pub fn continuous(
		label: impl Into<String>,
		min: f64,
		max: f64,
		value: f64,
	) -> ContinuousSlider<A> {
		ContinuousSlider { label: label.into(), min, max: max.max(min), value, _marker: PhantomData }
	}
}

/// A stack of sliders whose values share a column. A step change only
/// moves the thumb; a change to the list of steps or to the zoom, under
/// which text does not scale exactly, resizes the column.
struct ValueColumn {
	values:  Vec<NodeId>,
	pending: bool,
}

impl Slider {
	/// Aligns the discrete sliders under `parent`. Call after patching its
	/// rows so a removed slider no longer contributes to the column.
	pub fn align_values(doc: &mut Document, parent: NodeId) {
		Self::align_column(doc, parent, ".sld-v[data-steps]");
	}

	pub(super) fn align_column(doc: &mut Document, parent: NodeId, selector: &'static str) {
		let values = doc.query_all_in(parent, selector).expect("slider selector");
		if values.len() < 2 {
			if doc.take_state::<ValueColumn>(parent).is_some()
				&& let &[only] = values.as_slice()
			{
				doc.style(only).clear(P::Width);
			}
			return;
		}
		let first = values[0];
		let observed = if let Some(column) = doc.state_mut::<ValueColumn>(parent) {
			std::mem::replace(&mut column.values, values)[0] == first
		} else {
			doc.set_state(parent, ValueColumn { values, pending: false });
			false
		};
		if !observed {
			// Every value has the column's width: one tells of a new zoom.
			doc.observe_size(first, move |doc, _, _| Self::resize_column(doc, parent));
		}
		Self::resize_column(doc, parent);
	}

	pub(super) fn resize_column(doc: &mut Document, parent: NodeId) {
		let Some(column) = doc.state_mut::<ValueColumn>(parent) else {
			return;
		};
		if std::mem::replace(&mut column.pending, true) {
			return;
		}
		doc.after_layout(parent, move |doc| {
			// Read first: it lays out pending changes, whose patches look for
			// the column.
			let zoom = doc.zoom_of(parent).at_least(f32::EPSILON);
			let Some(mut column) = doc.take_state::<ValueColumn>(parent) else {
				return;
			};
			column.pending = false;
			// The sheet already lays out all the steps in ::before. Read
			// that box, not the value's previous (possibly clipped) width.
			// It is window px, the width written the values' own.
			let width = column
				.values
				.iter()
				.filter_map(|&v| doc.children(v).first())
				.map(|&probe| doc.box_size(probe).w)
				.fold(0.0, f32::max);
			let width = zoom.local(width);
			for &value in &column.values {
				doc.style(value).set(P::Width, Length::Px(width));
			}
			doc.set_state(parent, column);
		});
	}
}

/// A mounted [`Slider`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SliderHandle {
	/// The `.sld` container.
	pub root:  NodeId,
	/// The `.sld-track` (`role=slider`): focus, keys and the pointer.
	pub track: NodeId,
}

impl Handle for SliderHandle {
	fn root(&self) -> NodeId {
		self.root
	}
}

impl SliderHandle {
	/// The current step, independent of its spoken number.
	pub fn value(self, doc: &Document) -> usize {
		doc.state::<SliderNode>(self.root).map_or(0, |s| s.value)
	}

	/// Apply an authoritative model value without emitting input or commit.
	pub fn set_value(self, doc: &mut Document, step: usize) {
		let Some(s) = doc.state::<SliderNode>(self.root) else {
			return;
		};
		let step = step.min(s.max());
		if s.value != step {
			show(doc, self.root, step);
		}
	}
}

/// A mounted slider's live state, on its `.sld`.
struct SliderNode {
	/// The `.sld-track`.
	track:    NodeId,
	/// `.sld-bar`, which steps are measured along.
	bar:      NodeId,
	/// `.sld-fill`.
	fill:     NodeId,
	/// `.sld-thumb`.
	thumb:    NodeId,
	/// `.sld-v`.
	text:     NodeId,
	/// Each step's text.
	steps:    Vec<String>,
	/// Numeric scale, when different from step indices.
	values:   Vec<String>,
	/// The current step.
	value:    usize,
	/// A press is being dragged.
	dragging: bool,
}

impl SliderNode {
	/// The last step's index.
	const fn max(&self) -> usize {
		self.steps.len().saturating_sub(1)
	}
}

/// Shows step `i` on the slider at `root`: the fill and knob, the text,
/// `aria-valuenow` and `aria-valuetext`, `.min` on the first step.
fn show(ui: &mut Document, root: NodeId, i: usize) {
	let Some(s) = ui.state_mut::<SliderNode>(root) else {
		return;
	};
	s.value = i;
	let text = s.steps.get(i).cloned().unwrap_or_default();
	let now = s.values.get(i).cloned().unwrap_or_else(|| i.to_string());
	let max = s.max();
	let (track, fill, thumb, label) = (s.track, s.fill, s.thumb, s.text);
	let pct = if max == 0 {
		0.0
	} else {
		fraction(i, max) * 100.0
	};
	// A full-width fill scaled from its leading edge: a value change never
	// re-lays-out (`.sld-fill`, controls.css).
	ui.style(fill).var("--v", pct / 100.0);
	ui.style(thumb).set(P::Left, Length::Percent(pct));
	ui.set_text(label, &text);
	ui.set_attr(track, "aria-valuenow", now);
	ui.set_attr(track, "aria-valuetext", text);
	ui.toggle_class(root, "min", i == 0);
}

/// Moves the slider at `root` to step `i` (clamped), bubbling
/// [`SliderAction::Input`] when it changed; returns whether it did.
fn input(doc: &mut Document, root: NodeId, i: usize) -> bool {
	let Some((max, value)) = doc.state::<SliderNode>(root).map(|s| (s.max(), s.value)) else {
		return false;
	};
	let i = i.min(max);
	if i == value {
		return false;
	}
	show(doc, root, i);
	doc.emit(root, SliderAction::Input(i));
	true
}

/// Bubbles [`SliderAction::Commit`] for the slider at `root`'s current step.
fn commit(doc: &mut Document, root: NodeId) {
	let Some(value) = doc.state::<SliderNode>(root).map(|s| s.value) else {
		return;
	};
	doc.emit(root, SliderAction::Commit(value));
}

/// The step of the slider at `root` nearest window x `x` along its bar.
fn at(ui: &Document, root: NodeId, x: f32) -> usize {
	let Some((bar, max)) = ui.state::<SliderNode>(root).map(|s| (s.bar, s.max())) else {
		return 0;
	};
	let r = ui.rect_now(bar).raw();
	let t = ((x - r.x) / r.w.max(1.0)).clamp(0.0, 1.0);
	nearest(t, max)
}

/// Step `i` of `0..=max` as a fraction of the bar (`max` > 0).
#[expect(clippy::cast_precision_loss, reason = "a slider has far fewer than 2^24 steps")]
fn fraction(i: usize, max: usize) -> f32 {
	i as f32 / max as f32
}

/// The step of `0..=max` nearest fraction `t` (0–1) of the bar.
#[expect(
	clippy::cast_precision_loss,
	clippy::cast_possible_truncation,
	clippy::cast_sign_loss,
	reason = "t is in 0..=1, so the product is in 0..=max"
)]
fn nearest(t: f32, max: usize) -> usize {
	((t * max as f32).round() as usize).min(max)
}

impl<A: 'static> Slider<A> {
	fn sync_track(&self, ui: &mut Document, root: NodeId, track: NodeId) {
		ui.patch_attr(track, "aria-label", &self.label);
		if let (Some(min), Some(max)) = (self.values.first(), self.values.last()) {
			ui.patch_attr(track, "aria-valuemin", min);
			ui.patch_attr(track, "aria-valuemax", max);
		} else {
			ui.patch_attr(track, "aria-valuemin", "0");
			ui.patch_attr(track, "aria-valuemax", self.steps.len().saturating_sub(1).to_string());
		}
		ui.patch_attr(track, "tabindex", if self.disabled { "-1" } else { "0" });
		ui.toggle_class(root, "dis", self.disabled);
		ui.patch_attr(track, "aria-disabled", self.disabled.then_some("true"));
		ui.patch_attr(root, "title", self.title.as_deref());
	}

	/// The slider's canonical Document mount: the track, bar, fill, thumb and
	/// step text, wired to the pointer and keys and bubbling [`SliderAction`]s
	/// with no application effects.
	pub fn render(self, ui: &mut Document, parent: NodeId) -> SliderHandle {
		let root = ui.create(Tag::Span);
		ui.add_class(root, "sld");
		let track = ui.create(Tag::Span);
		ui.add_class(track, "sld-track");
		ui.set_attr(track, "role", "slider");
		self.sync_track(ui, root, track);
		let bar = ui.create(Tag::Span);
		ui.add_class(bar, "sld-bar");
		let fill = ui.create(Tag::Span);
		ui.add_class(fill, "sld-fill");
		let thumb = ui.create(Tag::Span);
		ui.add_class(thumb, "sld-thumb");
		let text = ui.create(Tag::Span);
		ui.add_class(text, "sld-v");
		// The track speaks the step (`aria-valuetext`).
		ui.set_attr(text, "aria-hidden", "true");
		ui.set_attr(text, "data-steps", self.steps.join("\n"));
		ui.append(bar, fill);
		ui.append(bar, thumb);
		ui.append(track, bar);
		ui.append(root, track);
		ui.append(root, text);
		ui.append(parent, root);
		let handle = SliderHandle { root, track };
		let start = self.value.min(self.steps.len().saturating_sub(1));
		ui.set_state(root, SliderNode {
			track,
			bar,
			fill,
			thumb,
			text,
			steps: self.steps,
			values: self.values,
			value: 0,
			dragging: false,
		});
		show(ui, root, start);
		// A click anywhere on it (the track, its text) stays here: a menu
		// around it closes on any click that reaches it.
		ui.on_event(root, EventKind::Click, |_, ev| ev.stop());
		ui.on_event(track, EventKind::PointerDown, move |doc, ev| {
			if ev.button != PointerButton::Primary || doc.has_class(root, "dis") {
				return;
			}
			ev.prevent();
			ev.stop();
			doc.focus(track);
			doc.set_pointer_capture(track);
			doc.add_class(root, "drag");
			if let Some(s) = doc.state_mut::<SliderNode>(root) {
				s.dragging = true;
			}
			let i = at(doc, root, ev.x);
			input(doc, root, i);
		});
		ui.on_event(track, EventKind::PointerMove, move |doc, ev| {
			if doc.state::<SliderNode>(root).is_some_and(|s| s.dragging) {
				let i = at(doc, root, ev.x);
				input(doc, root, i);
			}
		});
		let end = move |doc: &mut Document, _: &mut Event| {
			let dragged = doc
				.state_mut::<SliderNode>(root)
				.is_some_and(|s| std::mem::take(&mut s.dragging));
			if dragged {
				doc.remove_class(root, "drag");
				commit(doc, root);
			}
		};
		ui.on_event(track, EventKind::PointerUp, end);
		ui.on_event(track, EventKind::PointerCancel, end);
		ui.on_event(track, EventKind::LostPointerCapture, end);
		ui.on_event(track, EventKind::KeyDown, move |doc, ev| {
			if ev.mods.primary || ev.mods.secondary || ev.mods.alt || doc.has_class(root, "dis") {
				return;
			}
			let Some((now, max)) = doc.state::<SliderNode>(root).map(|s| (s.value, s.max())) else {
				return;
			};
			let to = match ev.key {
				Some(Key::Left) => now.saturating_sub(1),
				Some(Key::Right) => now + 1,
				Some(Key::Home) => 0,
				Some(Key::End) => max,
				_ => return,
			};
			ev.prevent();
			ev.stop();
			if input(doc, root, to) {
				commit(doc, root);
			}
		});
		handle
	}
}

/// Persistent state of a retained [`Slider`].
pub struct SliderState {
	handle:  SliderHandle,
	applied: usize,
}

impl SliderState {
	/// The retained control for owners updating only its current step.
	pub fn handle(&self) -> SliderHandle {
		self.handle
	}
}

impl<A: 'static> RetainedComponent for Slider<A> {
	type Action = SliderAction;
	type Props<'a> = Self;
	type State = SliderState;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("slider", &SLIDER_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: Self) -> (NodeId, SliderState) {
		let value = props.value;
		let handle = props.render(doc, parent);
		let applied = doc
			.state::<SliderNode>(handle.root)
			.map_or(value, |node| value.min(node.max()));
		(handle.root, SliderState { handle, applied })
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut SliderState, props: Self) {
		props.sync_track(doc, root, state.handle.track);
		let node = doc.state_mut::<SliderNode>(root).expect("mounted slider");
		let text = node.text;
		let steps = (node.steps != props.steps).then(|| props.steps.join("\n"));
		let changed = steps.is_some() || node.values != props.values;
		if changed {
			node.steps = props.steps;
			node.values = props.values;
		}
		let value = props.value.min(node.max());
		if props.disabled && std::mem::take(&mut node.dragging) {
			doc.release_pointer_capture();
			doc.remove_class(root, "drag");
		}
		if let Some(steps) = steps {
			doc.set_attr(text, "data-steps", steps);
			let column = doc
				.inclusive_ancestors(root)
				.find(|&p| doc.state::<ValueColumn>(p).is_some());
			if let Some(parent) = column {
				Slider::resize_column(doc, parent);
			}
		}
		if changed || value != state.applied {
			show(doc, root, value);
			state.applied = value;
		}
	}
}

/// What a retained [`ContinuousSlider`] bubbles ([`Document::emit`]): each new
/// value while it moves, and the value a gesture or key ended on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ContinuousSliderAction {
	/// A value the slider moved to.
	Input(f64),
	/// The value a press/drag or key ended on.
	Commit(f64),
}

/// A continuous slider with a numeric value.
pub struct ContinuousSlider<A: 'static = ()> {
	label:   String,
	min:     f64,
	max:     f64,
	value:   f64,
	_marker: PhantomData<fn() -> A>,
}

impl<A: 'static> Default for ContinuousSlider<A> {
	fn default() -> Self {
		Self {
			label:   String::new(),
			min:     0.0,
			max:     1.0,
			value:   0.0,
			_marker: PhantomData,
		}
	}
}

impl<A: 'static> ContinuousSlider<A> {
	/// Names it for assistive technologies.
	#[must_use]
	pub fn label(mut self, label: impl Into<String>) -> Self {
		self.label = label.into();
		self
	}

	/// Sets the inclusive interval, clamping the current value into it.
	#[must_use]
	pub fn range(mut self, min: f64, max: f64) -> Self {
		self.min = min;
		self.max = max.max(min);
		self.value = self.value.clamp(self.min, self.max);
		self
	}

	/// Sets the value (clamped into the interval).
	#[must_use]
	pub fn value(mut self, value: f64) -> Self {
		self.value = value;
		self
	}
}

/// Handle to a continuous slider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContinuousSliderHandle {
	/// The slider container.
	pub root:  NodeId,
	/// The focusable track.
	pub track: NodeId,
	/// The bar whose bounds define the pointer's value.
	pub bar:   NodeId,
}

impl Handle for ContinuousSliderHandle {
	fn root(&self) -> NodeId {
		self.root
	}
}

struct ContinuousNode {
	track:    NodeId,
	bar:      NodeId,
	fill:     NodeId,
	thumb:    NodeId,
	text:     NodeId,
	min:      f64,
	max:      f64,
	value:    f64,
	dragging: bool,
}

impl ContinuousSliderHandle {
	/// Sets the value without invoking callbacks.
	pub fn set_value(self, doc: &mut Document, value: f64) {
		continuous_show(doc, self.root, value);
	}

	/// Replaces the inclusive interval and clamps the current value.
	pub fn set_range(self, doc: &mut Document, min: f64, max: f64) {
		let Some(s) = doc.state_mut::<ContinuousNode>(self.root) else {
			return;
		};
		s.min = min;
		s.max = max.max(min);
		let value = s.value;
		doc.set_attr(self.track, "aria-valuemin", min.to_string());
		doc.set_attr(self.track, "aria-valuemax", max.max(min).to_string());
		continuous_show(doc, self.root, value);
	}
}

fn continuous_show(ui: &mut Document, root: NodeId, value: f64) {
	let Some(s) = ui.state_mut::<ContinuousNode>(root) else {
		return;
	};
	let value = value.clamp(s.min, s.max);
	s.value = value;
	let fraction = if s.max > s.min {
		(value - s.min) / (s.max - s.min)
	} else {
		0.0
	};
	let (track, fill, thumb, text, min) = (s.track, s.fill, s.thumb, s.text, s.min);
	let pct = (fraction * 100.0) as f32;
	// A full-width fill scaled from its leading edge: a value change never
	// re-lays-out (`.sld-fill`, controls.css).
	ui.style(fill).var("--v", pct / 100.0);
	ui.style(thumb).set(P::Left, Length::Percent(pct));
	ui.set_text(text, &value.to_string());
	ui.set_attr(track, "aria-valuenow", value.to_string());
	ui.set_attr(track, "aria-valuetext", value.to_string());
	ui.toggle_class(root, "min", value == min);
}

fn continuous_input(doc: &mut Document, root: NodeId, value: f64) -> bool {
	let Some((min, max, current)) = doc
		.state::<ContinuousNode>(root)
		.map(|s| (s.min, s.max, s.value))
	else {
		return false;
	};
	let value = value.clamp(min, max);
	if value == current {
		return false;
	}
	continuous_show(doc, root, value);
	doc.emit(root, ContinuousSliderAction::Input(value));
	true
}

fn continuous_commit(doc: &mut Document, root: NodeId) {
	let Some(value) = doc.state::<ContinuousNode>(root).map(|s| s.value) else {
		return;
	};
	doc.emit(root, ContinuousSliderAction::Commit(value));
}

fn continuous_at(ui: &Document, root: NodeId, x: f32) -> Option<f64> {
	let (bar, min, max) = ui
		.state::<ContinuousNode>(root)
		.map(|s| (s.bar, s.min, s.max))?;
	let rect = ui.rect_now(bar).raw();
	let t = f64::from(((x - rect.x) / rect.w.max(1.0)).clamp(0.0, 1.0));
	Some(min + t * (max - min))
}

impl<A: 'static> ContinuousSlider<A> {
	/// The slider's canonical Document mount: the track, bar, fill, thumb and
	/// value text, wired to the pointer and keys and bubbling
	/// [`ContinuousSliderAction`]s with no application effects.
	pub fn render(self, ui: &mut Document, parent: NodeId) -> ContinuousSliderHandle {
		let root = ui.create(Tag::Span);
		ui.add_class(root, "sld");
		let track = ui.create(Tag::Span);
		ui.add_class(track, "sld-track");
		ui.set_attr(track, "role", "slider");
		ui.set_attr(track, "aria-label", self.label);
		ui.set_attr(track, "aria-valuemin", self.min.to_string());
		ui.set_attr(track, "aria-valuemax", self.max.to_string());
		ui.set_attr(track, "tabindex", "0");
		let bar = ui.create(Tag::Span);
		ui.add_class(bar, "sld-bar");
		let fill = ui.create(Tag::Span);
		ui.add_class(fill, "sld-fill");
		let thumb = ui.create(Tag::Span);
		ui.add_class(thumb, "sld-thumb");
		let text = ui.create(Tag::Span);
		ui.add_class(text, "sld-v");
		ui.set_attr(text, "aria-hidden", "true");
		ui.append(bar, fill);
		ui.append(bar, thumb);
		ui.append(track, bar);
		ui.append(root, track);
		ui.append(root, text);
		ui.append(parent, root);
		ui.set_state(root, ContinuousNode {
			track,
			bar,
			fill,
			thumb,
			text,
			min: self.min,
			max: self.max,
			value: self.min,
			dragging: false,
		});
		continuous_show(ui, root, self.value);
		ui.on_event(root, EventKind::Click, |_, ev| ev.stop());
		ui.on_event(track, EventKind::PointerDown, move |doc, ev| {
			if ev.button != PointerButton::Primary {
				return;
			}
			ev.prevent();
			ev.stop();
			doc.focus(track);
			doc.set_pointer_capture(track);
			doc.add_class(root, "drag");
			if let Some(s) = doc.state_mut::<ContinuousNode>(root) {
				s.dragging = true;
			}
			if let Some(value) = continuous_at(doc, root, ev.x)
				&& !continuous_input(doc, root, value)
			{
				doc.emit(root, ContinuousSliderAction::Input(value));
			}
		});
		ui.on_event(track, EventKind::PointerMove, move |doc, ev| {
			if doc
				.state::<ContinuousNode>(root)
				.is_some_and(|s| s.dragging)
				&& let Some(value) = continuous_at(doc, root, ev.x)
			{
				continuous_input(doc, root, value);
			}
		});
		let end = move |doc: &mut Document, _: &mut Event| {
			let dragging = doc
				.state_mut::<ContinuousNode>(root)
				.is_some_and(|s| std::mem::take(&mut s.dragging));
			if dragging {
				doc.remove_class(root, "drag");
				continuous_commit(doc, root);
			}
		};
		ui.on_event(track, EventKind::PointerUp, end);
		ui.on_event(track, EventKind::PointerCancel, end);
		ui.on_event(track, EventKind::LostPointerCapture, end);
		ui.on_event(track, EventKind::KeyDown, move |doc, ev| {
			if ev.mods.primary || ev.mods.secondary || ev.mods.alt {
				return;
			}
			let Some((value, min, max)) = doc
				.state::<ContinuousNode>(root)
				.map(|s| (s.value, s.min, s.max))
			else {
				return;
			};
			let step = (max - min) * if ev.mods.shift { 0.1 } else { 0.01 };
			let next = match ev.key {
				Some(Key::Left) => value - step,
				Some(Key::Right) => value + step,
				Some(Key::Home) => min,
				Some(Key::End) => max,
				_ => return,
			};
			ev.prevent();
			ev.stop();
			if continuous_input(doc, root, next) {
				continuous_commit(doc, root);
			} else {
				doc.emit(root, ContinuousSliderAction::Input(value));
			}
		});
		ContinuousSliderHandle { root, track, bar }
	}
}

/// Persistent state of a retained [`ContinuousSlider`].
pub struct ContinuousSliderState {
	applied: f64,
}

impl<A: 'static> RetainedComponent for ContinuousSlider<A> {
	type Action = ContinuousSliderAction;
	type Props<'a> = Self;
	type State = ContinuousSliderState;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("slider", &SLIDER_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: Self) -> (NodeId, ContinuousSliderState) {
		let value = props.value;
		let handle = props.render(doc, parent);
		let applied = doc
			.state::<ContinuousNode>(handle.root)
			.map_or(value, |node| value.clamp(node.min, node.max));
		(handle.root, ContinuousSliderState { applied })
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut ContinuousSliderState, props: Self) {
		let node = doc
			.state_mut::<ContinuousNode>(root)
			.expect("mounted slider");
		let changed = (node.min, node.max) != (props.min, props.max);
		let track = node.track;
		node.min = props.min;
		node.max = props.max;
		doc.patch_attr(track, "aria-label", props.label);
		if changed {
			doc.set_attr(track, "aria-valuemin", props.min.to_string());
			doc.set_attr(track, "aria-valuemax", props.max.to_string());
		}
		let value = props.value.clamp(props.min, props.max);
		if changed || value != state.applied {
			continuous_show(doc, root, value);
			state.applied = value;
		}
	}
}

#[cfg(test)]
mod tests {
	use std::{cell::RefCell, rc::Rc};

	use stencil_ui::{Document, InputEvent, Key, Modifiers, Pointer, PointerButton, Tag};

	use super::{Slider, SliderAction, SliderHandle};
	use crate::{Menu, MenuItem};

	/// A menu holding a five-step slider (`Off`, `1`…`4`, on `2`) in a
	/// control row after one item, opened from a focused button.
	fn open() -> (Document, SliderHandle, Rc<RefCell<Vec<String>>>) {
		let mut doc = Document::new();
		let log: Rc<RefCell<Vec<String>>> = Rc::default();
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc.set_viewport(800.0, 600.0, 1.0);
		let body = doc.body();
		let opener = doc.create(Tag::Button);
		doc.append(body, opener);
		doc.focus(opener);
		// Mounted detached, then moved into the row.
		let host = doc.create(Tag::Span);
		let steps = ["Off", "1", "2", "3", "4"].map(String::from).to_vec();
		let log_actions = Rc::clone(&log);
		let slider_root = doc.mount_component::<Slider>(host, Slider::new("vCPU", steps).value(2));
		let handle = doc
			.update_component::<Slider, _>(slider_root, |_, state| state.handle)
			.expect("a just-mounted slider has state");
		doc.on_action(slider_root, move |_, action: &SliderAction| {
			match action {
				SliderAction::Input(i) => log_actions.borrow_mut().push(format!("input {i}")),
				SliderAction::Commit(i) => log_actions.borrow_mut().push(format!("commit {i}")),
			}
			false
		});
		let closed = Rc::clone(&log);
		Menu::default()
			.item(MenuItem::new("Rename"))
			.item(MenuItem::row("vCPU", host))
			.on_close(move |_| closed.borrow_mut().push("closed".into()))
			.open(&mut doc, 10.0, 10.0);
		doc.update(0.0);
		(doc, handle, log)
	}

	fn input(doc: &mut Document, event: InputEvent) {
		doc.handle_input(event);
	}

	fn key(doc: &mut Document, key: Key, mods: Modifiers) {
		input(doc, InputEvent::KeyDown { key, mods, repeat: false, physical: Default::default() });
	}

	fn attr(doc: &Document, handle: SliderHandle, name: &str) -> String {
		doc.attr(handle.track, name)
			.and_then(|v| v.text())
			.map_or_default(|v| v.into_owned())
	}

	#[test]
	fn keys_step_and_leave_the_menu_its_own() {
		let (mut doc, handle, log) = open();
		assert_eq!(attr(&doc, handle, "aria-valuenow"), "2");
		assert_eq!(attr(&doc, handle, "aria-valuemax"), "4");
		// Tab reaches the control row; the items keep ↑/↓.
		key(&mut doc, Key::Tab, Modifiers::default());
		assert_eq!(doc.focused(), Some(handle.track));
		key(&mut doc, Key::Right, Modifiers::default());
		key(&mut doc, Key::End, Modifiers::default());
		key(&mut doc, Key::End, Modifiers::default());
		key(&mut doc, Key::Home, Modifiers::default());
		key(&mut doc, Key::Left, Modifiers::default());
		assert_eq!(attr(&doc, handle, "aria-valuenow"), "0");
		assert_eq!(attr(&doc, handle, "aria-valuetext"), "Off");
		assert_eq!(*log.borrow(), [
			"input 3", "commit 3", "input 4", "commit 4", "input 0", "commit 0"
		]);
		key(&mut doc, Key::Escape, Modifiers::default());
		assert_eq!(log.borrow().last().map(String::as_str), Some("closed"));
	}

	fn settle(doc: &mut Document) {
		doc.begin_layout_batch();
		doc.finish_layout(|_| {});
	}

	#[test]
	fn a_menu_without_sliders_keeps_its_control_rows() {
		let mut doc = Document::new();
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc.set_viewport(800.0, 600.0, 1.0);
		let menu = Menu::default()
			.item(MenuItem::row("Name", "Orchard"))
			.item(MenuItem::row("Color", "Green"))
			.open(&mut doc, 10.0, 10.0);
		doc.update(0.0);
		doc.update(1000.0);
		let tree = |doc: &Document| {
			doc.query_all_in(menu.root, "*")
				.expect("descendants")
				.into_iter()
				.map(|n| (n, doc.text_content(n), doc.box_size(n)))
				.collect::<Vec<_>>()
		};
		let before = tree(&doc);
		settle(&mut doc);
		assert_eq!(before, tree(&doc));
	}

	#[test]
	fn a_submenu_has_its_own_slider_column() {
		let mut doc = Document::new();
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc.set_viewport(1000.0, 700.0, 1.0);
		let mut row = |step: &str| {
			let host = doc.create(Tag::Span);
			let slider = doc.mount_component::<Slider>(host, Slider::new("Rate", vec![step.into()]));
			(MenuItem::row("Rate", host), slider)
		};
		let (a, first) = row("1");
		let (b, second) = row("100 Mbps");
		let (c, third) = row("2");
		let (d, fourth) = row("No bandwidth limit");
		Menu::default()
			.item(a)
			.item(b)
			.item(MenuItem::submenu("More", vec![MenuItem::new("Auto"), c, d]))
			.open(&mut doc, 10.0, 10.0);
		doc.update(0.0);
		settle(&mut doc);
		let width = doc.box_size(first).w;
		for k in [Key::Down, Key::Right] {
			key(&mut doc, k, Modifiers::default());
		}
		settle(&mut doc);
		assert_eq!(doc.box_size(first).w, width);
		assert_eq!(doc.box_size(second).w, width);
		assert_eq!(doc.box_size(third).w, doc.box_size(fourth).w);
		assert!(doc.box_size(third).w > width);
	}

	#[test]
	fn a_slider_column_grows_and_shrinks_with_its_rows() {
		let mut doc = Document::new();
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc.set_viewport(800.0, 600.0, 1.0);
		let body = doc.body();
		let a = doc.mount_component::<Slider>(body, Slider::new("A", vec!["1".into()]));
		Slider::align_values(&mut doc, body);
		settle(&mut doc);
		let single = doc.box_size(a).w;
		let b =
			doc.mount_component::<Slider>(body, Slider::new("B", vec!["No bandwidth limit".into()]));
		Slider::align_values(&mut doc, body);
		settle(&mut doc);
		assert!(doc.box_size(a).w > single);
		assert_eq!(doc.box_size(a).w, doc.box_size(b).w);
		doc.remove(b);
		Slider::align_values(&mut doc, body);
		settle(&mut doc);
		assert_eq!(doc.box_size(a).w, single);
	}

	/// The column is as wide as its widest step at the zoom it was measured
	/// at, and at one its host takes later.
	#[test]
	fn a_zoomed_menus_slider_column_is_as_wide_as_its_widest_step() {
		const SMALL: f32 = 10.0 / 13.0;
		for (opened, later) in [(SMALL, 2.0), (2.0, SMALL)] {
			let mut doc = Document::new();
			crate::install(&mut doc, &[&crate::testing::GEIST]);
			doc.set_viewport(1600.0, 1200.0, 1.0);
			let body = doc.body();
			doc.style(body).var("--z", opened);
			doc.add_sheet("zoom", "body > .pop { zoom: var(--z) }");
			let mut row = |label: &'static str, step: &str| {
				let host = doc.create(Tag::Span);
				let steps = vec!["1".into(), step.into()];
				let slider = doc.mount_component::<Slider>(host, Slider::new(label, steps));
				(MenuItem::row(label, host), slider)
			};
			let (quality, first) = row("JPEG quality", "100");
			let (bitrate, second) = row("Bitrate", "No bandwidth limit");
			Menu::default()
				.item(quality)
				.item(bitrate)
				.open(&mut doc, 10.0, 10.0);
			for zoom in [opened, later] {
				doc.style(body).var("--z", zoom);
				doc.update(0.0);
				settle(&mut doc);
				doc.update(1000.0);
				assert_eq!(doc.current_zoom(second), zoom);
				let [a, b] = [first, second].map(|root| doc.children(root)[1]);
				let widest = doc.box_size(doc.children(b)[0]).w;
				assert!(widest > 50.0 * zoom, "wider than the value's least width: {widest}");
				for value in [a, b] {
					let width = doc.box_size(value).w;
					assert!(
						(width - widest).abs() < 0.01,
						"opened at {opened}, now {zoom}: {width} for a step of {widest}"
					);
				}
			}
		}
	}

	#[test]
	fn a_menus_sliders_share_the_widest_step_even_after_a_drag_or_patch() {
		for (off, unit) in [("Off", "GB"), ("Désactivé", "Go"), ("Desactivado", "GB")] {
			let mut doc = Document::new();
			crate::install(&mut doc, &[&crate::testing::GEIST]);
			doc.set_viewport(800.0, 600.0, 1.0);
			let cpu = doc.create(Tag::Span);
			let ram = doc.create(Tag::Span);
			let cpus = std::iter::once(off.to_owned()).chain((1..=8).map(|n| n.to_string()));
			let sizes = [1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64, 96, 128];
			let memory = std::iter::once(off.to_owned())
				.chain(sizes.map(|n| format!("{n} {unit}")))
				.collect();
			let first = doc.mount_component::<Slider>(cpu, Slider::new("vCPU", cpus.collect()));
			let second = doc.mount_component::<Slider>(ram, Slider::new("RAM", memory));
			Menu::default()
				.item(MenuItem::row("vCPU", cpu))
				.item(MenuItem::row("RAM", ram))
				.open(&mut doc, 10.0, 10.0);
			doc.update(0.0);
			let aligned = |doc: &mut Document| {
				doc.update(1000.0);
				settle(doc);
				let [a, b] = [first, second].map(|root| doc.rect_now(doc.children(root)[0]).raw());
				assert_eq!(a.x, b.x, "{off}: {a:?} and {b:?}");
				doc.box_size(first).w
			};
			let width = aligned(&mut doc);
			let track = doc.children(second)[0];
			let r = doc.rect_now(doc.children(track)[0]).raw();
			let y = r.y + r.h / 2.0;
			let (mods, pointer) = (Modifiers::default(), Pointer::MOUSE);
			let button = PointerButton::Primary;
			input(&mut doc, InputEvent::PointerDown { x: r.x, y, button, clicks: 1, pointer, mods });
			input(&mut doc, InputEvent::PointerMove { x: r.right(), y, pointer, mods });
			input(&mut doc, InputEvent::PointerUp { x: r.right(), y, button, pointer, mods });
			assert_eq!(
				doc.attr(track, "aria-valuenow")
					.and_then(|v| v.text())
					.as_deref(),
				Some("14")
			);
			assert_eq!(width, aligned(&mut doc));
			doc.patch_component::<Slider>(
				second,
				Slider::new("RAM", vec!["a much wider limit".into()]),
			);
			assert!(aligned(&mut doc) > width);
			doc.patch_component::<Slider>(second, Slider::new("RAM", vec![off.to_owned()]));
			assert!(aligned(&mut doc) <= width);
		}
	}

	#[test]
	fn a_press_sets_a_drag_follows_and_the_menu_stays_open() {
		let (mut doc, handle, log) = open();
		let bar = doc.children(handle.track)[0];
		let r = doc.rect_now(bar).raw();
		let y = r.y + r.h / 2.0;
		let (mods, pointer) = (Modifiers::default(), Pointer::MOUSE);
		let button = PointerButton::Primary;
		input(&mut doc, InputEvent::PointerDown { x: r.x, y, button, clicks: 1, pointer, mods });
		assert_eq!(attr(&doc, handle, "aria-valuenow"), "0");
		input(&mut doc, InputEvent::PointerMove { x: r.x + r.w, y, pointer, mods });
		input(&mut doc, InputEvent::PointerUp { x: r.x + r.w, y, button, pointer, mods });
		assert_eq!(attr(&doc, handle, "aria-valuenow"), "4");
		assert_eq!(*log.borrow(), ["input 0", "input 4", "commit 4"]);
		assert!(doc.contains(handle.root), "the menu is still open");
	}
}

#[cfg(test)]
mod retained_tests {
	use stencil_ui::{
		Document, Tag,
		css::{Length, Property},
	};

	use super::Slider;

	#[test]
	fn retained_slider_reflects_a_patched_step() {
		let mut doc = Document::new();
		let body = doc.body();
		let steps = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
		let root = doc.mount_component::<Slider>(body, Slider::new("Scale", steps.clone()));
		let track = doc
			.update_component::<Slider, _>(root, |_, state| state.handle.track)
			.expect("a just-mounted slider has state");
		assert_eq!(
			doc.attr(track, "aria-valuenow")
				.and_then(|v| v.text())
				.as_deref(),
			Some("0")
		);
		doc.patch_component::<Slider>(root, Slider::new("Scale", steps).value(2));
		assert_eq!(
			doc.attr(track, "aria-valuenow")
				.and_then(|v| v.text())
				.as_deref(),
			Some("2")
		);
	}

	/// The value holds its widest step's room, patched steps' too; a host too
	/// narrow for that cuts the text, not the track.
	#[test]
	fn the_value_holds_its_widest_steps_room_and_stays_in_its_host() {
		let mut doc = Document::new();
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc.set_viewport(800.0, 600.0, 1.0);
		let host = doc.create(Tag::Div);
		doc.style(host).set(Property::Width, Length::Px(500.0));
		let body = doc.body();
		doc.append(body, host);
		let steps = |widest: &str| vec!["1".to_owned(), widest.to_owned(), "2".to_owned()];
		let root = doc.mount_component::<Slider>(host, Slider::new("Scale", steps("no limit")));
		let mut widths = Vec::new();
		for widest in ["no limit", "no limit at all, ever"] {
			let mut last = None;
			for value in 0..3 {
				doc.patch_component::<Slider>(root, Slider::new("Scale", steps(widest)).value(value));
				doc.update(0.0);
				let width = doc.rect_now(root).raw().w;
				assert_eq!(*last.get_or_insert(width), width, "at step {value}");
			}
			widths.extend(last);
		}
		assert!(widths[0] < widths[1], "{widths:?}");

		doc.style(host).set(Property::Width, Length::Px(180.0));
		doc.update(0.0);
		let track = doc.children(root)[0];
		assert!((doc.rect_now(root).raw().w - 180.0).abs() < 0.5);
		assert!((doc.rect_now(track).raw().w - 112.0).abs() < 0.5);
	}

	#[test]
	fn slider_component_sheet_parses() {
		let (_, errors) =
			stencil_ui::css::parse_stylesheet(super::SLIDER_SHEET.css, super::SLIDER_SHEET.name);
		assert!(errors.is_empty(), "{}: {errors:?}", super::SLIDER_SHEET.name);
	}
}
