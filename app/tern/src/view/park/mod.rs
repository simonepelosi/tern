//! Parked panes: the session's deck ([`crate::session::park`]) at the bottom
//! of the stage.
//!
//! **Parking.** ⌃⇧↓ (Park pane in the palette) takes the focused pane out of
//! its tab, as does dropping a dragged pane on the pile; its program runs on
//! at its last size. A tab left empty goes: the deck is the temporary tab
//! parked panes are drawn from. The card joins the end of stack 1; a parked
//! pane that comes to need you moves to the end of stack 2 and stays there.
//!
//! **At rest** the cards wait in a pile on the stage's bottom edge
//! ([`pile`]): only their tops show, like a hand of cards held low. The
//! pile rests in the middle and slides sideways after a card dragged that
//! way; one dragged up lands where a dragged pane would
//! ([`super::panedrag`]), a swap parking the pane it lands on. A card
//! dragged up or down with the secondary button grows or shrinks the pile.
//! It holds the session's cards, or with [`PileScope::OwnTab`] those parked
//! out of the current tab and those whose tab is gone; the hand deals the
//! session's either way.
//!
//! [`PileScope::OwnTab`]: crate::settings::PileScope::OwnTab
//!
//! **The hand.** ⌃⇧↑ (Parked panes) deals the pile's cards out over the
//! stage, which stays put under a dimmed, blurred scrim ([`hand`]): a
//! column a standing (needs you, done, failed, working, idle), each card
//! saying what its pane is up to and which folders it changed ([`digest`]).
//! ↓↑ go on to the next card and back, →← to the
//! next column and back, each around the table's ends; ⏎ or ⌃⇧↑ again
//! deals the selected card into the current tab beside its focused block
//! (so does a click on an open card, or on one of the pile's); ⌫ closes its
//! pane (guarded); Esc or ⌃⇧↓ puts the hand away. The pointer resting on a
//! card shows its pane in a preview.
//!
//! **Faces.** A card of the pile shows its pane as it last looked
//! ([`face`]): captured as it is parked, whenever the pane's state changes
//! and, when its screen changed meanwhile, as the hand is put away; only
//! cards that show (the pile's front) are, and the pane the hand previews.
//!
//! **Turning over.** A card of the pile shows its index (its program's
//! symbol, or a card-form title's icon ([`crate::session::mark`]), set on
//! the paint like a badge, and that title's code, else the title) and its
//! pane as it last looked; its back, the same index over its full title,
//! set large, a word too long for the card shrinking to fit (`text-fit`),
//! and its state. The pile's card under the pointer turns over, and the
//! hand's cards turn to their faces as they are dealt ([`turn`]).

mod digest;
mod face;
mod hand;
mod pile;
mod table;
mod turn;

use stencil_i18n::tr;
use stencil_ui::{Document, NodeId};
use stencil_window::grammar::Grammar;

use self::face::{Face, Request, Taking};
pub use self::pile::{dodge, dragging};
use super::{
	Tern,
	reactive::{self, Change, Phase, Reaction},
	stage,
	standing::Group,
};
use crate::{
	layout::Place,
	session::{Alert, Pane, hosts},
	settings::PARK_PILE_SIZE_RANGE,
};

const PARK: stencil_ui::Sheet = stencil_ui::sheet!("../../../styles/park.css");

/// Find the direct slot in a retained layer, excluding generated
/// pseudo-elements.
fn slot(doc: &Document, root: NodeId, class: &str) -> NodeId {
	doc.children(root)
		.iter()
		.copied()
		.find(|&node| doc.has_class(node, class))
		.expect("mounted park slot")
}

/// What a card's paper says: its suit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Suit {
	/// Nothing runs and nothing happened.
	Idle,
	/// Its program works ([`Pane::busy`]).
	Working,
	/// It needs you: a calling alert.
	Calling,
	/// Its command or program failed.
	Failed,
}

impl Suit {
	/// Pane `p`'s suit.
	fn of(p: &Pane) -> Self {
		match p.signals.alert {
			Some(Alert::Exited(_) | Alert::Failed) => Self::Failed,
			Some(Alert::Done(status)) if status != 0 => Self::Failed,
			Some(Alert::Done(_) | Alert::Waiting | Alert::Finished) => Self::Calling,
			Some(Alert::Bell) | None if p.busy() => Self::Working,
			Some(Alert::Bell) | None => Self::Idle,
		}
	}

	/// Its class on a card (`park.css`).
	const fn class(self) -> &'static str {
		match self {
			Self::Idle => "idle",
			Self::Working => "working",
			Self::Calling => "calling",
			Self::Failed => "failed",
		}
	}
}

/// Pane `p`'s state in words.
fn status(p: &Pane) -> String {
	match p.signals.alert {
		Some(Alert::Waiting) => tr!("blocks.park.waiting_for_you").into_owned(),
		Some(Alert::Finished) => String::from("finished"),
		Some(Alert::Failed) => String::from("failed"),
		Some(Alert::Done(0)) => String::from("done"),
		Some(Alert::Done(status)) => {
			tr!("blocks.park.failed_status", status = stencil_i18n::Arg::display(&status))
		},
		Some(Alert::Exited(status)) => {
			tr!("blocks.park.exited_status", status = stencil_i18n::Arg::display(&status))
		},
		Some(Alert::Bell) | None if p.busy() => p
			.commands
			.running
			.as_ref()
			.map(|r| r.line.clone())
			.filter(|l| !l.is_empty())
			.unwrap_or_else(|| String::from("running")),
		Some(Alert::Bell) => tr!("blocks.park.rang_the_bell").into_owned(),
		None => String::from("idle"),
	}
}

