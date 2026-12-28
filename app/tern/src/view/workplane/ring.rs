//! A sheet's ring: its agent's subagents as cards turning above and below
//! it in depth, the carousel the user turns to bring one to the front (the
//! agent canvas's ring, stencil-app's `agents::{cluster, sheet, threads}`).
//!
//! The subagents come from the sheet's omp document ([`discover`]), read
//! again whenever it changed. Each takes the next of the ring's slots,
//! alternating above and below the sheet, which is the ring's slot 0; its
//! card ([`card`]) is a child of the stage beside the panes, so its stacking
//! interleaves with theirs ([`super::level`]), and is placed in depth about
//! the sheet's center by the ring's angle ([`stencil_kit::motion::ring`]).
//! Springs turn the ring (92/15.2), bring a new card in 360 ms after it came
//! (120/15), lift a hovered one (200/26) and fade one a surface shows
//! (260/32). Under the cards, the ring's rails, beads and the threads from
//! each subagent's row to its card ([`draw`]).
//!
//! Clicking a card turns the ring to it; clicking the card in front goes
//! into it ([`super::xp`]). A press on the turned sheet, Escape or the back
//! chip turn the ring back to the sheet, which lies flat again once it rests
//! in front.

mod card;
pub(in crate::view) mod discover;
mod draw;

use serde_json::{Value, json};
#[cfg(native)]
use stencil_harness::Awaiting;
use stencil_i18n::tr;
use stencil_kit::{
	Kbd,
	motion::{
		Spring,
		ring::{self as kit, Geom, wrap},
	},
};
use stencil_math::{Rect, Size, Vec2};
use stencil_term::Document;
use stencil_ui::{Document as UiDoc, Event, EventKind, NodeId, RetainedComponent, Tag, ui};

use self::{
	card::Card,
	discover::{Found, Stamp},
	draw::{Draw, Thread},
};
use super::{BANDS, Depth, Lens, Order, Placed, Plan, Tern, WorkplaneView, level, tab_of};
use crate::layout::Sheet;

/// The ring's spring: stiffness and damping.
const RING: (f64, f64) = (92.0, 15.2);
/// A new card's arrival spring.
const APPEAR: (f64, f64) = (120.0, 15.0);
/// A hovered card's lift spring.
const HOVER: (f64, f64) = (200.0, 26.0);
/// A card's fade while a surface shows it.
const VIS: (f64, f64) = (260.0, 32.0);
/// How long after it came a card starts arriving (ms).
const APPEAR_MS: f64 = 360.0;
/// How near its target a spring rests.
const REST: f64 = 1e-3;
/// How far a thread's start stays inside its sheet's top and bottom (plane
/// px): clear of its head and foot.
const INSIDE: (f32, f32) = (48.0, 44.0);
/// How far the ring turns the sheet before its threads are gone (degrees).
const THREAD_FADE: f64 = 16.0;
/// How long a card or sheet the ring brings to the front wears `.glint`,
/// which sweeps its `.wp-glint` (workplane.css) (ms).
const GLINT_MS: f64 = 700.0;
/// The back chip's margin from the surface's top left (px).
const CHIP_AT: f32 = 16.0;

/// Every sheet's ring on one Workplane.
#[derive(Debug, Default)]
pub(super) struct Rings {
	/// A ring for each sheet, in the order the sheets came.
	list:  Vec<Ring>,
	/// App time of the last tick (ms).
	last:  Option<f64>,
	/// The cards are hidden: the Workplane is out of sight.
	off:   bool,
	/// The back chip (`BackChip`) in `view.over`, once a ring turned.
	chip:  Option<NodeId>,
	/// How many turns away from a sheet there were: the order of the last
	/// one on each ring ([`Ring::turned`]).
	turns: u64,
}

#[derive(Clone, Copy)]
enum RingAction {
	Back,
}

#[derive(Clone, Default, PartialEq)]
struct BackChipProps {
	on:   bool,
	left: f32,
	top:  f32,
	text: String,
}

/// Retained back chip (`esc Back to <agent>`) shown over the surface.
struct BackChip;

impl RetainedComponent for BackChip {
	type Action = RingAction;
	type Props<'a> = BackChipProps;
	type State = BackChipProps;

	fn mount(doc: &mut UiDoc, parent: NodeId, props: BackChipProps) -> (NodeId, BackChipProps) {
		let root = doc.create(Tag::Button);
		doc.append(parent, root);
		(root, props)
	}

	fn patch(_doc: &mut UiDoc, _root: NodeId, state: &mut BackChipProps, props: BackChipProps) {
		*state = props;
	}

	fn render(doc: &mut UiDoc, root: NodeId, state: &mut BackChipProps) {
		ui!(patch doc, root =>
			<button class="wp-back" class:on={state.on} type="button" style:left={state.left} style:top={state.top}
				memo={state.clone()}
				on:click={|doc: &mut UiDoc, ev: &mut Event| {
					ev.stop();
					doc.emit(ev.current, RingAction::Back);
				}}>
				<Kbd key="esc"/>
				<span class="label">{state.text.as_str()}</span>
			</button>
		);
	}
}

