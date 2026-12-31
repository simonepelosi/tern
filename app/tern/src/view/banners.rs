//! Notification banners: what calls for you out of sight, announced in the
//! window's top right corner on its way into the Notification Center
//! ([`super::inbox`]).
//!
//! On the desktop a banner announces work that completed
//! ([`crate::inbox::completes`]: an agent done with its turn, a long command
//! that succeeded) and a command that failed ([`command_failed`]), whose
//! card stays until it leaves by a hand or its pane is seen: what waits on
//! you or an agent's failed turn stays on the stage as a needs-you card
//! until it is resolved instead of passing by. On the phone
//! every inbox entry that calls for you ([`Alert::is_calling`]: never a
//! bell) gets one. A banner slides in from the right as a glass card under
//! the layout's bar (under Carly while she shows), newest on top: the pane's
//! app icon wearing the alert's badge, the pane's label (and its session when
//! it is another one) and what happened. A newer entry for a pane whose card
//! is up shows on that card, which nudges. A card is never wider than the
//! stack: long labels ellipsize. A card over a web page cuts through it,
//! and so does its × while it shows (native-view holes,
//! `Document::set_native_hole`): the native page draws above the document.
//!
//! A card leaves one of four ways:
//! - **Seen**: its entries went (a click on it goes to the pane and reads them
//!   at once; or the pane was seen or closed, or the inbox dismissed them): it
//!   fades where it is.
//! - **Swiped**: two or three fingers swiping right over it, or a press
//!   dragging it right, take it along; let go past half the swipe and it slides
//!   off and its entries are dismissed, short of that it springs back. Its ×
//!   does the same at once.
//! - **Landed**: after [`STAY_MS`] ([`WAITING_MS`] for a program waiting on
//!   you; never for a failed command on the desktop) it slides off to the right
//!   like a swiped one, and the bell's count takes its entries in once it is
//!   gone ([`inbox::land`]). The clock waits while the pointer rests on the
//!   card or a finger holds it and while the window is in the background; more
//!   than [`MAX`] cards send the oldest early.
//! - **Stowed**: opening the Notification Center puts every card away, its
//!   history shows them.
//!
//! Its slot in the stack opens as a card arrives and closes once it left, so
//! the cards below glide. A pane's toasts give way to its card ([`shows`]).
//! Entries already in the inbox when the window opens are never announced.
//!
//! **On the phone** (`html.tn-phone`) one card shows face up, borrowing the
//! top bar, the older ones as edges under it that open the Attention sheet
//! ([`super::attention`]). A finger swiping it up past a third of its height,
//! or flicking it up, stows it to the bell (a light impact), sliding up and
//! away as a timed-out one does; short of that it springs back. A long press
//! offers Open, Dismiss and Mute this tab; the finger sliding on from there
//! closes the menu and takes the card. One waiting on you arrives with a
//! warning haptic, a failure with an error one.
//!
//! The pane's app icon wearing the alert's badge ([`icon`]) is shared with
//! the Notification Center's cards.

use stencil_i18n::tr;
use stencil_kit::{
	MenuItem,
	banners::{self, Banner, BannerAction, BannerTimes, Stack},
	motion::{Keyframe, OUT, fling::VelocityTracker, timing},
};
use stencil_math::Vec2;
use stencil_ui::{
	Document, EventKind, NodeId, PointerButton, Sheet, Tag,
	anim::Fill,
	css::{Property as P, TimingFunction, Transform},
	sheet, ui,
};
use tern_icons::Icon;

use super::{
	Tern,
	deck::{self, Card, Deck},
	inbox, phone,
	reactive::{self, Change, Phase, Reaction},
	touch::{self, Haptic},
};
use crate::{
	inbox::{Entry, command_failed, completes, line},
	session::{Alert, Session},
};

pub(in crate::view) const SHEET: Sheet = sheet!("../../styles/banners.css");

pub(in crate::view) fn install(app: &mut Tern) {
	reactive::install::<Banners>(&mut app.ui, app.banners.root, ());
}

impl Reaction for Banners {
	type Props = ();

	const PHASE: Phase = Phase::Overlays;
	const SHEET: Option<(&'static str, &'static Sheet)> = Some((banners::BANNERS_HOST, &SHEET));
	const SKINS: &'static [Sheet] = &[super::needs::SHEET, super::attention::ATTENTION];

