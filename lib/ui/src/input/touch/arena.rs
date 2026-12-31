//! Independent controls don't steal one another's implicit capture or timers.
//! Each contender runs the ordinary touch machine (including cancel, text, pan
//! and hold defaults) with its own press/drag and active path. Contacts on the
//! same surface still form the normal pinch, or the widget's raw touch
//! sequence.

use smallvec::SmallVec;

use super::{PointerInput, PointerType, TouchState};
use crate::{
	Document, NodeId, Tag,
	input::{Drag, InputState, Press, hold, pointer::MouseRelease},
};

#[derive(Default)]
pub(crate) struct Lane {
	touch:         TouchState,
	press:         Option<Press>,
	mouse_release: Option<MouseRelease>,
	drag:          Option<Drag>,
	active:        Vec<NodeId>,
	hold:          hold::Hold,
}

impl Lane {
	fn switch(state: &mut InputState, i: usize) {
		let lane = &mut state.lanes[i];
		std::mem::swap(&mut lane.touch, &mut state.touch);
		std::mem::swap(&mut lane.press, &mut state.press);
		std::mem::swap(&mut lane.mouse_release, &mut state.mouse_release);
		std::mem::swap(&mut lane.drag, &mut state.drag);
		std::mem::swap(&mut lane.active, &mut state.active_chain);
		std::mem::swap(&mut lane.hold, &mut state.hold);
	}

	pub(crate) fn active(&self, n: NodeId) -> bool {
		self.active.contains(&n)
	}
}

/// An independent interaction target, including one inside a field's label.
pub(in crate::input) fn is_control(doc: &Document, n: NodeId) -> bool {
	let tag = doc.node(n).tag();
	matches!(tag, Some(Tag::Button | Tag::Input | Tag::Textarea))
		|| (tag == Some(Tag::A) && doc.attr(n, "href").is_some())
		|| doc.attr(n, "data-gesture-drag").is_some()
		|| doc.attr(n, "role").and_then(|v| v.text()).is_some_and(|s| {
			matches!(
				s.as_ref(),
				"button" | "slider" | "checkbox" | "radio" | "switch" | "option" | "link"
			)
		})
}

pub(super) fn owner(doc: &Document, target: NodeId) -> Option<NodeId> {
	doc.inclusive_ancestors(target)
		.find(|&n| is_control(doc, n))
}

fn separate(doc: &Document, hit: Option<NodeId>, p: PointerInput) -> bool {
	let Some(first) = doc.input.touch.contacts.first() else {
		return false;
	};
	if p.pointer.kind != PointerType::Touch || first.pen || doc.input.touch.contacts.len() != 1 {
		return false;
	}
	let Some(new) = hit.and_then(|n| owner(doc, n)) else {
		return false;
	};
	first.control.is_some_and(|old| old != new)
}

pub(crate) fn down(
	doc: &mut Document,
	hit: Option<NodeId>,
	p: PointerInput,
	hit_at: &dyn Fn(&mut Document, f32, f32) -> Option<NodeId>,
) -> bool {
	if separate(doc, hit, p)
		&& !doc.input.lanes.iter().any(|l| l.touch.holds(p.pointer.id))
		&& !doc.input.touch.holds(p.pointer.id)
	{
		let i = doc.input.lanes.len();
		doc.input.lanes.push(Lane::default());
		return switched(doc, i, |d| super::down(d, hit, p, hit_at));
	}
	with(doc, p.pointer.id, |d| super::down(d, hit, p, hit_at))
}

pub(crate) fn with(doc: &mut Document, id: u32, f: impl FnOnce(&mut Document) -> bool) -> bool {
	let i = doc
		.input
		.lanes
		.iter()
		.position(|l| l.touch.holds(id) || l.press.is_some_and(|p| p.pointer.id == id));
	if let Some(i) = i {
		switched(doc, i, f)
	} else {
		f(doc)
	}
}

fn switched(doc: &mut Document, i: usize, f: impl FnOnce(&mut Document) -> bool) -> bool {
	Lane::switch(&mut doc.input, i);
	let ran = f(doc);
	hold::sync(doc);
	let state = &mut doc.input;
	Lane::switch(state, i);
	if state.lanes[i].touch.contacts.is_empty() && state.lanes[i].press.is_none() {
		state.lanes.remove(i);
	}
	ran
}

/// A mouse or hovering pen pressing beside an active direct contact must not
/// replace that contact's press or selection drag. Its normal pointer default
/// actions still run; only the lifecycle state is private to the additional id.
pub(crate) fn pointer_down(doc: &mut Document, p: PointerInput, hit: Option<NodeId>) -> bool {
	let input = &mut doc.input;
	if !input.touch.contacts.is_empty()
		&& !input.touch.holds(p.pointer.id)
		&& !input.lanes.iter().any(|l| {
			l.press
				.is_some_and(|press| press.pointer.id == p.pointer.id)
		}) {
		let i = input.lanes.len();
		input.lanes.push(Lane::default());
		return switched(doc, i, |d| super::pointer::down(d, hit, p));
	}
	with(doc, p.pointer.id, |d| super::pointer::down(d, hit, p))
}

pub(crate) fn raw(state: &InputState) -> bool {
	state.touch.raw() || state.lanes.iter().any(|lane| lane.touch.raw())
}

pub(crate) fn due(state: &InputState) -> Option<f64> {
	state
		.lanes
		.iter()
		.filter_map(|l| l.touch.long_due)
		.chain(state.touch.long_due)
		.min_by(f64::total_cmp)
}

pub(crate) fn fire(doc: &mut Document) -> bool {
	let now = doc.now;
	let ids: SmallVec<[u32; 2]> = doc
		.input
		.lanes
		.iter()
		.map(|l| &l.touch)
		.chain(std::iter::once(&doc.input.touch))
		.filter(|t| t.long_due.is_some_and(|at| at <= now))
		.filter_map(|t| t.contacts.first().map(|c| c.id))
		.collect();
	let mut ran = false;
	for id in ids {
		ran |= with(doc, id, |d| {
			if d.input.touch.long_due.is_some_and(|at| at <= now) {
				super::long_press(d)
			} else {
				false
			}
		});
	}
	ran
}