/// One sheet's ring.
#[derive(Debug)]
struct Ring {
	/// The sheet's pane.
	sheet:   u64,
	/// What its document was read at.
	read:    Option<Stamp>,
	/// Its subagents, in the order they came.
	members: Vec<Member>,
	/// The ring's angle (degrees): the angle of what is in front.
	spin:    Spring,
	/// The angle it springs toward.
	target:  f64,
	/// The angle the sheet's pose was last written at.
	posed:   f64,
	/// The subagent in front; `None`: the sheet.
	front:   Option<String>,
	/// The order of its last turn away from the sheet ([`Rings::turns`]).
	turned:  u64,
	/// Its drawing on the plane, while it has subagents.
	draw:    Option<Draw>,
}

/// A subagent on a ring.
#[derive(Debug)]
struct Member {
	/// What its document says of it.
	found:   Found,
	/// Its slot: ±1, ±2, …
	slot:    f64,
	/// Its angle on the ring (`slot` × [`kit::S`]).
	theta:   f64,
	/// Its arrival.
	appear:  Spring,
	/// The app time its arrival starts, until it did.
	due:     Option<f64>,
	/// Its lift under the pointer, and the lift it springs toward.
	hover:   (Spring, f64),
	/// How much it shows (a surface showing it hides it), and toward what.
	vis:     (Spring, f64),
	/// The app time it came: its thread draws on from then.
	born:    f64,
	/// Its card.
	card:    Card,
	/// Where its card shows, as last written.
	written: Option<Placed>,
	/// Where it sits on the ring now.
	g:       Option<Geom>,
	/// Its row's ghost is still to fly to it.
	ghost:   bool,
}

impl Member {
	/// Whether any of its springs still moves, or its arrival is due.
	fn moving(&self) -> bool {
		self.due.is_some()
			|| !rests(&self.appear, 1.0)
			|| !rests(&self.hover.0, self.hover.1)
			|| !rests(&self.vis.0, self.vis.1)
	}
}

/// How many of the subagents `doc` shows still run ([`Found::live`]): what
/// a sheet's card says it waits on ([`super::chrome`]).
pub(super) fn running(doc: &Document) -> usize {
	discover::discover(doc)
		.iter()
		.filter(|found| found.live())
		.count()
}

/// Whether `s` rests at `target`.
fn rests(s: &Spring, target: f64) -> bool {
	(s.x - target).abs() < REST && s.v.abs() < REST
}

/// Steps `s` toward `target` by `dt` s, landing on it once it rests.
fn step(s: &mut Spring, target: f64, (k, c): (f64, f64), dt: f64) {
	s.step(target, k, c, dt);
	if rests(s, target) {
		*s = Spring::at(target);
	}
}

impl Ring {
	/// A ring for sheet `sheet`, at its front.
	const fn new(sheet: u64) -> Self {
		Self {
			sheet,
			read: None,
			members: Vec::new(),
			spin: Spring::at(0.0),
			target: 0.0,
			posed: 0.0,
			front: None,
			turned: 0,
			draw: None,
		}
	}

	/// Whether it still moves.
	fn moving(&self) -> bool {
		!rests(&self.spin, self.target) || self.members.iter().any(Member::moving)
	}

	/// Subagent `agent`.
	fn member(&self, agent: &str) -> Option<&Member> {
		self.members.iter().find(|m| m.found.id == agent)
	}

	/// Subagent `agent`, to change.
	fn member_mut(&mut self, agent: &str) -> Option<&mut Member> {
		self.members.iter_mut().find(|m| m.found.id == agent)
	}

	/// Takes what it mounted away.
	fn remove(&self, ui: &mut UiDoc) {
		for m in &self.members {
			if ui.contains(m.card.root) {
				ui.remove(m.card.root);
			}
		}
		if let Some(draw) = &self.draw {
			draw.remove(ui);
		}
	}
}

/// Where a box at `alpha` degrees around the ring of `ring` sits and shows
/// (`placeSheets`): arriving (`appear`, -0.2 to 1.2, from slot side `side`),
/// lifted (`hover`) and shown (`vis`) as much as they say. With its
/// stacking order on the ring.
fn place(
	ring: &kit::Ring,
	alpha: f64,
	side: f64,
	appear: f64,
	hover: f64,
	vis: f64,
) -> (Geom, Depth, Order) {
	let ap = appear.clamp(-0.2, 1.2);
	let born = ap.clamp(0.0, 1.0);
	let alpha = alpha - side * (1.0 - born) * kit::S * 0.45;
	let mut g = ring.geom(alpha);
	g.s *= (0.86 + 0.14 * ap) * (1.0 + 0.03 * hover);
	let opacity = kit::opacity_at(g.d) * (born * 1.3).clamp(0.0, 1.0) * vis.clamp(0.0, 1.0);
	let fog = (kit::fog_at(g.d) - hover * 0.16).clamp(0.0, 1.0);
	let blur = kit::blur_at(g.d) * (1.0 - hover * 0.7);
	#[expect(clippy::cast_possible_truncation, reason = "plane px and fractions")]
	let depth = Depth {
		x:       0.0,
		y:       (g.y * 100.0).round() as f32 / 100.0,
		z:       (g.z * 100.0).round() as f32 / 100.0,
		rx:      (g.tilt * 1000.0).round() as f32 / 1000.0,
		ry:      0.0,
		s:       (g.s * 10_000.0).round() as f32 / 10_000.0,
		opacity: (opacity * 1000.0).round() as f32 / 1000.0,
		blur:    (blur * 100.0).round() as f32 / 100.0,
		fog:     (fog * 1000.0).round() as f32 / 1000.0,
	};
	let order = if g.d < 0.5 {
		Order::Front
	} else if g.d <= 1.0 + 1e-6 {
		Order::Near
	} else {
		Order::Back
	};
	(g, depth, order)
}