	fn react(app: &mut Tern, _: NodeId, _: &(), _: Change) {
		present(app);
	}
}

/// Most cards up at once; another sends the oldest into the bell early.
const MAX: usize = 3;
/// How long a card stays before it flies into the bell (ms).
const STAY_MS: f64 = 8_000.0;
/// How long a card about a program waiting on you stays (ms; the phone's:
/// the desktop shows none).
const WAITING_MS: f64 = 15_000.0;
/// How far past its height a phone card slides up as it goes (px).
const GO_PAST: f32 = 48.0;
/// A flick up at least this fast stows a phone card however short it went
/// (px/s).
const FLICK: f64 = 500.0;
/// The cards' transitions (ms; `.out`, `.go`, `.back`, `.gone` in
/// banners.css).
const TIMES: BannerTimes = BannerTimes { fade: 200.0, go: 240.0, back: 320.0, close: 300.0 };
/// A card nudging as it takes a newer entry (ms).
const NUDGE_MS: f64 = 340.0;
/// Space between Carly and the stack under her (px).
const GAP: f32 = 10.0;

/// The mounted stack and its cards.
#[derive(Debug, Default)]
pub struct Banners {
	/// `#banners`, holding [`Stack<Note>`] in document state.
	root: NodeId,
	/// Inbox entries numbered below it were offered already.
	next: u64,
}

/// Whether the window is in front (read by [`banners::BannerPolicy::stay`]).
#[derive(Clone, Copy)]
struct BannerFocused(bool);

/// What a card announces and shows.
#[derive(Debug)]
pub struct Note {
	/// The pane it is about.
	pane:   u64,
	/// The inbox entries it announced, oldest first.
	seqs:   Vec<u64>,
	/// The newest one's alert (it sets the stay).
	alert:  Alert,
	/// On its way to the bell: the badge counts its entries once it is gone.
	flying: bool,
	/// A finger on it (the phone).
	finger: Option<Finger>,
	/// That finger swiped it up or down: its lift is no tap.
	swiped: bool,
}

/// A finger on a phone card.
#[derive(Debug)]
struct Finger {
	/// Where it went down.
	at:       Vec2,
	/// Once the gesture arena gave the card the finger: whether it went up
	/// or down, the card following it, rather than sideways, the kit's drag.
	vertical: Option<bool>,
	/// Its long press opened the card's menu; sliding on closes it.
	menu:     bool,
	/// Its moves, for a flick.
	velocity: VelocityTracker,
}

/// Commands originating on the stack, including its phone gestures.
#[derive(Clone, Copy)]
enum Action {
	Land,
	Press(NodeId, PointerButton, f64, f32, f32),
	Move(NodeId, f64, f32, f32, bool),
	Release(NodeId, PointerButton, f64, f32, f32),
	Cancel(NodeId),
	Open(u64),
	Mute(u64),
}

/// Mounts the empty stack into `<body>`.
pub fn mount(app: &mut Tern) {
	let front = app.session.window_focused;
	let ui = &mut app.ui;
	let body = ui.body();
	let root = ui!(retain ui, body =>
		<div id="banners" class="tn-bn-stack" role="region" aria-label={tr!("phone.banners.notifications")} aria-live="polite"/>
	);
	let stay = std::rc::Rc::new(move |doc: &Document, slot: NodeId| {
		let focused = doc.state::<BannerFocused>(root).is_some_and(|f| f.0);
		if !focused {
			return None;
		}
		let phone = doc.has_class(doc.root(), "tn-phone");
		banners::stack::<Note>(doc, root)
			.and_then(|s| s.get(slot))
			.and_then(|b| stay(phone, b.data.alert))
	});
	banners::init::<Note>(ui, root, TIMES, Some(stay));
	ui.set_state(root, BannerFocused(front));
	ui.on_action::<BannerAction>(root, move |doc, act| {
		match *act {
			BannerAction::Expire(slot) => crate::view::defer(doc, move |app| fly(app, slot)),
			BannerAction::Activate(slot) => crate::view::defer(doc, move |app| activate(app, slot)),
			BannerAction::Dismissed(slot) => {
				crate::view::defer(doc, move |app| dismissed(app, slot));
			},
		}
		true
	});
	ui.on_action(root, |doc, action: &Action| {
		let action = *action;
		crate::view::defer(doc, move |app| match action {
			Action::Land => inbox::land(app),
			Action::Press(slot, button, time, x, y) => phone_press(app, slot, button, time, x, y),
			Action::Move(slot, time, x, y, won) => phone_move(app, slot, time, x, y, won),
			Action::Release(slot, button, time, x, y) => phone_release(app, slot, button, time, x, y),
			Action::Cancel(slot) => phone_cancel(app, slot),
			Action::Open(pane) => {
				app.session.focus(pane);
				app.render();
			},
			Action::Mute(pane) => super::attention::mute(app, pane),
		});
		true
	});
	app.banners.root = root;
	app.banners.next = app.session.inbox.next();
}

