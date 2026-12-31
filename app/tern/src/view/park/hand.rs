//! The hand: the parked panes dealt out over the stage as a tableau.
//!
//! **Columns.** Each card goes to the column of its pane's standing
//! ([`Group`]): needs you, done, failed, working, idle. The selection starts
//! at the top of the leftmost occupied column. Within a column, the longest at
//! it first while under way, the most recent first once stopped. A column's
//! cards stand open while the stage has room for them ([`table`]); one too tall
//! for it shuts the cards it cannot open to their name and one line, never the
//! selected one.
//!
//! **Faces.** An open card says what its pane is up to ([`Digest`]): its
//! name and how long it has been in its state, where its plan stands (a box
//! a todo), what it does now, waits on or ended with, the trail of its last
//! tool calls (a tick each, taller the further it reached, red when it
//! failed) and how full its context is. No picture of the pane: the pile's
//! cards keep those, and the preview shows one. A compact receipt beneath
//! an agent's card lists its most changed folders.
//!
//! **The deal.** Opening deals the cards out of the pile one after another
//! ([`STAGGER_MS`]), column by column: each flies back up from its place in
//! the pile and turns over as it lands ([`turn::draw`]); then the plans and
//! trails fill in (`park.css`, under `.deal`). Putting the hand away flies them
//! back together in half the time. Scenarios opening it at rest show it
//! dealt.
//!
//! **Keys.** Every arrow moves the selection while there is another card
//! that way round: ↓↑ go to the next and the previous card, down each
//! column in turn and around the table's ends; →← to the card at the same
//! height in the next and the previous column that holds cards, around
//! the ends too (with one column, along it). Home and End pick the first
//! and the last card; ⏎ or Space deals the selected card into the current
//! tab, ⌫ closes its pane (guarded), Esc puts the hand away. A click on an
//! open card deals it; on a shut one, picks it, which opens it.
//!
//! **The preview.** The selected card's pane shows in a preview, and the
//! pointer resting on another card ([`DWELL_MS`]) shows that one's
//! pane as it looks now ([`face`]): a translucent ghost over the half of
//! the table the card is not in, its latest rows at their own size
//! ([`ghost`]). The pointer goes through it to the cards under it. New
//! pane output refreshes the preview on the next capture, independently of
//! the card summary’s timer.
//!
//! **Size.** The table is laid out in its own px ([`table`]) and wears the
//! interface's zoom; a stage larger than [`BASE`] scales it up a little
//! ([`grow`]).
//!
//! While it is open the hand reads its panes again every [`REFRESH_MS`]: a
//! chat is read once per epoch of its document ([`Chat`]).

use std::{borrow::Cow, fmt::Write as _, path::PathBuf};

use stencil_hash::HashMap;
use stencil_i18n::tr;
use stencil_kit::{Kbd, motion::OUT};
use stencil_math::{Size, Vec2};
use stencil_term::surface::EpochId;
use stencil_ui::{
	Document, Event, Key, NodeId, PointerButton, TimerId,
	css::{Length, Property as P, Transform},
	gfx, ui,
};

use super::{
	Suit, Tern,
	digest::{Chat, Digest, Reach, Step, Tick, Went},
	face, pile, slot,
	table::{self, COLUMNS, Entry, Slot, Table},
	turn,
};
use crate::{
	plugins::ops::agents::chat,
	session::{Pane, Session},
	view::{
		deck::{self, Deck},
		guard, peek, stage,
		standing::Group,
		zoom,
	},
};

/// A card's flight from the pile (ms), on `--out`.
const FLIGHT_MS: f64 = 320.0;
/// The delay between one card setting off and the next (ms).
const STAGGER_MS: f64 = 40.0;
/// The most the cards' delays add up to (ms): a big deck deals faster.
const DEAL_MS: f64 = 360.0;
/// The hand's exit (ms): a sheet's (`--leave-sheet`), about half its
/// arrival.
const LEAVE_MS: f64 = 180.0;
/// How far into a deal the preview starts rising in (ms, `park.css`
/// `.pk-look`).
const LOOK_IN_MS: f64 = 120.0;
/// The part of its flight a card turns over in.
const TURN: (f32, f32) = (0.35, 0.95);
/// Time for the last card’s meters to fill (ms).
const SETTLE_MS: f64 = 360.0;
/// How often the open hand reads its panes again (ms).
const REFRESH_MS: f64 = 1000.0;
/// The most todo boxes a plan draws apart; more join into one bar.
const BOXES: usize = 24;
/// Where a card not in the pile rises from: this far under its place.
const RISE: f32 = 80.0;
/// The average advance of a char of the cards' type (px, `park.css`: 11 px
/// sans), a little wide so a line that may not fit wraps.
const CHAR: f32 = 6.2;
/// The column width (px) under which cards keep to what matters most: no
/// time by the name, the context as its share alone.
const NARROW: f32 = 150.0;
/// The largest stage the table is drawn at its own size on (px at the
/// interface's zoom).
const BASE: Size = Size::new(1440.0, 860.0);
/// The most a large stage scales the table up.
const GROW: f32 = 1.2;
/// How long the pointer rests on a card before its preview shows (ms).
const DWELL_MS: f64 = 180.0;
/// How long the preview stays once the pointer left its card (ms): the way
/// to the next card does not blink it.
const LINGER_MS: f64 = 120.0;
/// The preview's caption (px, `park.css`).
const CAPTION: f32 = 26.0;
/// Room between the preview and the cards, the table's middle and edges.
const ASIDE: f32 = 12.0;
/// The least room (px) under the cards the preview takes before it ghosts
/// over them instead.
const ROOM: f32 = 160.0;

/// The stage and the zoom the hand is laid out for.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Geometry {
	/// The panel's top left in the viewport (px).
	origin: Vec2,
	/// The stage, in the panel's px.
	stage:  gfx::Rect,
	/// The table's zoom: the interface's ([`zoom::factor`]) times what a
	/// large stage adds ([`grow`]). The table's px are the stage's over it.
	zoom:   f32,
}

impl Geometry {
	/// The table's size, in its own px.
	fn table(self) -> Size {
		self.stage.size() / self.zoom
	}
}

/// How much a `stage` px stage scales the table up: by its lesser proportion
/// past [`BASE`], up to [`GROW`], in twentieths so a live resize lays it out
/// again only now and then (as the pile's does).
fn grow(stage: Size) -> f32 {
	let by = (stage.w / BASE.w).min(stage.h / BASE.h);
	(by.clamp(1.0, GROW) * 20.0).round() / 20.0
}

