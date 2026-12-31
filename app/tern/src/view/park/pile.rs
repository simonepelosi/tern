//! The resting pile: the parked panes' cards on the stage's bottom edge.
//!
//! A half-disc pocket (`.pk-pocket`, shown while the pointer is on the pile
//! or a pane is dragged) sits on the edge, and the cards fan out of it from
//! a pivot below the edge ([`fan`]), so only their tops show: each card's
//! index, its program's symbol (or a card-form title's icon) and its name
//! (that title's code, else the title). Stack 1 fans to the left, stack 2
//! (needs you) to the right, apart and standing taller ([`LIFT`]). A card's
//! paper says its state (`park.css`): idle cards dim,
//! working ones in the accent's hue, those that need you red; the pile
//! shows no state dot.
//! A card arrives from below; one that comes to need you hops across to the
//! end of stack 2 (its face is taken again). The pointer on a card lifts it
//! out of the fan, upright and larger, and turns it over to its back, its
//! index over its full title ([`super::turn`]); a click deals it. Only the
//! risen picture moves (`.pk-rise`, which the pointer passes through): the
//! card's slot stays where the fan put it, reaching up over the risen card
//! while the pointer is on it, so the card under the pointer stays the one
//! lifted however it moves ([`stand`]). The hand rises from the
//! pile's cards and goes back into them ([`spot`]).
//!
//! **Many cards.** The pile shows at most [`SHOWN`] cards ([`front`]):
//! stack 2's newest, keeping a place for stack 1's newest (the pane just
//! parked); a count by the fan's left end (`.pk-more`) says how many older
//! ones it leaves out, and a click on it raises the hand, which holds every
//! card (they rise into it from under the stage's edge). Cards left out are
//! not mounted, so they neither paint nor have their faces taken
//! ([`super::face`]).
//!
//! **Size.** Drawn at its own size on stages up to [`BASE`], the pile
//! grows with a larger stage ([`zoom`], inline `zoom`) up to [`MAX_ZOOM`].
//! A card pressed with the secondary button (⌃-click on macOS) and dragged
//! up grows it, down shrinks it, [`DOUBLE`] px to double or halve it
//! ([`size`]), and the size it is let go at stays
//! ([`crate::settings::Settings::park_pile_size`], on top of the stage's).
//!
//! **Place.** The pile rests in the middle of the bottom edge; a card
//! pressed and moved sideways slides it along the edge, kept [`MARGIN`] px
//! inside the stage ([`left`]), and the place it is let go at stays
//! ([`crate::settings::Settings::park_pile`], a share of the stage's width).
//!
//! **Out of the caret's way.** While the line being typed reaches under its
//! cards, the pile turns see-through ([`dodge`], `.dodge`), as a `PiP`
//! does over the caret (omp's composer's too); the pointer over it brings it
//! back, so the mouse reaches it any time.
//!
//! **Drag.** A card pressed and moved up past the pane drag's threshold
//! leaves as a dragged pane does ([`panedrag`]): it lands on a pane, a tab
//! or a session the same way, and its slot in the fan dims (`.lifted`)
//! until the drag ends.
//!
//! **Drop.** While a pane is dragged (`.pk-pile.dragging`) the pocket shows,
//! even with nothing parked; a drag over it opens it wide and dropping
//! parks the pane. A card dragged out of the pile is refused there.
//!
//! **Over a page.** A browser block's page may draw above the document (a
//! native view, as on Windows and Linux): what of the pile shows there,
//! each card's paper, the pocket, the count and the drop label, is a hole
//! in it (`Document::set_native_hole`) rather than something covering it,
//! which would hide the live page behind its blurred still for as long as
//! a pane is parked.

use stencil_i18n::tr;
use stencil_math::{Size, Vec2};
use stencil_ui::{
	Document, DropOp, Event, NodeId, PointerButton,
	css::{Property as P, Transform},
	gfx, ui,
};

use super::{
	PARK, Suit, Tern,
	face::{self, Face, stale, want},
	slot,
	turn::{self, Turn},
};
use crate::{
	session::{Pane, Session},
	settings::PARK_PILE_SIZE_RANGE,
	view::{commands::Command, deck, panedrag},
};

