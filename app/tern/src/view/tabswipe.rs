//! Three fingers swiping left or right cycle the current session's tabs:
//! fingers left show the next tab (⇧⌘]), fingers right the previous one
//! (⇧⌘[), wrapping like the keys.
//!
//! A [`SwipeKind::Fingers`] swipe (three fingers on a trackpad, two on a
//! touch screen) anywhere over the window claims its `Began` when the
//! the session has another tab and no palette, search, picker or tab peek is up
//! ([`SwipeGate`], what [`sync`] last mirrored). While
//! the fingers move, the stage follows them, rubber-banded, the tab coming
//! in rides in beside it as its last still (`super::thumbs`), and a glass
//! chip at the edge the tab comes in from names it (Deck icon and title),
//! all there by [`CHIP_FULL`] of the way and
//! firming up once lifting would switch (the document's
//! [`SwipeTuning::commit`](stencil_ui::SwipeTuning::commit)). `Ended` slides
//! the stage out, switches through the keys' command and lets the tab
//! arrive from the side the fingers pulled it in from; `Canceled` springs
//! back. A swipe begun while the last one still slides out lands that one
//! first, so quick swipes step a tab each. A discrete three-finger swipe (a
//! lone `Ended`) switches directly (in Tiles on the carousel, from rest). In
//! Tiles the stage's carousel takes the switch over: on release the tab slides
//! on out from where the fingers left it as the next comes in beside it
//! ([`super::stage::carry`]), with no slide-out or arrival of its own. Two
//! fingers stay a git block's back / forward, or hide and show the
//! sidebar (`super::sidebar`) when the git block does not claim them.

use std::convert::Infallible;

use stencil_kit::gesture::SwipeFollow;
use stencil_ui::{
	Document, Event, EventKind, InlineStyle, NodeId, RetainedComponent, ScrollPhase, SwipeDirection,
	SwipeKind,
	css::{Property as P, Transform},
	ui,
};
use tern_icons::Icon;

use super::{Tern, commands::Command, deck, palette, peek, picker, thumbs::Thumb};

/// How far the stage follows the fingers at full progress (px, before the
/// rubber band).
const FOLLOW_PX: f32 = 140.0;
/// How far the chip slides in from its edge (px).
const CHIP_PX: f32 = 18.0;
/// The swipe progress by which the chip is all there.
const CHIP_FULL: f32 = 0.3;
/// The stage's classes while a swipe settles or its tab arrives.
const STAGE_CLASSES: [&str; 4] = ["tsw-go", "tsw-back", "tsw-in-next", "tsw-in-prev"];

/// The tab swipe's stylesheet, registered on the chip (`.tsw`) and on the
/// stage (`.tn-stage`) whose settle and arrival classes it carries.
const TABSWIPE: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/tabswipe.css");

/// The destination chip and the swipe under way.
#[derive(Debug, Default)]
pub struct TabSwipe {
	/// The claimed swipe.
	swipe:   SwipeFollow<Swipe>,
	/// A committed swipe whose stage slides out before its tab shows.
	leaving: Option<Swipe>,
}

/// Gate inputs provided on the document root for [`GateView`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SwipeGateInput {
	pub free: bool,
	pub next: bool,
	pub prev: bool,
}

/// Overlays that block both tab and sidebar swipes.
pub(super) fn overlays_clear(app: &Tern) -> bool {
	!palette::is_open(app)
		&& !super::search::is_open(app)
		&& !picker::is_open(app)
		&& !peek::is_open(app)
		&& !peek::zooming(app)
}

/// Snapshot of whether a tab swipe may be claimed right now.
pub(super) fn gate_input(app: &Tern) -> SwipeGateInput {
	SwipeGateInput {
		free: overlays_clear(app),
		next: destination(app, Way::Next).is_some(),
		prev: destination(app, Way::Prev).is_some(),
	}
}

fn chip_root(ui: &Document) -> NodeId {
	ui.get_element_by_id("tn-tsw")
		.expect("tabswipe chip mounted")
}

/// What a claimed swipe may be, as of the last [`sync`]: the finger moves
/// the stage, so a claim is mirrored on `<body>` and read back
/// synchronously while the swipe's phases arrive.
#[derive(Clone, Copy, Default)]
struct SwipeGate {
	/// No palette, search, picker or tab peek is up.
	free:    bool,
	/// Another tab lies after this one.
	next:    bool,
	/// Another tab lies before this one.
	prev:    bool,
	/// A swipe is under way.
	claimed: bool,
}