/// Where a card flies from when the hand opens, and back to when it closes:
/// its card in the pile, as a move, turn and scale of the card in its place
/// about its bottom center (the pile card's face's).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Flight {
	/// From its place to the pile card's (the table's px).
	by:    Vec2,
	/// The pile card's turn (degrees).
	turn:  f32,
	/// The pile card's width over its own.
	scale: f32,
}

impl Flight {
	/// A card rising from under its place: one the pile leaves out.
	const RISING: Self = Self { by: Vec2::new(0.0, RISE), turn: 0.0, scale: 0.6 };

	/// The transform `p` of the way from the pile (0) to its place (1).
	fn at(self, p: f32) -> [Transform; 3] {
		let k = 1.0 - p;
		[
			Transform::translate(self.by.x * k, self.by.y * k),
			Transform::rotate(self.turn * k),
			Transform::scale(self.scale * k + p),
		]
	}
}

/// A move between the pile (0) and the table (1).
#[derive(Clone, Copy, Debug, Default)]
struct Run {
	/// Where it set off.
	from:  f32,
	/// When (ms).
	start: f64,
	/// How long it takes (ms).
	ms:    f64,
}

impl Run {
	/// Where it is at `now` on its way `to`, and whether it got there.
	fn at(self, to: f32, now: f64) -> (f32, bool) {
		if self.ms <= 0.0 {
			return (to, true);
		}
		#[expect(clippy::cast_possible_truncation, reason = "a fraction")]
		let t = ((now - self.start) / self.ms).clamp(0.0, 1.0) as f32;
		(self.from + (to - self.from) * OUT.evaluate(t), t >= 1.0)
	}
}

/// Flight state belongs to the visible, keyed card. A change of column
/// preserves an in-flight turn; a hidden card needs no motion state.
#[derive(Clone, Copy)]
struct Travel {
	from: Flight,
	run:  Run,
	pos:  f32,
}

#[derive(Clone, Copy)]
enum HandAction {
	LookDue,
	Refresh,
	Resized,
	ClearDeal,
	Hover(u64, bool),
	Press(u64),
	Key(Key),
	Close,
}

/// What the hand keeps of a pane's chat between reads.
struct Read {
	/// The document epoch `chat` was read at.
	epoch: Option<EpochId>,
	/// Where its agent works.
	cwd:   PathBuf,
	/// What its chat says.
	chat:  Chat,
}

/// The hand's views and state.
#[derive(Default)]
pub(super) struct Hand {
	/// `.pk-hand`.
	root:     NodeId,
	/// The card the pointer is on.
	over:     Option<u64>,
	/// The pane the preview shows.
	looking:  Option<u64>,
	/// The preview's next step: showing once the pointer rested, or going
	/// once it left.
	look_due: Option<TimerId>,
	/// It is open (or opening).
	open:     bool,
	/// The scrim: 0 closed … 1 open.
	pos:      f32,
	/// How the scrim moves.
	scrim:    Run,
	/// The scrim or a card is on its way.
	moving:   bool,
	/// Its cards are dealt: one mounted now stands in its place at once.
	dealt:    bool,
	/// The selected card's pane.
	selected: Option<u64>,
	/// The card each column opens whatever its room: the one last selected
	/// there.
	picked:   [Option<u64>; 5],
	/// The height →← keep to over several columns (the table's px): the
	/// top of the card they set off from.
	level:    Option<f32>,
	/// The deck's digests in tableau order, including panes beyond the
	/// visible slots: keyboard navigation and re-dealing need them too.
	cards:    Vec<(u64, Digest)>,
	/// What it is laid out for.
	geometry: Geometry,
	/// The cards' places.
	laid:     Table,
	/// The chats read.
	reads:    HashMap<u64, Read>,
	/// The next read of the panes.
	refresh:  Option<TimerId>,
	/// The end of the deal's settling.
	settle:   Option<TimerId>,
}

impl Hand {
	/// `.pk-hand`.
	pub(super) const fn root(&self) -> NodeId {
		self.root
	}

	/// Whether it is open or on its way.
	pub(super) fn is_open(&self) -> bool {
		self.open || self.pos > 0.0
	}

	/// Whether it is up (not on its way down).
	pub(super) const fn raised(&self) -> bool {
		self.open
	}

	/// Whether it moves.
	pub(super) const fn moving(&self) -> bool {
		self.moving
	}

	/// The selected card's pane.
	pub(super) const fn selected(&self) -> Option<u64> {
		self.selected
	}

	/// The scrim's position: 0 closed … 1 open.
	pub(super) const fn pos(&self) -> f32 {
		self.pos
	}

	/// The cards' panes, in the tableau's order.
	pub(super) fn panes(&self) -> impl Iterator<Item = u64> + '_ {
		self.cards.iter().map(|&(pane, _)| pane)
	}

	/// The pane currently shown in the preview, or waiting for its first image.
	pub(super) const fn previewed(&self) -> Option<u64> {
		self.looking
	}

	/// The column pane `pane`'s card stands in.
	pub(super) fn group(&self, pane: u64) -> Option<Group> {
		self.cards.iter().find(|c| c.0 == pane).map(|c| c.1.group)
	}

	fn layer(&self, doc: &Document) -> NodeId {
		slot(doc, slot(doc, self.root, "pk-table"), "pk-tz")
	}

	fn cards_layer(&self, doc: &Document) -> NodeId {
		slot(doc, self.layer(doc), "pk-cards")
	}

	fn positions(&self) -> impl Iterator<Item = (u64, Group, Slot)> + '_ {
		self
			.cards
			.iter()
			.zip(&self.laid.slots)
			.map(|((pane, digest), &slot)| (*pane, digest.group, slot))
	}
}