/// Turn between neighboring cards (degrees).
const STEP: f32 = 13.0;
/// The widest the fan opens (degrees).
const MAX_SPAN: f32 = 64.0;
/// The most cards the pile shows: as many as fan out about [`STEP`] apart
/// within [`MAX_SPAN`], so each one's index stays readable.
const SHOWN: usize = 6;
/// Extra turn between the two stacks, in steps.
const GROUP_GAP: f32 = 0.9;
/// How much taller stack 2's cards stand (px).
const LIFT: f32 = 8.0;
/// The least room between the pile and the stage's side edges (px).
const MARGIN: f32 = 10.0;
/// The pile's width (px, `park.css`).
const WIDTH: f32 = 260.0;
/// A card's width in the pile (px, `park.css`).
const CARD_W: f32 = 70.0;
/// How far the card under the pointer rises out of its slot (px).
const RAISE: f32 = 48.0;
/// How much larger the card under the pointer stands.
const GROW: f32 = 1.15;
/// How far under the edge the cards turn about (px, `park.css`).
const PIVOT: f32 = 90.0;
/// How far a card's box reaches under its face, toward the pivot (px,
/// `park.css`).
const STEM: f32 = 40.0;
/// Room around the caret its cards must keep clear of before the pile
/// turns see-through (px, as a `PiP`'s).
const CARET_PAD: f32 = 8.0;
/// A new card rising into the pile (ms, `pkArrive`).
const ARRIVE_MS: f64 = 420.0;
/// A card hopping over to stack 2 (ms, `pkHop`).
const HOP_MS: f64 = 600.0;
/// The largest stage (px) the pile is drawn at its own size on.
const BASE: Size = Size::new(1280.0, 800.0);
/// The most a large stage scales the pile up.
const MAX_ZOOM: f32 = 2.0;
/// How far (px) a card pressed with the secondary button is dragged up to
/// double the pile's size, or down to halve it.
const DOUBLE: f32 = 120.0;

/// Local state on a keyed fan slot. The previous stack and paper tell the
/// next capture when to refresh, even without an intervening screen write.
#[derive(Clone, Copy)]
struct FanCard {
	pane:    u64,
	calling: bool,
	suit:    Suit,
	angle:   f32,
	turn:    Turn,
}

impl FanCard {
	fn paper(doc: &Document, root: NodeId) -> NodeId {
		slot(doc, slot(doc, root, "pk-rise"), "pk-c")
	}
}

#[derive(Clone, Copy)]
enum Action {
	Raise,
	Deal(u64),
	Hover(u64, bool),
	Drag(u64),
	Slide(f32),
	Size(f32),
}

/// A press on a card, until it is let go or leaves as a pane drag.
#[derive(Clone, Copy, Debug)]
struct Press {
	/// The card's pane.
	pane:    u64,
	/// Where the press started (viewport px).
	at:      Vec2,
	/// What moving it does.
	gesture: Gesture,
}

/// What moving a pressed card does.
#[derive(Clone, Copy, Debug)]
enum Gesture {
	/// A primary press not yet moved past the pane drag's threshold.
	Pending,
	/// Slides the pile: its center on the stage when the slide began (px).
	Slide(f32),
	/// Sizes the pile (a secondary press): its size when the press began.
	Size(f32),
}

/// The pile's mounted views and state.
#[derive(Default)]
pub struct Pile {
	/// `.pk-pile`.
	root:      NodeId,
	/// The stage's size as last laid out ([`staged`]); `None` before the
	/// first layout.
	stage:     Option<Size>,
	/// The caret or the pile may have moved since the pile last looked: the
	/// next [`fit`] checks again ([`dodge`]).
	recheck:   bool,
	/// Panes just parked: their cards rise in.
	arriving:  Vec<u64>,
	/// The zoom it wears ([`zoom`] times its size; 0 before the stage first
	/// laid out).
	zoom:      f32,
	/// Live placement and size, committed only when the gesture ends.
	drag_at:   Option<f32>,
	drag_size: Option<f32>,
}

impl Pile {
	fn fan(&self, doc: &Document) -> NodeId {
		slot(doc, self.root, "pk-fan")
	}

	fn card(&self, doc: &Document, pane: u64) -> Option<NodeId> {
		doc.children(self.fan(doc)).iter().copied().find(|&node| {
			doc.state::<FanCard>(node)
				.is_some_and(|card| card.pane == pane)
		})
	}

	/// The zoom it wears, 1 before the stage first laid out.
	fn worn(&self) -> f32 {
		if self.zoom > 0.0 { self.zoom } else { 1.0 }
	}
}