impl SwipeGate {
	/// Whether a swipe `way` may be claimed now.
	fn allows(self, way: Way) -> bool {
		self.free
			&& match way {
				Way::Next => self.next,
				Way::Prev => self.prev,
			}
	}
}

/// Which way a swipe cycles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
	/// Fingers left: the next tab, coming in from the right.
	Next,
	/// Fingers right: the previous tab, coming in from the left.
	Prev,
}

impl Way {
	/// The way fingers moving `direction` cycle, if horizontal.
	const fn of(direction: SwipeDirection) -> Option<Self> {
		match direction {
			SwipeDirection::Left => Some(Self::Next),
			SwipeDirection::Right => Some(Self::Prev),
			SwipeDirection::Up | SwipeDirection::Down => None,
		}
	}

	/// Tabs along ([`super::vtabs::cycled`]).
	const fn step(self) -> isize {
		match self {
			Self::Next => 1,
			Self::Prev => -1,
		}
	}

	/// The way the stage moves with the fingers.
	const fn sign(self) -> f32 {
		match self {
			Self::Next => -1.0,
			Self::Prev => 1.0,
		}
	}

	/// The keys' command.
	const fn command(self) -> Command {
		match self {
			Self::Next => Command::NextTab,
			Self::Prev => Command::PrevTab,
		}
	}

	/// The stage's arrival class.
	const fn arrival(self) -> &'static str {
		match self {
			Self::Next => "tsw-in-next",
			Self::Prev => "tsw-in-prev",
		}
	}

	/// The `@keyframes` the arrival class runs.
	const fn arrival_keyframes(self) -> &'static str {
		match self {
			Self::Next => "tswInNext",
			Self::Prev => "tswInPrev",
		}
	}
}

/// A claimed or committed swipe.
#[derive(Clone, Copy, Debug)]
struct Swipe {
	/// Where it goes.
	way:   Way,
	/// The tab it began on: once another shows, the swipe switches nothing.
	from:  u64,
	/// The stage moved with the fingers, so a cancel springs it back.
	moved: bool,
	/// How far it moved (px).
	x:     f32,
}

/// The chip's retained gate component: mirrors [`SwipeGateInput`] onto
/// `<body>` as [`SwipeGate`] inside the document pass.
struct GateView;

impl RetainedComponent for GateView {
	type Action = Infallible;
	type Props<'a> = ();
	type State = ();

	fn mount(_doc: &mut Document, root: NodeId, (): ()) -> (NodeId, ()) {
		(root, ())
	}

	fn patch(_doc: &mut Document, _root: NodeId, _state: &mut (), (): ()) {}

	fn render(doc: &mut Document, root: NodeId, _state: &mut ()) {
		let input = doc
			.use_context::<SwipeGateInput>(root)
			.copied()
			.unwrap_or_default();
		let body = doc.body();
		let claimed = doc.state::<SwipeGate>(body).is_some_and(|g| g.claimed);
		doc.set_state(body, SwipeGate {
			free: input.free,
			next: input.next,
			prev: input.prev,
			claimed,
		});
	}
}

/// Mirrors what a tab swipe may claim right now onto `<body>`; the swipe
/// listener reads it synchronously ([`SwipeGate`]).
pub fn sync(app: &mut Tern) {
	let input = gate_input(app);
	let body = app.ui.body();
	let claimed = app.ui.state::<SwipeGate>(body).is_some_and(|g| g.claimed);
	app.ui.set_state(body, SwipeGate {
		free: input.free,
		next: input.next,
		prev: input.prev,
		claimed,
	});
}

/// Mounts the chip into the panel and listens for swipes over the window
/// and for the end of the stage's motion.
pub fn mount(app: &mut Tern) {
	let panel = app.regions.panel;
	let stage = app.stage.root();
	let ui = &mut app.ui;
	let root = ui!(retain ui, panel => <div id="tn-tsw" class="tsw" aria-hidden="true"/>);
	ui.attach_component_sheets(root, "tsw", &[TABSWIPE]);
	ui.attach_component_sheets(stage, super::stage::STAGE_HOST, &[TABSWIPE]);
	let body = ui.body();
	ui.on_event(body, EventKind::Swipe, swipe);
	ui.on_event(stage, EventKind::TransitionEnd, settled);
	ui.on_event(stage, EventKind::TransitionCancel, settled);
	ui.on_event(stage, EventKind::AnimationEnd, arrived);
	ui.on_event(stage, EventKind::AnimationCancel, arrived);
	ui.mount_component::<GateView>(root, ());
	sync(app);
}