/// Syncs [`BannerFocused`] on the stack root when window focus changes.
fn sync_focus(app: &mut Tern) {
	if let Some(front) = app.ui.state_mut::<BannerFocused>(app.banners.root) {
		front.0 = app.session.window_focused;
	}
}

/// Brings the cards up to date with the inbox.
///
/// Announces its new entries a banner is for ([`announces`]; none while the
/// Notification Center lists them), fades the cards whose entries went,
/// sends the oldest past [`MAX`] into the bell. Runs before
/// the inbox reaction, which leaves what the cards hold out of its count
/// ([`held`]).
fn present(app: &mut Tern) {
	sync_focus(app);
	let next = app.session.inbox.next();
	let empty =
		banners::stack::<Note>(&app.ui, app.banners.root).is_none_or(|s| s.cards().is_empty());
	if empty && app.banners.next == next {
		return;
	}
	let _span = tracing::trace_span!("banners_sync").entered();
	let from = std::mem::replace(&mut app.banners.next, next);
	// Before the cards whose entries went fade: a repeat replaces its
	// pane's entry, and the card showing it takes the new one.
	if from < next && !inbox::is_open(app) && !super::attention::is_open(app) {
		let phone = phone::on(app);
		// Newest first in the log; push oldest first, without copying
		// entries or their details. Announcing never mutates the log.
		let news = app
			.session
			.inbox
			.entries()
			.partition_point(|e| e.seq >= from);
		for i in (0..news).rev() {
			let e = &app.session.inbox.entries()[i];
			if announces(phone, e.alert) && !super::summon::holds(app, e.pane) {
				announce(app, e.pane, e.seq, e.alert);
			}
		}
	}
	let root = app.banners.root;
	let mut visible = 0;
	for slot in up(app) {
		let Some(b) = banners::stack_mut::<Note>(&mut app.ui, root).and_then(|s| s.get_mut(slot))
		else {
			continue;
		};
		b.data.seqs.retain(|&seq| listed(&app.session, seq));
		let latest = b.data.seqs.last().copied();
		let Some(entry) = app
			.session
			.inbox
			.entries()
			.iter()
			.find(|e| Some(e.seq) == latest)
		else {
			banners::fade::<Note>(&mut app.ui, root, slot);
			continue;
		};
		let card = b.card();
		let changed = b.data.alert != entry.alert;
		b.data.alert = entry.alert;
		// A tab may have been renamed, a session switched, or just the
		// newest entry dismissed while an older one remains live.
		if !patch(&mut app.ui, card, &app.session, entry) {
			banners::fade::<Note>(&mut app.ui, root, slot);
			continue;
		}
		visible += 1;
		if visible > MAX {
			fly(app, slot);
		} else if changed {
			banners::arm::<Note>(&mut app.ui, root, slot);
		}
	}
}

/// Whether a banner announces `alert`: on the phone whatever calls for you,
/// on the desktop completed work and failed commands (what needs you stays
/// on the stage).
const fn announces(phone: bool, alert: Alert) -> bool {
	if phone {
		alert.is_calling()
	} else {
		completes(alert) || command_failed(alert)
	}
}

/// The deck and the alert glyph are independent leaves. A clock, title
/// or repeat count changing never remounts the pane's icon.
pub(super) fn icon(ui: &mut Document, host: NodeId, face: Option<Card>, alert: Alert) {
	let (kind, tone) = inbox::look(alert);
	ui!(patch ui, host =>
		<span>
			if let Some(card) = face {
				<span class="tn-bn-deck" memo={card}>
					{|doc, parent| deck::mount(doc, parent, &Deck { cards: vec![card], ..Deck::default() }, None)}
				</span>
			}
			<span class={format!("tn-bn-k {tone}")} memo={alert}>
				<i:{kind}/>
			</span>
		</span>
	);
}