/// The ring a sheet of `size` turns on.
fn ring_of(size: Size) -> kit::Ring {
	kit::Ring::new(f64::from(size.w), f64::from(size.h))
}

/// The stacking band of a box at level `z` ([`super::level`]). A sheet a
/// surface raised over the plane ([`super::xp`]) counts in the top band:
/// its cards stay under the plane's layer, dimmed with the plane.
fn band(z: i32) -> usize {
	usize::try_from((z - 1).max(0) / 4)
		.unwrap_or_default()
		.min(BANDS - 1)
}

impl Rings {
	/// Turns the sheets of `plan` its rings hold off their front in depth
	/// (`lens` places their boxes), and stacks them with their cards; a
	/// sheet at rest in front stays flat, its text crisp.
	pub(super) fn pose(&self, lens: &Lens, sheets: &[Sheet], plan: &mut Plan) {
		for ring in &self.list {
			let alpha = wrap(-ring.spin.x);
			if alpha.abs() < REST && ring.front.is_none() {
				continue;
			}
			let Some(sheet) = sheets.iter().find(|s| s.pane == ring.sheet) else {
				continue;
			};
			let Some(p) = plan.of_mut(ring.sheet) else {
				continue;
			};
			let (_, depth, order) = place(&ring_of(sheet.size), alpha, 0.0, 1.0, 0.0, 1.0);
			*p = lens.posed(sheet.at, sheet.size, depth, level(band(p.z), order), p.tile);
		}
	}

	/// Takes the cards it mounted on the stage away, as its Workplane goes.
	pub(super) fn release(&self, ui: &mut UiDoc) {
		for ring in &self.list {
			ring.remove(ui);
		}
		if let Some(chip) = self.chip.filter(|&c| ui.contains(c)) {
			ui.remove(chip);
		}
	}

	/// Whether a ring still moves.
	fn moving(&self) -> bool {
		self.list.iter().any(Ring::moving)
	}

	/// The ring of sheet `sheet`.
	fn of(&self, sheet: u64) -> Option<&Ring> {
		self.list.iter().find(|r| r.sheet == sheet)
	}

	/// The ring of sheet `sheet`, to change.
	fn of_mut(&mut self, sheet: u64) -> Option<&mut Ring> {
		self.list.iter_mut().find(|r| r.sheet == sheet)
	}
}

/// Workplane `id`'s rings, to change.
fn rings_mut(app: &mut Tern, id: u64) -> Option<&mut Rings> {
	app.stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
		.map(|v| &mut v.rings)
}

/// Steps Workplane `id`'s rings at app time `now` and writes what moved;
/// whether one still moves.
///
/// It reads a sheet's document again once it changed, steps the springs,
/// places the cards and draws the rails, beads and threads where the camera
/// puts them this frame, and writes the sheets' poses when a ring turned.
pub(super) fn tick(app: &mut Tern, id: u64, now: f64) -> bool {
	let showing = app
		.stage
		.pane_root(id)
		.is_some_and(|root| !app.ui.has_class(root, "off"));
	let Tern { ui, stage, .. } = app;
	let Some(rings) = stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
		.map(|v| &mut v.rings)
	else {
		return false;
	};
	let dt = ((now - rings.last.unwrap_or(now)) / 1000.0).clamp(0.0, 0.05);
	rings.last = Some(now);
	let hide = !showing;
	let flip = rings.off != hide;
	rings.off = hide;
	if flip {
		let cards: Vec<NodeId> = rings
			.list
			.iter()
			.flat_map(|r| r.members.iter().map(|m| m.card.root))
			.collect();
		for card in cards {
			ui.toggle_class(card, "off", hide);
		}
	}
	if !showing {
		return false;
	}
	let sheets: Vec<u64> = rings.list.iter().map(|r| r.sheet).collect();
	for sheet in sheets {
		read(app, id, sheet, now);
	}
	let Some(rings) = rings_mut(app, id) else {
		return false;
	};
	let mut turned = false;
	for ring in &mut rings.list {
		step(&mut ring.spin, ring.target, RING, dt);
		if ring.spin.x != ring.posed {
			ring.posed = ring.spin.x;
			turned = true;
		}
		for m in &mut ring.members {
			if m.due.is_some_and(|due| now >= due) {
				m.due = None;
			}
			let appear = if m.due.is_some() { 0.0 } else { 1.0 };
			step(&mut m.appear, appear, APPEAR, dt);
			step(&mut m.hover.0, m.hover.1, HOVER, dt);
			step(&mut m.vis.0, m.vis.1, VIS, dt);
		}
	}
	let moving = rings.moving();
	if turned {
		super::apply(app, id);
	}
	let drawing = draw_rings(app, id, now);
	moving || drawing
}