/// Mounts the hand into the panel (after the stage).
pub(super) fn mount(app: &mut Tern) {
	let panel = app.regions.panel;
	let ui = &mut app.ui;
	let root = ui!(retain ui, panel =>
		<div class="pk-hand" tabindex="-1" aria-label={tr!("blocks.park.parked_panes")}
			on:keydown={|doc, ev| keydown(doc, ev)}>
			<div class="pk-away" title={tr!("blocks.park.back_to_the_terminal_esc")} on:click={HandAction::Close}/>
			<div class="pk-table">
				<div class="pk-tz">
					<div class="pk-heads" aria-hidden="true"/>
					<div class="pk-cards" role="listbox" aria-label={tr!("blocks.park.parked_panes")}/>
					<div class="pk-keys" aria-hidden="true">
						<span><Kbd key="←"/><Kbd key="→"/>{tr!("blocks.park.column")}</span>
						<span><Kbd key="↑"/><Kbd key="↓"/>{tr!("blocks.park.card")}</span>
						<span><Kbd key={stencil_kit::named_chord(&["enter"])}/>{tr!("blocks.park.deal_into_this_tab")}</span>
						<span><Kbd key={stencil_kit::named_chord(&["backspace"])}/>{tr!("blocks.park.close_pane")}</span>
						<span><Kbd key="esc"/>{tr!("blocks.park.put_away")}</span>
					</div>
					<div class="pk-look" aria-hidden="true"/>
				</div>
			</div>
		</div>
	);
	ui.set_focus_boundary(root, true);
	ui.on_action(root, move |doc, &action: &HandAction| {
		crate::view::defer(doc, move |app| match action {
			HandAction::LookDue => {
				let hand = &mut app.park.hand;
				hand.look_due = None;
				if hand.open {
					let target = hand.over.or(hand.selected);
					look(app, target);
				}
			},
			HandAction::Refresh => {
				app.park.hand.refresh = None;
				if app.park.hand.open {
					render(app);
					refresh_later(app);
				}
			},
			HandAction::Resized => {
				if app.park.hand.open {
					render(app);
				}
			},
			HandAction::ClearDeal => {
				app.park.hand.settle = None;
				app.ui.remove_class(root, "deal");
			},
			HandAction::Hover(pane, on) => hover(app, pane, on),
			HandAction::Press(pane) => press(app, pane),
			HandAction::Key(key) => keydown_deferred(app, key),
			HandAction::Close => close(app),
		});
		true
	});
	app.park.hand.root = root;
}

// ------------------------------------------------------------ opening

/// Opens the hand on the first card at the left; `deal` flies the cards out of
/// the pile, else it stands dealt at once (scenarios).
pub(super) fn open(app: &mut Tern, deal: bool) {
	if peek::is_open(app) {
		peek::show(app, peek::Level::Closed);
	}
	let hand = &mut app.park.hand;
	hand.open = true;
	hand.dealt = false;
	hand.selected = None;
	hand.picked = [None; 5];
	hand.level = None;
	render(app);
	let root = app.park.hand.root;
	app.ui.focus(root);
	refresh_later(app);
	start(app, deal);
}

/// Sets the hand off toward where it is going: its cards one after another
/// when it opens with `deal`, all at once when it closes; without, it is
/// there.
fn start(app: &mut Tern, deal: bool) {
	let now = app.ui.now;
	let hand = &mut app.park.hand;
	let open = hand.open;
	let ms = match (deal, open) {
		(false, _) => 0.0,
		(true, true) => FLIGHT_MS,
		(true, false) => LEAVE_MS,
	};
	let layer = hand.cards_layer(&app.ui);
	let n = app.ui.children(layer).len();
	#[expect(clippy::cast_precision_loss, reason = "a deck's cards")]
	let stagger = STAGGER_MS.min(DEAL_MS / n.max(1) as f64);
	hand.scrim = Run { from: hand.pos, start: now, ms };
	for i in 0..n {
		let node = app.ui.children(layer)[i];
		let Some(card) = app.ui.state_mut::<Travel>(node) else {
			continue;
		};
		#[expect(clippy::cast_precision_loss, reason = "a deck's cards")]
		let delay = if open { stagger * i as f64 } else { 0.0 };
		card.run = Run { from: card.pos, start: now + delay, ms };
	}
	hand.moving = true;
	let root = hand.root;
	if let Some(timer) = hand.settle.take() {
		app.ui.cancel_timer_for(root, timer);
	}
	app.ui.toggle_class(root, "deal", deal && open);
	app.ui.remove_class(root, "at-rest");
	if deal && open {
		// The preview rises in with the cards rather than popping in once
		// the last has landed.
		if let Some(timer) = app.park.hand.look_due.take() {
			app.ui.cancel_timer_for(root, timer);
		}
		let timer = app.ui.after_for(root, LOOK_IN_MS, move |doc| {
			doc.emit(root, HandAction::LookDue);
		});
		app.park.hand.look_due = Some(timer);
	}
	tick(app, now);
}

/// Reads the panes again in [`REFRESH_MS`], while the hand stays open.
fn refresh_later(app: &mut Tern) {
	let root = app.park.hand.root;
	if let Some(timer) = app.park.hand.refresh.take() {
		app.ui.cancel_timer_for(root, timer);
	}
	let timer = app.ui.after_for(root, REFRESH_MS, move |doc| {
		doc.emit(root, HandAction::Refresh);
	});
	app.park.hand.refresh = Some(timer);
}

/// Puts the hand away, its cards flying back to the pile; keyboard focus
/// goes back to the focused pane at once.
pub(super) fn close(app: &mut Tern) {
	if !app.park.hand.open {
		return;
	}
	app.park.hand.open = false;
	look(app, None);
	start(app, true);
	stage::focus_grid(app);
}

/// Opens (`open`) or closes the hand at rest, without motion (scenarios,
/// another overview opening over it).
pub(super) fn show(app: &mut Tern, open: bool) {
	if open {
		self::open(app, false);
	} else if app.park.hand.is_open() {
		app.park.hand.open = false;
		look(app, None);
		start(app, false);
	}
}

/// The stage resized: an open hand lays itself out for the new size once
/// the frame that measured it is laid out.
pub(super) fn resized(app: &mut Tern) {
	if !app.park.hand.open {
		return;
	}
	let root = app.park.hand.root;
	app.ui.after_layout(root, move |doc| {
		doc.emit(root, HandAction::Resized);
	});
}

/// Advances the hand's motion; returns whether frames are needed.
pub(super) fn tick(app: &mut Tern, now: f64) -> bool {
	if !app.park.hand.moving {
		return false;
	}
	let Tern { ui, park, .. } = app;
	let hand = &mut park.hand;
	let to = f32::from(u8::from(hand.open));
	let (pos, mut there) = hand.scrim.at(to, now);
	hand.pos = pos;
	let layer = hand.cards_layer(ui);
	for i in 0..ui.children(layer).len() {
		let node = ui.children(layer)[i];
		let Some(card) = ui.state_mut::<Travel>(node) else {
			continue;
		};
		let (pos, landed) = card.run.at(to, now);
		there &= landed;
		if pos != card.pos {
			card.pos = pos;
			let travel = *card;
			fly(ui, node, travel);
		}
	}
	let shown = hand.is_open();
	ui.toggle_class(hand.root, "open", shown);
	let away = slot(ui, hand.root, "pk-away");
	let heads = slot(ui, hand.layer(ui), "pk-heads");
	ui.style(away).set(P::Opacity, pos);
	ui.style(heads).set(P::Opacity, pos);
	pile::away(app, shown);
	if !there {
		return true;
	}
	app.park.hand.moving = false;
	if app.park.hand.open {
		landed(app);
	} else {
		closed(app);
	}
	false
}