/// The stack (`#banners`), for a card no inbox entry makes (the session
/// daemon's, [`super::daemon`]), which stays at its foot: the cards arrive
/// above it.
pub const fn root(app: &Tern) -> NodeId {
	app.banners.root
}

/// How many inbox entries cards still hold (up, or on their way into the
/// bell): the badge counts them once they land.
pub fn held(app: &Tern) -> usize {
	banners::stack::<Note>(&app.ui, app.banners.root)
		.map_or(&[][..], Stack::cards)
		.iter()
		.filter(|b| b.is_up() || b.data.flying)
		.flat_map(|b| &b.data.seqs)
		.filter(|&&seq| listed(&app.session, seq))
		.count()
}

/// Whether a card about pane `pane` is up: its toasts would only repeat it.
pub fn shows(app: &Tern, pane: u64) -> bool {
	banners::stack::<Note>(&app.ui, app.banners.root)
		.map_or(&[][..], Stack::cards)
		.iter()
		.any(|b| b.data.pane == pane && b.is_up())
}

/// Puts every card away: the Notification Center opens and lists their
/// entries.
pub fn stow(app: &mut Tern) {
	let root = app.banners.root;
	for slot in up(app) {
		banners::fade::<Note>(&mut app.ui, root, slot);
	}
	app.banners.next = app.session.inbox.next();
}

/// Starts the cards' clocks over as the window comes to the front, stops
/// them while it is in the background.
pub fn rearm(app: &mut Tern) {
	sync_focus(app);
	let root = app.banners.root;
	for slot in up(app) {
		banners::arm::<Note>(&mut app.ui, root, slot);
	}
}

/// The cards for `state`, top first: the pane, the entries announced, where
/// the card is (`up`, `flying`, `gone`) and whether a hand holds it (a
/// press or a swipe on it not yet let go).
pub fn state(app: &Tern) -> serde_json::Value {
	banners::stack::<Note>(&app.ui, app.banners.root)
		.map_or(&[][..], Stack::cards)
		.iter()
		.map(|b| {
			let phase = if b.is_up() {
				"up"
			} else if b.data.flying {
				"flying"
			} else {
				"gone"
			};
			serde_json::json!({
				"pane": b.data.pane,
				"entries": b.data.seqs,
				"phase": phase,
				"held": b.is_held(),
			})
		})
		.collect()
}

/// Whether the inbox still lists entry `seq`.
fn listed(s: &Session, seq: u64) -> bool {
	s.inbox.entries().iter().any(|e| e.seq == seq)
}

/// The slots of the cards up, top first.
fn up(app: &Tern) -> Vec<NodeId> {
	banners::stack::<Note>(&app.ui, app.banners.root)
		.map_or(&[][..], Stack::cards)
		.iter()
		.filter(|b| b.is_up())
		.map(Banner::slot)
		.collect()
}

/// The card in slot `slot`.
fn banner(app: &Tern, slot: NodeId) -> Option<&Banner<Note>> {
	banners::stack::<Note>(&app.ui, app.banners.root).and_then(|s| s.get(slot))
}

/// Announces an entry on its pane's card when one is up (which nudges), else
/// on a new card on top; either way the card's clock starts over.
fn announce(app: &mut Tern, pane: u64, seq: u64, alert: Alert) {
	if app.session.pane(pane).is_none() {
		return;
	}
	let root = app.banners.root;
	let shown = banners::stack_mut::<Note>(&mut app.ui, root).and_then(|s| {
		s.cards_mut()
			.iter_mut()
			.find(|b| b.data.pane == pane && b.is_up())
			.map(|b| {
				b.data.seqs.push(seq);
				b.data.alert = alert;
				b.slot()
			})
	});
	let slot = shown.unwrap_or_else(|| create(app, pane, seq, alert));
	if shown.is_some() {
		nudge(app, slot);
	} else {
		// What calls for you is felt on the phone as it arrives.
		match alert {
			Alert::Waiting => touch::haptic(app, Haptic::Warning),
			Alert::Done(status) if status != 0 => touch::haptic(app, Haptic::Error),
			Alert::Exited(_) | Alert::Failed => touch::haptic(app, Haptic::Error),
			_ => {},
		}
	}
	banners::arm::<Note>(&mut app.ui, root, slot);
}

