//! Moving between an ask's questions with a sideways swipe on a phone
//! ([`crate::Env::phone`]).
//!
//! An ask with several questions shows one at a time, docked over the
//! composer: the ask card (`omp.ask.card`, which older omp builds leave in
//! the transcript) opens one and folds the others (`open:<n>` on each), the
//! ask panel (`omp.editor.ask`) has a tab per question
//! (`omp.ask.questions`). A finger's swipe over either opens the question
//! after (left) or before (right) the open one, sending exactly what a tap
//! on that fold or tab sends: an open text field's `outside` action, then
//! the question's own. That is all it can send: before the first question
//! and after the last there is nothing to open, so it gives a little and
//! springs back. The answers and the draft are the program's and stay as
//! they are.
//!
//! The engine's gesture arena (`data-gesture-drag`) decides between the swipe
//! and what else a finger does there: a vertical drag scrolls, a hold selects
//! text. A press on something that itself goes sideways ([`OWN`], or
//! scrolling sideways), one on selected text and one at the screen's edge
//! ([`EDGE`]) never arm it.
//!
//! While it follows, `.ph-ask-drag` is on the ask with `--ph-ask-dx`, and
//! `.ph-ask-slide` until the question is home again (`omp-phone.css`).

use std::{cell::RefCell, rc::Rc};

use serde_json::Value;
use stencil_math::Vec2;
use stencil_term::{Document, Kind, Node};
use stencil_ui::{Document as UiDoc, EventKind, NodeId, PointerButton, css::Length};

use crate::{
	Haptic,
	props::Props,
	swipe::{self, Side, Track},
	view::{Cx, FitWhen, Mounted, Output, State, outside, run_act, run_item_action},
};

/// The ask that folds its questions: docked over the composer, or in the
/// transcript from older omp builds.
const CARD: &str = "omp.ask.card";
/// The ask with a tab per question, always docked.
const DOCKED: &str = "omp.editor.ask";
/// What keeps a sideways drag for itself: fields (an `editor` and an `input`
/// node are both a `textbox`), sliders, code, tables (markdown's and a
/// `table` node), tab strips and the deck's cards (a swipe there is an
/// answer).
const OWN: &str = "input, textarea, [role='textbox'], .sf-slider, [role='slider'], pre, .code, \
                   .sf-code, .sf-diff, table, .tbl, .sf-table, .sf-tabs, .sf-swipe";
/// How near the screen's sides (window px) a press is the system's Back
/// swipe or the drawer's (`#tn-ph-edge`).
const EDGE: f32 = 24.0;
/// The share of the finger's way the question follows...
const FOLLOW: f32 = 0.4;
/// ...and toward a side with no question.
const RESIST: f32 = 0.1;
/// How long the question springs home (ms; its transition in
/// `omp-phone.css`).
const SPRING_MS: f64 = 350.0;

/// A question a swipe opens: the tap it stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
	/// Fold `id`'s click, `open:<n>`.
	Fold { id: String, act: String },
	/// Tab `item` of strip `id`.
	Tab { id: String, item: String },
}

/// Where the ask stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Place {
	/// The questions before and after the open one.
	before: Option<Step>,
	after:  Option<Step>,
}

impl Place {
	/// The question a drag toward `side` brings in.
	const fn toward(&self, side: Side) -> Option<&Step> {
		match side {
			Side::Left => self.after.as_ref(),
			Side::Right => self.before.as_ref(),
			Side::Up | Side::Down => None,
		}
	}
}

/// A finger on the ask: the last to press it, others are no part of the drag.
#[derive(Debug)]
struct Held {
	/// The pointer's id.
	pointer: u32,
	track:   Track,
	/// Where the ask stood as it pressed.
	from:    Place,
	/// The gesture arena gave the ask its drag.
	won:     bool,
}

/// An ask's questions and the finger on them.
#[derive(Debug, Default)]
struct Asked {
	place: Place,
	held:  Option<Held>,
}

impl Asked {
	/// The press of pointer `id`, when it is the one held.
	fn held_by(&mut self, id: u32) -> Option<&mut Held> {
		self.held.as_mut().filter(|h| h.pointer == id)
	}
}

/// The kind state of an ask's column.
#[derive(Default)]
struct Pager(Option<Rc<RefCell<Asked>>>);

/// Hooks an ask on the phone, once.
pub fn mark(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	if !cx.env.phone
		|| node.kind() != Kind::Col
		|| !matches!(Props(node.props()).str("role"), Some(CARD | DOCKED))
	{
		return;
	}
	m.fit = Some(FitWhen { always: true, ..FitWhen::default() });
	let el = m.el;
	let pager = m.state::<Pager>();
	if pager.0.is_none() {
		let asked = Rc::<RefCell<Asked>>::default();
		pager.0 = Some(Rc::clone(&asked));
		listen(cx, el, &asked);
	}
}