/// Mounts the pile into the stage and its drop target.
pub fn mount(app: &mut Tern) {
	let stage = app.stage.root();
	let ui = &mut app.ui;
	let clip = ui!(retain ui, stage => <div class="pk-clip"/>);
	let root = ui!(retain ui, clip =>
		<div class="pk-pile" role="group" aria-label={tr!("blocks.park.parked_panes")}
			on:dragenter={|doc, ev| over(doc, ev)}
			on:dragover={|doc, ev| over(doc, ev)}
			on:dragleave={|doc, ev| doc.remove_class(ev.current, "drop")}
			on:drop={|doc, ev| dropped(doc, ev)}>
			<div class="pk-pocket" aria-hidden="true"/>
			<div class="pk-fan"/>
			<button class="pk-more off"
				on:click={|doc, ev: &mut Event| {
					if ev.button == PointerButton::Primary {
						ev.stop();
						doc.emit(ev.current, Action::Raise);
					}
				}}/>
			<span class="pk-drop-l" aria-hidden="true">{tr!("blocks.park.park")}</span>
		</div>
	);
	ui.attach_component_sheets(clip, "tn-park", &[PARK]);
	for part in ["pk-pocket", "pk-more", "pk-drop-l"] {
		ui.set_native_hole(slot(ui, root, part), true);
	}
	ui.on_action(root, |doc, &action: &Action| {
		crate::view::defer(doc, move |app| match action {
			Action::Raise => super::raise(app),
			Action::Deal(pane) => super::deal(app, pane),
			Action::Hover(pane, on) => hover(app, pane, on),
			Action::Drag(pane) => panedrag::start(app, panedrag::Dragged::Pane(pane)),
			Action::Slide(share) => {
				let stage = app.ui.box_size(app.stage.root()).w;
				if stage > 0.0 {
					let z = app.park.pile.worn();
					app.park.pile.drag_at = Some(center(stage, z, share) / stage);
					place(app);
					dodge(app);
				}
			},
			Action::Size(to) => {
				app.park.pile.drag_size = Some(rounded_size(to));
				wear(app);
				dodge(app);
			},
		});
		true
	});
	app.park.pile.root = root;
}

/// How many cards of stack 1 and of stack 2 the pile has over the current
/// tab ([`Session::piled`]).
fn piled(session: &Session) -> (usize, usize) {
	let count = |stack: &[u64]| stack.iter().filter(|&&pane| session.piled(pane)).count();
	let deck = session.park();
	(count(&deck.quiet), count(&deck.calling))
}

/// How many of `quiet` cards of stack 1 and `calling` of stack 2 the pile
/// shows, each stack's newest: stack 2's first, leaving stack 1's newest a
/// place, up to [`SHOWN`] in all.
fn front(quiet: usize, calling: usize) -> (usize, usize) {
	let calling = calling.min(SHOWN - usize::from(quiet > 0));
	(quiet.min(SHOWN - calling), calling)
}

/// Turns of `quiet` cards of stack 1 then `calling` of stack 2 (degrees),
/// centered on upright.
fn fan(quiet: usize, calling: usize) -> Vec<f32> {
	let n = quiet + calling;
	if n == 0 {
		return Vec::new();
	}
	let gap = if quiet > 0 && calling > 0 {
		GROUP_GAP
	} else {
		0.0
	};
	#[expect(clippy::cast_precision_loss, reason = "a handful of cards")]
	let steps = (n - 1) as f32 + gap;
	let step = if steps > 0.0 {
		STEP.min(MAX_SPAN / steps)
	} else {
		0.0
	};
	let mut turn = -step * steps / 2.0;
	let mut out = Vec::with_capacity(n);
	for i in 0..n {
		out.push(turn);
		turn += step;
		if i + 1 == quiet {
			turn += step * gap;
		}
	}
	out
}