/// A finger down on card `slot` (the phone): it may swipe it up; a long
/// press opens its menu.
fn phone_press(app: &mut Tern, slot: NodeId, button: PointerButton, time: f64, x: f32, y: f32) {
	if !phone::on(app) {
		return;
	}
	let root = app.banners.root;
	let Some(b) = banners::stack_mut::<Note>(&mut app.ui, root).and_then(|s| s.get_mut(slot)) else {
		return;
	};
	if button == PointerButton::Secondary {
		if let Some(f) = &mut b.data.finger {
			f.menu = true;
		}
		card_menu(app, slot, x, y);
		return;
	}
	if b.is_up() {
		let mut velocity = VelocityTracker::default();
		velocity.add(time, f64::from(x), f64::from(y));
		let at = Vec2::new(x, y);
		b.data.finger = Some(Finger { at, vertical: None, menu: false, velocity });
		b.data.swiped = false;
	}
}

/// The finger moving: past the slop up or down more than sideways, the
/// card follows it (resisting downward); past it any way, the menu its long
/// press opened closes.
fn phone_move(app: &mut Tern, slot: NodeId, time: f64, x: f32, y: f32, won: bool) {
	let root = app.banners.root;
	let Some(b) = banners::stack_mut::<Note>(&mut app.ui, root).and_then(|s| s.get_mut(slot)) else {
		return;
	};
	let card = b.card();
	let Some(f) = &mut b.data.finger else {
		return;
	};
	f.velocity.add(time, f64::from(x), f64::from(y));
	let d = Vec2::new(x, y) - f.at;
	let mut close = false;
	if f.vertical.is_none() {
		if !won {
			return;
		}
		// The arena's way: sideways when it went more across than down.
		let sideways = d.x.abs() > d.y.abs();
		f.vertical = Some(!sideways);
		close = std::mem::take(&mut f.menu);
		b.data.swiped = !sideways;
	}
	let follows = b.data.swiped;
	if close {
		super::menus::close(app);
	}
	if !follows {
		return;
	}
	let y = if d.y > 0.0 { d.y * 0.2 } else { d.y };
	app.ui.add_class(card, "held");
	app.ui
		.style(card)
		.set(P::Transform, Transform::translate_y(y));
}

/// The finger lifted: swiped up past a third of the card (not flicked back
/// down) or flicked up, it stows into the bell; short of that it springs
/// back. The long press's own (secondary) release leaves the finger down.
fn phone_release(app: &mut Tern, slot: NodeId, button: PointerButton, time: f64, x: f32, y: f32) {
	if button != PointerButton::Primary {
		return;
	}
	let root = app.banners.root;
	let Some(b) = banners::stack_mut::<Note>(&mut app.ui, root).and_then(|s| s.get_mut(slot)) else {
		return;
	};
	let card = b.card();
	let Some(mut f) = b.data.finger.take().filter(|f| f.vertical == Some(true)) else {
		return;
	};
	f.velocity.add(time, f64::from(x), f64::from(y));
	let vy = f.velocity.velocity(time).y;
	let h = app.ui.rect(card).raw().h.max(1.0);
	if vy < -FLICK || (f.at.y - y > h / 3.0 && vy < FLICK) {
		touch::haptic(app, Haptic::Light);
		fly(app, slot);
	} else {
		banners::spring::<Note>(&mut app.ui, root, slot);
	}
}

/// The system took the finger away: a card it swiped springs back.
fn phone_cancel(app: &mut Tern, slot: NodeId) {
	let root = app.banners.root;
	let swiped = banners::stack_mut::<Note>(&mut app.ui, root)
		.and_then(|s| s.get_mut(slot))
		.and_then(|b| b.data.finger.take())
		.is_some_and(|f| f.vertical == Some(true));
	if swiped {
		banners::spring::<Note>(&mut app.ui, root, slot);
	}
}