/// The pile, the hand and the faces.
#[derive(Default)]
pub struct View {
	/// The resting pile.
	pile:     pile::Pile,
	/// The hand.
	hand:     hand::Hand,
	/// Each parked pane's face.
	faces:    Vec<Face>,
	/// Captures under way.
	taking:   Vec<Taking>,
	/// Panes whose faces wait for a capture, in order.
	due:      Vec<Request>,
	/// Next quiet-frame check after an input hold (document ms).
	quiet_at: f64,
	/// The last capture's token.
	token:    u64,
	/// A card of the pile is turning ([`turn::show`]).
	turning:  bool,
}

impl View {
	/// Pane `pane`'s face.
	fn face(&self, pane: u64) -> Option<&Face> {
		self.faces.iter().find(|f| f.pane == pane)
	}

	/// `.pk-hand`, which wears the grid's font variables (`stage`) for the
	/// cards' Nerd Fonts glyphs.
	pub const fn root(&self) -> NodeId {
		self.hand.root()
	}

	/// Whether the hand is open or on its way.
	pub fn is_open(&self) -> bool {
		self.hand.is_open()
	}
}

impl Reaction for View {
	type Props = ();

	const PHASE: Phase = Phase::Overlays;
	const SCREENS: bool = true;
	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> = Some(("tn-park", &PARK));

	fn react(app: &mut Tern, _: NodeId, (): &(), change: Change) {
		match change {
			Change::Screens => {
				pile::dodge(app);
				face::refresh_preview(app);
			},
			Change::Full => {
				let session = &app.session;
				app.park.faces.retain(|f| session.parked(f.pane));
				app.park.due.retain(|r| session.parked(r.pane));
				face::cancel_unparked(app);
				// Receiving a missing screen need not invalidate any painted node.
				face::wake_queued(app);
				pile::render(app);
				if app.park.hand.raised() {
					if app.session.park().is_empty() {
						hand::close(app);
					} else {
						hand::render(app);
						face::refresh_preview(app);
					}
				}
			},
		}
	}
}

/// Whether pane `pane` is parked with its face in sight
/// ([`super::stage::keep_whole`]).
pub(in crate::view) fn shows_face(app: &Tern, pane: u64) -> bool {
	app.session.parked(pane) && face::shown(app, pane)
}

pub(in crate::view) fn install(app: &mut Tern) {
	reactive::install::<View>(&mut app.ui, app.park.root(), ());
}

/// Mounts the pile into the stage and the hand into the panel (after the
/// stage).
pub fn mount(app: &mut Tern) {
	pile::mount(app);
	hand::mount(app);
}

// ------------------------------------------------------------ parking

/// ⌃⇧↓: parks the focused pane; with the hand open, puts it away instead.
pub fn park_focused(app: &mut Tern) {
	if app.park.hand.raised() {
		hand::close(app);
		return;
	}
	if let Some(id) = app.session.focus_id() {
		park(app, id);
	}
}

/// Parks pane `pane`; false when the session refuses
/// ([`Session::park_pane`](crate::session::Session::park_pane)).
///
/// Its face is taken from the stage as it shows now, then its card joins
/// the pile; a pane off the stage, in a tab not shown, just joins the deck.
pub fn park(app: &mut Tern, pane: u64) -> bool {
	let staged = app.session.tab().is_some_and(|t| t.holds(pane));
	if !app.session.park_pane(pane) {
		return false;
	}
	if staged {
		// The stage still has its live geometry until render.
		face::take(app, pane);
		pile::arriving(app, pane);
	}
	app.render();
	true
}

/// Deals parked pane `pane` into the current tab; the hand goes.
pub fn deal(app: &mut Tern, pane: u64) {
	if !app.session.deal(pane) {
		return;
	}
	hand::close(app);
	app.render();
	stage::focus_grid(app);
}

/// Deals parked pane `pane` to `place` on pane `target`, where its card
/// was dropped ([`super::panedrag`]): a swap parks `target`, its face taken
/// as it leaves the stage. False when the session refuses.
pub fn deal_onto(app: &mut Tern, pane: u64, target: u64, place: Place) -> bool {
	let swap = place == Place::Swap;
	if !app.session.move_pane(pane, target, place) {
		return false;
	}
	if swap {
		face::take(app, target);
		pile::arriving(app, target);
	}
	true
}

/// ⌃⇧↑: opens the hand on the first card at the left; open, deals the
/// selected card into the current tab.
pub fn raise(app: &mut Tern) {
	if app.park.hand.raised() {
		if let Some(pane) = app.park.hand.selected() {
			deal(app, pane);
		}
		return;
	}
	if app.session.park().is_empty() {
		return;
	}
	hand::open(app, true);
}

/// Whether the hand is up (not on its way down): it keeps the keys, so the
/// focused pane's grid or composer doesn't take them back
/// ([`stage::focus_grid`]).
pub const fn raised(app: &Tern) -> bool {
	app.park.hand.raised()
}

/// Closes the hand without motion (another overview opens over it).
pub fn close_now(app: &mut Tern) {
	hand::show(app, false);
}

/// Advances the hand's motion and the pile's turning cards; returns whether
/// frames are needed.
pub fn tick(app: &mut Tern) -> bool {
	let _span = tracing::trace_span!("park_tick").entered();
	// Document time, which the hand's runs and the pile's turns start on:
	// the app clock runs apart from it once the timeline was frozen or
	// slowed.
	let now = app.ui.now;
	let turning = app.park.turning && {
		let Tern { ui, park, .. } = app;
		park.turning = pile::show_turns(ui, &park.pile, now);
		park.turning
	};
	hand::tick(app, now) || turning
}

// ------------------------------------------------------------ sync

/// The stage resized (the stage's size observer): the pile zooms and moves
/// for it, and an open hand lays itself out again.
pub fn stage_resized(app: &mut Tern, stage: stencil_ui::gfx::Size) {
	pile::staged(app, stage);
	hand::resized(app);
}