/// The two newest stack slices share a single key space: a pane keeps its
/// live turn, drag slot and painter when it hops into the calling stack.
pub(super) fn render(app: &mut Tern) {
	wear(app);
	let Tern { ui, session, park, .. } = app;
	let deck = session.park();
	let (all_quiet, all_calling) = piled(session);
	let (quiet, calling) = front(all_quiet, all_calling);
	let n = quiet + calling;
	let left_out = all_quiet + all_calling - n;
	let pile = &mut park.pile;
	let root = pile.root;
	let layer = pile.fan(ui);
	if n == 0 && ui.children(layer).is_empty() {
		return;
	}
	ui.toggle_class(root, "has", n != 0);
	let more = slot(ui, root, "pk-more");
	ui!(patch ui, more =>
		<button class:off={left_out == 0}
			aria-label={(left_out > 0).then(|| tr!("blocks.park.left_out_more_parked_panes", left_out = left_out))}
			title={Command::ParkedPanes.title()}>
			{(left_out > 0).then(|| tr!("blocks.park.left_out", left_out = left_out))}
		</button>
	);
	let session = &*session;
	let shown = |pane: &u64| session.piled(*pane);
	let rows = deck
		.quiet
		.iter()
		.copied()
		.filter(shown)
		.skip(all_quiet - quiet)
		.chain(
			deck
				.calling
				.iter()
				.copied()
				.filter(shown)
				.skip(all_calling - calling),
		)
		.zip(fan(quiet, calling))
		.enumerate()
		.filter_map(|(i, (pane, angle))| {
			let p = session.pane(pane)?;
			Some((i, pane, angle, p, p.label(), super::status(p)))
		});
	let mut captures = Vec::new();
	let stage = app.stage.root();
	let faces = &park.faces;
	ui!(patch ui, layer =>
		<div>
			for (i, pane, angle, source, label, status) in rows, key = pane {
				<button class="pk-card" aria-label={format!("{label} · {status}")}
					on:pointerdown={move |doc, ev| press(doc, stage, root, pane, ev)}
					on:pointermove={move |doc, ev| drag(doc, stage, root, ev)}
					on:pointerup={move |doc, _| release(doc, root)}
					on:pointercancel={move |doc, _| release(doc, root)}
					on:click={move |doc, ev: &mut Event| {
						if ev.button == PointerButton::Primary {
							ev.stop();
							doc.emit(ev.current, Action::Deal(pane));
						}
					}}
					on:pointerenter={Action::Hover(pane, true)}
					on:pointerleave={Action::Hover(pane, false)}>
					{|doc, node| {
						let previous = doc.state::<FanCard>(node).copied();
						let card = FanCard {
							pane,
							calling: i >= quiet,
							suit: Suit::of(source),
							angle,
							turn: previous.map_or_default(|c| c.turn),
						};
						let hop = card.calling && previous.is_some_and(|before| !before.calling);
						if hop {
							doc.add_class(node, "hop");
							doc.after_for(node, HOP_MS, move |doc| doc.remove_class(node, "hop"));
						}
						if previous.is_none()
							&& let Some(at) = pile.arriving.iter().position(|&id| id == pane)
						{
							pile.arriving.swap_remove(at);
							doc.add_class(node, "arrive");
							doc.after_for(node, ARRIVE_MS, move |doc| doc.remove_class(node, "arrive"));
						}
						if previous.is_none_or(|before| before.suit != card.suit || hop) {
							captures.push((pane, previous.is_some()));
						}
						doc.set_state(node, card);
						doc.toggle_class(node, "calling", card.calling);
						let rise = paper(doc, node, session, source, card.suit, &label, &status);
						doc.set_native_hole(FanCard::paper(doc, node), true);
						stand(doc, node, rise, card, i, n);
						if previous.is_none() {
							let face = faces.iter().find(|face| face.pane == pane);
							draw_face(doc, node, face.and_then(Face::painter));
						}
						rise
					}}
				</button>
			}
		</div>
	);
	// Queue only after all the new visible slots are reachable by `face`.
	for (pane, changed) in captures {
		if changed || stale(app, pane) {
			want(app, pane);
		}
	}
	dodge(app);
}

fn paper(
	doc: &mut Document,
	node: NodeId,
	s: &Session,
	p: &Pane,
	suit: Suit,
	label: &str,
	status: &str,
) -> NodeId {
	let mark = p.mark();
	let code = mark.as_ref().map(|m| m.code.as_ref());
	let title = mark.as_ref().map_or(label, |m| m.title.as_ref());
	let icon = deck::Card { mark: None, ..deck::Card::of(s, p) };
	let tile = deck::Deck { cards: vec![icon], ..deck::Deck::default() };
	ui!(retain doc, node =>
		<div class="pk-rise">
			<div class="pk-c" class:marked={code.is_some()}
				class:idle={suit == Suit::Idle} class:working={suit == Suit::Working}
				class:calling={suit == Suit::Calling} class:failed={suit == Suit::Failed}>
				<div class="pk-fr">
					<div class="pk-ix">
						<span class="pk-ic">{deck::Face(&icon)}</span>
						<span class="pk-n">{code.unwrap_or(title)}</span>
					</div>
					<div class="pk-face"><span class="pk-tile">{deck::IconStack(&tile)}</span></div>
				</div>
				<div class="pk-bk" aria-hidden="true">
					<div class="pk-ix">
						<span class="pk-ic">{deck::Face(&icon)}</span>
						<span class="pk-n">{code}</span>
					</div>
					<div class="pk-bb">
						<div class="pk-bt">{title}</div>
						<div class="pk-bs">{status}</div>
					</div>
				</div>
			</div>
		</div>
	)
}

pub(super) fn visible(app: &Tern, pane: u64) -> bool {
	app.park.pile.card(&app.ui, pane).is_some()
}

pub(super) fn paint(app: &mut Tern, pane: u64) {
	if let Some(node) = app.park.pile.card(&app.ui, pane) {
		draw_face(&mut app.ui, node, app.park.face(pane).and_then(Face::painter));
	}
}

