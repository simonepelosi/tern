//! The guided tour of the demo computer (`#tn-tour`, `styles/tour.css`).
//!
//! One step at a time: the window dims but for the control the step is about
//! ([`Step::at`]), which stays lit and live, and a card beside it says what
//! it is. Next has Tern do the step itself ([`Act`]) as a finger would; the
//! user can do it instead, and the tour moves on as soon as what the step
//! leads to shows ([`Step::until`]). Skip leaves it for good, and a step
//! whose control is not there is passed over, so the tour never stands in
//! the way of a window the user took elsewhere.
//!
//! The script is [`STEPS`]. It runs on the demo computer only.

use stencil_i18n::tr;
use stencil_kit::motion;
use stencil_ui::{
	Document, NodeId,
	gfx::Rect,
	input::{InputEvent, Key, Modifiers, Physical, Pointer, PointerButton, PointerType},
	top_layer::{InputTrap, LayerTier},
	ui,
};

use super::{
	Tern,
	commands::Command,
	file::{self, FileRef},
	touch::{self, Haptic},
};
use crate::plugins::Origin;
mod script;

use script::STEPS;

const SHEET: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/tour.css");

/// How often a shown step looks where its control is (ms).
const FOLLOW_MS: f64 = 60.0;
/// The room between a control and the edge of its light (CSS px).
const HALO: f32 = 6.0;
/// The room between the light and the card.
const GAP: f32 = 12.0;
/// The card's distance from the window's sides.
const MARGIN: f32 = 16.0;
/// How long a step waits for its control before it is passed over (ms).
const FIND_MS: f64 = 4000.0;
/// How long what a step leads to may take before the tour goes on without it
/// (ms): an agent's whole turn fits.
const ACT_MS: f64 = 30_000.0;
/// How long a synthetic finger rests on a control (ms), so its press shows.
const PRESS_MS: f64 = 140.0;
/// Between two typed characters (ms).
const KEY_MS: f64 = 45.0;

/// One step of the tour.
struct Step {
	/// What it is about, in a word or two.
	title: fn() -> std::borrow::Cow<'static, str>,
	/// What it does, in a sentence or two.
	text:  fn() -> std::borrow::Cow<'static, str>,
	/// What Tern does as the step begins, to bring what it is about into the
	/// window.
	first: Act,
	/// The control to light: the first of these selectors that shows. Empty
	/// for a step about the whole window.
	at:    &'static [&'static str],
	/// What Next does.
	act:   Act,
	/// Shows once the step is done, by Next or by the user.
	until: Option<&'static str>,
}