/// Reads sheet `sheet`'s document once it changed since the last read, and
/// follows what it says on its ring: cards for subagents that came, what
/// each does, and none for those gone.
fn read(app: &mut Tern, id: u64, sheet: u64, now: f64) {
	let doc = app
		.session
		.pane(sheet)
		.and_then(|p| p.term.as_ref())
		.and_then(|term| term.screen().surfaces().live())
		.map(|s| (discover::stamp(s.key(), s.doc()), s.doc()));
	let Some(rings) = app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.map(|v| &v.rings)
	else {
		return;
	};
	let Some(ring) = rings.of(sheet) else {
		return;
	};
	let stamp = doc.as_ref().map(|(s, _)| *s);
	if ring.read == stamp {
		return;
	}
	let seen = ring.read.is_some();
	let found = doc.map_or_default(|(_, doc)| discover::discover(doc));
	follow(app, id, sheet, stamp, seen, found, now);
}

/// Follows `found`, sheet `sheet`'s subagents as its document read at
/// `stamp` says (`seen`: a read came before), on its ring.
fn follow(
	app: &mut Tern,
	id: u64,
	sheet: u64,
	stamp: Option<Stamp>,
	seen: bool,
	found: Vec<Found>,
	now: f64,
) {
	let stage_root = app.stage.root();
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::workplane::WorkplaneView>(id) else {
		return;
	};
	let world = view.world;
	let off = view.rings.off;
	let Some(ring) = view.rings.of_mut(sheet) else {
		return;
	};
	ring.read = stamp;
	// Those gone take their cards with them.
	ring.members.retain(|m| {
		let kept = found.iter().any(|f| f.id == m.found.id);
		if !kept && ui.contains(m.card.root) {
			ui.remove(m.card.root);
		}
		kept
	});
	if let Some(draw) = ring.draw.as_mut() {
		let members = &ring.members;
		draw.retain(ui, |agent| members.iter().any(|m| m.found.id == agent));
	}
	if ring
		.front
		.as_deref()
		.is_some_and(|f| ring.member(f).is_none())
	{
		ring.front = None;
		ring.target = ring.spin.x + wrap(-ring.spin.x);
	}
	for f in found {
		if let Some(m) = ring.member_mut(&f.id) {
			if m.found != f {
				m.card.fill(ui, &f);
				m.found = f;
			}
			continue;
		}
		let used: Vec<f64> = ring.members.iter().map(|m| m.slot).collect();
		let parent = f
			.parent
			.as_deref()
			.and_then(|p| ring.member(p))
			.map_or(0.0, |p| p.slot);
		let kids = ring
			.members
			.iter()
			.filter(|m| m.found.parent == f.parent)
			.count();
		let slot = kit::slot(&used, parent, kids);
		let card = Card::mount(ui, stage_root);
		card.fill(ui, &f);
		ui.toggle_class(card.root, "off", off);
		listen(ui, card.root, id, sheet, &f.id);
		ring.members.push(Member {
			found: f,
			slot,
			theta: slot * kit::S,
			appear: Spring::at(0.0),
			due: Some(now + APPEAR_MS),
			hover: (Spring::at(0.0), 0.0),
			vis: (Spring::at(1.0), 1.0),
			born: now,
			card,
			written: None,
			g: None,
			ghost: seen,
		});
	}
	match (&ring.draw, ring.members.is_empty()) {
		(None, false) => ring.draw = Some(Draw::mount(ui, world)),
		(Some(draw), true) => {
			draw.remove(ui);
			ring.draw = None;
		},
		_ => {},
	}
	update_front(ui, ring);
	chip(app, id);
}

/// Wires subagent `agent`'s card `root` on sheet `sheet`'s ring: a click
/// turns the ring to it, or goes into it once in front; the pointer over it
/// lifts it unless it is in front.
fn listen(ui: &mut UiDoc, root: NodeId, id: u64, sheet: u64, agent: &str) {
	let a = agent.to_owned();
	ui.on(root, EventKind::Click, move |doc, ev| {
		ev.stop();
		let a = a.clone();
		super::super::defer(doc, move |app| click(app, id, sheet, &a));
	});
	let a = agent.to_owned();
	ui.on(root, EventKind::PointerEnter, move |doc, _| {
		let a = a.clone();
		super::super::defer(doc, move |app| hover(app, id, sheet, &a, true));
	});
	let a = agent.to_owned();
	ui.on(root, EventKind::PointerLeave, move |doc, _| {
		let a = a.clone();
		super::super::defer(doc, move |app| hover(app, id, sheet, &a, false));
	});
}