fn draw_face(doc: &mut Document, node: NodeId, painter: Option<face::Cover>) {
	let front = slot(doc, FanCard::paper(doc, node), "pk-fr");
	let face = slot(doc, front, "pk-face");
	doc.toggle_class(slot(doc, face, "pk-tile"), "off", painter.is_some());
	if let Some(painter) = painter {
		painter.install(doc, face);
	} else {
		doc.clear_painted(face);
	}
}

/// Turn the hit slot about the fan pivot, and lift only its paper.
fn stand(ui: &mut Document, node: NodeId, rise: NodeId, card: FanCard, i: usize, n: usize) {
	let lift = if card.calling { -LIFT } else { 0.0 };
	ui.style(node)
		.set(P::ZIndex, z(i, n, card.turn))
		.set(P::Transform, [Transform::rotate(card.angle), Transform::translate_y(lift)]);
	let (raise, turn, grow) = if card.turn.over() {
		(-RAISE, -card.angle, GROW)
	} else {
		(0.0, 0.0, 1.0)
	};
	ui.style(rise).set(P::Transform, [
		Transform::translate_y(raise),
		Transform::rotate(turn),
		Transform::scale(grow),
	]);
}

/// The turned card stands over all its neighbors.
fn z(i: usize, n: usize, turn: Turn) -> i32 {
	let at = if turn.over() { n } else { i };
	i32::try_from(at).unwrap_or(i32::MAX)
}

/// The pointer comes onto (`on`) or leaves pane `pane`'s card: it rises
/// over its neighbors and turns over to its back, or back to its face.
fn hover(app: &mut Tern, pane: u64, on: bool) {
	let now = app.ui.now;
	let Tern { ui, park, .. } = app;
	let layer = park.pile.fan(ui);
	let Some(node) = park.pile.card(ui, pane) else {
		return;
	};
	let n = ui.children(layer).len();
	let i = ui
		.children(layer)
		.iter()
		.position(|&slot| slot == node)
		.expect("fan card");
	let Some(card) = ui.state_mut::<FanCard>(node) else {
		return;
	};
	park.turning |= card.turn.set(on, now);
	let card = *card;
	let rise = slot(ui, node, "pk-rise");
	stand(ui, node, rise, card, i, n);
}

/// Draws the pile's cards where their turns have them at `now`; returns
/// whether any still turns.
pub(super) fn show_turns(ui: &mut Document, pile: &Pile, now: f64) -> bool {
	let mut turning = false;
	let layer = pile.fan(ui);
	for i in 0..ui.children(layer).len() {
		let node = ui.children(layer)[i];
		if let Some(card) = ui.state::<FanCard>(node).copied() {
			let paper = FanCard::paper(ui, node);
			turning |= turn::show(ui, paper, card.turn, now);
		}
	}
	turning
}

/// A pane drag exposes the drop pocket, even with no parked cards. A card
/// leaving the fan dims and turns back to its face; it cannot park again.
pub fn dragging(app: &mut Tern, pane: u64, on: bool) {
	let root = app.park.pile.root;
	app.ui.toggle_class(root, "dragging", on);
	app.ui
		.toggle_class(root, "dragging-card", on && app.session.parked(pane));
	if !on {
		app.ui.remove_class(root, "drop");
	}
	let Some(node) = app.park.pile.card(&app.ui, pane) else {
		return;
	};
	app.ui.toggle_class(node, "lifted", on);
	if on {
		hover(app, pane, false);
	}
}

/// Pane `pane` was just parked: its card rises into the pile.
pub fn arriving(app: &mut Tern, pane: u64) {
	app.park.pile.arriving.push(pane);
}

/// The face's bottom center, angle and width in viewport px. The hand
/// reads the laid-out fan once it has measured the stage.
pub(super) fn spot(doc: &Document, pile: &Pile, pane: u64) -> Option<(Vec2, f32, f32)> {
	let card = doc.state::<FanCard>(pile.card(doc, pane)?)?;
	let (angle, lift) = (card.angle, if card.calling { LIFT } else { 0.0 });
	let z = pile.worn();
	let fan = doc.rect_now(pile.fan(doc)).raw();
	let (sin, cos) = angle.to_radians().sin_cos();
	let reach = (STEM + lift) * z;
	let pivot = Vec2::new(fan.x, fan.y + PIVOT * z);
	Some((pivot + Vec2::new(reach * sin, -reach * cos), angle, CARD_W * z))
}

/// The hand is open (`on`): the pile hides, its cards risen into the hand.
pub(super) fn away(app: &mut Tern, on: bool) {
	let root = app.park.pile.root;
	app.ui.toggle_class(root, "away", on);
}

/// How much a `stage` px stage scales the pile: by the stage's lesser
/// proportion past [`BASE`], up to [`MAX_ZOOM`], in twentieths so a live
/// resize lays it out again only now and then.
fn zoom(stage: Size) -> f32 {
	let z = (stage.w / BASE.w).min(stage.h / BASE.h);
	(z.clamp(1.0, MAX_ZOOM) * 20.0).round() / 20.0
}