/// Shows `card` where its flight has it: on its way from the pile, back up
/// in its paper's color, then turning over to its face ([`TURN`], `.up`
/// once that shows) and landed (`.landed`).
fn fly(ui: &mut Document, node: NodeId, card: Travel) {
	let p = card.pos;
	let landed = p >= 1.0;
	if landed {
		ui.style(node).clear(P::Transform);
	} else {
		ui.style(node).set(P::Transform, card.from.at(p));
	}
	let over = 1.0 - ((p - TURN.0) / (TURN.1 - TURN.0)).clamp(0.0, 1.0);
	let paper = slot(ui, node, "pk-c");
	turn::draw(ui, paper, over * over * (3.0 - 2.0 * over));
	ui.toggle_class(node, "up", over < 0.5);
	ui.toggle_class(node, "landed", landed);
}

/// Every card is in its place; its meters finish filling.
fn landed(app: &mut Tern) {
	let root = app.park.hand.root;
	app.park.hand.dealt = true;
	app.ui.add_class(root, "at-rest");
	let hand = &app.park.hand;
	let target = hand.over.or(hand.selected);
	look(app, target);
	if app.ui.has_class(root, "deal") {
		let timer = app.ui.after_for(root, SETTLE_MS, move |doc| {
			doc.emit(root, HandAction::ClearDeal);
		});
		app.park.hand.settle = Some(timer);
	}
}

/// Back in the pile: drops the hand's cards and what it read, and has the
/// pile's faces that went stale meanwhile taken again.
fn closed(app: &mut Tern) {
	let Tern { ui, park, .. } = app;
	let hand = &mut park.hand;
	hand.pos = 0.0;
	hand.dealt = false;
	hand.selected = None;
	hand.over = None;
	let preview = slot(ui, hand.layer(ui), "pk-look");
	if let Some(&picture) = ui.children(preview).last() {
		ui.clear_painted(picture);
	}
	hand.cards.clear();
	hand.laid = Table::default();
	place_cards(ui, &app.session, hand, &park.pile);
	hand.reads.clear();
	let root = hand.root;
	for timer in [hand.refresh.take(), hand.settle.take(), hand.look_due.take()]
		.into_iter()
		.flatten()
	{
		ui.cancel_timer_for(root, timer);
	}
	for class in ["open", "deal", "at-rest"] {
		ui.remove_class(hand.root, class);
	}
	pile::away(app, false);
	face::want_changed(app);
}

// ------------------------------------------------------------ reading

/// Read every pane for layout and navigation, but parse a chat only once
/// per document epoch and working directory. Stable sorting preserves deck
/// order for equal timestamps.
pub(super) fn render(app: &mut Tern) {
	sync_geometry(app);
	let now = stencil_time::clock::now();
	let Tern { session: s, park, .. } = app;
	let hand = &mut park.hand;
	let deck = s.park();
	hand.reads.retain(|pane, _| deck.holds(*pane));
	hand.cards.clear();
	for pane in deck.cards() {
		let Some(p) = s.pane(pane) else { continue };
		let digest = if let Some(surface) = chat(p) {
			let doc = surface.doc();
			let read = hand.reads.entry(pane).or_insert_with(|| Read {
				epoch: None,
				cwd:   PathBuf::new(),
				chat:  Chat::default(),
			});
			let epoch = doc.epoch();
			if read.epoch != Some(epoch) || read.cwd != p.dir.path {
				read.cwd.clone_from(&p.dir.path);
				read.chat = Chat::read(doc, &read.cwd);
				read.epoch = Some(epoch);
			}
			Digest::of(s, p, Some(&read.chat), now)
		} else {
			Digest::of(s, p, None, now)
		};
		hand.cards.push((pane, digest));
	}
	hand.cards.sort_by(|(_, a), (_, b)| {
		table::column(a.group)
			.cmp(&table::column(b.group))
			.then_with(|| {
				if a.group.under_way() {
					a.since.cmp(&b.since)
				} else {
					b.since.cmp(&a.since)
				}
			})
	});
	// Keep the selection on its card, or start in the leftmost occupied column.
	if hand.selected.is_none_or(|pane| hand.group(pane).is_none()) {
		hand.selected = hand.cards.first().map(|c| c.0);
	}
	if let Some(pane) = hand.selected
		&& let Some(group) = hand.group(pane)
	{
		hand.picked[table::column(group)] = Some(pane);
	}
	lay(app);
}

/// Measures the stage and the zoom, and sizes the table for them.
fn sync_geometry(app: &mut Tern) {
	let panel = app.ui.rect(app.regions.panel).raw();
	let s = app.ui.rect(app.stage.root()).raw();
	let ui_zoom = zoom::factor(app).max(0.01);
	let geometry = Geometry {
		origin: panel.origin(),
		stage:  gfx::Rect::from_origin_size(s.origin() - panel.origin(), s.size()),
		zoom:   ui_zoom * grow(s.size() / ui_zoom),
	};
	let hand = &mut app.park.hand;
	if hand.geometry == geometry {
		return;
	}
	hand.geometry = geometry;
	let size = geometry.table();
	let table = slot(&app.ui, hand.root, "pk-table");
	let layer = hand.layer(&app.ui);
	let stage = geometry.stage;
	app.ui
		.style(table)
		.set(P::Left, stage.x)
		.set(P::Top, stage.y)
		.set(P::Width, stage.w)
		.set(P::Height, stage.h);
	app.ui
		.style(layer)
		.set(P::Zoom, geometry.zoom)
		.set(P::Width, size.w)
		.set(P::Height, size.h);
}

/// How many lines a card `wide` px gives `line`, what its block is about:
/// none when that only repeats one of the card's `names` (a shell's
/// command), two when one does not hold it.
fn lines(line: &str, names: [&str; 2], wide: f32) -> u8 {
	let said = line.strip_prefix("$ ").unwrap_or(line);
	if line.is_empty() || names.contains(&said) {
		return 0;
	}
	// The face's and the block's paddings (`park.css`).
	let fits = ((wide - 36.0) / CHAR).floor();
	#[expect(clippy::cast_precision_loss, reason = "a line's chars")]
	let long = line.chars().count() as f32 > fits;
	if long { 2 } else { 1 }
}

/// A card's height when open, by the rows its face shows (`park.css`); its
/// block gives `lines` lines to what it is about.
fn height(digest: &Digest, lines: u8) -> f32 {
	// The name, the line under it and the paddings; the block's margin,
	// paddings and few words.
	let mut height = 62.0 + 36.0 + 14.0 * f32::from(lines);
	if !digest.plan.steps.is_empty() {
		height += 36.0;
	}
	if !digest.trail.is_empty() {
		height += 28.0;
	}
	if digest.context.is_some() {
		height += 22.0;
	}
	if let Some(receipt) = &digest.receipt {
		let rows = receipt.folders.len() + usize::from(receipt.more > 0);
		// Top margin and vertical padding, then the 18 px rows in park.css.
		height += [16.0, 34.0, 52.0, 70.0][rows];
	}
	height
}