/// A click on subagent `agent`'s card on sheet `sheet`'s ring.
fn click(app: &mut Tern, id: u64, sheet: u64, agent: &str) {
	let front = app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.and_then(|v| v.rings.of(sheet))
		.is_some_and(|r| r.front.as_deref() == Some(agent));
	if front {
		let target = super::xp::Target::Subagent { sheet, agent: agent.to_owned() };
		super::xp::open(app, id, target);
	} else {
		// The card is on the ring: the turn cannot fail.
		let _ = turn(app, id, sheet, Some(agent));
	}
}

/// The pointer came over subagent `agent`'s card (`on`) or left it.
fn hover(app: &mut Tern, id: u64, sheet: u64, agent: &str, on: bool) {
	let Tern { ui, stage, .. } = app;
	let Some(ring) = stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
		.and_then(|v| v.rings.of_mut(sheet))
	else {
		return;
	};
	let front = ring.front.as_deref() == Some(agent);
	let Some(m) = ring.member_mut(agent) else {
		return;
	};
	let lift = on && !front;
	m.hover.1 = if lift { 1.0 } else { 0.0 };
	// The class also asks for the frame the lift starts in.
	ui.toggle_class(m.card.root, "hover", lift);
}

/// Marks what is in front of `ring`: `.front` on its card.
fn update_front(ui: &mut UiDoc, ring: &mut Ring) {
	for m in &mut ring.members {
		let front = ring.front.as_deref() == Some(m.found.id.as_str());
		ui.toggle_class(m.card.root, "front", front);
		if front {
			m.hover.1 = 0.0;
			ui.remove_class(m.card.root, "hover");
		}
	}
}

/// Places Workplane `id`'s cards where the camera puts them at app time
/// `now` and draws its rings' rails, beads and threads; whether a thread is
/// still drawing on.
fn draw_rings(app: &mut Tern, id: u64, now: f64) -> bool {
	let Some(tab) = tab_of(app, id) else {
		return false;
	};
	let Some(view) = app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.filter(|v| v.measured)
	else {
		return false;
	};
	let sheets = view.sheets(tab);
	let plan = view.plan(tab);
	let lens = view.lens();
	let open = view.xp.is_open();
	// Each subagent's row: where its thread starts.
	let rows = rows(app, id, &sheets);
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::workplane::WorkplaneView>(id) else {
		return false;
	};
	let over = view.over;
	let mut drawing = false;
	for ring in &mut view.rings.list {
		let Some(sheet) = sheets.iter().find(|s| s.pane == ring.sheet) else {
			continue;
		};
		if ring.members.is_empty() {
			continue;
		}
		let z = plan.of(ring.sheet).map_or(1, |p| p.z);
		let kr = ring_of(sheet.size);
		let sheet_alpha = wrap(-ring.spin.x);
		let fade = (1.0 - sheet_alpha.abs() / THREAD_FADE).clamp(0.0, 1.0);
		let Some(draw) = ring.draw.as_mut() else {
			continue;
		};
		draw.show(ui);
		draw.rails(ui, &kr, sheet.at, sheet.size);
		let (sg, ..) = place(&kr, sheet_alpha, 0.0, 1.0, 0.0, 1.0);
		draw.bead(ui, None, &kr, sheet.at, (&sg, sheet_alpha, 1.0));
		let frame = sheet.frame();
		for m in &mut ring.members {
			let alpha = wrap(m.theta - ring.spin.x);
			let (g, depth, mut order) =
				place(&kr, alpha, kit::sign(m.slot), m.appear.x, m.hover.0.x, m.vis.0.x);
			// Only the card currently selected as front may take Order::Front;
			// when the main sheet sits in front (`ring.front.is_none()`), keep
			// every subagent card behind it.
			if matches!(order, Order::Front) && ring.front.as_deref() != Some(m.found.id.as_str()) {
				order = Order::Near;
			}
			m.g = Some(g);
			let p = lens.posed(sheet.at, sheet.size, depth, level(band(z), order), false);
			if m.written != Some(p) {
				super::write(ui, m.card.root, &p);
				m.written = Some(p);
			}
			draw.bead(ui, Some(&m.found.id), &kr, sheet.at, (&g, alpha, m.appear.x));
			let row = rows
				.iter()
				.find(|(pane, node, _)| *pane == ring.sheet && *node == m.found.node)
				.map(|(.., r)| *r);
			let side: f32 = if wrap(m.theta) >= 0.0 { 1.0 } else { -1.0 };
			let thread = row.filter(|_| !open).map(|row| {
				let x = if side > 0.0 { row.x + row.w } else { row.x };
				let mut y = row.y + row.h / 2.0;
				let (lo, hi) = (frame.y + INSIDE.0, frame.y + frame.h - INSIDE.1);
				let mut vis = fade * (m.appear.x * 1.2).clamp(0.0, 1.0);
				if y < lo {
					vis *= f64::from((1.0 - (lo - y) / 140.0).clamp(0.25, 1.0));
					y = lo;
				}
				if y > hi {
					vis *= f64::from((1.0 - (y - hi) / 140.0).clamp(0.25, 1.0));
					y = hi;
				}
				let edge = f64::from(side * sheet.size.w / 2.0);
				Thread {
					from: Vec2::new(x, y),
					to: sheet.at + draw::point(kit::proj_local(&g, edge, 0.0, None)),
					side,
					d: g.d,
					vis,
					prog: draw::progress(now, m.born),
					live: m.found.live(),
				}
			});
			drawing |= thread
				.as_ref()
				.is_some_and(|t| t.vis >= 0.01 && t.prog < 1.0);
			draw.link(ui, ring.sheet, &m.found.id, thread.as_ref());
			if m.ghost
				&& let Some(t) = thread.as_ref().filter(|t| t.vis >= 0.5)
			{
				m.ghost = false;
				let from = lens.to_stage(t.from);
				let k = lens.zoom();
				let (rw, rh) = row.map_or((0.0, 0.0), |r| (r.w * k, r.h * k));
				let left = if side > 0.0 { from.x - rw } else { from.x };
				let box_ = Rect::new(left, from.y - rh / 2.0, rw, rh);
				let (gz, ..) = place(&kr, alpha, 0.0, 1.0, 0.0, 1.0);
				let to = lens.to_stage(sheet.at + draw::point(kit::proj_local(&gz, 0.0, 0.0, None)));
				draw::ghost(ui, over, (&m.found.name, &m.found.task), box_, to, &gz, k);
			}
		}
	}
	drawing
}