/// The stage resized ([`super::stage_resized`], from the stage's size
/// observer): the pile zooms and moves for it ([`wear`]).
pub(super) fn staged(app: &mut Tern, stage: gfx::Size) {
	app.park.pile.stage = Some(stage);
	wear(app);
	dodge(app);
}

/// Keeps the pile out of the caret's way when either may have moved.
pub(super) fn fit(app: &mut Tern) {
	// Earlier fits can write new geometry. Leave the check queued for the
	// next layout round instead of flushing their writes here.
	if !app.park.pile.recheck || app.ui.needs_flush() {
		return;
	}
	app.park.pile.recheck = false;
	check_dodge(app);
}

/// Zooms the pile for the stage's size times the size it was given (at its
/// own size, none) and puts it in its place; nothing before the stage laid
/// out.
fn wear(app: &mut Tern) {
	let Some(stage) = app.park.pile.stage else {
		return;
	};
	let z = zoom(stage) * scale(app);
	if app.park.pile.zoom != z {
		app.park.pile.zoom = z;
		let root = app.park.pile.root;
		let mut style = app.ui.style(root);
		if z == 1.0 {
			style.clear(P::Zoom);
		} else {
			style.set(P::Zoom, z);
		}
	}
	place(app);
}

// ------------------------------------------------------------ the place

/// The pile's left edge (px) on a `stage` px wide stage at zoom `z`, its
/// center at `share` of the width, kept [`MARGIN`] px inside both edges (a
/// stage too narrow for that centers it).
fn left(stage: f32, z: f32, share: f32) -> f32 {
	let w = WIDTH * z;
	let room = stage - w - 2.0 * MARGIN;
	if room <= 0.0 {
		return (stage - w) / 2.0;
	}
	(share * stage - w / 2.0).clamp(MARGIN, MARGIN + room)
}

/// The pile's center (px) where [`left`] puts it.
fn center(stage: f32, z: f32, share: f32) -> f32 {
	left(stage, z, share) + WIDTH * z / 2.0
}

fn at(app: &Tern) -> f32 {
	app.park
		.pile
		.drag_at
		.unwrap_or(app.session.window_chrome().park_pile)
}

fn scale(app: &Tern) -> f32 {
	app.park
		.pile
		.drag_size
		.unwrap_or(app.session.window_chrome().park_pile_size)
}

/// Puts the pile on the stage's bottom edge at its current position;
/// nothing before the stage laid out.
fn place(app: &mut Tern) {
	let Some(size) = app.park.pile.stage else {
		return;
	};
	let stage = size.w;
	let z = app.park.pile.worn();
	let share = at(app);
	let root = app.park.pile.root;
	// The pile's own zoom scales the px written into its style.
	app.ui.style(root).set(P::Left, left(stage, z, share) / z);
}

/// A press on pane `pane`'s card: a primary one moved past the pane drag's
/// threshold slides the pile or leaves as a dragged pane; a secondary one
/// (⌃-click on macOS, which deals nothing) sizes the pile ([`drag`]).
fn press(doc: &mut Document, stage: NodeId, root: NodeId, pane: u64, ev: &Event) {
	let ctrl_click = cfg!(target_os = "macos") && ev.mods.secondary;
	let sizing =
		ev.button == PointerButton::Secondary || (ev.button == PointerButton::Primary && ctrl_click);
	release(doc, root);
	if !sizing && (ev.button != PointerButton::Primary || ev.mods.secondary) {
		return;
	}
	let gesture = if sizing {
		doc.deny_click();
		doc.add_class(root, "sizing");
		// The rendered width includes the stage's growth and the user's
		// multiplier. Only the latter changes as the pointer moves.
		let from = doc.box_size(root).w / (WIDTH * zoom(doc.box_size(stage)));
		Gesture::Size(from)
	} else {
		Gesture::Pending
	};
	doc.set_state(root, Press { pane, at: Vec2::new(ev.x, ev.y), gesture });
}