/// A long press on card `slot`: Open pane, Mute this tab, Dismiss.
fn card_menu(app: &mut Tern, slot: NodeId, x: f32, y: f32) {
	let Some(pane) = banner(app, slot).map(|b| b.data.pane) else {
		return;
	};
	let stack = app.banners.root;
	touch::haptic(app, Haptic::Medium);
	let items = vec![
		MenuItem::new(tr!("phone.banners.open_pane"))
			.lead(Icon::Open)
			.on_click(move |doc| {
				doc.emit(stack, Action::Open(pane));
			}),
		MenuItem::new(tr!("phone.banners.mute_this_tab"))
			.lead(Icon::BellOff)
			.on_click(move |doc| {
				doc.emit(stack, Action::Mute(pane));
			}),
		MenuItem::new(tr!("phone.banners.dismiss"))
			.lead(Icon::X)
			.on_click(move |doc| banners::dismiss::<Note>(doc, stack, slot)),
	];
	super::menus::open_at(app, x, y, items);
}

/// Mounts one slot per live pane. The kit owns its timers, exit and hand.
fn create(app: &mut Tern, pane: u64, seq: u64, alert: Alert) -> NodeId {
	let stack = app.banners.root;
	let ui = &mut app.ui;
	let slot = ui.create(Tag::Div);
	ui.append(stack, slot);
	let mut card = NodeId::default();
	let mut x = NodeId::default();
	ui!(patch ui, slot =>
		<div class="tn-bn">
			<div class="tn-bn-in">
				<div ref={&mut card} class="tn-bn-card" role="group">
					<span class="tn-bn-ic" aria-hidden="true"/>
					<div class="tn-bn-tx"/>
					<button ref={&mut x} class="tn-bn-x" tabindex="-1" aria-label={tr!("phone.banners.dismiss")} title={tr!("phone.banners.dismiss")}><i:x/></button>
				</div>
			</div>
		</div>
	);
	ui.set_native_hole(card, true);
	ui.set_native_hole(x, true);
	let note = Note { pane, seqs: vec![seq], alert, flying: false, finger: None, swiped: false };
	banners::push::<Note>(ui, stack, slot, card, Some(x), note);
	ui.on(card, EventKind::PointerDown, move |doc, ev| {
		if !doc.has_class(doc.root(), "tn-phone") {
			return;
		}
		let button = ev.button;
		let (time, x, y) = (ev.time, ev.x, ev.y);
		if button == PointerButton::Secondary {
			ev.prevent();
			ev.stop();
		}
		doc.emit(slot, Action::Press(slot, button, time, x, y));
	});
	ui.on(card, EventKind::PointerMove, move |doc, ev| {
		if !doc.has_class(doc.root(), "tn-phone") {
			return;
		}
		let won = doc.gesture_won(ev.current);
		let (time, x, y) = (ev.time, ev.x, ev.y);
		doc.emit(slot, Action::Move(slot, time, x, y, won));
	});
	ui.on(card, EventKind::PointerUp, move |doc, ev| {
		let (button, time, x, y) = (ev.button, ev.time, ev.x, ev.y);
		doc.emit(slot, Action::Release(slot, button, time, x, y));
	});
	ui.on(card, EventKind::PointerCancel, move |doc, _| {
		doc.emit(slot, Action::Cancel(slot));
	});
	slot
}

/// Patch the slot in place, keeping the very same card and close control
/// that the kit wired when the pane first announced an entry.
fn patch(ui: &mut Document, card: NodeId, s: &Session, e: &Entry) -> bool {
	let Some(label) = inbox::label(s, e.pane) else {
		return false;
	};
	let session = s
		.pane_tab(e.pane)
		.map(|t| t.space)
		.filter(|&id| id != s.space)
		.and_then(|id| s.space_of(id))
		.map_or("", |sp| sp.name.as_str());
	let face = s
		.pane(e.pane)
		.map(|p| Card { mark: None, ..Card::of(s, p) });
	let (line, machine) = line(e.alert, &label, &e.detail);
	let label = match face {
		Some(f) => f.beside(label),
		None => label,
	};
	let glyph = inbox::child(ui, card, "tn-bn-ic");
	let text = inbox::child(ui, card, "tn-bn-tx");
	let mut body = NodeId::default();
	ui.patch_attr(
		card,
		"aria-label",
		tr!("phone.banners.notification_item", label = &label, line = &line,),
	);
	let phone = ui.has_class(ui.root(), "tn-phone");
	ui.patch_attr(card, "data-gesture-drag", if phone { "both" } else { "x" });
	ui!(patch ui, text =>
		<div>
			<div class="tn-bn-hd">
				<span class="tn-bn-t">{label}</span>
				<span class="tn-bn-s">{session}</span>
			</div>
			<div ref={&mut body} class="tn-bn-b"/>
		</div>
	);
	icon(ui, glyph, face, e.alert);
	inbox::detail(ui, body, &line, machine);
	true
}