/// Post-layout pass, every frame.
///
/// Keeps the pile out of the caret's way when the caret or the pile moved
/// ([`pile::dodge`]), then starts the next waiting face capture
/// ([`face::fit`]); both read the frame's layout and are flag- or
/// queue-driven, cheap while idle. The cards' session icons are fitted with
/// the tabs' ([`super::deck::fit_faces`]).
pub fn fit(app: &mut Tern) {
	pile::fit(app);
	face::fit(app);
}

/// Scenario readiness: no face capture is under way or about to start
/// ([`face::pending`]), and the hand and the pile's cards are still.
pub fn ready(app: &Tern) -> bool {
	app.park.taking.is_empty() && !face::pending(app) && !app.park.hand.moving() && !app.park.turning
}

// ------------------------------------------------------------ scenarios

/// The `park` world commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Op {
	/// Parks the focused pane (⌃⇧↓).
	#[op("park")]
	Park,
	/// Opens the hand at rest on the first card at the left.
	#[op("park hand")]
	Hand,
	/// Selects the hand's card `n`, counting down each column in turn (1 is
	/// the first column's first card).
	#[op("park pick {n}")]
	Pick(usize),
	/// Deals the selected card (the first, with the hand closed).
	#[op("park deal")]
	Deal,
	/// Closes the hand at rest.
	#[op("park close")]
	Close,
	/// Rests the pile with its center `percent` of the way across the
	/// stage (50 is the middle), as sliding it there does.
	#[op("park at {percent}")]
	At(u8),
	/// Sizes the pile at `percent` of its own size (100; 50 to 200), as
	/// dragging a card up or down with the secondary button does.
	#[op("park size {percent}")]
	Size(u16),
	/// Parks block `pane` as Park pane does, its program running on out of
	/// every tab (`tern park`).
	#[op("park block {pane}")]
	Block(u64),
	/// Brings parked block `pane` back in a tab of its own, last in session
	/// `space` or else in the session that parked it, and shows it unless
	/// `quiet`: then the window shows what it showed (`tern unpark`).
	#[op("park unpark {pane} [in {space}] [quiet]")]
	Unpark {
		/// The parked block.
		pane:  u64,
		/// The session it goes to.
		space: Option<u64>,
		/// Leave the tab shown and the focus as they are.
		quiet: bool,
	},
}

impl Op {
	/// Runs it; `park` fails without a focused pane, `park hand` and
	/// `park deal` with nothing parked, `park pick` past the last card,
	/// `park at` past 100, `park size` outside 50 to 200, `park block` for
	/// a block in no tab, one parked already or one that has its tab to
	/// itself, `park unpark` for a block that is not parked, an unknown
	/// session or one on another host.
	pub fn run(self, app: &mut Tern) -> Result<(), String> {
		app.render();
		match self {
			Self::Park => {
				let id = app
					.session
					.focus_id()
					.ok_or_else(|| tr!("blocks.park.no_pane_has_focus").into_owned())?;
				park(app, id);
			},
			Self::Hand => {
				if app.session.park().is_empty() {
					return Err(tr!("blocks.park.nothing_is_parked").into_owned());
				}
				hand::show(app, true);
			},
			Self::Pick(n) => {
				let pane = n
					.checked_sub(1)
					.and_then(|i| app.park.hand.panes().nth(i))
					.ok_or_else(|| tr!("blocks.park.the_hand_has_no_card_n", n = n))?;
				hand::select(app, pane);
			},
			Self::Deal => {
				let pane = app
					.park
					.hand
					.selected()
					.filter(|_| app.park.hand.raised())
					.or_else(|| app.session.park().first())
					.ok_or_else(|| tr!("blocks.park.nothing_is_parked").into_owned())?;
				deal(app, pane);
				hand::show(app, false);
			},
			Self::Close => hand::show(app, false),
			Self::At(percent) => {
				if percent > 100 {
					return Err(tr!("blocks.park.park_at_percent_past_100", percent = percent));
				}
				pile::put(app, f32::from(percent) / 100.0);
			},
			Self::Size(percent) => {
				let size = f32::from(percent) / 100.0;
				let (least, most) = PARK_PILE_SIZE_RANGE;
				if !(least..=most).contains(&size) {
					return Err(tr!(
						"blocks.park.park_size_percent_outside_50_to_200",
						percent = percent
					));
				}
				pile::size(app, size);
			},
			Self::Block(pane) => park_block(app, pane)?,
			Self::Unpark { pane, space, quiet } => unpark(app, pane, space, quiet)?,
		}
		Ok(())
	}

	/// Whether its reply goes out once it ran, not once the cards are still:
	/// `tern park` and `tern unpark` send these to a window that may be out
	/// of sight, which captures no face to wait for.
	pub const fn at_once(self) -> bool {
		matches!(self, Self::Block(_) | Self::Unpark { .. })
	}
}

/// `park block`: parks block `pane` ([`park`]), or says why it cannot.
fn park_block(app: &mut Tern, pane: u64) -> Result<(), String> {
	if park(app, pane) {
		return Ok(());
	}
	let s = &app.session;
	let id = stencil_i18n::Arg::display(&pane);
	Err(if s.parked(pane) {
		tr!("blocks.park.block_n_is_already_parked", pane = id)
	} else if s.indivisible(pane) {
		tr!("blocks.park.block_n_has_its_tab_to_itself", pane = id)
	} else {
		tr!("blocks.park.no_block_n_in_a_tab", pane = id)
	})
}