/// Where each subagent's row shows on its sheet (plane px), for the rings
/// of Workplane `id` that have subagents: the sheet's pane, the row's node
/// and its box. Measured against the sheet's pane in the same layout, so
/// the camera's moves between frames leave it right.
fn rows(app: &mut Tern, id: u64, sheets: &[Sheet]) -> Vec<(u64, String, Rect)> {
	let wanted: Vec<(u64, Vec<String>)> = app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.map_or_default(|v| {
			v.rings
				.list
				.iter()
				.filter(|r| !r.members.is_empty())
				.map(|r| (r.sheet, r.members.iter().map(|m| m.found.node.clone()).collect()))
				.collect()
		});
	let Tern { ui, stage, session, .. } = app;
	let mut out = Vec::new();
	for (pane, nodes) in wanted {
		let Some(sheet) = sheets.iter().find(|s| s.pane == pane) else {
			continue;
		};
		let (Some(root), Some(term)) =
			(stage.pane_root(pane), session.pane(pane).and_then(|p| p.term.as_ref()))
		else {
			continue;
		};
		let Some(view) = stage.surfaces(pane).and_then(|v| v.live(term)) else {
			continue;
		};
		let r = ui.rect(root).raw();
		if r.w <= 0.0 {
			continue;
		}
		let k = sheet.size.w / r.w;
		let frame = sheet.frame();
		for node in nodes {
			let Some(row) = view.rect(ui, &node).filter(|row| row.w > 0.0) else {
				continue;
			};
			let at = Rect::new(
				frame.x + (row.x - r.x) * k,
				frame.y + (row.y - r.y) * k,
				row.w * k,
				row.h * k,
			);
			out.push((pane, node, at));
		}
	}
	out
}

/// Follows the session and each sheet's agent for Workplane `id`, which
/// shows: a ring for each sheet, a card for each subagent its agent runs.
pub(super) fn sync(app: &mut Tern, id: u64) {
	let Some(sheets) =
		tab_of(app, id).map(|t| t.sheets.iter().map(|s| s.pane).collect::<Vec<u64>>())
	else {
		return;
	};
	let now = app.ui.now;
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::workplane::WorkplaneView>(id) else {
		return;
	};
	let rings = &mut view.rings;
	rings.list.retain(|r| {
		let kept = sheets.contains(&r.sheet);
		if !kept {
			r.remove(ui);
		}
		kept
	});
	for &sheet in &sheets {
		if rings.of(sheet).is_none() {
			rings.list.push(Ring::new(sheet));
		}
	}
	for sheet in sheets {
		read(app, id, sheet, now);
	}
	chip(app, id);
}

/// The stage box subagent `agent`'s card on sheet `sheet`'s ring shows in,
/// where a surface going into it grows from ([`super::xp`]).
pub(super) fn card(app: &Tern, id: u64, sheet: u64, agent: &str) -> Option<Rect> {
	let view = app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)?;
	let tab = tab_of(app, id)?;
	let sheets = view.sheets(tab);
	let s = sheets.iter().find(|s| s.pane == sheet)?;
	let g = view.rings.of(sheet)?.member(agent)?.g?;
	let lens = view.lens();
	let (hw, hh) = (f64::from(s.size.w) / 2.0, f64::from(s.size.h) / 2.0);
	let corners = [(-hw, -hh), (hw, -hh), (-hw, hh), (hw, hh)]
		.map(|(x, y)| lens.to_stage(s.at + draw::point(kit::proj_local(&g, x, y, None))));
	let (mut lo, mut hi) = (corners[0], corners[0]);
	for c in corners {
		lo = lo.min(c);
		hi = hi.max(c);
	}
	Some(Rect::new(lo.x, lo.y, hi.x - lo.x, hi.y - lo.y))
}