/// One scoped press owns both the synchronous click decision and the
/// deltas sent to the window. No copy of the press lives on the body.
fn drag(doc: &mut Document, stage: NodeId, root: NodeId, ev: &mut Event) {
	let Some(press) = doc.state::<Press>(root).copied() else {
		return;
	};
	let d = Vec2::new(ev.x, ev.y) - press.at;
	if let Gesture::Size(from) = press.gesture {
		ev.stop();
		doc.emit(root, Action::Size(from * (-d.y / DOUBLE).exp2()));
		return;
	}
	let width = doc.box_size(stage).w;
	let from = match press.gesture {
		Gesture::Slide(from) => from,
		Gesture::Pending if d.length() < panedrag::THRESHOLD => return,
		Gesture::Pending if d.y.abs() >= d.x.abs() || width <= 0.0 => {
			let _ = doc.take_state::<Press>(root);
			doc.emit(root, Action::Drag(press.pane));
			return;
		},
		Gesture::Pending => {
			doc.deny_click();
			let from = doc.rect_now(root).raw().center().x - doc.rect_now(stage).raw().x;
			doc.set_state(root, Press { gesture: Gesture::Slide(from), ..press });
			doc.add_class(root, "sliding");
			from
		},
		Gesture::Size(_) => unreachable!(),
	};
	ev.stop();
	doc.emit(root, Action::Slide((from + d.x) / width));
}

fn release(doc: &mut Document, root: NodeId) {
	let Some(press) = doc.take_state::<Press>(root) else {
		return;
	};
	match press.gesture {
		Gesture::Pending => {},
		Gesture::Slide(_) => {
			doc.remove_class(root, "sliding");
			crate::view::defer(doc, |app| {
				if let Some(share) = app.park.pile.drag_at.take() {
					app.change_chrome(|c| c.park_pile = share);
				}
			});
		},
		Gesture::Size(_) => {
			doc.remove_class(root, "sizing");
			crate::view::defer(doc, |app| {
				if let Some(size) = app.park.pile.drag_size.take() {
					app.change_chrome(|c| c.park_pile_size = size);
				}
			});
		},
	}
}

fn rounded_size(to: f32) -> f32 {
	let (least, most) = PARK_PILE_SIZE_RANGE;
	(to.clamp(least, most) * 100.0).round() / 100.0
}

/// Sizes the pile at `to` times its own size (within
/// [`PARK_PILE_SIZE_RANGE`], in hundredths) on top of the stage's zoom, and
/// keeps that size.
pub(super) fn size(app: &mut Tern, to: f32) {
	let size = rounded_size(to);
	app.park.pile.drag_size = None;
	app.change_chrome(|c| c.park_pile_size = size);
	wear(app);
	dodge(app);
}

/// Rests the pile with its center as near `share` of the stage's width as
/// keeps it inside, and keeps that place.
pub(super) fn put(app: &mut Tern, share: f32) {
	let stage = app.ui.box_size(app.stage.root()).w;
	if stage <= 0.0 {
		return;
	}
	let z = app.park.pile.worn();
	let share = center(stage, z, share) / stage;
	app.park.pile.drag_at = None;
	app.change_chrome(|c| c.park_pile = share);
	place(app);
	dodge(app);
}

// ------------------------------------------------------------ the caret

/// The focused pane's surface editor caret, or its terminal cursor's cell,
/// in viewport px from the published layout.
fn caret(app: &Tern) -> Option<gfx::Rect> {
	let Tern { ui, session, stage, .. } = app;
	let id = session.focus_id()?;
	let term = session.pane(id)?.term.as_ref()?;
	if let Some(el) = stage
		.surfaces(id)
		.and_then(|v| v.live(term))
		.and_then(|v| v.caret(ui))
	{
		return Some(ui.rect_now(el).raw());
	}
	let (row, col) = term.screen().cursor()?;
	stage.grid(ui, id)?.cell_rect(ui, row, col, 1)
}

/// Whether `a` and `b` overlap.
fn meets(a: gfx::Rect, b: gfx::Rect) -> bool {
	a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}

/// The caret or the pile moved: the next [`fit`] checks whether the pile
/// turns see-through ([`check_dodge`]).
///
/// The check reads that frame's layout, so renders and typing force no
/// style and layout pass of their own. Between frames (typing) it asks for
/// one.
pub fn dodge(app: &mut Tern) {
	if !std::mem::replace(&mut app.park.pile.recheck, true) {
		let now = app.ui.now;
		app.ui.wake_at(now);
	}
}

/// The pile turns see-through while the line being typed reaches under its
/// cards.
///
/// That is while the focused pane's caret, with [`CARET_PAD`] around it, is
/// under a card or past one on its row, so what was just typed stays
/// readable too.
fn check_dodge(app: &mut Tern) {
	let root = app.park.pile.root;
	let layer = app.park.pile.fan(&app.ui);
	let under = !app.ui.children(layer).is_empty()
		&& !app.park.is_open()
		&& caret(app).is_some_and(|c| {
			let p = CARET_PAD;
			let typed = gfx::Rect::new(0.0, c.y - p, c.right() + p, c.h + 2.0 * p);
			let ui = &app.ui;
			let more = slot(ui, root, "pk-more");
			ui.children(layer)
				.iter()
				.map(|&node| FanCard::paper(ui, node))
				.chain((!ui.has_class(more, "off")).then_some(more))
				.any(|node| meets(ui.rect_now(node).raw(), typed))
		});
	app.ui.toggle_class(root, "dodge", under);
}