/// `park unpark`: moves parked block `pane` into a new last tab of session
/// `space`, else of the session whose deck holds it, and unless `quiet`
/// focuses it there, as dealing a card does (the hand goes, a summoned
/// pane goes back to its tab).
fn unpark(app: &mut Tern, pane: u64, space: Option<u64>, quiet: bool) -> Result<(), String> {
	let s = &app.session;
	let id = stencil_i18n::Arg::display(&pane);
	let Some(from) = s.parked_in(pane) else {
		return Err(tr!("blocks.park.block_n_is_not_parked", pane = id));
	};
	let space = space.unwrap_or(from);
	let session = stencil_i18n::Arg::display(&space);
	if s.space_of(space).is_none() {
		return Err(tr!("blocks.park.no_session_n", space = session));
	}
	// Refused here, not by the move, which would toast it in the window.
	if hosts::host_of(pane) != hosts::host_of(space) {
		return Err(tr!("blocks.park.block_n_cannot_move_to_session_n", pane = id, space = session));
	}
	if !app.session.move_pane_to_space(pane, space) {
		return Err(tr!("blocks.park.block_n_is_not_parked", pane = id));
	}
	if !quiet {
		app.session.send_back(pane);
		app.session.focus(pane);
		hand::close(app);
	}
	app.render();
	Ok(())
}

/// The deck for `state`: its cards in order with their stacks, standings
/// and papers, the pile's place and the hand (its selected card counted as
/// `park pick` counts).
pub fn state(app: &Tern) -> serde_json::Value {
	let s = &app.session;
	let park = s.park();
	let cards: Vec<serde_json::Value> = park
		.cards()
		.filter_map(|pane| {
			let p = s.pane(pane)?;
			Some(serde_json::json!({
				"pane": pane,
				"label": p.label(),
				"stack": if park.calls(pane) { "calling" } else { "quiet" },
				"group": Group::of(p).key(),
				"suit": Suit::of(p).class(),
				"face": app.park.face(pane).is_some_and(|f| f.fragment.is_some()),
			}))
		})
		.collect();
	let hand = &app.park.hand;
	let selected = hand.panes().position(|pane| Some(pane) == hand.selected());
	serde_json::json!({
		"cards": cards,
		"pile": pile::state(app),
		"hand": {
			"open": hand.raised(),
			"pos": (hand.pos() * 100.0).round() / 100.0,
			"selected": selected,
		},
	})
}

#[cfg(test)]
mod tests {
	use stencil_ui::{Key, PointerButton, gfx};

	use super::*;

	/// A window of one tab split in two, laid out.
	fn split_app() -> (Tern, u64, u64) {
		use crate::view::commands::Command;

		let settings =
			crate::settings::Settings { shell: String::from("/bin/sh"), ..Default::default() };
		let session = crate::session::Session::new(settings, std::env::temp_dir(), true);
		let mut app = Tern::new(session);
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		Command::SplitRight.run(&mut app);
		app.render();
		app.ui.update(1000.0);
		laid_out(&mut app);
		let [left, right] = leaves(&app)[..] else {
			panic!("two panes");
		};
		(app, left, right)
	}

	fn leaves(app: &Tern) -> Vec<u64> {
		app.session.tab().expect("a tab").root.leaves()
	}

	/// Use the window's post-layout pass: the stage now publishes the size
	/// used to place the pile during fit, before the park's capture pass.
	fn laid_out(app: &mut Tern) {
		app.ui.begin_layout_batch();
		stencil_ui::finish_layout_with(
			app,
			|app| &mut app.ui,
			|app| {
				let now = app.ui.now;
				stencil_window::Doc::fit(app, now);
			},
		);
		app.drain_deferred();
	}

	/// ⌃⇧↓ parks the focused pane; ⌃⇧↑ raises the hand on the first card and
	/// again deals it back beside the focused pane.
	#[test]
	fn parking_then_raising_twice_brings_the_pane_back() {
		use crate::view::commands::Command;

		let (mut app, left, right) = split_app();
		assert_eq!(app.session.focus_id(), Some(right));
		Command::ParkPane.run(&mut app);
		assert_eq!(leaves(&app), [left], "the split closed");
		assert_eq!(app.session.park().cards().collect::<Vec<_>>(), [right]);
		assert!(app.session.pane(right).is_some(), "its program runs on");
		let root = app.stage.pane_root(right).expect("parked pane");
		assert!(app.ui.has_class(root, "pk-parked"));
		assert_eq!(app.ui.query_all(".tn-body.sf-paused").unwrap().len(), 1);

		Command::ParkedPanes.run(&mut app);
		assert!(app.park.hand.raised(), "the hand rises");
		assert_eq!(app.park.hand.selected(), Some(right), "on its card");

		Command::ParkedPanes.run(&mut app);
		assert!(!app.park.hand.raised(), "dealing puts the hand away");
		assert_eq!(leaves(&app), [left, right]);
		assert_eq!(app.session.focus_id(), Some(right));
		assert!(app.session.park().is_empty());
		assert!(!app.ui.has_class(root, "pk-parked"));
		assert!(!app.ui.has_class(root, "pk-capture"), "the in-flight take was retired");
		assert!(app.ui.query_all(".tn-body.sf-paused").unwrap().is_empty());
	}

	/// The raised hand keeps the keys through renders: the focused pane
	/// doesn't take them back until Esc puts the hand away.
	#[test]
	fn the_raised_hand_keeps_the_keys() {
		use stencil_ui::{InputEvent, Modifiers};

		use crate::view::commands::Command;

		let (mut app, left, _) = split_app();
		Command::ParkPane.run(&mut app);
		Command::ParkedPanes.run(&mut app);
		let hand = app.park.root();
		assert_eq!(app.ui.focused(), Some(hand));
		app.render();
		stage::focus_grid(&mut app);
		assert_eq!(app.ui.focused(), Some(hand), "the hand keeps the keys");
		app.ui.handle_input(InputEvent::KeyDown {
			key:      Key::Escape,
			mods:     Modifiers::default(),
			repeat:   false,
			physical: Default::default(),
		});
		app.drain_deferred();
		assert!(!app.park.hand.raised(), "Esc puts the hand away");
		let grid = app
			.stage
			.grid(&app.ui, left)
			.map(stencil_termview::Grid::root);
		let focused = app.ui.focused().expect("focus");
		assert!(
			grid.is_some_and(|g| app.ui.closest(focused, ".tv").is_some_and(|tv| tv == g)),
			"closing gives the keys back to the pane"
		);
	}