/// Reads where the ask stands, after every pass.
pub fn fit(cx: &mut Cx<'_>, node: &Node, m: &Mounted) {
	let Some(asked) = m.get::<Pager>().and_then(|p| p.0.as_ref()) else {
		return;
	};
	let place = if cx.env.phone {
		place(cx.doc(), node)
	} else {
		Place::default()
	};
	asked.borrow_mut().place = place;
}

/// The questions around the open one of ask `node`.
fn place(doc: &Document, node: &Node) -> Place {
	let mut around = Around::default();
	around.read(doc, node);
	if let Some(tabs) = around.tabs {
		return beside_tab(tabs);
	}
	let folds = &around.folds;
	// The open question is the one with no fold; with none open (the card
	// waits for its Submit) every question is before.
	let open = if around.open {
		(0..=folds.len()).find(|n| folds.iter().all(|(m, ..)| m != n))
	} else {
		None
	};
	let step = |(_, id, act): &(usize, &str, &str)| Step::Fold {
		id:  (*id).to_owned(),
		act: (*act).to_owned(),
	};
	let before = folds.iter().filter(|(n, ..)| open.is_none_or(|o| *n < o));
	let after = folds.iter().filter(|(n, ..)| open.is_some_and(|o| *n > o));
	Place {
		before: before.max_by_key(|(n, ..)| *n).map(step),
		after:  after.min_by_key(|(n, ..)| *n).map(step),
	}
}

/// The question tabs around the active one of strip `tabs`. The Review tab
/// is no question: a swipe leaves it, never enters it.
fn beside_tab(tabs: &Node) -> Place {
	let p = Props(tabs.props());
	let ids: Vec<&str> = p
		.arr("items")
		.iter()
		.filter_map(|i| i.get("id").and_then(Value::as_str))
		.collect();
	let active = p.str("active").unwrap_or_default();
	let Some(at) = ids.iter().position(|id| *id == active) else {
		return Place::default();
	};
	let step = |i: usize| {
		ids.get(i)
			.filter(|id| is_question(id))
			.map(|id| Step::Tab { id: tabs.id().to_owned(), item: (*id).to_owned() })
	};
	Place { before: at.checked_sub(1).and_then(step), after: step(at + 1) }
}

/// Whether tab `id` is a question's: its number (`2`, `t2`).
fn is_question(id: &str) -> bool {
	let n = id.strip_prefix('t').unwrap_or(id);
	!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
}

/// What an ask's nodes say about its questions.
#[derive(Default)]
struct Around<'d> {
	/// The question tabs.
	tabs:  Option<&'d Node>,
	/// The folded questions: number, node and action.
	folds: Vec<(usize, &'d str, &'d str)>,
	/// Whether a question is open.
	open:  bool,
}

impl<'d> Around<'d> {
	fn read(&mut self, doc: &'d Document, node: &'d Node) {
		for kid in doc.children(node) {
			let p = Props(kid.props());
			match p.str("role") {
				Some("omp.ask.questions") => self.tabs = Some(kid),
				Some("omp.ask.open") => self.open = true,
				Some("omp.ask.fold") => {
					if let Some(act) = p.obj("actions").and_then(|a| a.str("click"))
						&& let Some(n) = act.strip_prefix("open:").and_then(|n| n.parse().ok())
					{
						self.folds.push((n, kid.id(), act));
					}
					continue;
				},
				_ => {},
			}
			self.read(doc, kid);
		}
	}
}