/// Lands a sliding switch at once and drops a claimed swipe and the
/// stage's swipe styles: the tab peek is about to move the stage (a stage
/// the peek already moves is left alone).
pub fn settle(app: &mut Tern) {
	let stage = app.stage.root();
	let styled = STAGE_CLASSES.iter().any(|c| app.ui.has_class(stage, c));
	let body = app.ui.body();
	let claimed = app
		.ui
		.state_mut::<SwipeGate>(body)
		.is_some_and(|g| std::mem::take(&mut g.claimed));
	if !styled && !claimed && !app.tabswipe.swipe.is_held() && app.tabswipe.leaving.is_none() {
		return;
	}
	if app.tabswipe.swipe.take().is_some() {
		hide_chip(app);
	}
	if let Some(s) = app.tabswipe.leaving.take() {
		switch(app, s);
	}
	clear_stage(app);
}

/// The window's swipe listener: three fingers moving left or right.
fn swipe(doc: &mut Document, ev: &mut Event) {
	if ev.swipe_kind != SwipeKind::Fingers {
		return;
	}
	let Some(way) = ev.swipe.and_then(Way::of) else {
		return;
	};
	let _span = tracing::trace_span!("tab_swipe").entered();
	let body = doc.body();
	let mut gate = doc.state::<SwipeGate>(body).copied().unwrap_or_default();
	match ev.phase {
		ScrollPhase::Began => {
			if !gate.allows(way) {
				return;
			}
			gate.claimed = true;
			doc.set_state(body, gate);
			ev.prevent();
			crate::view::defer(doc, move |app| {
				if can(app, way) {
					begin(app, way);
				} else {
					let body = app.ui.body();
					if let Some(g) = app.ui.state_mut::<SwipeGate>(body) {
						g.claimed = false;
					}
				}
			});
		},
		ScrollPhase::Changed => {
			if !gate.claimed {
				return;
			}
			let progress = ev.progress;
			ev.prevent();
			crate::view::defer(doc, move |app| follow(app, progress));
		},
		ScrollPhase::Ended => {
			if gate.claimed {
				gate.claimed = false;
				doc.set_state(body, gate);
				ev.prevent();
				crate::view::defer(doc, commit);
			} else if ev.progress >= 1.0 && gate.allows(way) {
				// A discrete swipe: a lone `Ended` with the full progress.
				ev.prevent();
				crate::view::defer(doc, move |app| discrete(app, way));
			}
		},
		ScrollPhase::Canceled => {
			if !gate.claimed {
				return;
			}
			gate.claimed = false;
			doc.set_state(body, gate);
			ev.prevent();
			crate::view::defer(doc, cancel);
		},
		ScrollPhase::None => {},
	}
}

/// Whether a swipe `way` has somewhere to go now: another tab in the
/// session, nothing modal up, the stage not moved by the peek.
fn can(app: &Tern, way: Way) -> bool {
	overlays_clear(app) && destination(app, way).is_some()
}

/// The index of the tab a swipe `way` shows, unless it is the active one.
fn destination(app: &Tern, way: Way) -> Option<usize> {
	super::vtabs::cycled(app, way.step(), false).filter(|&i| i != app.session.nav.active)
}

/// Only the first frame supplies a new destination. The following frames
/// move the same painted still and chip without touching the deck or text.
enum Preview<'a> {
	Start { deck: &'a deck::Deck, title: &'a str, thumb: Option<Thumb>, offset: f32 },
	Move { opacity: f32, slide: f32, offset: f32 },
	End,
}