/// Card `slot` took a newer entry: it nudges (not while a hand holds it).
fn nudge(app: &mut Tern, slot: NodeId) {
	let Some(card) = banner(app, slot).filter(|b| !b.is_held()).map(Banner::card) else {
		return;
	};
	let keys = Vec::from([1.0, 1.035, 1.0].map(|s| {
		Keyframe::new()
			.set(P::Transform, Transform::scale(s as f32))
			.ease(OUT)
	}));
	app.ui
		.animate(card, keys, timing(NUDGE_MS, TimingFunction::Linear, Fill::None));
}

/// How long a card showing `alert` stays; `None` until a hand takes it or
/// its pane is seen (a failed command's on the desktop).
const fn stay(phone: bool, alert: Alert) -> Option<f64> {
	match alert {
		Alert::Waiting => Some(WAITING_MS),
		_ if !phone && command_failed(alert) => None,
		_ => Some(STAY_MS),
	}
}

/// Goes to card `slot`'s pane, switching tab and session, and reads the
/// card's entries: it fades at once.
fn activate(app: &mut Tern, slot: NodeId) {
	let root = app.banners.root;
	let Some(b) = banners::stack_mut::<Note>(&mut app.ui, root).and_then(|s| s.get_mut(slot)) else {
		return;
	};
	if std::mem::take(&mut b.data.swiped) {
		return;
	}
	let pane = b.data.pane;
	// On the phone the cards under the face-up one are its edges: they
	// open the Attention sheet.
	if phone::on(app) && up(app).first() != Some(&slot) {
		super::attention::open(app, false);
		return;
	}
	touch::haptic(app, Haptic::Light);
	app.session.focus(pane);
	// Clicked on purpose, unlike a pane passed through: read now rather
	// than after the pane's dwell in sight, which a summoned pane in front
	// or a pane already in sight never starts.
	dismissed(app, slot);
}

/// Dismisses card `slot`'s entries.
fn dismissed(app: &mut Tern, slot: NodeId) {
	let seqs = banner(app, slot).map_or_default(|b| b.data.seqs.clone());
	for seq in seqs {
		app.session.dismiss_entry(seq);
	}
	app.render();
}

/// Sends card `slot` to the bell: it slides off to the right (up on the
/// phone) as a swiped one does, its slot closes, and once it is gone the
/// badge takes its entries in.
fn fly(app: &mut Tern, slot: NodeId) {
	let stack = app.banners.root;
	let Some(card) = banners::slide_off::<Note>(&mut app.ui, stack, slot) else {
		return;
	};
	if phone::on(app) {
		// The phone's card borrows the top bar: it goes up and away.
		let h = app.ui.local_rect(card).raw().h;
		app.ui
			.style(card)
			.set(P::Transform, Transform::translate_y(-(h + GO_PAST)));
	}
	if let Some(b) = banners::stack_mut::<Note>(&mut app.ui, stack).and_then(|s| s.get_mut(slot)) {
		b.data.flying = true;
	}
	app.ui.after_for(stack, TIMES.go + TIMES.close, move |doc| {
		// The kit removes the slot at this same deadline. Release its
		// entries before counting even if this timer runs first.
		if let Some(b) = banners::stack_mut::<Note>(doc, stack).and_then(|s| s.get_mut(slot)) {
			b.data.flying = false;
		}
		doc.emit(stack, Action::Land);
	});
}

/// Places the stack below Carly from this frame's layout, or below the bar when
/// hidden.
///
/// Runs in the post-layout fit so changing `top` settles before paint without
/// forcing a layout in the middle of render.
pub fn place(app: &mut Tern) {
	let below = super::carly::bottom(app);
	let stack = app.banners.root;
	match below {
		Some(y) => {
			// The stack's px are at its zoom.
			let top = (y + GAP) / app.ui.node(stack).style().computed.zoom();
			app.ui.style(stack).set(P::Top, top);
		},
		None => {
			app.ui.style(stack).clear(P::Top);
		},
	}
}