/// Re-deal from the same domain digests when the selection changes. Hidden
/// entries still participate in navigation but don't keep a card subtree.
fn lay(app: &mut Tern) {
	let Tern { ui, session, park, .. } = app;
	let hand = &mut park.hand;
	let stage = hand.geometry.table();
	let mut counts = [0; 5];
	for (_, digest) in &hand.cards {
		counts[table::column(digest.group)] += 1;
	}
	let (_, wide) = table::columns(stage.w, counts);
	let entries: Vec<_> = hand
		.cards
		.iter()
		.map(|(pane, digest)| {
			let pane = *pane;
			let p = session.pane(pane).expect("parked pane");
			let n = if digest.line.is_empty() {
				0
			} else {
				let label = p.label();
				let mark = p.mark();
				let title = mark.as_ref().map_or(label.as_str(), |m| m.title.as_ref());
				lines(&digest.line, [&label, title], wide)
			};
			Entry { pane, group: digest.group, height: height(digest, n) }
		})
		.collect();
	hand.laid = table::deal(stage, &entries, hand.picked);
	let table = slot(ui, hand.root, "pk-table");
	ui.toggle_class(table, "narrow", hand.laid.width < NARROW);
	place_cards(ui, session, hand, &park.pile);
	place_heads(ui, hand);
	// A crowded column can retire the hovered slot without a pointer-leave.
	// Keep the preview on the surviving selection in that case.
	if let Some(pane) = hand.over
		&& !hand
			.positions()
			.any(|(id, _, place)| id == pane && place.shown)
	{
		hand.over = None;
	}
	if let Some(pane) = hand.looking
		&& !hand
			.positions()
			.any(|(id, _, place)| id == pane && place.shown)
	{
		let target = hand.over.or(hand.selected);
		look(app, target);
	} else {
		draw_look(app);
	}
}

fn place_heads(doc: &mut Document, hand: &Hand) {
	let layer = slot(doc, hand.layer(doc), "pk-heads");
	let columns = &hand.laid.columns;
	ui!(patch doc, layer =>
		<div>
			for (group, column) in COLUMNS.into_iter().zip(columns), key = group.key() {
				<div class="pk-col" data-group={group.key()} class:off={!column.shown} class:none={column.cards == 0}>
					<i class="pk-cd"/>
					<span class="pk-ch">{group.heading()}</span>
					<span class="pk-cm">{(column.hidden > 0).then(|| format!("{} more", column.hidden))}</span>
					<span class="pk-cn">{column.cards}</span>
				</div>
			}
			for (group, column) in COLUMNS.into_iter().zip(columns), key = group.key() {
				<div class="pk-slot" data-group={group.key()} class:off={!column.shown || column.cards > 0}/>
			}
		</div>
	);
	for (i, column) in columns.iter().enumerate() {
		if column.shown {
			for at in [i, i + columns.len()] {
				let node = doc.children(layer)[at];
				doc.style(node)
					.set(P::Left, column.left)
					.set(P::Width, hand.laid.width);
			}
		}
	}
}

fn place_cards(doc: &mut Document, session: &Session, hand: &Hand, pile: &pile::Pile) {
	let layer = hand.cards_layer(doc);
	let rows = hand
		.cards
		.iter()
		.zip(&hand.laid.slots)
		.enumerate()
		.filter(|(_, (_, place))| place.shown)
		.map(|(at, ((pane, digest), &place))| {
			let p = session.pane(*pane).expect("visible parked pane");
			(at, *pane, p, digest, place)
		});
	ui!(patch doc, layer =>
		<div>
			for (at, pane, source, digest, place) in rows, key = pane {
				<div class="pk-hc" role="option" data-group={digest.group.key()}
					class:shut={!place.open} class:sel={hand.selected == Some(pane)}
					aria-selected={if hand.selected == Some(pane) { "true" } else { "false" }}
					on:pointerenter={HandAction::Hover(pane, true)}
					on:pointerleave={HandAction::Hover(pane, false)}
					on:click={move |doc, ev: &mut Event| {
						if ev.button == PointerButton::Primary {
							ev.stop();
							doc.emit(ev.current, HandAction::Press(pane));
						}
					}}>
					{|doc, node| {
						let width = hand.laid.width;
						let paper = face_card(doc, node, session, source, digest, width);
						let g = hand.geometry;
						let base = Vec2::new(
							g.origin.x + g.stage.x + (place.left + width / 2.0) * g.zoom,
							g.origin.y + g.stage.y + (place.top + place.height) * g.zoom,
						);
						let from = pile::spot(doc, pile, pane).map_or(Flight::RISING, |(spot, turn, w)| Flight {
							by: (spot - base) / g.zoom,
							turn,
							scale: w / (width * g.zoom).max(1.0),
						});
						let mut travel = doc.state::<Travel>(node).copied().unwrap_or(Travel {
							from,
							run: Run::default(),
							pos: f32::from(u8::from(hand.dealt)),
						});
						travel.from = from;
						doc.set_state(node, travel);
						doc.style(node)
							.set(P::Left, place.left).set(P::Top, place.top)
							.set(P::Width, width).set(P::Height, place.height)
							.set(P::ZIndex, i32::try_from(at).unwrap_or(i32::MAX));
						fly(doc, node, travel);
						paper
					}}
				</div>
			}
		</div>
	);
}

/// Caption shared by a visible card and the live preview, read from the pane.
fn caption<'a>(s: &Session, p: &'a Pane, label: &'a str) -> (Cow<'a, str>, Cow<'a, str>) {
	match p.mark() {
		Some(mark) => (mark.code, mark.title),
		None => (Cow::Borrowed(label), Cow::Owned(s.place(p).label)),
	}
}