fn preview(ui: &mut Document, root: NodeId, frame: Preview<'_>) {
	let mut chip = NodeId::default();
	let mut still = NodeId::default();
	ui!(patch ui, root =>
		<div>
			<div class="tsw-room"><div ref={&mut still} class="tsw-still"/></div>
			<div ref={&mut chip} class="tsw-chip"/>
		</div>
	);
	match frame {
		Preview::Start { deck, title, thumb, offset } => {
			ui!(patch ui, chip =>
				<div>
					<span class="tsw-b"><i:back/></span>
					<span class="tsw-dk">{deck::IconStack(deck)}</span>
					<span class="tsw-t">{title}</span>
					<span class="tsw-f"><i:chev-r/></span>
				</div>
			);
			match thumb {
				Some(thumb) => ui.set_painted(still, thumb),
				None => ui.clear_painted(still),
			}
			ui.style(still)
				.set(P::Transform, Transform::translate_x(offset));
			ui.style(chip).set(P::Opacity, 0.0).clear(P::Transform);
		},
		Preview::Move { opacity, slide, offset } => {
			ui.style(chip)
				.set(P::Opacity, opacity)
				.set(P::Transform, Transform::translate_x(slide));
			ui.style(still)
				.set(P::Transform, Transform::translate_x(offset));
		},
		Preview::End => {
			ui.clear_painted(still);
			ui.style(still).clear(P::Transform);
			ui.style(chip).clear(P::Opacity).clear(P::Transform);
		},
	}
}

/// Claims a swipe `way`: lands the last one, names the destination and
/// lays the chip over the stage at the edge it comes in from.
fn begin(app: &mut Tern, way: Way) {
	land(app);
	let s = &app.session;
	let Some((tab, from)) = destination(app, way)
		.and_then(|i| s.tabs.get(i))
		.zip(s.tab().map(|t| t.id))
	else {
		return;
	};
	let icon = deck::Deck::of(s, tab);
	let title = icon.beside(s.tab_title(tab));
	// The tab coming in shows beside the stage as it follows the fingers.
	let thumb = app.thumbs.painter(tab.id);
	let stage = app.stage.root();
	clear_stage(app);
	let (area, panel) = (app.ui.rect(stage).raw(), app.ui.rect(app.regions.panel).raw());
	let root = chip_root(&app.ui);
	let ui = &mut app.ui;
	ui.set_style(
		root,
		InlineStyle::new()
			.with(P::Left, area.x - panel.x)
			.with(P::Top, area.y - panel.y)
			.with(P::Width, area.w)
			.with(P::Height, area.h),
	);
	preview(ui, root, Preview::Start {
		deck: &icon,
		title: &title,
		thumb,
		offset: -way.sign() * area.w,
	});
	ui.remove_class(root, "done");
	ui.remove_class(root, "ready");
	ui.toggle_class(root, "next", way == Way::Next);
	ui.add_class(root, "on");
	app.tabswipe
		.swipe
		.claim(Swipe { way, from, moved: false, x: 0.0 });
}

/// Moves the stage and the chip as far as the claimed swipe reached
/// (`progress` of the way).
fn follow(app: &mut Tern, progress: f32) {
	let Some(s) = app.tabswipe.swipe.held() else {
		return;
	};
	let tuning = app.ui.host_config().tuning.swipe;
	let p = progress.clamp(0.0, 1.0);
	let sign = s.way.sign();
	// The chip slides in from its edge and is all there a short way in;
	// its ring says when lifting switches.
	let shown = (p / CHIP_FULL).min(1.0);
	let root = chip_root(&app.ui);
	let stage = app.stage.root();
	let ui = &mut app.ui;
	ui.toggle_class(root, "ready", p >= tuning.commit);
	// Rubber-banded: the stage lags the fingers more as it goes.
	let x = sign * FOLLOW_PX * p.mul_add(-0.35, 1.0) * p;
	ui.style(stage).set(P::Transform, Transform::translate_x(x));
	// The tab coming in rides a stage's width behind it.
	let w = ui.box_size(root).w;
	preview(ui, root, Preview::Move {
		opacity: shown,
		slide:   -sign * CHIP_PX * (1.0 - shown),
		offset:  x - sign * w,
	});
	app.tabswipe.swipe.claim(Swipe { moved: true, x, ..s });
}