/// What Tern does for a step.
#[derive(Clone, Copy)]
enum Act {
	/// Nothing: the step only tells.
	Tell,
	/// Taps the lit control.
	Tap,
	/// Runs a window command.
	Run(Command),
	/// Types a line into the focused terminal and presses Return.
	Type(&'static str),
	/// Taps the lit field, types into it and presses Return.
	Say(&'static str),
	/// Opens this file of the home as Files does.
	Open(&'static str),
}

impl Act {
	/// How long it takes to do and be seen (ms).
	fn takes(self) -> f64 {
		/// What a done thing shows before the tour goes on.
		const SEEN: f64 = 900.0;
		match self {
			Self::Tell => 0.0,
			Self::Tap | Self::Run(_) | Self::Open(_) => SEEN,
			Self::Type(line) | Self::Say(line) => line.len() as f64 * KEY_MS + SEEN,
		}
	}
}

/// Where the tour is.
#[derive(Clone, Copy, PartialEq)]
enum Phase {
	/// Looking for the step's control since this time.
	Finding(f64),
	/// Shown, waiting for the user.
	Shown,
	/// Done by Tern at this time; waiting for what it leads to.
	Acting(f64),
}

/// The tour's state (a field of the window's).
#[derive(Default)]
pub struct Tour {
	/// The running tour.
	on: Option<Running>,
}

/// A running tour.
struct Running {
	/// The layer.
	root:  NodeId,
	/// The dimmed glass with the hole in it.
	dim:   NodeId,
	/// The ring around the hole.
	ring:  NodeId,
	/// The card.
	card:  NodeId,
	/// The step, an index into [`STEPS`].
	step:  usize,
	/// How far it is.
	phase: Phase,
	/// The light's rectangle as drawn last.
	hole:  Option<Rect>,
}

impl Tour {
	/// Whether the tour shows.
	pub const fn is_on(&self) -> bool {
		self.on.is_some()
	}
}

/// Starts the tour at its first step, or from the start again.
pub fn start(app: &mut Tern) {
	stop(app);
	let body = app.ui.body();
	let ui = &mut app.ui;
	let (mut dim, mut ring, mut card) = (NodeId::default(), NodeId::default(), NodeId::default());
	let root = ui!(retain ui, body =>
		<div id="tn-tour" class="tn-tour">
			<div ref={&mut dim} class="tr-dim" aria-hidden="true"/>
			<div ref={&mut ring} class="tr-ring" aria-hidden="true" hidden/>
			<section ref={&mut card} class="tr-card" role="dialog" aria-live="polite" aria-labelledby="tn-tour-t" hidden/>
		</div>
	);
	ui.attach_component_sheets(root, "tn-tour", &[SHEET]);
	// Over every sheet and menu a step opens.
	ui.show_top_layer(root, LayerTier::Tooltip, InputTrap::None);
	let phase = Phase::Finding(ui.now);
	app.tour.on = Some(Running { root, dim, ring, card, step: 0, phase, hole: None });
	follow(app);
}

/// Ends the tour.
pub fn stop(app: &mut Tern) {
	if let Some(tour) = app.tour.on.take() {
		let root = tour.root;
		motion::leave(&mut app.ui, root, move |doc| doc.remove(root));
	}
}

/// Looks where the step's control is and moves the light there, now and
/// every [`FOLLOW_MS`] while the tour runs.
fn follow(app: &mut Tern) {
	advance(app);
	let Some(tour) = &app.tour.on else {
		return;
	};
	app.ui.after_for(tour.root, FOLLOW_MS, |doc| {
		super::reactive::defer_tracked(doc, follow);
	});
}

/// Moves the tour's state on as the window stands.
fn advance(app: &mut Tern) {
	let Some(tour) = &app.tour.on else {
		return;
	};
	let (index, phase, now) = (tour.step, tour.phase, app.ui.now);
	if index > 0 && !app.session.on_demo() {
		stop(app);
		return;
	}
	let Some(step) = STEPS.get(index) else {
		stop(app);
		return;
	};
	let done = step
		.until
		.is_some_and(|selector| shown(&app.ui, selector).is_some());
	match phase {
		// What it leads to is there already: nothing to show.
		Phase::Finding(since) if done && now >= since && !matches!(step.act, Act::Tell) => {
			go(app, index + 1);
		},
		Phase::Finding(since) if now < since => {},
		Phase::Finding(since) => match target(&app.ui, step) {
			Some(at) => show(app, at),
			None if now - since > FIND_MS => {
				tracing::debug!(step = index, "a tour step's control is not there");
				go(app, index + 1);
			},
			None => {},
		},
		Phase::Shown if done => go(app, index + 1),
		Phase::Shown => {
			if let Some(at) = target(&app.ui, step) {
				light(app, at);
			}
		},
		Phase::Acting(since) => {
			let spent = now - since;
			let over = match step.until {
				Some(_) => done || spent > ACT_MS,
				None => spent >= step.act.takes(),
			};
			if over {
				go(app, index + 1);
			}
		},
	}
}

/// Turns to step `index`, the end past the last.
fn go(app: &mut Tern, index: usize) {
	let now = app.ui.now;
	let Some(tour) = &mut app.tour.on else {
		return;
	};
	if index >= STEPS.len() {
		stop(app);
		return;
	}
	// What the step opens arrives before the light looks for it.
	let first = STEPS[index].first;
	(tour.step, tour.phase) = (index, Phase::Finding(now + first.takes()));
	let (root, card) = (tour.root, tour.card);
	app.ui.set_attr(card, "hidden", true);
	perform(app, root, first, None);
}

/// Has Tern do the shown step.
fn next(app: &mut Tern) {
	let now = app.ui.now;
	let Some(tour) = &mut app.tour.on else {
		return;
	};
	if tour.phase != Phase::Shown {
		return;
	}
	let Some(step) = STEPS.get(tour.step) else {
		return;
	};
	if !app.session.on_demo() {
		return;
	}
	tour.phase = Phase::Acting(now);
	let root = tour.root;
	app.ui.set_attr(tour.card, "hidden", true);
	// A moving composer or sheet can leave the light behind. Show the
	// whole action, then dim again once its result has a target.
	app.ui.set_attr(tour.dim, "hidden", true);
	app.ui.set_attr(tour.ring, "hidden", true);
	tour.hole = None;
	app.ui.set_style(tour.dim, "");
	touch::haptic(app, Haptic::Selection);
	let at = target(&app.ui, step).flatten();
	perform(app, root, step.act, at);
	advance(app);
}

/// Does `act`, on the control at `at` when it is about one.
fn perform(app: &mut Tern, root: NodeId, act: Act, at: Option<Rect>) {
	match (act, at) {
		(Act::Tell, _) => {},
		(Act::Tap, Some(at)) => tap(&mut app.ui, root, at),
		(Act::Say(line), Some(at)) => {
			tap(&mut app.ui, root, at);
			say(&mut app.ui, root, line);
		},
		(Act::Tap | Act::Say(_), None) => {},
		(Act::Run(command), _) => command.run(app),
		(Act::Type(line), _) => type_line(app, root, line),
		(Act::Open(path), _) => open(app, path),
	}
}

/// The window's size.
fn window(ui: &Document) -> (f32, f32) {
	let rect = ui.rect_now(ui.body()).raw();
	(rect.w, rect.h)
}

/// The first element `selector` names that shows in the window, and where.
fn shown(ui: &Document, selector: &str) -> Option<Rect> {
	let nodes = ui
		.query_all(selector)
		.inspect_err(|error| tracing::error!(selector, error = %error, "bad tour selector"))
		.ok()?;
	let (width, height) = window(ui);
	nodes.into_iter().find_map(|node| {
		let rect = ui.rect_now(node).raw();
		(ui.visible(node)
			&& rect.w >= 1.0
			&& rect.h >= 1.0
			&& rect.x < width
			&& rect.y < height
			&& rect.x + rect.w > 0.0
			&& rect.y + rect.h > 0.0)
			.then_some(rect)
	})
}

/// Where `step`'s control is: `Some(None)` for a step about the whole
/// window, `None` while the control does not show.
fn target(ui: &Document, step: &Step) -> Option<Option<Rect>> {
	if step.at.is_empty() {
		return Some(None);
	}
	step
		.at
		.iter()
		.find_map(|selector| shown(ui, selector))
		.map(Some)
}

/// Shows the step's card beside `at`.
fn show(app: &mut Tern, at: Option<Rect>) {
	let Some(tour) = &mut app.tour.on else {
		return;
	};
	let Some(step) = STEPS.get(tour.step) else {
		return;
	};
	tour.phase = Phase::Shown;
	let (card, number, last) = (tour.card, tour.step + 1, tour.step + 1 == STEPS.len());
	let (title, text) = ((step.title)(), (step.text)());
	let of = tr!("tour.step_of", number = number, count = STEPS.len());
	let go = if last {
		tr!("tour.done")
	} else {
		tr!("tour.next")
	};
	let ui = &mut app.ui;
	ui!(patch ui, card =>
		<section class="tr-card" role="dialog" aria-live="polite" aria-labelledby="tn-tour-t">
			<div class="tr-head">
				<h2 id="tn-tour-t" class="tr-t">{title}</h2>
				<span class="tr-n">{of}</span>
			</div>
			<p class="tr-p">{text}</p>
			<div class="tr-acts">
				<button class="tr-skip tp-press tp-btn" type="button" hidden={last}
					on:click={|doc, _| super::defer(doc, stop)}>{tr!("tour.skip")}</button>
				<button class="btn accent tr-next tp-press tp-btn" type="button"
					on:click={|doc, _| super::defer(doc, next)}>{go}</button>
			</div>
		</section>
	);
	ui.set_attr(tour.dim, "hidden", false);
	ui.set_attr(card, "hidden", false);
	light(app, at);
}

/// Draws the light at `at` and puts the card where it fits.
fn light(app: &mut Tern, at: Option<Rect>) {
	let Some(tour) = &mut app.tour.on else {
		return;
	};
	let (width, height) = window(&app.ui);
	let hole = at.map(|r| halo(r, width, height));
	let (dim, ring, card) = (tour.dim, tour.ring, tour.card);
	let moved = tour.hole != hole;
	tour.hole = hole;
	let ui = &mut app.ui;
	if moved {
		ui.set_style(dim, clip(hole, width, height).as_str());
		ui.set_attr(ring, "hidden", hole.is_none());
		if let Some(r) = hole {
			ui.set_style(
				ring,
				format!("left:{}px;top:{}px;width:{}px;height:{}px", r.x, r.y, r.w, r.h).as_str(),
			);
		}
	}
	let tall = ui.rect(card).raw().h;
	let top = place(hole, tall, height);
	ui.set_style(card, format!("top:{top}px").as_str());
}

/// The light around a control at `r`: [`HALO`] wider, its ring kept inside a
/// window of `width` by `height`.
fn halo(r: Rect, width: f32, height: f32) -> Rect {
	/// The ring's width and the room it keeps from the window's edge.
	const EDGE: f32 = 4.0;
	let (x, y) = ((r.x - HALO).max(EDGE), (r.y - HALO).max(EDGE));
	let right = (r.x + r.w + HALO).min(width - EDGE);
	let bottom = (r.y + r.h + HALO).min(height - EDGE);
	Rect { x, y, w: (right - x).max(0.0), h: (bottom - y).max(0.0) }
}

/// The dim's outline: the window less a rounded hole, whose inside neither
/// dims nor takes touches.
fn clip(hole: Option<Rect>, width: f32, height: f32) -> String {
	/// The hole's corner radius.
	const RADIUS: f32 = 14.0;
	let Some(Rect { x, y, w, h }) = hole else {
		return String::new();
	};
	let r = RADIUS.min(w / 2.0).min(h / 2.0);
	let (right, bottom) = (x + w, y + h);
	format!(
		"clip-path:path(evenodd,\"M0 0H{width}V{height}H0Z M{} {y}H{}A{r} {r} 0 0 1 {right} \
		 {}V{}A{r} {r} 0 0 1 {} {bottom}H{}A{r} {r} 0 0 1 {x} {}V{}A{r} {r} 0 0 1 {} {y}Z\")",
		x + r,
		right - r,
		y + r,
		bottom - r,
		right - r,
		x + r,
		bottom - r,
		y + r,
		x + r,
	)
}

/// The top of a card `tall` px high in a window `height` px high: below the
/// light, else above it, else inside its foot (a light as large as the
/// window), in the middle without one.
fn place(hole: Option<Rect>, tall: f32, height: f32) -> f32 {
	let Some(hole) = hole else {
		return ((height - tall) / 2.0).max(MARGIN);
	};
	let below = hole.y + hole.h + GAP;
	let above = hole.y - GAP - tall;
	if below + tall + MARGIN <= height {
		below
	} else if above >= MARGIN {
		above
	} else {
		(height - tall - MARGIN * 3.0).max(MARGIN)
	}
}

/// Opens the file at `path` below the demo computer's home in a tab.
fn open(app: &mut Tern, path: &str) {
	let Some(home) = crate::daemon::demo::home() else {
		return;
	};
	let file = FileRef { host: app.session.current_host(), path: home.join(path) };
	file::open_from(app, file::Open::new(file, file::Where::Tab), Origin::Files);
}

/// Taps the middle of `at` with a finger.
fn tap(ui: &mut Document, owner: NodeId, at: Rect) {
	let (x, y) = (at.x + at.w / 2.0, at.y + at.h / 2.0);
	let pointer = Pointer { kind: PointerType::Touch, primary: true, ..Pointer::default() };
	let mods = Modifiers::default();
	ui.handle_input(InputEvent::PointerDown {
		x,
		y,
		button: PointerButton::Primary,
		clicks: 1,
		pointer,
		mods,
	});
	ui.after_for(owner, PRESS_MS, move |doc| {
		doc.handle_input(InputEvent::PointerUp {
			x,
			y,
			button: PointerButton::Primary,
			pointer,
			mods,
		});
	});
}

/// Types `line` into the focused pane a character at a time, then Return.
fn type_line(app: &mut Tern, owner: NodeId, line: &'static str) {
	let Some(pane) = app.session.focus_id() else {
		return;
	};
	let keys = line.chars().chain(std::iter::once('\r'));
	for (index, key) in keys.enumerate() {
		app.ui.after_for(owner, KEY_MS * index as f64, move |doc| {
			super::defer(doc, move |app| {
				if let Some(term) = app.session.pane_mut(pane).and_then(|p| p.term.as_mut()) {
					term.write(key.encode_utf8(&mut [0; char::MAX_LEN_UTF8]).as_bytes());
				}
			});
		});
	}
}

/// Types `line` into the field a tap just focused, then Return.
fn say(ui: &mut Document, owner: NodeId, line: &'static str) {
	/// From the tap to the first character (ms): the field opens.
	const OPENS_MS: f64 = 600.0;
	for (index, key) in line.chars().enumerate() {
		ui.after_for(owner, KEY_MS.mul_add(index as f64, OPENS_MS), move |doc| {
			doc.handle_input(InputEvent::Text(key.to_string()));
		});
	}
	let end = KEY_MS.mul_add(line.chars().count() as f64 + 4.0, OPENS_MS);
	ui.after_for(owner, end, |doc| {
		doc.handle_input(InputEvent::KeyDown {
			key:      Key::Enter,
			mods:     Modifiers::default(),
			repeat:   false,
			physical: Physical::default(),
		});
	});
}

#[cfg(test)]
mod tests {
	use super::*;

	const TALL: f32 = 160.0;
	const HEIGHT: f32 = 844.0;

	fn at(y: f32, h: f32) -> Option<Rect> {
		Some(Rect { x: 0.0, y, w: 390.0, h })
	}

	#[test]
	fn the_card_never_covers_the_light_while_there_is_room_beside_it() {
		for y in (0..HEIGHT as i32 - 44).step_by(20) {
			let top = place(at(y as f32, 44.0), TALL, HEIGHT);
			let clear = top >= y as f32 + 44.0 || top + TALL <= y as f32;
			assert!(clear && top >= 0.0 && top + TALL <= HEIGHT, "light at {y}, card at {top}");
		}
	}

	#[test]
	fn a_light_as_large_as_the_window_keeps_the_card_inside() {
		let top = place(at(0.0, HEIGHT), TALL, HEIGHT);
		assert!(top >= 0.0 && top + TALL <= HEIGHT);
	}
}