fn face_card(
	doc: &mut Document,
	node: NodeId,
	s: &Session,
	p: &Pane,
	digest: &Digest,
	width: f32,
) -> NodeId {
	let label = p.label();
	let (name, sub) = caption(s, p, &label);
	let mark = p.mark();
	let title = mark.as_ref().map_or(label.as_str(), |m| m.title.as_ref());
	let n = lines(&digest.line, [&label, title], width);
	doc.toggle_class(node, "pk-l0", n == 0);
	doc.toggle_class(node, "pk-l2", n == 2);
	let mut spoken = format!("{label}, {}, {}", digest.group.heading(), digest.head);
	if !digest.line.is_empty() {
		let _ = write!(spoken, ": {}", digest.line);
	}
	doc.set_attr(node, "aria-label", spoken);

	let suit = Suit::of(p);
	let icon = deck::Card { mark: None, ..deck::Card::of(s, p) };
	let tile = Deck { cards: vec![icon], ..Deck::default() };
	let plan = &digest.plan;
	let done = (!plan.steps.is_empty()).then(|| format!("{}/{}", plan.done(), plan.steps.len()));
	let at = if digest.line.is_empty() {
		&digest.head
	} else {
		&digest.line
	};
	let mut fill = None;
	let percent = digest.context.map(|c| (c * 100.0).round());
	let card = ui!(retain doc, node =>
		<div class="pk-c" class:marked={mark.is_some()}
			class:idle={suit == Suit::Idle} class:working={suit == Suit::Working}
			class:calling={suit == Suit::Calling} class:failed={suit == Suit::Failed}>
			<div class="pk-fr pk-tf">
				<div class="pk-th">
					<span class="pk-ti">{deck::IconStack(&tile)}</span>
					<span class="pk-n">{&*name}</span>
					<span class="pk-at">{&digest.at}</span>
				</div>
				<div class="pk-tt">{sub}</div>
				<div class="pk-sum">
					if let Some(count) = &done { {count} " · " }
					{at}
				</div>
				if let Some(count) = &done {
					<div class="pk-plan" class:many={plan.steps.len() > BOXES} aria-hidden="true">
						for (i, step) in plan.steps.iter().enumerate(), key = i {
							<i class={match step { Step::Done => "d", Step::Now => "n", Step::Todo => "t" }}/>
						}
					</div>
					<div class="pk-step"><b>{count}</b><span>{&plan.label}</span></div>
				}
				<div class="pk-now">
					<div class="pk-nh">
						<span>{&digest.head}</span>
						<span class="pk-np">{digest.percent.map(|p| tr!("blocks.park.p", p = p))}</span>
					</div>
					<div class="pk-nl" title={&digest.line}>{&digest.line}</div>
				</div>
				if !digest.trail.is_empty() {
					<div class="pk-trail">
						<span class="pk-ticks" aria-hidden="true">
							for (i, &tick) in digest.trail.iter().enumerate(), key = i {
								<i class={reach(tick)} class:bad={tick.went == Went::Wrong}
									class:now={p.alive() && i + 1 == digest.trail.len() && tick.went == Went::Running}/>
							}
						</span>
						<span class="pk-calls">{(digest.calls > 0).then(|| tr!("blocks.park.call_count", count = digest.calls))}</span>
					</div>
				}
				if let (Some(context), Some(percent)) = (digest.context, percent) {
					<div class="pk-ctx" data-level={if context >= 0.9 { "bad" } else if context >= 0.75 { "warn" } else { "" }}>
						<span class="pk-cx">{tr!("blocks.park.ctx")}</span>
						<span class="pk-cb"><i ref={&mut fill}/></span>
						<span class="pk-cp">{tr!("blocks.park.percent", percent = percent)}</span>
					</div>
				}
				if let Some(receipt) = digest.receipt.as_deref() {
					<div class="pk-receipt">
						for (i, folder) in receipt.folders.iter().enumerate(), key = i {
							<div class="pk-receipt-row">
								<span class="pk-receipt-dir" title={&folder.label}>{&folder.label}</span>
								<span class="pk-receipt-add">{(folder.added > 0).then(|| format!("+{}", folder.added))}</span>
								<span class="pk-receipt-del">{(folder.removed > 0).then(|| format!("−{}", folder.removed))}</span>
							</div>
						}
						if receipt.more > 0 {
							<div class="pk-receipt-more">
								{format!("+{} more {}", receipt.more, if receipt.more == 1 { "folder" } else { "folders" })}
							</div>
						}
					</div>
				}
			</div>
			<div class="pk-bk pk-tb" aria-hidden="true">
				<span class="pk-ic">{deck::Face(&icon)}</span>
				<span class="pk-n">{&*name}</span>
			</div>
		</div>
	);
	if let (Some(fill), Some(width)) = (fill, percent) {
		doc.style(fill).set(P::Width, Length::Percent(width));
	}
	card
}

/// The class of `tick`'s height on a trail.
const fn reach(tick: Tick) -> &'static str {
	match tick.reach {
		Reach::Read => "r",
		Reach::Run => "m",
		Reach::Edit => "e",
	}
}

// ------------------------------------------------------------ selection

/// Selects pane `pane`'s card, which opens if its column had shut it.
pub(super) fn select(app: &mut Tern, pane: u64) {
	let hand = &mut app.park.hand;
	let Some(group) = hand.group(pane) else {
		return;
	};
	hand.selected = Some(pane);
	hand.picked[table::column(group)] = Some(pane);
	hand.level = None;
	lay(app);
	// The preview follows the selection while the pointer rests on no card.
	if app.park.hand.over.is_none() {
		look(app, Some(pane));
	}
}

/// A click on pane `pane`'s card: an open one is dealt, a shut one picked.
fn press(app: &mut Tern, pane: u64) {
	let hand = &app.park.hand;
	if !hand.open {
		return;
	}
	let open = hand
		.positions()
		.any(|(id, _, slot)| id == pane && slot.open);
	if open {
		super::deal(app, pane);
	} else {
		select(app, pane);
	}
}

/// Moves the selection one card back or on (`by`) in the tableau's order:
/// down each column in turn, around the table's ends.
fn along(app: &mut Tern, by: isize) {
	let hand = &app.park.hand;
	let n = hand.cards.len();
	let Some(at) = hand.cards.iter().position(|c| Some(c.0) == hand.selected) else {
		return;
	};
	let to = at.checked_add_signed(by).map_or(n - 1, |to| to % n);
	let pane = hand.cards[to].0;
	select(app, pane);
}

/// Moves the selection one column back or on (`by`) among those holding
/// cards, around the table's ends, to the card standing nearest the height
/// of the one it set off from (so going back comes back to that card); a
/// table of one column moves along it instead.
fn across(app: &mut Tern, by: isize) {
	let hand = &app.park.hand;
	let columns: Vec<_> = COLUMNS
		.into_iter()
		.zip(&hand.laid.columns)
		.filter_map(|(group, column)| (column.cards > 0).then_some(group))
		.collect();
	let Some((_, group, slot)) = hand
		.positions()
		.find(|(pane, ..)| Some(*pane) == hand.selected)
	else {
		return;
	};
	let n = columns.len();
	if n < 2 {
		return along(app, by);
	}
	let at = columns
		.iter()
		.position(|&g| g == group)
		.expect("selected column");
	let level = hand.level.unwrap_or(slot.top);
	let to = columns[at.checked_add_signed(by).map_or(n - 1, |to| to % n)];
	let nearest = hand
		.positions()
		.filter(|&(_, group, place)| place.shown && group == to)
		.min_by(|a, b| (a.2.top - level).abs().total_cmp(&(b.2.top - level).abs()));
	if let Some((pane, ..)) = nearest {
		select(app, pane);
		app.park.hand.level = Some(level);
	}
}