	/// With cards kept to their own tabs the pile changes with the tab, and
	/// the hand still deals the whole session's.
	#[test]
	fn the_pile_follows_the_tab_and_the_hand_shows_every_card() {
		use crate::{settings::PileScope, view::commands::Command};

		let (mut app, left, right) = split_app();
		Command::ParkPane.run(&mut app);
		app.session.new_tab();
		app.render();
		let cards = |app: &Tern| app.ui.query_all(".pk-card").expect("parses").len();
		assert_eq!(cards(&app), 1, "every tab shows it by default");

		app.session.settings.park_pile_scope = PileScope::OwnTab;
		app.render();
		assert_eq!(cards(&app), 0);
		assert_eq!(pile::state(&app)["more"], 0);
		Command::ParkedPanes.run(&mut app);
		assert_eq!(app.park.hand.selected(), Some(right), "the hand has it");
		hand::close(&mut app);

		app.session.focus(left);
		app.render();
		assert_eq!(cards(&app), 1, "back on its tab");
	}

	/// A pane dragged onto the pile is parked; the pile takes it even with
	/// nothing parked yet.
	#[test]
	fn a_pane_dropped_on_the_pile_is_parked() {
		use stencil_ui::{DragData, DragOps, DropOp, InputEvent, Modifiers, input::DragKinds};

		use crate::view::panedrag::{self, Dragged, PAYLOAD};

		let (mut app, left, right) = split_app();
		panedrag::begin(&mut app, Dragged::Pane(left));
		let pile = app.ui.query_all(".pk-pile").expect("parses")[0];
		let r = app.ui.rect(pile).raw();
		assert!(r.w > 0.0, "the pile shows while a pane is dragged");
		let (x, y) = (r.center().x, r.bottom() - 20.0);
		let mods = Modifiers::default();
		let kinds = DragKinds { text: true, ..DragKinds::default() };
		let input = |app: &mut Tern, ev| {
			app.ui.handle_input(ev);
			app.drain_deferred();
		};
		input(&mut app, InputEvent::DragEnter { x, y, kinds, allowed: DragOps::MOVE, mods });
		assert_eq!(app.ui.input().drop_operation(), Some(DropOp::Move), "the pile takes it");
		let data = DragData { text: Some(format!("{PAYLOAD}{left}")), ..DragData::default() };
		input(&mut app, InputEvent::Drop { x, y, data, op: DropOp::Move });
		app.render();
		assert_eq!(leaves(&app), [right]);
		assert_eq!(app.session.park().cards().collect::<Vec<_>>(), [left]);
	}

	#[test]
	fn parked_cards_stop_at_the_widget_bar_even_when_the_pile_is_zoomed() {
		use stencil_ui::{InputEvent, Modifiers, Pointer, color::Rgba, css::Property};

		use crate::{settings::Layout, widgets::Placed};

		let (mut app, _, right) = split_app();
		app.session.settings.layout = Layout::Tiles;
		app.session.settings.widgets = vec![Placed::new("clock")];
		pile::size(&mut app, 1.5);
		park(&mut app, right);
		laid_out(&mut app);
		app.ui.update(2000.0);

		let card = app.ui.query_all(".pk-card").unwrap()[0];
		let bar = crate::view::widgets::bar(&app);
		let top = app.ui.rect(bar).raw().y;
		let rect = app.ui.rect(card).raw();
		let [start, end] = app.ui.visible_part(card).unwrap();
		assert!(end > start, "the card is still visible");
		assert!((rect.y + end - top).abs() < 1.0, "the card ends at the bar");
		let (x, y) = (rect.center().x, top - 8.0);
		assert_eq!(app.ui.hit_test(x, y), Some(card));
		app.ui.handle_input(InputEvent::PointerMove {
			x,
			y,
			pointer: Pointer::MOUSE,
			mods: Modifiers::default(),
		});
		app.drain_deferred();
		app.ui.update(2016.0);
		app.ui.update(3000.0);
		tick(&mut app);
		let rise = slot(&app.ui, card, "pk-rise");
		let lifted = app.ui.rect(rise).raw();
		assert!(lifted.y < rect.y && lifted.bottom() > top);

		// Isolate the lifted artwork's contribution on either side of the clip.
		let gpu = gfx::Gpu::new().expect("GPU");
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut edge = |ui: &mut Document| {
			let clear = Rgba::TRANSPARENT;
			let (scene, fonts) = ui.frame(&gpu, &mut renderer);
			let image = renderer.render_to_image(&gpu, scene, fonts, 1280, 800, 1.0, clear);
			let (x, y) = (x as u32, top.round() as u32);
			[image.pixel(x, y - 1), image.pixel(x, y)]
		};
		let [above, inside] = edge(&mut app.ui);
		app.ui.style(rise).set(Property::Opacity, 0.0);
		app.ui.update(3000.0);
		let [bare_above, bare_inside] = edge(&mut app.ui);
		assert_ne!(above, bare_above, "the lifted card reaches the bar");
		assert_eq!(inside, bare_inside, "the lifted card stops at the bar");
	}