/// The pointer handlers of ask `el`.
fn listen(cx: &mut Cx<'_>, el: NodeId, asked: &Rc<RefCell<Asked>>) {
	let a = Rc::clone(asked);
	cx.on(el, EventKind::PointerDown, move |st, ui, ev| {
		let mut a = a.borrow_mut();
		drop_drag(ui, el, &mut a);
		if !st.host.phone
			|| !st.host.listens
			|| ev.button != PointerButton::Primary
			|| !ui.direct(ev.pointer)
			|| a.place == Place::default()
			|| at_edge(ui, ev.x)
			|| goes_sideways(ui, ev.target, el)
			|| on_selection(ui, Vec2::new(ev.x, ev.y))
		{
			return;
		}
		a.held = Some(Held {
			pointer: ev.pointer.id,
			track:   Track::new(Vec2::new(ev.x, ev.y), ui.now),
			from:    a.place.clone(),
			won:     false,
		});
		ui.set_attr(el, "data-gesture-drag", "x");
	});
	let a = Rc::clone(asked);
	cx.on(el, EventKind::PointerMove, move |st, ui, ev| {
		let mut a = a.borrow_mut();
		let Some(h) = a.held_by(ev.pointer.id) else {
			return;
		};
		h.track.follow(Vec2::new(ev.x, ev.y), ui.now);
		if !ui.gesture_won(el) {
			return;
		}
		h.won = true;
		ev.prevent();
		// The chat around the ask would pan by the way it slants.
		ev.stop();
		let dx = h.track.drag().x;
		let side = if dx < 0.0 { Side::Left } else { Side::Right };
		let share = if h.from.toward(side).is_some() {
			FOLLOW
		} else {
			RESIST
		};
		let dx = ui.zoom_of(el).local(dx * share);
		ui.add_class(el, "ph-ask-drag");
		ui.add_class(el, "ph-ask-slide");
		ui.style(el).var("--ph-ask-dx", Length::Px(dx));
		st.dirty = true;
	});
	let a = Rc::clone(asked);
	cx.on(el, EventKind::PointerUp, move |st, ui, ev| {
		let mut a = a.borrow_mut();
		if a.held_by(ev.pointer.id).is_none() {
			return;
		}
		let held = drop_drag(ui, el, &mut a);
		st.dirty = true;
		let Some(Held { track, from, .. }) = held.filter(|h| h.won) else {
			return;
		};
		ev.prevent();
		// Nor does the chat take it for a flick or a tap.
		ev.stop();
		// Another question opened under the finger: this swipe was not for it.
		if from != a.place {
			return;
		}
		let drag = track.drag();
		if drag.x.abs() <= drag.y.abs() {
			return;
		}
		let r = ui.rect(el).raw();
		let progress = Vec2::new(drag.x / swipe::reach(r.w), 0.0);
		let speed = track.release(ui.now);
		let side = swipe::thrown_toward(progress, speed, |side| from.toward(side).is_some());
		if let Some(step) = side.and_then(|side| from.toward(side)) {
			open(st, ui, step, ev);
		}
	});
	let a = Rc::clone(asked);
	cx.on(el, EventKind::PointerCancel, move |st, ui, ev| {
		let mut a = a.borrow_mut();
		if a.held_by(ev.pointer.id).is_some() {
			drop_drag(ui, el, &mut a);
			st.dirty = true;
		}
	});
}

/// Opens `step`'s question as a tap on it would, which first leaves an open
/// text field: the swipe has no click of its own to do that, and omp opens
/// no question while a note is being written.
fn open(st: &mut State, ui: &mut UiDoc, step: &Step, ev: &stencil_ui::Event) {
	let (Step::Fold { id, .. } | Step::Tab { id, .. }) = step;
	if let Some(target) = st.nodes.get(id).map(|m| m.el) {
		outside(st, ui, EventKind::Click, target, ev.mods);
	}
	match step {
		Step::Fold { id, act } => run_act(st, ui, id, act, ev.mods),
		Step::Tab { id, item } => run_item_action(st, ui, id, item, "select", ev),
	}
	st.out.push(Output::Haptic(Haptic::Selection));
}

/// Ends the drag on `el`: the question springs home.
fn drop_drag(ui: &mut UiDoc, el: NodeId, asked: &mut Asked) -> Option<Held> {
	let held = asked.held.take()?;
	ui.remove_attr(el, "data-gesture-drag");
	ui.remove_class(el, "ph-ask-drag");
	ui.style(el).clear_var("--ph-ask-dx");
	if held.won {
		ui.debounce(el, SPRING_MS, move |ui| {
			// Unless a finger drags it again.
			if !ui.has_class(el, "ph-ask-drag") {
				ui.remove_class(el, "ph-ask-slide");
			}
		});
	}
	Some(held)
}

/// Whether a press at window `x` is within [`EDGE`] of the screen's sides.
fn at_edge(ui: &UiDoc, x: f32) -> bool {
	let w = ui.rect_now(ui.root()).raw().w;
	x < EDGE || x > w - EDGE
}

/// Whether window point `at` is on the document's selected text.
fn on_selection(ui: &UiDoc, at: Vec2) -> bool {
	stencil_ui::input::selection_rects(ui)
		.iter()
		.any(|r| r.contains(at))
}

/// Whether something from `target` up to ask `el` takes a sideways drag.
fn goes_sideways(ui: &UiDoc, target: NodeId, el: NodeId) -> bool {
	ui.closest(target, OWN)
		.is_some_and(|n| ui.ancestors(n).any(|a| a == el))
		|| ui
			.inclusive_ancestors(target)
			.take_while(|&n| n != el)
			.any(|n| ui.user_scrollable(n)[0])
}