/// Keys while the hand has focus (see the module docs); chords go on to
/// the app's shortcuts (⌃⇧↑ deals, ⌃⇧↓ puts the hand away).
fn keydown(doc: &mut Document, ev: &mut Event) {
	let Some(key) = ev.key else {
		return;
	};
	if ev.mods.primary || ev.mods.secondary {
		return;
	}
	if matches!(
		key,
		Key::Left
			| Key::Right
			| Key::Up
			| Key::Down
			| Key::Home
			| Key::End
			| Key::Enter
			| Key::Space
			| Key::Backspace
			| Key::Delete
			| Key::Escape
	) {
		ev.prevent();
		ev.stop();
		doc.emit(ev.current, HandAction::Key(key));
	}
}

fn keydown_deferred(app: &mut Tern, key: Key) {
	match key {
		Key::Left => across(app, -1),
		Key::Right => across(app, 1),
		Key::Up => along(app, -1),
		Key::Down => along(app, 1),
		Key::Home | Key::End => {
			let cards = &app.park.hand.cards;
			let card = if key == Key::Home {
				cards.first()
			} else {
				cards.last()
			};
			if let Some(pane) = card.map(|card| card.0) {
				select(app, pane);
			}
		},
		Key::Enter | Key::Space => {
			if let Some(pane) = app.park.hand.selected {
				super::deal(app, pane);
			}
		},
		Key::Backspace | Key::Delete => {
			if let Some(pane) = app.park.hand.selected {
				guard::close(app, guard::Target::Pane(pane));
				app.render();
			}
		},
		Key::Escape => close(app),
		_ => {},
	}
}

// ------------------------------------------------------------ the preview

/// The pointer comes onto (`on`) or leaves pane `pane`'s card: its preview
/// shows once the pointer rested there ([`DWELL_MS`]; at once in place of
/// another card's), and goes a moment after it left ([`LINGER_MS`]).
fn hover(app: &mut Tern, pane: u64, on: bool) {
	let root = app.park.hand.root;
	let hand = &mut app.park.hand;
	if on {
		hand.over = Some(pane);
	} else if hand.over == Some(pane) {
		hand.over = None;
	} else {
		return;
	}
	let (over, looking) = (hand.over.or(hand.selected), hand.looking);
	if let Some(timer) = hand.look_due.take() {
		app.ui.cancel_timer_for(root, timer);
	}
	if over == looking {
		return;
	}
	if on && looking.is_some() {
		return look(app, over);
	}
	let wait = if on { DWELL_MS } else { LINGER_MS };
	let timer = app.ui.after_for(root, wait, move |doc| {
		doc.emit(root, HandAction::LookDue);
	});
	app.park.hand.look_due = Some(timer);
}

/// Shows pane `pane`'s preview, or with none (and while the hand is on its
/// way down) hides it; while it deals the preview comes in with the cards,
/// at the place its card lands ([`LOOK_IN_MS`]). [`face::refresh_preview`]
/// queues a capture if its contents changed.
fn look(app: &mut Tern, pane: Option<u64>) {
	let hand = &mut app.park.hand;
	let before = hand.looking;
	hand.looking = pane.filter(|_| hand.open);
	if let Some(selected) = hand.looking.filter(|p| Some(*p) != before) {
		face::selected_preview(app, selected);
	} else {
		face::refresh_preview(app);
	}
	draw_look(app);
}

/// Pane `pane`'s picture was taken: the preview showing that pane draws it.
pub(super) fn pictured(app: &mut Tern, pane: u64) {
	if app.park.hand.previewed() == Some(pane) {
		draw_look(app);
	}
}

/// Where the preview goes and how large it draws its pane ([`ghost`]), in
/// the table's px.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Ghost {
	left:   f32,
	top:    f32,
	width:  f32,
	/// The picture's height, under the caption.
	height: f32,
	/// Table px per pane px.
	scale:  f32,
}

/// The preview of a pane whose content is `content` px on a `table` px
/// table drawn at `zoom`, whose columns' cards end at `clears`: in the free
/// room under a run of neighbouring columns (out to the table's edges at
/// its ends), the run showing the most of the pane at the largest size,
/// nearest `card` on a tie. The pane draws at its own size on screen,
/// smaller only to fit the run's width, centered there on the keys' line,
/// cut to its latest rows. With no run [`ROOM`] tall, a ghost over the half
/// of the table the card is not in (the foot, unless the card sits low).
fn ghost(table: Size, zoom: f32, content: Size, clears: &[table::Clear], card: gfx::Rect) -> Ghost {
	let (w, h) = (table.w, table.h);
	let full = 1.0 / zoom;
	let floor = h - table::KEYS - ASIDE;
	let card_x = card.center().x;
	// The pane at the most room `left..right` gives it, centered there and
	// on the keys' line, its rows below `top` cut.
	let fit = |left: f32, right: f32, top: f32| {
		let scale = full.min((right - left) / content.w.max(1.0));
		let width = content.w * scale;
		let height = (content.h * scale).min((floor - top - CAPTION).max(0.0));
		Ghost {
			left: (left + right - width) / 2.0,
			top: floor - CAPTION - height,
			width,
			height,
			scale,
		}
	};
	let mut best: Option<(f32, f32, Ghost)> = None;
	for i in 0..clears.len() {
		for j in i..clears.len() {
			let left = if i == 0 { table::PAD } else { clears[i].left };
			let right = if j + 1 == clears.len() {
				w - table::PAD
			} else {
				clears[j].right
			};
			let top = clears[i..=j].iter().map(|c| c.foot).fold(0.0, f32::max) + ASIDE;
			if floor - top - CAPTION < ROOM {
				continue;
			}
			let at = fit(left, right, top);
			// The most of the pane at the largest size; the nearer the card on a
			// tie.
			let score = at.width * at.height * at.scale;
			let far = (at.left + at.width / 2.0 - card_x).abs();
			if best.is_none_or(|(s, f, _)| score > s + 1.0 || (score > s - 1.0 && far < f)) {
				best = Some((score, far, at));
			}
		}
	}
	if let Some((.., at)) = best {
		return at;
	}
	// No room under the cards: a ghost over the half the card is not in.
	let scale = full.min((w - 2.0 * table::PAD) / content.w.max(1.0));
	let width = content.w * scale;
	let left = (card_x - width / 2.0).clamp(table::PAD, (w - table::PAD - width).max(table::PAD));
	let middle = h / 2.0;
	let low = card.center().y > middle;
	let (from, to) = if low {
		(ASIDE, middle - ASIDE)
	} else {
		(middle, floor)
	};
	let height = (content.h * scale).min((to - from - CAPTION).max(0.0));
	// High, it sits on the keys' line; low, it hangs from the table's top.
	let top = if low { from } else { to - CAPTION - height };
	Ghost { left, top, width, height, scale }
}