	/// A card pressed and dragged out of the pile lands where the pane drag
	/// shows (here: left of the pane it is dropped on), and the press deals
	/// nothing by itself; the pile refuses its own card.
	#[test]
	fn a_card_dragged_out_of_the_pile_lands_where_it_is_dropped() {
		use stencil_ui::{
			DragData, DragOps, DropOp, InputEvent, Modifiers, Pointer, input::DragKinds,
		};

		use crate::view::panedrag::{Dragged, PAYLOAD};

		let (mut app, left, right) = split_app();
		park(&mut app, right);
		app.ui.update(2000.0);
		let card = app.ui.query_all(".pk-card").expect("parses")[0];
		let r = app.ui.rect(card).raw();
		let (x, y) = (r.center().x, r.y + 12.0);
		let (pointer, mods) = (Pointer::MOUSE, Modifiers::default());
		let input = |app: &mut Tern, ev| {
			app.ui.handle_input(ev);
			app.drain_deferred();
		};
		let button = PointerButton::Primary;
		input(&mut app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		input(&mut app, InputEvent::PointerMove { x, y: y - 40.0, pointer, mods });
		assert_eq!(
			app.pane_drag.dragging(),
			Some(Dragged::Pane(right)),
			"the card left as a pane drag"
		);
		assert!(app.ui.has_class(card, "lifted"));
		assert_eq!(leaves(&app), [left], "the press dealt nothing");

		let kinds = DragKinds { text: true, ..DragKinds::default() };
		let allowed = DragOps::MOVE;
		input(&mut app, InputEvent::DragEnter { x, y: y - 40.0, kinds, allowed, mods });
		assert_eq!(app.ui.input().drop_operation(), None, "the pile refuses its own card");

		let pane = app
			.ui
			.rect(app.stage.pane_root(left).expect("the pane's view"))
			.raw();
		let (x, y) = (pane.x + pane.w * 0.1, pane.center().y);
		input(&mut app, InputEvent::DragOver { x, y, allowed, mods });
		assert_eq!(app.ui.input().drop_operation(), Some(DropOp::Move), "the pane takes it");
		let data = DragData { text: Some(format!("{PAYLOAD}{right}")), ..DragData::default() };
		input(&mut app, InputEvent::Drop { x, y, data, op: DropOp::Move });
		app.render();
		assert_eq!(leaves(&app), [right, left]);
		assert!(app.session.park().is_empty());
		assert_eq!(app.session.focus_id(), Some(right));
		assert!(app.pane_drag.dragging().is_none());
	}

	/// The pointer resting near a pile card's outer edge keeps that card
	/// lifted while it rises, straightens and turns over: lifting it never
	/// takes the card out from under the pointer, which would drop it, lift
	/// it again and leave it flipping back and forth.
	#[test]
	fn a_pointed_pile_card_stays_lifted() {
		use stencil_ui::{InputEvent, Modifiers, Pointer};

		use crate::view::commands::Command;

		let (mut app, ..) = split_app();
		for _ in 0..2 {
			Command::SplitRight.run(&mut app);
			app.render();
		}
		for _ in 0..3 {
			Command::ParkPane.run(&mut app);
		}
		laid_out(&mut app);
		// The fan opens as cards join it.
		app.ui.update(2000.0);
		app.ui.update(3000.0);
		let first = app.session.park().first().expect("parked");
		let (bottom, angle, _) = pile::spot(&app.ui, &app.park.pile, first).expect("in the pile");
		assert!(angle < 0.0, "the first card leans left");
		// Into the card's top, past where it stands once lifted.
		let (sin, cos) = angle.to_radians().sin_cos();
		let (up, out) = (75.0, -25.0);
		let (x, y) = (bottom.x + up * sin + out * cos, bottom.y - up * cos + out * sin);
		let pointer = Pointer::MOUSE;
		let mods = Modifiers::default();
		app.ui
			.handle_input(InputEvent::PointerMove { x, y, pointer, mods });
		app.drain_deferred();
		let card = app.ui.query_all(".pk-card").expect("parses")[0];
		// A second and a half of frames: the lift, the turn and their ease.
		for frame in 1..=90_u32 {
			let now = 3000.0 + 16.0 * f64::from(frame);
			app.ui.update(now);
			tick(&mut app);
			app.ui.update_hover();
			app.drain_deferred();
			let hovered = app.ui.query_all(".pk-card:hover").expect("parses");
			assert_eq!(hovered, [card], "the pointed card at {now} ms");
		}
		let face = app.ui.query_all(".pk-card .pk-c").expect("parses")[0];
		assert!(app.ui.has_class(face, "over"), "turned over to its title");
	}

	/// A card pressed and moved sideways slides the pile along the edge,
	/// which keeps that place; the card stays parked and its release deals
	/// nothing.
	#[test]
	fn a_card_moved_sideways_slides_the_pile() {
		use stencil_ui::{InputEvent, Modifiers, Pointer};

		let (mut app, left, right) = split_app();
		park(&mut app, right);
		laid_out(&mut app);
		app.ui.update(2000.0);
		let pile = app.ui.query_all(".pk-pile").expect("parses")[0];
		let before = app.ui.rect(pile).raw();
		let card = app.ui.query_all(".pk-card").expect("parses")[0];
		let r = app.ui.rect(card).raw();
		let (x, y) = (r.center().x, r.y + 12.0);
		let (pointer, mods, button) = (Pointer::MOUSE, Modifiers::default(), PointerButton::Primary);
		let input = |app: &mut Tern, ev| {
			app.ui.handle_input(ev);
			app.drain_deferred();
		};
		input(&mut app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		input(&mut app, InputEvent::PointerMove { x: x - 30.0, y: y - 4.0, pointer, mods });
		input(&mut app, InputEvent::PointerMove { x: x - 200.0, y: y - 6.0, pointer, mods });
		assert_eq!(app.session.window_chrome().park_pile, 0.5, "only a preview");
		assert_eq!(app.session.settings.window_chrome().park_pile, 0.5);
		input(&mut app, InputEvent::PointerUp { x: x - 200.0, y: y - 6.0, button, pointer, mods });
		app.render();
		assert!(app.pane_drag.dragging().is_none(), "no pane drag");
		assert_eq!(leaves(&app), [left], "nothing dealt");
		assert_eq!(app.session.park().cards().collect::<Vec<_>>(), [right]);
		let after = app.ui.rect(pile).raw();
		assert!((before.x - 200.0 - after.x).abs() < 0.5, "it followed the pointer");
		let stage = app.ui.rect(app.stage.root()).raw();
		let share = (after.center().x - stage.x) / stage.w;
		let kept = app.session.window_chrome().park_pile;
		assert!((kept - share).abs() < 1e-3, "and keeps that place");
		assert_eq!(app.session.settings.window_chrome().park_pile, kept);
	}

	/// A card dragged up with the secondary button grows the pile about its
	/// center, one dragged down shrinks it no smaller than its least, and the
	/// pile keeps that size; the press deals nothing.
	#[test]
	fn a_card_dragged_with_the_secondary_button_sizes_the_pile() {
		use stencil_ui::{InputEvent, Modifiers, Pointer};

		use crate::settings::PARK_PILE_SIZE_RANGE;

		let (mut app, left, right) = split_app();
		park(&mut app, right);
		laid_out(&mut app);
		app.ui.update(2000.0);
		let pile = app.ui.query_all(".pk-pile").expect("parses")[0];
		let before = app.ui.rect(pile).raw();
		let card = app.ui.query_all(".pk-card").expect("parses")[0];
		let r = app.ui.rect(card).raw();
		let (x, y) = (r.center().x, r.y + 12.0);
		let (pointer, mods) = (Pointer::MOUSE, Modifiers::default());
		let button = PointerButton::Secondary;
		let input = |app: &mut Tern, ev| {
			app.ui.handle_input(ev);
			app.drain_deferred();
		};
		input(&mut app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		input(&mut app, InputEvent::PointerMove { x, y: y - 120.0, pointer, mods });
		app.render();
		let grown = app.ui.rect(pile).raw();
		assert_eq!(app.session.window_chrome().park_pile_size, 1.0, "only a preview");
		assert_eq!(app.session.settings.window_chrome().park_pile_size, 1.0);
		assert!((grown.w - 2.0 * before.w).abs() < 0.5, "120 px up doubles it");
		let middle = |r: gfx::Rect| r.center().x;
		assert!((middle(grown) - middle(before)).abs() < 0.5, "about its center");
		assert!((grown.y + grown.h - before.y - before.h).abs() < 0.5, "on the edge");

		input(&mut app, InputEvent::PointerMove { x, y: y + 360.0, pointer, mods });
		input(&mut app, InputEvent::PointerUp { x, y: y + 360.0, button, pointer, mods });
		app.render();
		assert_eq!(app.session.window_chrome().park_pile_size, PARK_PILE_SIZE_RANGE.0);
		assert_eq!(app.session.settings.window_chrome().park_pile_size, PARK_PILE_SIZE_RANGE.0);
		let shrunk = app.ui.rect(pile).raw();
		assert!((shrunk.w - before.w * PARK_PILE_SIZE_RANGE.0).abs() < 0.5);
		assert!(app.pane_drag.dragging().is_none(), "no pane drag");
		assert_eq!(leaves(&app), [left], "nothing dealt");
		assert_eq!(app.session.park().cards().collect::<Vec<_>>(), [right]);
	}

	#[test]
	fn moving_and_sizing_the_pile_only_changes_this_window_and_future_defaults() {
		let (mut a, ..) = split_app();
		let (mut b, ..) = split_app();
		let placement = |app: &Tern| {
			let chrome = app.session.window_chrome();
			(chrome.park_pile, chrome.park_pile_size)
		};
		let before = placement(&b);

		pile::put(&mut a, 0.25);
		pile::size(&mut a, 1.5);
		let (at, size) = placement(&a);
		assert!((at - 0.25).abs() < 1e-3);
		assert_eq!(size, 1.5);

		// Ephemeral windows don't publish their settings to the save bus.
		crate::settings::publish(&a.session.settings);
		assert!(b.session.follow_saved().is_some());
		assert_eq!(placement(&b), before);

		let new = Tern::new(crate::session::Session::new(
			b.session.settings.clone(),
			std::env::temp_dir(),
			true,
		));
		assert_eq!(placement(&new), placement(&a));
	}

	/// A window whose deck holds `n` parked panes, laid out, and those panes
	/// in the order they were parked.
	fn parked(n: usize) -> (Tern, Vec<u64>) {
		use crate::view::commands::Command;

		let (mut app, ..) = split_app();
		for _ in 1..n {
			Command::SplitRight.run(&mut app);
			app.render();
		}
		for _ in 0..n {
			Command::ParkPane.run(&mut app);
		}
		laid_out(&mut app);
		app.ui.update(2000.0);
		let deck = app.session.park().cards().collect();
		(app, deck)
	}

	/// The hand's cards (`.pk-hc`), in the order it mounted them.
	fn hand_cards(app: &Tern) -> Vec<NodeId> {
		app.ui.query_all(".pk-hc").expect("parses")
	}

	/// Presses `key` with the hand focused.
	fn press(app: &mut Tern, key: Key) {
		use stencil_ui::{InputEvent, Modifiers};

		app.ui.handle_input(InputEvent::KeyDown {
			key,
			mods: Modifiers::default(),
			repeat: false,
			physical: Default::default(),
		});
		app.drain_deferred();
	}

	/// Each card stands in its column and the hand opens on the first card at
	/// the left.
	#[test]
	fn the_hand_deals_each_card_into_its_standings_column() {
		let (mut app, deck) = parked(3);
		let [a, b, c] = deck[..] else {
			panic!("three cards");
		};
		app.session
			.record(b, Alert::Waiting, String::from("Allow the edit?"));
		app.session.pane_mut(c).expect("parked").commands.running = Some(crate::session::Running {
			line:    String::from("cargo build"),
			started: stencil_time::clock::instant(),
		});
		app.render();
		hand::show(&mut app, true);
		app.ui.update(3000.0);
		assert_eq!(app.park.hand.panes().collect::<Vec<_>>(), [b, c, a]);
		assert_eq!(app.park.hand.selected(), Some(b), "on the first card at the left");
		let cards = hand_cards(&app);
		let groups: Vec<String> = cards
			.iter()
			.map(|&card| {
				let group = app.ui.attr(card, "data-group").and_then(|v| v.text());
				group.unwrap_or_default().into_owned()
			})
			.collect();
		assert_eq!(groups, ["waiting", "working", "idle"]);
		let mut heads = app.ui.query_all(".pk-col").expect("parses");
		heads.sort_by(|&a, &b| app.ui.rect(a).raw().x.total_cmp(&app.ui.rect(b).raw().x));
		let headings: Vec<_> = heads
			.iter()
			.map(|&head| {
				app.ui
					.attr(head, "data-group")
					.and_then(|v| v.text())
					.unwrap()
					.into_owned()
			})
			.collect();
		assert_eq!(headings, ["waiting", "done", "failed", "working", "idle"]);
		let lefts: Vec<f32> = cards
			.iter()
			.map(|&card| app.ui.rect(card).raw().x)
			.collect();
		assert!(lefts.is_sorted_by(|a, b| a < b), "a column each, in that order: {lefts:?}");
		assert!(cards.iter().all(|&card| app.ui.has_class(card, "landed")), "dealt at rest");
	}

	/// The selection after each of `keys`, pressed in turn.
	fn walk(app: &mut Tern, keys: &[Key]) -> Vec<u64> {
		let mut at = Vec::with_capacity(keys.len());
		for &key in keys {
			press(app, key);
			at.push(app.park.hand.selected().expect("a card is selected"));
		}
		at
	}

	/// No arrow stalls while there is another card: ↓↑ go through the cards,
	/// down each column in turn and around the table's ends; →← go to the
	/// card at the same height in the next column that holds cards, around
	/// the ends too. ⏎ deals the selected card.
	#[test]
	fn every_arrow_moves_the_selection() {
		let (mut app, deck) = parked(3);
		let [a, b, c] = deck[..] else {
			panic!("three cards");
		};
		app.session
			.record(b, Alert::Waiting, String::from("Allow the edit?"));
		app.render();
		hand::show(&mut app, true);
		// Needs you: b. Idle: a over c, as they were parked.
		assert_eq!(app.park.hand.panes().collect::<Vec<_>>(), [b, a, c]);
		assert_eq!(app.park.hand.selected(), Some(b), "on the first card");
		assert_eq!(walk(&mut app, &[Key::Down; 4]), [a, c, b, a], "on, and around the end");
		assert_eq!(walk(&mut app, &[Key::Up; 2]), [b, c], "back, and around the start");
		// →← keep to the height they set off from: from c, the second of its
		// column, around the end onto b, which stands alone, and back on c.
		assert_eq!(walk(&mut app, &[Key::Right, Key::Left]), [b, c]);
		// From b, a stands at its height in the next column.
		assert_eq!(walk(&mut app, &[Key::Home, Key::Right, Key::Left]), [b, a, b]);
		press(&mut app, Key::End);
		press(&mut app, Key::Enter);
		assert!(!app.park.hand.raised(), "dealing puts the hand away");
		assert!(leaves(&app).contains(&c), "the selected card is dealt");
		assert_eq!(app.session.park().len(), 2);
	}

	/// With every card in one column, → and ← have no column to go to: they
	/// move along it.
	#[test]
	fn the_side_arrows_move_along_a_lone_column() {
		let (mut app, deck) = parked(2);
		let [a, b] = deck[..] else {
			panic!("two cards");
		};
		hand::show(&mut app, true);
		assert_eq!(app.park.hand.selected(), Some(a));
		assert_eq!(walk(&mut app, &[Key::Right, Key::Right, Key::Left]), [b, a, b]);
	}

	/// ⌃⇧↑ deals the cards out of the pile one after another; Esc flies
	/// them back together.
	#[test]
	fn the_cards_fly_out_of_the_pile_one_after_another() {
		use crate::view::commands::Command;

		let (mut app, _) = parked(3);
		let start = app.ui.now;
		Command::ParkedPanes.run(&mut app);
		let cards = hand_cards(&app);
		let hand = app.park.root();
		let landed = |app: &Tern| {
			cards
				.iter()
				.map(|&c| app.ui.has_class(c, "landed"))
				.collect::<Vec<_>>()
		};
		assert_eq!(landed(&app), [false; 3]);
		// A flight takes 320 ms; each card sets off 40 ms after the one before.
		app.ui.update(start + 330.0);
		assert!(tick(&mut app));
		assert_eq!(landed(&app), [true, false, false]);
		assert!(!app.ui.has_class(hand, "at-rest"));
		app.ui.update(start + 410.0);
		assert!(!tick(&mut app), "dealt: no more frames");
		assert_eq!(landed(&app), [true; 3]);
		assert!(app.ui.has_class(hand, "at-rest"), "all cards have landed");
		press(&mut app, Key::Escape);
		assert!(app.park.is_open(), "on its way down");
		// Back in the pile in 180 ms.
		app.ui.update(start + 500.0);
		assert!(tick(&mut app));
		app.ui.update(start + 630.0);
		assert!(!tick(&mut app));
		assert!(!app.park.is_open());
		assert!(hand_cards(&app).is_empty(), "the cards are back in the pile");
	}
}