/// Hides (`open`) or shows again the card of `agent` on sheet `sheet`'s
/// ring while a surface shows it ([`super::xp`]).
pub(super) fn set_open(app: &mut Tern, id: u64, sheet: u64, agent: &str, open: bool) {
	let Tern { ui, stage, .. } = app;
	let Some(m) = stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
		.and_then(|v| v.rings.of_mut(sheet))
		.and_then(|r| r.member_mut(agent))
	else {
		return;
	};
	m.vis.1 = if open { 0.0 } else { 1.0 };
	// The class also asks for the frame the fade starts in.
	ui.toggle_class(m.card.root, "open", open);
}

/// Escape on the plane: turns a ring turned to a subagent back to its
/// sheet (the one turned last); whether one turned.
pub(super) fn back(app: &mut Tern, id: u64) -> bool {
	let sheet = app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.and_then(|v| {
			v.rings
				.list
				.iter()
				.filter(|r| r.front.is_some())
				.max_by_key(|r| r.turned)
				.map(|r| r.sheet)
		});
	sheet.is_some_and(|sheet| turn(app, id, sheet, None).is_ok())
}

/// A press on sheet `sheet`'s block while its ring shows a subagent in
/// front: the ring turns back to the sheet; whether it took the press.
pub(super) fn press_sheet(app: &mut Tern, id: u64, sheet: u64) -> bool {
	let turned = app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.and_then(|v| v.rings.of(sheet))
		.is_some_and(|r| r.front.is_some());
	turned && turn(app, id, sheet, None).is_ok()
}

/// Turns sheet `sheet`'s ring to subagent `agent` (`None`: back to the
/// sheet), as clicking its card does: the ring springs the short way
/// round, and a glint sweeps what comes to the front ([`sweep`]).
///
/// # Errors
/// When the ring has no card for `agent`.
pub(super) fn turn(app: &mut Tern, id: u64, sheet: u64, agent: Option<&str>) -> Result<(), String> {
	let missing = || tr!("stage.workplane_ring.no_subagent", agent = agent.unwrap_or_default());
	let sheet_root = app.stage.pane_root(sheet);
	let Tern { ui, stage, .. } = app;
	let rings = stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
		.map(|v| &mut v.rings)
		.ok_or_else(missing)?;
	rings.turns += 1;
	let turns = rings.turns;
	let ring = rings.of_mut(sheet).ok_or_else(missing)?;
	let (theta, glint) = match agent {
		Some(agent) => {
			let m = ring.member(agent).ok_or_else(missing)?;
			(m.theta, Some(m.card.root))
		},
		None => (0.0, sheet_root),
	};
	ring.front = agent.map(str::to_owned);
	if agent.is_some() {
		ring.turned = turns;
	}
	ring.target = ring.spin.x + wrap(theta - ring.spin.x);
	let moved = (ring.target - ring.spin.x).abs() > 1.0;
	update_front(ui, ring);
	if moved && let Some(glint) = glint {
		sweep(ui, glint);
	}
	chip(app, id);
	Ok(())
}

/// Sweeps the glint of `el` (a card, or a sheet's pane), the parent of
/// its `.wp-glint`, as the ring brings it to the front.
fn sweep(ui: &mut UiDoc, el: NodeId) {
	ui.add_class(el, "glint");
	ui.after_for(el, GLINT_MS, move |doc| {
		doc.remove_class(el, "glint");
	});
}

/// Shows Workplane `id`'s back chip (`esc Back to <agent>`) at the
/// surface's top left while one of its rings shows a subagent in front,
/// naming the agent of the sheet turned last.
fn chip(app: &mut Tern, id: u64) {
	let turned = app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.and_then(|v| {
			v.rings
				.list
				.iter()
				.filter(|r| r.front.is_some())
				.max_by_key(|r| r.turned)
				.map(|r| r.sheet)
		});
	let name = turned.map(|sheet| {
		let card = super::chrome::title(app, sheet).map(std::borrow::Cow::Borrowed);
		card
			.or_else(|| app.session.pane(sheet).and_then(|p| p.title()))
			.filter(|t| !t.is_empty())
			.map_or_else(
				|| tr!("stage.workplane_ring.agent").into_owned(),
				std::borrow::Cow::into_owned,
			)
	});
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::workplane::WorkplaneView>(id) else {
		return;
	};
	let Some(name) = name else {
		if let Some(chip) = view.rings.chip.filter(|&c| ui.contains(c)) {
			let prev = ui
				.component_state::<BackChip>(chip)
				.cloned()
				.unwrap_or_default();
			ui.patch_component::<BackChip>(chip, BackChipProps { on: false, ..prev });
		}
		return;
	};
	let chip_at = |origin: f32| ((origin + CHIP_AT) * 10.0).round_ties_even() / 10.0;
	let props = BackChipProps {
		on:   true,
		left: chip_at(view.origin.x),
		top:  chip_at(view.origin.y),
		text: tr!("stage.workplane_ring.back", agent = name),
	};
	if let Some(chip) = view.rings.chip.filter(|&c| ui.contains(c)) {
		ui.patch_component::<BackChip>(chip, props);
	} else {
		let chip = ui.mount_component::<BackChip>(view.over, props);
		ui.on_action::<RingAction>(chip, move |doc, _| {
			super::super::defer(doc, move |app| {
				back(app, id);
			});
			true
		});
		view.rings.chip = Some(chip);
	}
}