/// Draws the preview of the pane it shows where [`ghost`] puts it. A pane
/// without a picture yet shows none until one is taken ([`pictured`]).
fn draw_look(app: &mut Tern) {
	let hand = &app.park.hand;
	let node = slot(&app.ui, hand.layer(&app.ui), "pk-look");
	let preview = hand.looking.and_then(|pane| {
		let (_, _, place) = hand
			.positions()
			.find(|&(id, _, place)| id == pane && place.shown)?;
		let p = app.session.pane(pane)?;
		let face = app.park.face(pane)?;
		let card = gfx::Rect::new(place.left, place.top, hand.laid.width, place.height);
		let clears = table::clears(&hand.laid);
		let at = ghost(hand.geometry.table(), hand.geometry.zoom, face.content(), &clears, card);
		let painted = at.scale * hand.geometry.zoom;
		Some((at, face.glimpse(painted)?, p))
	});
	let Some((at, painter, p)) = preview else {
		app.ui.remove_class(node, "on");
		return;
	};
	let label = p.label();
	let (title, sub) = caption(&app.session, p, &label);
	let ui = &mut app.ui;
	let mut picture = NodeId::default();
	ui!(patch ui, node =>
		<div>
			<div class="pk-lc"><b>{title}</b><span>{sub}</span></div>
			<div ref={&mut picture} class="pk-lp"/>
		</div>
	);
	painter.install(ui, picture);
	ui.style(picture).set(P::Height, at.height);
	ui.style(node)
		.set(P::Left, at.left)
		.set(P::Top, at.top)
		.set(P::Width, at.width);
	ui.toggle_class(node, "on", at.width >= 1.0 && at.height >= 1.0);
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_flight_ends_in_the_cards_place_at_its_own_size() {
		let flight = Flight { by: Vec2::new(120.0, 300.0), turn: -13.0, scale: 0.3 };
		assert_eq!(flight.at(0.0), [
			Transform::translate(120.0, 300.0),
			Transform::rotate(-13.0),
			Transform::scale(0.3)
		]);
		assert_eq!(flight.at(1.0), [
			Transform::translate(0.0, 0.0),
			Transform::rotate(0.0),
			Transform::scale(1.0)
		]);
	}

	#[test]
	fn a_run_eases_from_where_it_set_off() {
		let run = Run { from: 0.25, start: 100.0, ms: 200.0 };
		assert_eq!(run.at(1.0, 50.0), (0.25, false), "not yet off");
		let (mid, there) = run.at(1.0, 200.0);
		assert!(mid > 0.25 && mid < 1.0 && !there);
		assert_eq!(run.at(1.0, 300.0), (1.0, true));
		// Turned around: back down from where it was.
		assert_eq!(Run { from: mid, start: 200.0, ms: 0.0 }.at(0.0, 200.0), (0.0, true));
	}

	#[test]
	fn a_larger_stage_grows_the_table_up_to_its_cap() {
		assert_eq!(grow(Size::new(900.0, 600.0)), 1.0, "small windows keep its own size");
		assert_eq!(grow(BASE), 1.0);
		// The lesser proportion rules.
		assert_eq!(grow(Size::new(2880.0, 946.0)), 1.1);
		assert_eq!(grow(Size::new(1656.0, 1720.0)), 1.15);
		assert_eq!(grow(Size::new(4000.0, 3000.0)), GROW);
	}

	#[test]
	fn the_preview_takes_the_roomiest_free_run_under_the_cards_at_the_panes_own_size() {
		let table = Size::new(1440.0, 900.0);
		let floor = 900.0 - table::KEYS - ASIDE;
		// Five 272 px columns from 16 px, the fourth's cards reaching low.
		let clears = |feet: [f32; 5]| -> Vec<table::Clear> {
			[16.0, 300.0, 584.0, 868.0, 1152.0]
				.into_iter()
				.zip(feet)
				.map(|(left, foot)| table::Clear { left, right: left + 272.0, foot })
				.collect()
		};
		let low_fourth = clears([350.0, 350.0, 350.0, 800.0, 350.0]);
		let card = gfx::Rect::new(868.0, 46.0, 272.0, 460.0);
		// The empty room under the first three, at full size, on the keys' line.
		let at = ghost(table, 1.0, Size::new(700.0, 1600.0), &low_fourth, card);
		assert_eq!(at.scale, 1.0);
		assert_eq!((at.left, at.width), ((16.0 + 856.0 - 700.0) / 2.0, 700.0));
		assert_eq!(
			(at.top, at.top + CAPTION + at.height),
			(350.0 + ASIDE, floor),
			"under their cards"
		);
		// A zoomed table draws the pane at its own size on screen.
		assert_eq!(ghost(table, 1.25, Size::new(700.0, 1600.0), &low_fourth, card).scale, 0.8);
		// Even feet: the whole width, so a wide pane keeps its size; a
		// narrow one goes nearest its card.
		let even = clears([350.0; 5]);
		let wide = ghost(table, 1.0, Size::new(1300.0, 400.0), &even, card);
		assert_eq!((wide.scale, wide.height), (1.0, 400.0), "a short pane keeps its own height");
		let narrow = ghost(table, 1.0, Size::new(200.0, 400.0), &even, card);
		assert_eq!(narrow.left, 868.0 + 36.0, "under its own column");
		// No room under any card: a ghost over the half the card is not in.
		let full = clears([820.0; 5]);
		let over = ghost(table, 1.0, Size::new(700.0, 1600.0), &full, card);
		assert_eq!((over.top, over.top + CAPTION + over.height), (450.0, floor));
		let low = ghost(
			table,
			1.0,
			Size::new(700.0, 1600.0),
			&full,
			gfx::Rect::new(16.0, 600.0, 272.0, 200.0),
		);
		assert_eq!((low.top, low.left), (ASIDE, table::PAD));
	}

	#[test]
	fn a_block_gives_its_line_the_lines_it_needs() {
		let names = ["cargo build", "tern"];
		// 200 px hold 24 chars.
		assert_eq!(lines("", names, 200.0), 0);
		assert_eq!(lines("$ cargo build", names, 200.0), 0, "a shell's command names it already");
		assert_eq!(lines("Allow bash: git push -f?", names, 200.0), 1);
		assert_eq!(lines("Allow bash: git push -f origin omp2", names, 200.0), 2);
	}
}