/// The fingers lifted the claimed swipe: slides the stage out, then
/// switches ([`land`], once [`settled`]); in Tiles the carousel slides on
/// from where the fingers left the stage.
fn commit(app: &mut Tern) {
	let Some(s) = app.tabswipe.swipe.take() else {
		return;
	};
	hide_chip(app);
	if super::stage::slides(app) {
		clear_stage(app);
		super::stage::carry(app, s.x);
		switch(app, s);
		return;
	}
	let stage = app.stage.root();
	let w = app.ui.rect(stage).raw().w.max(FOLLOW_PX);
	let ui = &mut app.ui;
	ui.add_class(stage, "tsw-go");
	ui.style(stage)
		.set(P::Transform, Transform::translate_x(s.way.sign() * w * 0.5))
		.set(P::Opacity, 0.0);
	app.tabswipe.leaving = Some(s);
}

/// A discrete three-finger swipe (a lone `Ended`) switches directly; in
/// Tiles the carousel brings the tab in, from rest.
fn discrete(app: &mut Tern, way: Way) {
	land(app);
	let from = app.session.tab().map_or_default(|t| t.id);
	let s = Swipe { way, from, moved: false, x: 0.0 };
	if super::stage::slides(app) {
		super::stage::carry(app, 0.0);
	}
	if switch(app, s) {
		arrive(app, way);
	}
}

/// The stage's listener for its transitions' ends and cancels: the slide
/// out's fade (`.tsw-go`, which always runs: the stage goes from shown to
/// transparent) lands the switch, the spring back's move (`.tsw-back`)
/// drops its class. A swipe begun meanwhile cleared both classes first.
fn settled(doc: &mut Document, ev: &mut Event) {
	let stage = ev.current;
	if ev.target != stage {
		return;
	}
	match ev.property {
		Some(P::Opacity) if doc.has_class(stage, "tsw-go") => {
			crate::view::defer(doc, land);
		},
		Some(P::Transform) if doc.has_class(stage, "tsw-back") => {
			doc.remove_class(stage, "tsw-back");
		},
		_ => {},
	}
}

/// The stage's listener for its animations' ends and cancels: an arrival
/// that ran its course or was cut short drops its class, so it does not
/// play again on the next reveal.
fn arrived(doc: &mut Document, ev: &mut Event) {
	let stage = ev.current;
	if ev.target != stage {
		return;
	}
	for way in [Way::Next, Way::Prev] {
		if ev.animation.as_deref() == Some(way.arrival_keyframes()) {
			doc.remove_class(stage, way.arrival());
		}
	}
}

/// Lands a committed swipe whose stage slides out: the stage comes back
/// and its tab shows, arriving.
fn land(app: &mut Tern) {
	let Some(s) = app.tabswipe.leaving.take() else {
		return;
	};
	clear_stage(app);
	if switch(app, s) {
		arrive(app, s.way);
	}
}

/// Runs swipe `s`'s command unless another tab than the one it began on
/// shows by now; returns whether it ran.
fn switch(app: &mut Tern, s: Swipe) -> bool {
	if app.session.tab().map(|t| t.id) != Some(s.from) {
		return false;
	}
	s.way.command().run(app);
	true
}

/// Lets the tab just shown arrive from the side `way` brings it in from
/// (nothing in Tiles, whose carousel brings it); [`arrived`] drops the
/// class.
fn arrive(app: &mut Tern, way: Way) {
	if super::stage::slides(app) {
		return;
	}
	let stage = app.stage.root();
	clear_stage(app);
	app.ui.add_class(stage, way.arrival());
}

/// The fingers lifted the claimed swipe short of the threshold: springs
/// the stage back ([`settled`] drops the spring once it rests). A stage
/// that never moved has nothing to spring back.
fn cancel(app: &mut Tern) {
	let Some(s) = app.tabswipe.swipe.take() else {
		return;
	};
	hide_chip(app);
	if !s.moved {
		return;
	}
	let stage = app.stage.root();
	app.ui.add_class(stage, "tsw-back");
	app.ui.style(stage).clear(P::Transform);
}

/// Fades the chip out.
fn hide_chip(app: &mut Tern) {
	let root = chip_root(&app.ui);
	let ui = &mut app.ui;
	preview(ui, root, Preview::End);
	ui.add_class(root, "done");
	ui.remove_class(root, "on");
	ui.remove_class(root, "ready");
}

/// Puts the stage back where it rests, with none of the swipe's classes.
fn clear_stage(app: &mut Tern) {
	let stage = app.stage.root();
	let ui = &mut app.ui;
	for class in STAGE_CLASSES {
		ui.remove_class(stage, class);
	}
	ui.style(stage).clear(P::Transform).clear(P::Opacity);
}