// ------------------------------------------------------------ drop

/// A pane dragged over the pile: the pocket opens wide to take it. A card
/// dragged out of it is already parked: refused, it goes back when let go.
fn over(doc: &mut Document, ev: &mut Event) {
	if !doc.has_class(ev.current, "dragging") || !ev.kinds.text {
		return;
	}
	let takes = !doc.has_class(ev.current, "dragging-card");
	doc.toggle_class(ev.current, "drop", takes);
	ev.set_drop_operation(takes.then_some(DropOp::Move));
	ev.stop();
	crate::view::defer(doc, |app| panedrag::set_hover(app, None));
}

/// A pane dropped on the pile: parks it. The drag may have opened another
/// tab on its way, whose pile then keeps the card.
fn dropped(doc: &mut Document, ev: &mut Event) {
	doc.remove_class(ev.current, "drop");
	let Some(pane) = panedrag::payload(ev) else {
		return;
	};
	ev.stop();
	if doc.has_class(ev.current, "dragging-card") {
		return;
	}
	crate::view::defer(doc, move |app| {
		panedrag::clear(app);
		if super::park(app, pane) && app.session.home_here(pane) {
			app.render();
		}
	});
}

/// The pile for `state`: where it rests (a share of the stage's width), its
/// size (times its own), whether it is see-through, how many cards it shows
/// and how many it leaves out.
pub fn state(app: &Tern) -> serde_json::Value {
	let pile = &app.park.pile;
	let (quiet, calling) = piled(&app.session);
	serde_json::json!({
		"at": (at(app) * 100.0).round() / 100.0,
		"size": scale(app),
		"dodge": app.ui.has_class(pile.root, "dodge"),
		"cards": app.ui.children(pile.fan(&app.ui)).len(),
		"more": (quiet + calling).saturating_sub(SHOWN),
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_fan_opens_evenly_about_upright() {
		let turns = fan(3, 0);
		assert_eq!(turns, [-STEP, 0.0, STEP]);
		assert!(fan(0, 0).is_empty());
		assert_eq!(fan(1, 0), [0.0]);
	}

	#[test]
	fn the_stacks_stand_apart_and_a_big_pile_stays_within_its_span() {
		let turns = fan(2, 2);
		let inner = turns[1] - turns[0];
		assert!(turns[2] - turns[1] > inner, "the gap between the stacks is wider");
		assert!((turns[0] + turns[3]).abs() < 1e-4, "centered");
		let many = fan(20, 6);
		let span = many.last().expect("cards") - many.first().expect("cards");
		assert!(span <= MAX_SPAN + 1e-3);
	}

	#[test]
	fn a_big_pile_shows_each_stacks_newest_cards() {
		// Small piles show every card.
		assert_eq!(front(2, 1), (2, 1));
		assert_eq!(front(SHOWN, 0), (SHOWN, 0));
		// Stack 2 comes first but leaves stack 1's newest a place.
		assert_eq!(front(3, 4), (2, 4));
		assert_eq!(front(10, 10), (1, SHOWN - 1));
		assert_eq!(front(0, 10), (0, SHOWN));
		assert_eq!(front(40, 0), (SHOWN, 0));
	}

	#[test]
	fn a_larger_stage_grows_the_pile_up_to_its_cap() {
		assert_eq!(zoom(Size::new(800.0, 500.0)), 1.0, "small windows keep its own size");
		assert_eq!(zoom(BASE), 1.0);
		// The lesser proportion rules: a wide, short stage barely grows it.
		assert_eq!(zoom(Size::new(2560.0, 880.0)), 1.1);
		assert_eq!(zoom(Size::new(1920.0, 1200.0)), 1.5);
		assert_eq!(zoom(Size::new(6000.0, 4000.0)), MAX_ZOOM);
	}

	#[test]
	fn the_pile_rests_where_it_was_put_but_inside_the_stage() {
		assert_eq!(left(1280.0, 1.0, 0.5), 640.0 - WIDTH / 2.0, "the middle");
		assert_eq!(left(1280.0, 1.0, 0.0), MARGIN);
		assert_eq!(left(1280.0, 1.0, 1.0), 1280.0 - WIDTH - MARGIN);
		// A grown pile keeps the same margin.
		assert_eq!(left(2560.0, 2.0, 1.0), 2560.0 - 2.0 * WIDTH - MARGIN);
		// A stage too narrow for the pile and its margins centers it.
		assert_eq!(left(200.0, 1.0, 0.0), (200.0 - WIDTH) / 2.0);
	}
}