/// How many subagent cards Workplane `id`'s rings show.
#[cfg(native)]
pub(super) fn cards(app: &Tern, id: u64) -> usize {
	app.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.map_or(0, |v| v.rings.list.iter().map(|r| r.members.len()).sum())
}

/// What a `workplane turn …` command waits for: the shown Workplane's rings
/// at rest.
#[cfg(native)]
pub(super) fn turned(app: &Tern) -> Awaiting {
	let moving = super::shown(app)
		.and_then(|id| {
			app.stage
				.registered::<crate::view::workplane::WorkplaneView>(id)
		})
		.is_some_and(|v| v.rings.moving());
	if moving {
		Awaiting::Clock
	} else {
		Awaiting::Nothing
	}
}

/// What a `workplane subagents` command waits for: the cards it counts
/// (the agents' output, in real time), then the rings at rest.
#[cfg(native)]
pub(super) fn arrived(app: &Tern) -> Awaiting {
	if !super::subagents_shown(app) {
		return Awaiting::Work;
	}
	turned(app)
}

/// Workplane view `view`'s rings, for `ctl state` and scenarios: each
/// sheet's angle, what is in front and its subagents.
pub(super) fn state(view: &WorkplaneView) -> Value {
	let rings: Vec<Value> = view
		.rings
		.list
		.iter()
		.filter(|r| !r.members.is_empty())
		.map(|r| {
			let members: Vec<Value> = r
				.members
				.iter()
				.map(|m| {
					json!({
						"agent": m.found.id, "name": m.found.name, "status": m.found.status,
						"slot": m.slot, "front": r.front.as_deref() == Some(m.found.id.as_str()),
						"open": m.vis.1 == 0.0, "shown": m.appear.x,
					})
				})
				.collect();
			json!({
				"sheet": r.sheet, "angle": r.spin.x, "target": r.target, "front": r.front,
				"moving": r.moving(), "members": members,
			})
		})
		.collect();
	json!(rings)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_ring_at_rest_in_front_leaves_its_sheet_flat_and_a_turned_one_poses_it() {
		let lens = Lens {
			v:      stencil_kit::motion::plane::Viewport { ox: 0.0, oy: 0.0, w: 1280.0, h: 800.0 },
			origin: Vec2::ZERO,
			cam:    stencil_kit::motion::plane::Cam { x: 0.0, y: 0.0, k: 1.0 },
			rests:  true,
			recede: None,
			corner: 0.0,
		};
		let sheets = vec![Sheet::new(7, Vec2::ZERO, 0)];
		let flat = lens.plan(&sheets);
		let mut rings = Rings::default();
		rings.list.push(Ring::new(7));
		let mut plan = lens.plan(&sheets);
		rings.pose(&lens, &sheets, &mut plan);
		assert_eq!(plan.of(7), flat.of(7), "at rest in front the sheet stays as it lies");
		// Turned to the subagent one slot above: the sheet sits one slot
		// below, smaller, tilted away, fogged and a step back in stacking.
		let ring = &mut rings.list[0];
		ring.spin = Spring::at(kit::S);
		ring.front = Some("A".into());
		let mut plan = lens.plan(&sheets);
		rings.pose(&lens, &sheets, &mut plan);
		let posed = plan.of(7).expect("the sheet");
		let was = flat.of(7).expect("the sheet");
		let d = posed.depth.expect("a pose");
		assert!(d.y > 100.0, "below the axis: {}", d.y);
		assert!(d.z < 0.0 && d.rx < 0.0 && (d.s - 0.5).abs() < 1e-3, "{d:?}");
		assert!(d.fog > 0.1 && d.opacity < 1.0, "{d:?}");
		assert_eq!(posed.z, was.z - 1, "Near, one under Front");
		assert_eq!((posed.w, posed.h), (was.w, was.h), "laid out at its own size");
	}

	#[test]
	fn cards_take_slots_by_distance_and_stack_behind_the_front() {
		let ring = ring_of(Size::new(640.0, 580.0));
		let (g1, d1, o1) = place(&ring, kit::S, 1.0, 1.0, 0.0, 1.0);
		let (_, d2, o2) = place(&ring, 2.0 * kit::S, 1.0, 1.0, 0.0, 1.0);
		let (_, d0, o0) = place(&ring, 0.0, 1.0, 1.0, 0.0, 1.0);
		assert_eq!((o0, o1, o2), (Order::Front, Order::Near, Order::Back));
		assert!(g1.y < 0.0, "slot 1 is above the sheet");
		assert!(d2.blur > d1.blur && d2.fog > d1.fog && d2.opacity < d1.opacity);
		assert_eq!(d0, Depth::FLAT);
		// Not yet arrived: it waits nearer the front, behind the sheet, unseen.
		let (_, born, _) = place(&ring, kit::S, 1.0, 0.0, 0.0, 1.0);
		assert!(born.opacity == 0.0 && born.y > d1.y && born.y < 0.0);
	}
}
