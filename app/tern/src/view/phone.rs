//! The phone shell: Tern on an iPhone.
//!
//! The iOS client ([`CLIENT`], the web client in a phone's or tablet's
//! browser, or any window a scenario's `phone on` makes one) under
//! [`COMPACT`] px wide, or filling a foldable phone opened up ([`unfolded`])
//! unless Settings › Appearance › Desktop layout when unfolded is on, trades
//! its layout's chrome for a phone's (`html.tn-phone`, `styles/phone.css`; no
//! `lay-*` class applies meanwhile and [`super::shell::layout`] is `None`):
//!
//! - **The top bar** (`#tn-ph-top`): the menu button, wearing the active tab's
//!   Deck icon, which opens the drawer — or, in a child page of the focused
//!   pane (a git diff over its list, a subagent over its parent), Back named
//!   for the level above, a hold listing every level and the drawer (the one
//!   back rule, [`super::phone_nav`]); two lines that stay: the active tab's
//!   title (with `1/3` in a split tab: which pane shows) over where its focused
//!   pane is (its directory, or the command it runs beside a live dot), or what
//!   the focused pane's own page says ([`page_title`]), a press on them raising
//!   the switcher ([`super::phone_switch`]); a page's own buttons
//!   ([`page_tools`]); the bell (the inbox badge, moved here from `#tabbar`), ⋯
//!   (the pane and tab sheet, [`super::phone_actions`]) and New
//!   ([`super::phone_new`]; held, Carly, as the bell held). It is the status
//!   line's home: pane headers leave the directory to it. The software keyboard
//!   up (the window short of 520 px), it slims to the title.
//! - **No bar at the bottom**: `#tabbar` hides, and the panes run to the
//!   window's foot, where a chat's composer sits.
//! - **The drawer** (`#tn-drawer`), the sidebar, lying under the window
//!   (`#tn-ph-win`: the top bar, the panes and a scrim, one card), which slides
//!   aside by the drawer's width to show it, shrinking a little ([`SHRINK`])
//!   and rounding its corners ([`ROUND`]) as it goes (X's navigation), while
//!   the drawer comes from a little behind ([`DEPTH`]) and the scrim dims the
//!   card. It is Home, under one header line: the host card (the account's
//!   picture or the host's initial, the host with a chevron, `@user` there and
//!   the connection; a press opens Hosts, [`super::phone_hosts`]), then the
//!   search ([`super::phone_search`], which takes the line over as a field) and
//!   the cards toggle. Under it, the tabs that need you ([`mark`]: a failure, a
//!   question, a bell, a finish) lead the list, tinted, out of their sessions
//!   until seen; then the host's sessions, each heading its tabs (a press on
//!   its name folds it, `⋯` its actions, `+` a tab there): each tab its Deck
//!   icon, title, what it runs or its directory and a status chip when
//!   something in it needs you ([`mark`]), else, while it runs, how long (its
//!   clock, [`Start`]: `14s`, `4m`, `1h 3m`, moving on only while the drawer is
//!   open), a split tab's other panes under it on a tree guide (its row stands
//!   for the focused one, [`panes_of`]). A press on a tab shows it, on a pane
//!   focuses it; a swipe left on either offers Park and Close
//!   ([`super::phone_swipe`]), a long press on a tab its menu. As cards, each
//!   tab shows its last picture instead ([`super::thumbs`]). Then New session,
//!   plugins' `sidebar.panel` mounts (`#tn-dw-panels`), Parked for later (while
//!   any are), Carly, Files and Settings, the list running to the screen's
//!   foot. The Deck opens it; the scrim, Esc or choosing a row closes it. At
//!   the focused pane's root a finger pulls it in from the left edge
//!   (`#tn-ph-edge`; in a child page that edge pops the page instead) and
//!   pushes it back out (a sideways drag on it or the scrim), following 1:1;
//!   let go, it settles by how far it is out and how fast it moved ([`FLING`]);
//!   cancellation keeps its prior open state. On Android, the system owns its
//!   reserved Back edges: completing Back, after the keyboard and other
//!   transients dismiss, closes the open drawer, else goes up a level of a
//!   child page, else opens the drawer.
//! - **One pane at a time**: a split tab shows its focused pane over the whole
//!   stage, as a zoom would (`stage`); the drawer reaches the others. The
//!   parked panes' pile, which would cover a chat's composer, hides.
//! - **Connect your computer** (`.tn-hello`): a device that runs no programs of
//!   its own (iOS) shows, until a host is added, how to connect one — Connect
//!   from mobile's code on the computer, scanned with the Camera — and a way to
//!   add a host by address, in place of a terminal that can't start.
//! - **Settings** cover the window as a stack
//!   ([`stencil_kit::prefs::set_stacked`]): the pages as a list, each one
//!   pushed with a back arrow.
//!
//! The bell, the settings sheet and plugins' sidebar mounts move into place
//! when the shell comes and back when it goes ([`apply`]), so each keeps its
//! one set of handlers.
//!
//! Wider than the shell, the client keeps the desktop layouts. An iPad sizes
//! them for a finger (`html.tn-touch`, `styles/touch.css`); Android on a large
//! screen (a tablet, an unfolded foldable, a monitor in desktop mode or `DeX`,
//! [`large`]) wears the desktop's own sizes instead (`html.tn-desk`,
//! [`desk`]): its rows, type and spacing, shortcuts and scrollbars, as a
//! computer draws them. The keyboard still waits to be raised and the key row
//! still rides it.

use serde_json::{Value, json};
#[cfg(native)]
use stencil_harness::{CommandError, Settle};
use stencil_i18n::tr;
use stencil_kit::{
	DotState, StatusDot,
	motion::{
		Keyframe, SAMPLE_HZ,
		fling::{self, SpringParams},
		timing,
	},
};
use stencil_math::DVec2;
use stencil_ui::{
	Document, Event, ImageKey, Key, NodeId, PatchChild, PointerButton, Retention, Tag,
	anim::{AnimId, Fill},
	css::{Property as P, TimingFunction, Transform},
	ui,
};
use stencil_window::grammar::{Grammar, OnOff};
use tern_icons::Icon;
#[cfg(native)]
use tern_plugins::replica::slots::Slot;

#[cfg(native)]
use super::replica::mount::rehost;
use super::{
	Tern, account,
	commands::Command,
	deck::{self, Card, Deck},
	edge_panel::Drag,
	guard::{self, Target},
	hosts, inbox, menus, palette, place, prefs,
	reactive::{self, Change, Phase, Reaction},
	stage,
	tabbar::{self, TabRow},
	touch::{self, Haptic},
};
use crate::session::{Pane, hosts::HostState, place::Place};

pub(super) const PHONE: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/phone.css");
pub(super) const AGENT: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/phone-agent.css");
const LAYOUT: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/phone-layout.css", effects);
const TOUCH: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/touch.css");

pub(in crate::view) fn install(app: &mut Tern) {
	let win = slot(&app.ui, "tn-ph-win");
	reactive::install::<Phone>(&mut app.ui, win, ());
}

impl Reaction for Phone {
	type Props = ();

	const PHASE: Phase = Phase::Details;
	const SCREENS: bool = true;
	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> = Some(("tn-phone", &PHONE));
	const SKINS: &'static [stencil_ui::Sheet] = &[
		AGENT,
		super::prefs::PHONE_SETTINGS_APPEARANCE,
		super::file::FILE_PHONE,
		super::attention::ATTENTION,
	];

	fn react(app: &mut Tern, owner: NodeId, _: &(), change: Change) {
		present_hello(app, owner);
		super::phone_watch::sync(app);
		if change == Change::Full {
			super::phone_start_folder::sync_browse(app);
		}
		// A screen update can change the focused terminal's dock or
		// full-screen mode without moving focus (also on a tablet).
		if change == Change::Screens && client(app) {
			super::softkeys::follow_focus(app);
		}
		if !on(app) {
			return;
		}
		sync_top(app);
		super::file::phone::sync_bar(app, page_tools(app), top_bar(app));
		super::phone_hosts::sync(app);
		if app.phone_ui.bar.open
			&& (palette::is_open(app) || prefs::is_open(app) || inbox::is_open(app))
		{
			app.phone_ui.bar.prev = None;
			set_open(app, false);
		}
		if app.phone_ui.bar.open || app.phone_ui.bar.drag.is_some() {
			sync_drawer(app);
			super::phone_search::sync(app);
		}
	}
}

/// Named, document-owned chrome slots survive the panel and bell moving.
fn slot(doc: &Document, id: &str) -> NodeId {
	doc.get_element_by_id(id).expect("mounted phone slot")
}

/// Whether this build is the phone client: its compact windows take the
/// shell.
const CLIENT: bool = cfg!(not(hosts));
/// Whether this build runs no programs of its own
/// ([`crate::limits::this_room`]): its sessions wait for a host.
const HOSTLESS: bool = cfg!(not(hosts));
/// The widest window that takes the shell (px): an iPhone in portrait, an
/// iPad's Slide Over.
const COMPACT: f32 = 600.0;
/// The longest window side (dp) that still takes the shell on a screen at
/// least 600 dp across ([`unfolded`]): a foldable phone opened up (the Galaxy
/// Z Fold's and Pixel Fold's inner screens, about 750 × 830, either way up),
/// short of the smallest tablets' long side.
#[cfg(target_os = "android")]
const UNFOLDED: i32 = 960;
/// How far behind its place the drawer waits under the window, as a
/// fraction of its width (the `-0.3` in `phone.css`): it follows the window
/// out, a little slower.
const DEPTH: f32 = 0.3;
/// How much the window shrinks as it slides off the drawer (the `0.9` scale
/// in `phone.css`).
const SHRINK: f32 = 0.1;
/// How round the window's corners get once it slid off (px; `phone.css`).
const ROUND: f32 = 36.0;
/// How fast a released drag must move to settle the way it went, however far
/// out the drawer is (px/ms).
const FLING: f32 = 0.35;
/// How long the drawer takes to slide (ms; the transitions in `phone.css`):
/// a closed one hides from assistive tech once it is out of sight.
const SLIDE_MS: f64 = 420.0;
/// A released drawer's spring: smooth (no overshoot), `UIKit`'s .5 s
/// response ([`settle`]).
const SETTLE_RESPONSE: f64 = 0.5;
/// The damping ratio of a hard fling open: a little bounce (.3).
const FLING_ZETA: f64 = 0.7;
/// Faster than this (drawer widths per second) a fling open is hard.
const HARD_FLING: f64 = 4.0;

/// The phone shell: whether it shows, its mounted parts and the drawer's
/// state (a field of the app).
#[derive(Default)]
pub struct Phone {
	/// The shell shows (`html.tn-phone`).
	on:                bool,
	/// A scenario (`phone on`), or a touch-first device under the web client,
	/// made this window the phone client.
	client:            bool,
	/// A scenario made it run no programs of its own (`phone no-host`).
	hostless:          bool,
	/// The window wears the desktop's sizes (`html.tn-desk`, [`desk`]).
	desk:              bool,
	/// A scenario made its screen a large Android one (`phone large`).
	large:             bool,
	/// A scenario made its screen a foldable phone's opened up (`phone
	/// unfolded`).
	unfolded:          bool,
	/// The drawer is open.
	open:              bool,
	/// Bumped as the drawer opens or closes, so a late hide leaves a newer
	/// state alone.
	seq:               u32,
	/// What had focus before the drawer opened (it gets it back).
	prev:              Option<NodeId>,
	/// A drag moving the drawer.
	drag:              Option<Drag>,
	/// The springs a released drag settles the drawer, scrim and card on
	/// ([`settle`]).
	settling:          Vec<AnimId>,
	/// How long the settling springs run (ms), so a closing drawer hides
	/// only once it landed.
	settle_ms:         f64,
	/// A press on the open drawer or the scrim that may become a drag.
	press:             Option<stencil_math::Vec2>,
	/// The drawer shows its tabs as cards ([`toggle_cards`]).
	cards:             bool,
	/// The drawer's search ([`super::phone_search`]).
	pub(super) search: super::phone_search::Search,
	/// The Hosts page ([`super::phone_hosts`]).
	pub(super) hosts:  super::phone_hosts::Page,
	/// The Watch card ([`super::phone_watch`]).
	pub(super) watch:  super::phone_watch::Watch,
	/// The New sheet's choices ([`super::phone_new`]).
	pub(super) new:    super::phone_new::New,
	/// The row a finger swipes aside ([`super::phone_swipe`]).
	pub(super) swipes: super::phone_swipe::Swipes,
	/// The one back rule's edge pop ([`super::phone_nav`]).
	pub(super) nav:    super::phone_nav::Nav,
}

/// Typed actions emitted from the phone shell's retained nodes and scoped
/// timers.
#[derive(Clone, Copy)]
enum PhoneAction {
	RetryHost,
	Fold(u64),
	NewTab(u64),
	SessionActions(u64),
	ShowTab(u64),
	ShowPane(u64, u64),
	RefreshCards,
	HideDrawer(u32),
	StopSettling(u32),
}

/// Borrowed insertion points for the drawer search.
pub(super) struct Drawer {
	pub(super) find:    NodeId,
	pub(super) nav:     NodeId,
	pub(super) results: NodeId,
}

/// Who the avatars show: the signed-in Stencil account (its picture once
/// loaded), else the host the current session runs on.
#[derive(Clone, Debug, PartialEq)]
struct Who {
	/// The account's handle, else the host's name.
	name:    String,
	/// The account's picture.
	picture: Option<ImageKey>,
}

/// What the top bar shows.
#[derive(Clone, Debug, PartialEq)]
struct Top {
	/// The active tab's id.
	tab:   Option<u64>,
	/// Its Deck icon.
	deck:  Deck,
	/// The active tab's title (the session's name without a tab).
	title: String,
	/// The focused pane's directory.
	place: Place,
	/// The command it runs, while busy.
	run:   Option<String>,
	/// The levels above where the focused pane is ([`super::phone_nav`]).
	above: Vec<super::phone_nav::Crumb>,
	/// Which of a split tab's panes shows, of how many.
	of:    Option<(usize, usize)>,
	/// The focused pane's own page's title ([`page_title`]).
	page:  Option<PageTitle>,
}

/// Inputs for one drawer patch.
struct Sheet {
	/// The avatar's.
	who:    Who,
	/// The host the current session runs on.
	host:   String,
	/// `@user` there, when known.
	user:   Option<String>,
	/// The connection, for a remote host: its words, tone and detail.
	link:   Option<(std::borrow::Cow<'static, str>, &'static str, String)>,
	/// Whether it offers Retry: a remote host whose link is stalled,
	/// reconnecting or failed.
	retry:  bool,
	/// The tabs that need you ([`Mark::needs`]), out of their sessions, in
	/// the list's order.
	top:    Vec<TabItem>,
	/// The host's sessions, in switcher order.
	spaces: Vec<Space>,
	/// The current session's parked panes.
	parked: usize,
	/// Whether Carly can be asked ([`super::carly::offered`]).
	carly:  bool,
	/// Where Files opens (its row's line).
	files:  Option<String>,
	/// Its tabs show as cards.
	cards:  bool,
}

/// A session in the drawer: its head and its tabs.
struct Space {
	/// Its id.
	id:     u64,
	/// Its name.
	name:   String,
	/// Its color label.
	color:  Option<crate::session::TabColor>,
	/// It is the current one.
	on:     bool,
	/// It is locked (closing its tabs asks first).
	locked: bool,
	/// Its tabs are folded away.
	folded: bool,
	/// Its tabs as the tab lists show them.
	tabs:   Vec<TabItem>,
}

/// A tab in the drawer.
struct TabItem {
	/// As the tab lists show it.
	row:   TabRow,
	/// Its second line: the command its focused pane runs while busy, else
	/// that pane's directory (empty when the title says it), after its
	/// session's name when it leads the list out of another session.
	sub:   String,
	/// `sub` is a running command.
	runs:  bool,
	/// What needs you in it, else that it runs, over all its panes
	/// ([`mark`]): its card's chip, and whether it leads the list.
	mark:  Option<Mark>,
	/// Its row's chip: what needs you ([`mark`]) in the panes the row stands
	/// for (the one pane, or a split tab's focused one; none for a named
	/// split tab, whose panes each carry theirs).
	chip:  Option<Mark>,
	/// Without a chip, when that pane's work started: its row's clock.
	clock: Option<Start>,
	/// Its panes but the one its row names ([`panes_of`]), when it is split.
	panes: Vec<PaneItem>,
	/// Its focused pane's thumbnail, if available in card mode.
	shot:  Option<super::thumbs::Thumb>,
}

/// A tab's status chip: its words and tone (`phone.css`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mark {
	/// Its words (`exit 2`, `waiting`, `running`).
	words: String,
	/// Its tone: `bad`, `warn`, `pen`, `ok` or `live`.
	tone:  &'static str,
	/// It is an inbox entry (anything but running): the tab leads the
	/// drawer's list until it is seen.
	needs: bool,
}

/// A split tab's pane in the drawer.
#[derive(Clone, Debug, PartialEq)]
struct PaneItem {
	/// Its id.
	id:    u64,
	/// What it is called ([`crate::session::Pane::label`]).
	label: String,
	/// Its icon.
	card:  Card,
	/// It has its tab's focus.
	on:    bool,
	/// Its status ([`mark`]): its row's chip when it needs you, else only
	/// its row's spoken label.
	mark:  Option<Mark>,
	/// Without a chip, when its work started: its row's clock.
	clock: Option<Start>,
}

/// When a pane's work started, which a running row's clock counts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Start {
	/// Its program said it works ([`crate::session::PaneSignals::since`],
	/// on [`stencil_time::clock::now`]): an agent's turn.
	Said(jiff::Timestamp),
	/// Its shell's command started (OSC 133;C, on
	/// [`stencil_time::clock::instant`]).
	Ran(web_time::Instant),
}

impl Start {
	/// When busy pane `p`'s work started: its program's turn while it says
	/// it works, else its command's; `None` while it is idle.
	fn of(p: &Pane) -> Option<Self> {
		if !p.busy() {
			return None;
		}
		p.signals
			.since
			.filter(|_| p.working())
			.map(Self::Said)
			.or_else(|| p.commands.running.as_ref().map(|r| Self::Ran(r.started)))
	}

	/// How long it has run, on the clock it started on.
	fn elapsed(self) -> std::time::Duration {
		match self {
			Self::Said(at) => {
				std::time::Duration::try_from(stencil_time::clock::now().duration_since(at))
					.unwrap_or_default()
			},
			Self::Ran(at) => stencil_time::clock::since(at),
		}
	}
}

/// A row's clock: `14s` under a minute, `4m` under an hour, then `1h 3m`.
fn clock_text(d: std::time::Duration) -> String {
	let s = d.as_secs();
	match s {
		0..60 => format!("{s}s"),
		60..3_600 => format!("{}m", s / 60),
		_ if s / 60 % 60 == 0 => format!("{}h", s / 3_600),
		_ => format!("{}h {}m", s / 3_600, s / 60 % 60),
	}
}

/// How long until clock text of `d` changes (ms): the next second under a
/// minute, else the next minute.
fn clock_next(d: std::time::Duration) -> f64 {
	let ms = d.as_secs_f64() * 1_000.0;
	let unit = if ms < 60_000.0 { 1_000.0 } else { 60_000.0 };
	unit - ms % unit
}

/// Mounts the window card (its top bar and scrim; `#panel` joins it while
/// the shell shows), the drawer and the edge strip into `<body>`, hidden
/// until the shell shows.
pub fn mount(app: &mut Tern) {
	let ui = &mut app.ui;
	let body = ui.body();
	// Device metrics and the touch client policy span unrelated hosts:
	// the stage, tablet tabs, kit overlays, the composer and keyboard.
	stencil_kit::add_sheets(ui, &[LAYOUT]);
	let win = ui!(retain ui, body => <div id="tn-ph-win"/>);
	// The card's fill is drawn over the drawer: as the body's own paint it
	// would follow the drawer's canvas there, and the body would composite
	// the drawer, the top bar and every pane again in each frame one of them
	// changes. As the card's own canvas it lies under the card's fragments,
	// and the present pass draws them all itself.
	ui.set_retention(win, Retention::FRAGMENT);
	let mut run_node = NodeId::default();
	let mut say = NodeId::default();
	let top = ui!(retain ui, win =>
		<header id="tn-ph-top" aria-label={tr!("phone.shell.tab")}>
			<button id="tn-ph-menu" class="icon-btn ph-menu tp-press tp-btn" aria-label={tr!("phone.shell.menu")} title={tr!("phone.shell.menu")}
				aria-haspopup="dialog" aria-expanded="false"
				on:click={|doc, _| crate::view::defer(doc, toggle)}>
				<span id="tn-ph-dk" class="ph-dk"/><i:align-left/>
			</button>
			<button id="tn-ph-back" class="ph-back" hidden
				on:click={|doc, _| {
					crate::view::defer(doc, |app| {
						super::phone_nav::back(app);
					});
				}}
				on:pointerdown={|doc, ev| {
					let mut cloned = ev.clone();
					if ev.button == PointerButton::Secondary {
						ev.prevent();
						ev.stop();
					}
					crate::view::defer(doc, move |app| super::phone_nav::back_press(app, &mut cloned));
				}}>
				<i:back/><span id="tn-ph-to" class="ph-to"/>
			</button>
			<button id="tn-ph-head" class="ph-head tp-press" aria-haspopup="dialog"
				on:click={|doc, ev| {
					ev.stop();
					crate::view::defer(doc, head_press);
				}}
				on:pointerdown={|doc, ev| {
					let mut cloned = ev.clone();
					if ev.button == PointerButton::Secondary {
						ev.prevent();
						ev.stop();
					}
					crate::view::defer(doc, move |app| super::phone_peek::title_hold(app, &mut cloned));
				}}>
				<span id="tn-ph-title" class="ph-t"/>
				<span id="tn-ph-sub" class="ph-sub">
					<span id="tn-ph-run" ref={&mut run_node} class="ph-run" hidden><span id="tn-ph-say" ref={&mut say} class="ph-say"/></span>
					<span id="tn-ph-place" class="ph-place"/>
				</span>
			</button>
			<span class="ph-sp"/>
			<span id="tn-ph-page" class="ph-page-tools"/>
			<span id="tn-ph-tools" class="ph-tools">
				<button id="tn-ph-more" class="icon-btn ph-more tp-press tp-btn" aria-label={tr!("phone.shell.pane_and_tab_actions")}
					title={tr!("phone.shell.pane_and_tab_actions")} aria-haspopup="dialog"
					on:click={|doc, _| crate::view::defer(doc, super::phone_actions::open)}><i:more/></button>
				<button class="icon-btn ph-add tp-press tp-btn" aria-label={tr!("phone.shell.new")}
					title={tr!("phone.shell.new_tab_or_block_hold_to_ask_carly")} aria-haspopup="dialog"
					on:click={|doc, _| crate::view::defer(doc, super::phone_new::open)}
					on:pointerdown={|doc, ev| {
						if ev.button == PointerButton::Secondary {
							ev.prevent();
							ev.stop();
							crate::view::defer(doc, super::attention::hold);
						}
					}}><i:plus/></button>
			</span>
		</header>
	);
	// Scrolling a pane must not rasterize the phone's unchanged vector
	// chrome again. Its own updates still damage this small retained canvas.
	ui.set_retention(top, Retention::FRAGMENT);
	let dot = ui.mount_component::<StatusDot>(
		run_node,
		StatusDot::new(DotState::Live).title(&tr!("phone.shell.running")),
	);
	ui.insert_before(run_node, dot, Some(say));
	ui!(retain ui, win =>
		<div id="tn-ph-scrim" aria-hidden="true" data-gesture-drag="left"
			on:click={|doc, _| crate::view::defer(doc, close)}
			on:pointerdown={|doc, ev| {
				let (button, x, y) = (ev.button, ev.x, ev.y);
				crate::view::defer(doc, move |app| press(app, button, x, y));
			}}
			on:pointermove={|doc, ev| {
				let won = doc.gesture_won(ev.current);
				let (x, time) = (ev.x, ev.time);
				crate::view::defer(doc, move |app| press_move(app, x, time, won));
			}}
			on:pointerup={|doc, _| crate::view::defer(doc, release)}
			on:pointercancel={|doc, _| crate::view::defer(doc, cancel)}/>
	);
	let d_root = ui!(retain ui, body =>
		<aside id="tn-drawer" data-gesture-drag="left" role="dialog" aria-modal="false" aria-label={tr!("phone.shell.menu")} tabindex="-1"
			aria-hidden="true" hidden
			on:keydown={|doc, ev| {
				if ev.key == Some(Key::Escape)
					&& !(ev.mods.primary || ev.mods.secondary || ev.mods.alt)
				{
					ev.prevent();
					ev.stop();
					crate::view::defer(doc, close);
				}
			}}
			on:pointerdown={|doc, ev| {
				let (button, x, y) = (ev.button, ev.x, ev.y);
				crate::view::defer(doc, move |app| press(app, button, x, y));
			}}
			on:pointermove={|doc, ev| {
				let won = doc.gesture_won(ev.current);
				let (x, time) = (ev.x, ev.time);
				crate::view::defer(doc, move |app| press_move(app, x, time, won));
			}}
			on:pointerup={|doc, _| crate::view::defer(doc, release)}
			on:pointercancel={|doc, _| crate::view::defer(doc, cancel)}>
			<header id="tn-dw-find" class="dw-me">
				<button id="tn-dw-card" class="dw-card tp-press" aria-haspopup="dialog"
					on:click={|doc, _| crate::view::defer(doc, super::phone_hosts::open)}>
					<span id="tn-dw-av" class="dw-av" aria-hidden="true"/>
					<span class="dw-id">
						<span class="dw-hn">
							<span id="tn-dw-host" class="dw-host"/>
							<i:chev/>
						</span>
						<span id="tn-dw-handle" class="dw-handle"/>
					</span>
				</button>
				<span id="tn-dw-retry" class="dw-retry-at"/>
				<button class="icon-btn dw-search tp-press tp-btn"
					aria-label={tr!("phone.shell.jump_to_tab_file_action")} title={tr!("phone.shell.jump_to_tab_file_action")}
					on:click={|doc, _| crate::view::defer(doc, super::phone_search::open)}><i:search/></button>
				<button id="tn-dw-look" class="icon-btn dw-look tp-press tp-btn" aria-pressed="false"
					aria-label={tr!("phone.shell.show_tabs_as_cards")} title={tr!("phone.shell.show_tabs_as_cards")}
					on:click={|doc, _| crate::view::defer(doc, toggle_cards)}><i:grid/></button>
			</header>
			<nav id="tn-dw-nav" class="dw-nav" aria-label={tr!("phone.shell.menu")}>
				<div id="tn-dw-spaces" class="dw-spaces"/>
				<button class="dw-row dw-new tp-press" on:click={|doc, _| crate::view::defer(doc, |app| run(app, Command::NewSession))}>
					<i:stack/><span class="lbl">{tr!("phone.shell.new_session")}</span>
				</button>
				<div id="tn-dw-panels" class="dw-panels"/>
				<div class="dw-sep"/>
				<button id="tn-dw-parked" class="dw-row tp-press" aria-haspopup="dialog"
					on:click={|doc, _| crate::view::defer(doc, |app| {
						close(app);
						super::phone_switch::open_parked(app);
					})}>
					<i:cards/><span class="lbl">{tr!("phone.shell.parked_for_later")}</span><span id="tn-dw-count" class="meta"/>
				</button>
				<button id="tn-dw-carly" class="dw-row tp-press" on:click={|doc, _| crate::view::defer(doc, |app| run(app, Command::Carly))}>
					<i:sparkle/><span class="lbl">{tr!("phone.shell.carly")}</span>
				</button>
				<button class="dw-row dw-files tp-press" on:click={|doc, _| crate::view::defer(doc, |app| run(app, Command::Files))}>
					<i:files/><span class="dw-tx"><span class="lbl">{tr!("phone.shell.files")}</span><span id="tn-dw-files" class="dw-sub"/></span>
				</button>
				<button class="dw-row tp-press" on:click={|doc, _| crate::view::defer(doc, |app| {
					close(app);
					prefs::open(app, None);
				})}>
					<i:gear/><span class="lbl">{tr!("phone.shell.settings")}</span>
				</button>
			</nav>
			<div id="tn-dw-results" class="dw-results" hidden/>
		</aside>
	);
	// The drawer translates as one surface; its text and vector icons only
	// need rasterizing when the account, sessions or selection change.
	ui.set_retention(d_root, Retention::FRAGMENT);
	ui.attach_component_sheets(d_root, "tn-drawer", &[super::tabbar::TABS, PHONE]);
	ui.set_focus_boundary(d_root, true);
	// The strip a finger pulls the drawer in from.
	let edge = ui!(retain ui, body =>
		<div id="tn-ph-edge" aria-hidden="true" data-gesture-edge="right"
			on:pointerdown={|doc, ev| {
				if ev.button == PointerButton::Primary {
					ev.prevent();
					doc.set_pointer_capture(ev.current);
					let mut cloned = ev.clone();
					crate::view::defer(doc, move |app| edge_down(app, &mut cloned));
				}
			}}
			on:pointermove={|doc, ev| {
				let won = doc.gesture_won(ev.current);
				let cloned = ev.clone();
				crate::view::defer(doc, move |app| edge_move(app, &cloned, won));
			}}
			on:pointerup={|doc, _| crate::view::defer(doc, edge_up)}
			on:pointercancel={|doc, _| crate::view::defer(doc, edge_cancel)}/>
	);
	ui.attach_component_sheets(edge, "tn-phone", &[PHONE]);
	let panel = app.regions.panel;
	let step = if stencil_platform::camera::SUPPORTED {
		tr!("phone.shell.scan_the_code_it_shows_that_s_it")
	} else {
		tr!("phone.shell.point_this_device_s_camera_at_the_code")
	};
	let mut hello_card = NodeId::default();
	let mut scan = NodeId::default();
	let mut demo = NodeId::default();
	let hello = ui!(retain ui, panel =>
		<section id="tn-hello" class="tn-hello" aria-labelledby="tn-hello-t" hidden>
			<nav class="hl-nav" aria-label={tr!("phone.shell.connect")}>
				<button class="hl-hosts tp-press tp-btn" aria-label={tr!("phone.shell.hosts")} title={tr!("phone.shell.hosts")}
					on:click={|doc, _| crate::view::defer(doc, |app| {
						// A tablet's wide window has no Hosts page: the
						// palette's host switcher lists them instead.
						if on(app) {
							super::phone_hosts::open(app);
						} else {
							Command::SwitchHost.run(app);
						}
					})}>
					<i:back/>{tr!("phone.shell.hosts")}
				</button>
				<button class="icon-btn hl-gear tp-press tp-btn" aria-label={tr!("phone.shell.settings")} title={tr!("phone.shell.settings")}
					on:click={|doc, _| crate::view::defer(doc, |app| prefs::open(app, None))}><i:gear/></button>
			</nav>
			<div id="tn-hello-steps" ref={&mut hello_card} class="hl-card">
				<span class="hl-ring" aria-hidden="true"><span class="hl-mark"><i:tern/></span></span>
				<h1 id="tn-hello-t" class="hl-t">{tr!("phone.shell.connect_your_computer")}</h1>
				<p class="hl-lead">{tr!("phone.shell.tern_here_runs_the_sessions_on_your_computer")}</p>
				<ol class="hl-steps">
					<li><span class="hl-n">"1"</span><span class="hl-step">{tr!("phone.shell.on_your_computer_open_tern_and_choose")}<b>{tr!("phone.shell.connect_from_mobile")}</b>{tr!("phone.shell.in_the_command_palette")}</span></li>
					<li><span class="hl-n">"2"</span><span class="hl-step">{step}</span></li>
				</ol>
				<div class="hl-acts">
					<button ref={&mut scan} class="btn accent hl-add hl-scan tp-press tp-btn" on:click={|doc, _| crate::view::defer(doc, |app| {
						#[cfg(native)]
						super::scan::open(app);
						#[cfg(wasm)]
						let _ = app;
					})}>
						<i:scan-qr/>{tr!("phone.shell.scan_the_code")}
					</button>
					<button class="btn hl-add hl-addr tp-press tp-btn" on:click={|doc, _| crate::view::defer(doc, |app| Command::AddRemoteHost.run(app))}>
						<i:server/>{tr!("phone.shell.add_a_host_by_address")}
					</button>
					<button ref={&mut demo} class="btn quiet hl-add hl-demo tp-press tp-btn" on:click={|doc, _| crate::view::defer(doc, |app| Command::TryDemo.run(app))}>
						{tr!("phone.shell.try_a_demo")}
					</button>
				</div>
			</div>
		</section>
	);
	ui.set_attr(scan, "hidden", !stencil_platform::camera::SUPPORTED);
	ui.set_attr(demo, "hidden", !cfg!(unix));
	ui.attach_component_sheets(hello, "tn-hello", &[PHONE, super::attention::ATTENTION]);
	let (wait, _) = super::link::mount_cold(app, hello, hello_card);
	app.ui.set_attr(wait, "id", "tn-hello-wait");
	super::phone_nav::mount(app, win, top);
	super::phone_hosts::mount(app);
	super::phone_watch::mount(app);
	let hosts = slot(&app.ui, "tn-ph-hosts");
	app.ui
		.attach_component_sheets(hosts, "tn-phone-hosts", &[PHONE, super::phone_sheet::SHEET]);
	let watch = slot(&app.ui, "tn-ph-watch");
	app.ui
		.attach_component_sheets(watch, "tn-phone-watch", &[PHONE]);
	stencil_kit::add_sheets(&mut app.ui, &[TOUCH]);
	app.ui.on_action::<PhoneAction>(d_root, |doc, action| {
		let action = *action;
		crate::view::defer(doc, move |app| match action {
			PhoneAction::RetryHost => {
				#[cfg(native)]
				app.session.retry_host(app.session.current_host());
				app.render();
			},
			PhoneAction::RefreshCards => app.render(),
			PhoneAction::Fold(id) => fold(app, id),
			PhoneAction::NewTab(id) => new_tab_in(app, id),
			PhoneAction::SessionActions(id) => super::phone_switch::session_actions(app, id),
			PhoneAction::ShowTab(id) => {
				if !super::phone_swipe::swallow(app)
					&& let Some(index) = app.session.tab_index(id)
				{
					show_tab(app, index);
				}
			},
			PhoneAction::ShowPane(tab, pane) => {
				if !super::phone_swipe::swallow(app)
					&& let Some(index) = app.session.tab_index(tab)
				{
					show_pane(app, index, pane);
				}
			},
			PhoneAction::HideDrawer(seq) => {
				if app.phone_ui.bar.seq == seq
					&& !app.phone_ui.bar.open
					&& app.phone_ui.bar.drag.is_none()
				{
					let root = slot(&app.ui, "tn-drawer");
					app.ui.set_attr(root, "hidden", true);
				}
			},
			PhoneAction::StopSettling(seq) => {
				if app.phone_ui.bar.seq == seq && app.phone_ui.bar.drag.is_none() {
					stop_settling(app);
				}
			},
		});
		true
	});
}

/// `#tn-ph-top`, the top bar: views of a pane's own pages put their state
/// on it as classes.
pub fn top_bar(app: &Tern) -> NodeId {
	slot(&app.ui, "tn-ph-top")
}

pub(super) fn title_button(app: &Tern) -> NodeId {
	slot(&app.ui, "tn-ph-head")
}

/// The line under the top bar's title (`.ph-sub`): where the pane is, or
/// what a pane's own page says ([`PageTitle::sub`]).
pub fn title_sub(app: &Tern) -> NodeId {
	slot(&app.ui, "tn-ph-sub")
}

/// Where the top bar's leading button wears the active tab's Deck icon
/// (`.ph-dk`).
pub fn deck_icon(app: &Tern) -> NodeId {
	slot(&app.ui, "tn-ph-dk")
}

/// `.ph-page-tools`, before the bell, ⋯ and New: a pane's own page puts
/// its buttons here (an editor's Undo and Done) and hides `.ph-tools`
/// with a class on [`top_bar`] while they show.
pub fn page_tools(app: &Tern) -> NodeId {
	slot(&app.ui, "tn-ph-page")
}

/// Whether the welcome (connect a host) covers the panes.
pub fn greets(app: &Tern) -> bool {
	!app.is_embed() && hostless(app) && app.session.current_host() == crate::session::hosts::LOCAL
}

/// Whether the phone shell shows.
pub const fn on(app: &Tern) -> bool {
	app.phone_ui.bar.on
}

/// Whether the window is the touch-first phone client (the iOS app, the web
/// client in a phone's or tablet's browser, or a window a scenario's
/// `phone on` made one), at any width.
pub const fn client(app: &Tern) -> bool {
	CLIENT || app.phone_ui.bar.client
}

/// Makes the web client the phone client when its browser runs on a
/// touch-first device (`touch_first`); a desktop browser keeps the desktop's
/// layout and rules.
#[cfg(wasm)]
pub const fn touch_first(app: &mut Tern, touch_first: bool) {
	app.phone_ui.bar.client = touch_first;
}

/// Whether to offer Android's unfolded layout preference, also in scenarios
/// emulating a large Android screen (`phone large`).
pub(super) const fn android_layouts(app: &Tern) -> bool {
	cfg!(target_os = "android") || app.phone_ui.bar.large
}

/// Whether the window should show the shell: a phone client's, at most
/// [`COMPACT`] px wide or unfolded without the desktop layout override.
fn wanted(app: &Tern) -> bool {
	let width = app.ui.viewport.w;
	!app.is_embed()
		&& client(app)
		&& width > 0.0
		&& (width <= COMPACT || (!app.session.settings.desktop_when_unfolded && unfolded(app)))
}

/// Whether the window fills a foldable phone opened up: on Android, a screen
/// at least 600 dp across (Android's line for tablet layouts) whose window is
/// shorter than [`UNFOLDED`] either way, as the software keyboard leaves it.
/// Too small for the desktop's panes side by side and too wide for
/// [`COMPACT`], it is a phone held in two hands, unless its user has the
/// desktop's panes there anyway (`desktop_when_unfolded`, [`wanted`]). A phone
/// on its side (under 600 dp across) and a tablet keep the desktop layouts. A
/// scenario's `phone unfolded` stands in for one.
fn unfolded(app: &Tern) -> bool {
	#[cfg(target_os = "android")]
	if let Some(screen) = stencil_platform::android::screen_dp() {
		return screen.smallest >= 600 && screen.width.max(screen.height) < UNFOLDED;
	}
	app.phone_ui.bar.unfolded
}

/// Whether the window's screen is a large Android one (a tablet, an
/// unfolded foldable, a monitor in desktop mode or `DeX`), or a scenario's
/// `phone large` stands in for one.
fn large(app: &Tern) -> bool {
	#[cfg(target_os = "android")]
	if stencil_platform::android::large_screen() {
		return true;
	}
	app.phone_ui.bar.large
}

/// Whether the touch client, wider than the shell, wears the desktop's sizes
/// (`html.tn-desk`): on a large Android screen ([`large`]).
pub const fn desk(app: &Tern) -> bool {
	app.phone_ui.bar.desk
}

/// Whether the window should wear the desktop's sizes ([`desk`]).
fn desk_wanted(app: &Tern) -> bool {
	client(app) && !wanted(app) && large(app)
}

/// Turns the shell on or off as the window's width and the client call for it.
///
/// `html.tn-phone`, the bell into the top bar, plugins' `sidebar.panel` mounts
/// into the drawer and the settings sheet over the whole window, or back. Runs
/// before the views sync (they read [`on`]).
pub fn apply(app: &mut Tern) {
	let desk = desk_wanted(app);
	if desk != app.phone_ui.bar.desk {
		tracing::debug!(desk, "desktop sizes");
		app.phone_ui.bar.desk = desk;
		let html = app.ui.root();
		app.ui.toggle_class(html, "tn-desk", desk);
	}
	let on = wanted(app);
	if on == app.phone_ui.bar.on {
		return;
	}
	tracing::debug!(on, "phone shell");
	if !on {
		end_drag(app);
		super::phone_nav::cancel(app);
		set_open(app, false);
	}
	app.phone_ui.bar.on = on;
	let menu = slot(&app.ui, "tn-ph-menu");
	app.ui.take_state::<MenuMotion>(menu);
	let html = app.ui.root();
	app.ui.toggle_class(html, "tn-phone", on);
	if on {
		super::chat_select::entered(&mut app.ui);
	}
	// The panes join the window card, under its top bar, or go back to their
	// place in `<body>` (before the ambient band).
	let panel = app.regions.panel;
	if on {
		let win = slot(&app.ui, "tn-ph-win");
		let first = app.ui.children(win).first().copied();
		app.ui.insert_before(win, panel, first);
	} else {
		let body = app.ui.body();
		let band = app
			.ui
			.query_all("#tn-band")
			.ok()
			.and_then(|n| n.first().copied());
		app.ui.insert_before(body, panel, band);
	}
	if let Some(bell) = inbox::badge_button(app) {
		if on {
			let tools = slot(&app.ui, "tn-ph-tools");
			let more = slot(&app.ui, "tn-ph-more");
			app.ui.insert_before(tools, bell, Some(more));
		} else {
			let strip = tabbar::strip(app);
			let peers = slot(&app.ui, "tn-peers");
			app.ui.insert_before(strip, bell, Some(peers));
		}
	}
	#[cfg(native)]
	{
		let panels = if on {
			slot(&app.ui, "tn-dw-panels")
		} else {
			app.regions.sidebar
		};
		rehost(&mut app.ui, Slot::Sidebar, panels);
	}
	let sheet = prefs::root(app);
	let to = if on { app.ui.body() } else { app.stage.root() };
	app.ui.append(to, sheet);
}

/// Shows the welcome while the current session waits for a host this device
/// can't be ([`HOSTLESS`]): the session is this device's, which runs nothing.
/// While a host is on its way ([`crate::session::Session::arriving`]: the
/// one a relaunch reconnects to, or one just added) it says so, its sessions
/// showing once it attaches, instead of how to connect a computer.
fn present_hello(app: &mut Tern, win: NodeId) {
	if !hostless(app) {
		return;
	}
	let visible = greets(app);
	let waiting = super::link::cold_host(&app.session).filter(|_| visible);
	let ui = &mut app.ui;
	let hello = slot(ui, "tn-hello");
	ui.set_attr(hello, "hidden", !visible);
	ui.toggle_class(win, "ph-hello", visible);
	ui.toggle_class(slot(ui, "tn-ph-edge"), "ph-hello", visible);
	ui.set_attr(slot(ui, "tn-hello-wait"), "hidden", waiting.is_none());
	ui.set_attr(slot(ui, "tn-hello-steps"), "hidden", waiting.is_some());
	ui.set_attr(
		hello,
		"aria-labelledby",
		if waiting.is_some() {
			"tn-hello-w"
		} else {
			"tn-hello-t"
		},
	);
	if let Some(host) = waiting {
		let said = if matches!(host.link.state, HostState::Failed(_)) {
			tr!("phone.shell.cannot_reach", name = &host.name)
		} else {
			tr!("phone.shell.connecting_to", name = &host.name)
		};
		ui.set_text(slot(ui, "tn-hello-w"), &said);
	}
}

/// Re-renders once the window crossed [`COMPACT`] (each frame: a rotation,
/// a resize, Slide Over) or moved to a screen of another class (a monitor
/// connected for desktop mode).
pub fn follow(app: &mut Tern) {
	if wanted(app) != app.phone_ui.bar.on || desk_wanted(app) != app.phone_ui.bar.desk {
		app.render();
	}
}

// ------------------------------------------------------------------ the top
// bar

/// Who the avatars show: you — the signed-in Stencil account, else whom you
/// act as on the current host, else that host.
fn who(app: &Tern) -> Who {
	let s = &app.session;
	let host = s.host(s.current_host());
	let name = account::signed_in_as(app).map_or_else(
		|| {
			host
				.and_then(|h| h.link.identity.as_ref())
				.map(|i| i.acting().user.clone())
				.or_else(|| host.map(|h| h.name.clone()))
				.unwrap_or_default()
		},
		str::to_owned,
	);
	Who { name, picture: app.picture.shown() }
}

/// A pane's own page's title for the top bar, over its tab's title and
/// where it is: a git diff's file, an open file and its save state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageTitle {
	/// The title.
	pub title: String,
	/// The line under it (always shown).
	pub sub:   String,
	/// The line's tone (`data-tone` on `.ph-sub`), if it has one.
	pub tone:  Option<&'static str>,
}

/// The title pane `pane` (the focused one) gives the top bar while it shows
/// a page of its own; `None` keeps the tab's. Each kind with such pages
/// answers here.
fn page_title(app: &Tern, pane: u64) -> Option<PageTitle> {
	if let Some((title, sub, tone)) = super::file::phone::phone_top(app, pane) {
		return Some(PageTitle { title, sub, tone });
	}
	if let Some((title, sub)) = super::git::phone_title(app, pane) {
		return Some(PageTitle { title, sub, tone: None });
	}
	None
}

/// A press on the top bar's title while pane `pane` (the focused one) shows
/// a page of its own: true when that page took it (its own sheet), so the
/// switcher stays shut. Each kind with such pages answers here.
fn page_press(app: &mut Tern, pane: u64) -> bool {
	super::file::phone::phone_title(app, pane) || super::git::phone_title_press(app, pane)
}

/// Shows the active tab and where its focused pane is (or what the focused
/// pane's own page says, [`page_title`]); a split tab's title says which of
/// its panes shows (`1/3`).
fn sync_top(app: &mut Tern) {
	super::phone_agent::title(app);
	let s = &app.session;
	let status = super::widgets::status(s);
	let tab = s.tab();
	let page = tab.and_then(|t| page_title(app, t.focus));
	let top = Top {
		tab: tab.map(|t| t.id),
		deck: tab.map_or_default(|t| Deck::of(s, t)),
		title: tabbar::active_title(app).unwrap_or_else(|| s.current_space().name.clone()),
		place: status.place,
		run: status.running.filter(|_| status.busy),
		above: super::phone_nav::here(app),
		of: tab.and_then(|t| {
			let leaves = t.root.leaves();
			let at = leaves.iter().position(|&l| l == t.focus)?;
			(leaves.len() > 1).then_some((at + 1, leaves.len()))
		}),
		page,
	};
	let dk = deck_icon(app);
	let head = title_button(app);
	let sub = title_sub(app);
	let ui = &mut app.ui;
	let menu = slot(ui, "tn-ph-menu");
	// A tab handoff gets a fresh stack. Within a tab the deck retains its
	// tiles and animates the change of depth, split or close itself.
	ui.reconcile_children(
		dk,
		top.tab.map(|tab| (dk, tab, &top.deck)),
		|doc, parent, _, deck| deck::mount(doc, parent, deck, None),
		|doc, root, _, deck| deck::patch(doc, root, deck),
	);
	ui.toggle_class(menu, "decked", top.tab.is_some());
	lead(ui, menu, top.above.into_iter().last());
	let title = top
		.page
		.as_ref()
		.map_or(top.title.as_str(), |p| p.title.as_str());
	let of = top.of.map(|(at, n)| format!("{at}/{n}"));
	let name = slot(ui, "tn-ph-title");
	ui!(patch ui, name =>
		<span class="ph-t">
			<span class="ph-nm">{title}</span>
			<span class="ph-count" hidden={of.is_none() || top.page.is_some()}>{of.as_deref().unwrap_or_default()}</span>
			<i:chev/>
		</span>
	);
	let what = match &of {
		Some(of) => tr!("phone.shell.pane_position", title = title, position = of),
		None => title.to_owned(),
	};
	ui.set_attr(head, "title", tr!("phone.shell.switch_pane_title", what = &what));
	ui.set_attr(head, "aria-label", tr!("phone.shell.switch_pane_aria", what = &what));
	match top.page.as_ref().and_then(|p| p.tone) {
		Some(tone) => ui.set_attr(sub, "data-tone", tone),
		None => ui.remove_attr(sub, "data-tone"),
	}
	let run = slot(ui, "tn-ph-run");
	let path = slot(ui, "tn-ph-place");
	if let Some(page) = top.page {
		ui.set_attr(run, "hidden", true);
		ui.remove_attr(path, "hidden");
		ui.set_text(path, &page.sub);
		ui.set_attr(path, "title", page.sub);
	} else if let Some(line) = top.run {
		ui.remove_attr(run, "hidden");
		ui.set_text(slot(ui, "tn-ph-say"), &line);
		ui.set_attr(run, "title", line);
		ui.set_attr(path, "hidden", true);
	} else {
		ui.set_attr(run, "hidden", true);
		ui.remove_attr(path, "hidden");
		place::path(ui, path, &top.place.label);
		ui.set_attr(path, "title", top.place.path);
	}
}

/// The previous destination is the origin of the next Back animation.
struct MenuMotion(Option<super::phone_nav::Crumb>);

fn lead(ui: &mut Document, menu: NodeId, parent: Option<super::phone_nav::Crumb>) {
	let back = slot(ui, "tn-ph-back");
	ui.set_attr(menu, "hidden", parent.is_some());
	ui.set_attr(back, "hidden", parent.is_none());
	if let Some(parent) = &parent {
		ui.set_text(slot(ui, "tn-ph-to"), &parent.label);
		let label = tr!("phone.shell.back_to", label = &parent.label);
		ui.set_attr(back, "title", label.clone());
		ui.set_attr(back, "aria-label", label);
	}
	if let Some(was) = ui.state_mut::<MenuMotion>(menu) {
		if was.0 != parent {
			let shown = if parent.is_some() { back } else { menu };
			was.0 = parent;
			ui.add_class(shown, "ph-in");
		}
	} else {
		ui.set_state(menu, MenuMotion(parent));
	}
}

/// A press on the title: the focused pane's own page takes it
/// ([`page_press`]), else the switcher rises (the tab's panes, the
/// session's other tabs, Parked for later).
fn head_press(app: &mut Tern) {
	let Some(pane) = app.session.tab().map(|t| t.focus) else {
		return;
	};
	if !page_press(app, pane) {
		super::phone_switch::open(app);
	}
}

// ------------------------------------------------------------------ the drawer

/// What the drawer shows now.
fn sheet(app: &Tern) -> Sheet {
	let s = &app.session;
	let id = s.current_host();
	let host = s.host(id);
	let cards = app.phone_ui.bar.cards;
	let mut spaces: Vec<Space> = s
		.host_spaces(id)
		.into_iter()
		.map(|sp| Space {
			id:     sp.id,
			name:   sp.name.clone(),
			color:  sp.color,
			on:     sp.id == s.space,
			locked: sp.locked,
			folded: sp.folded,
			tabs:   tabbar::tab_rows(app, sp.id)
				.into_iter()
				.map(|row| {
					let tab = &s.tabs[row.index];
					let run = s
						.pane(tab.focus)
						.filter(|p| p.busy())
						.and_then(|p| p.commands.running.as_ref())
						.map(|r| r.line.clone())
						.filter(|l| !l.is_empty());
					let runs = run.is_some();
					let mut sub = run.unwrap_or_else(|| {
						s.pane(tab.focused_leaf())
							.map_or_default(|p| s.place(p).label)
					});
					// A tab named after what it runs or where it is says it once.
					if sub == row.title {
						sub.clear();
					}
					let leaves = tab.root.leaves();
					let all = mark(s, &leaves);
					let chip = match leaves.len() {
						1 => all.clone(),
						_ if row.named => None,
						_ => mark(s, &[tab.focused_leaf()]),
					}
					.filter(|m| m.needs);
					let lead = match leaves.len() {
						1 => leaves.first().copied(),
						_ if row.named => None,
						_ => Some(tab.focused_leaf()),
					};
					let clock = lead
						.filter(|_| chip.is_none())
						.and_then(|p| s.pane(p))
						.and_then(Start::of);
					TabItem {
						sub,
						runs,
						mark: all,
						chip,
						clock,
						panes: panes_of(s, tab, &row),
						shot: if cards {
							app.thumbs
								.pane_painter(tab.id, tab.focus)
								.or_else(|| app.thumbs.painter(tab.id))
						} else {
							None
						},
						row,
					}
				})
				.collect(),
		})
		.collect();
	let mut top = Vec::new();
	for sp in &mut spaces {
		for mut tab in sp
			.tabs
			.extract_if(.., |t| t.mark.as_ref().is_some_and(|m| m.needs))
		{
			if !sp.on {
				tab.sub = if tab.sub.is_empty() {
					sp.name.clone()
				} else {
					format!("{} · {}", sp.name, tab.sub)
				};
			}
			top.push(tab);
		}
	}
	Sheet {
		who: who(app),
		host: host.map_or_default(|h| h.name.clone()),
		user: host
			.and_then(|h| h.link.identity.as_ref())
			.map(|i| format!("@{}", i.acting().user)),
		link: host.filter(|h| !h.is_local()).map(|h| {
			let (words, tone) = link(&h.link.state);
			(words, tone, h.link.state.describe())
		}),
		retry: host.is_some_and(|h| !h.is_local() && h.link.state.retryable()),
		top,
		spaces,
		parked: s.park().len(),
		carly: super::carly::offered(app),
		files: super::files::phone::drawer_meta(app),
		cards,
	}
}

/// The status chip of panes `leaves`: what needs you in them first (a
/// failure, then a question, a bell, a finish), else that one runs
/// something. Marks clear as their entries do, which viewing the pane does.
fn mark(s: &crate::session::Session, leaves: &[u64]) -> Option<Mark> {
	use crate::session::Alert;
	let rank = |a: &Alert| match a {
		Alert::Done(n) | Alert::Exited(n) if *n != 0 => 0,
		Alert::Failed => 0,
		Alert::Waiting => 1,
		Alert::Bell => 2,
		_ => 3,
	};
	let alert = leaves
		.iter()
		.filter_map(|&p| s.inbox.mark(p))
		.min_by_key(rank);
	let needs = |words: &str, tone| Some(Mark { words: words.to_owned(), tone, needs: true });
	match alert {
		Some(Alert::Done(n) | Alert::Exited(n)) if n != 0 => {
			needs(&tr!("phone.shell.exit_status", status = n), "bad")
		},
		Some(Alert::Failed) => needs(&tr!("phone.shell.mark_failed"), "bad"),
		Some(Alert::Waiting) => needs(&tr!("phone.shell.mark_waiting"), "pen"),
		Some(Alert::Bell) => needs(&tr!("phone.shell.mark_bell"), "warn"),
		Some(Alert::Done(_) | Alert::Exited(_) | Alert::Finished) => {
			needs(&tr!("phone.shell.mark_done"), "ok")
		},
		None if leaves.iter().any(|&p| s.pane(p).is_some_and(Pane::busy)) => Some(Mark {
			words: tr!("phone.shell.mark_running").into_owned(),
			tone:  "live",
			needs: false,
		}),
		None => None,
	}
}

/// Tab `tab`'s panes in reading order, when it is split (none otherwise),
/// but the focused one when `row` is titled after it: that row stands for it.
fn panes_of(s: &crate::session::Session, tab: &crate::session::Tab, row: &TabRow) -> Vec<PaneItem> {
	let leaves = tab.root.leaves();
	if leaves.len() < 2 {
		return Vec::new();
	}
	let lead = tab.focused_leaf();
	leaves
		.into_iter()
		.filter(|&id| row.named || id != lead)
		.filter_map(|id| s.pane(id))
		.map(|p| {
			let mark = mark(s, &[p.id]);
			PaneItem {
				id: p.id,
				label: p.label(),
				card: Card::of(s, p),
				on: p.id == tab.focus,
				clock: Start::of(p).filter(|_| mark.as_ref().is_none_or(|m| !m.needs)),
				mark,
			}
		})
		.collect()
}

/// Whether this window runs no programs of its own (the iOS app, or a
/// scenario's `phone no-host`): its sessions wait for a host.
pub(super) const fn hostless(app: &Tern) -> bool {
	HOSTLESS || app.phone_ui.bar.hostless
}

/// A remote host's connection in a word or two, and its tone (`phone.css`).
pub(super) fn link(state: &HostState) -> (std::borrow::Cow<'static, str>, &'static str) {
	match state {
		HostState::Connected => (tr!("phone.shell.connected"), "ok"),
		HostState::Connecting | HostState::Resuming => (tr!("phone.shell.connecting"), "wait"),
		HostState::Stalled | HostState::Reconnecting { .. } => {
			(tr!("phone.shell.reconnecting"), "wait")
		},
		HostState::Verify(_) => (tr!("phone.shell.verify_its_key"), "wait"),
		HostState::Failed(_) => (tr!("phone.shell.disconnected"), "bad"),
	}
}

/// The header and destinations stay mounted while search takes their place.
fn sync_drawer(app: &mut Tern) {
	let next = sheet(app);
	let ui = &mut app.ui;
	let avatar = slot(ui, "tn-dw-av");
	let card = slot(ui, "tn-dw-card");
	let handle = slot(ui, "tn-dw-handle");
	let retry_slot = slot(ui, "tn-dw-retry");
	let toggle = slot(ui, "tn-dw-look");
	let spaces = slot(ui, "tn-dw-spaces");
	let picture = &app.picture;
	let initial = &next.who.name;
	ui.memo::<Who, _>(avatar, (initial.clone(), next.who.picture), |ui, node| {
		ui.set_text(node, &hosts::initial(initial));
		ui.style(node)
			.set(P::BackgroundImage, stencil_kit::avatar_background(initial));
		ui.clear_painted(node);
		ui.remove_class(node, "has-img");
		picture.paint(ui, node);
	});
	ui.set_text(slot(ui, "tn-dw-host"), &next.host);
	ui.set_attr(card, "aria-label", tr!("phone.shell.host_card", host = &next.host));
	ui.set_attr(card, "title", tr!("phone.shell.hosts"));
	let user = next.user.as_deref();
	let link = next
		.link
		.as_ref()
		.map(|(words, tone, detail)| (words.as_ref(), *tone, detail.as_str()));
	ui!(patch ui, handle =>
		<span class="dw-handle">
			if let Some(user) = user {
				<span class="dw-user">{user}</span>
			}
			if let Some((words, tone, detail)) = link {
				<span class="dw-link" data-tone={tone} title={detail}>{words}</span>
			}
		</span>
	);
	let retry = next.retry;
	let host_name = next.host.as_str();
	ui!(patch ui, retry_slot =>
		<span class="dw-retry-at">
			if retry {
				<button class="dw-retry tp-press tp-btn" title={tr!("phone.shell.reconnect_to", host = host_name)}
					on:click={PhoneAction::RetryHost}>{tr!("phone.shell.retry")}</button>
			}
		</span>
	);
	ui.toggle_class(toggle, "on", next.cards);
	ui.set_attr(toggle, "aria-pressed", if next.cards { "true" } else { "false" });
	let look = if next.cards {
		tr!("phone.shell.show_tabs_as_a_list")
	} else {
		tr!("phone.shell.show_tabs_as_cards")
	};
	ui.set_attr(toggle, "aria-label", look.clone());
	ui.set_attr(toggle, "title", look);
	let cards = next.cards;
	ui!(patch ui, spaces =>
		<div class="dw-spaces" class:dw-cards={cards}>
			if !next.top.is_empty() {
				{|doc, parent| tab_list(doc, parent, &next.top, cards, true)}
			}
			for space in &next.spaces, key = space.id {
				<section class="dw-space" class:on={space.on} class:folded={space.folded}>
					<div class="dw-sh">
						<button class="dw-sn tp-press" data-tc={space.color.map(crate::session::TabColor::key)}
							aria-current={if space.on { "true" } else { "false" }}
							aria-expanded={if space.folded { "false" } else { "true" }}
							title={if space.folded { tr!("phone.shell.show_its_tabs") } else { tr!("phone.shell.fold_its_tabs") }}
							on:click={PhoneAction::Fold(space.id)}>
							<span class="tn-tc" aria-hidden="true"/>
							<span class="lbl">{space.name.as_str()}</span>
							<span class="meta">{space.tabs.len()}</span>
							<span class="dw-chev" aria-hidden="true"><i:chev/></span>
							if space.locked {
								<span class="dw-lock" title={tr!("phone.shell.locked")} aria-label={tr!("phone.shell.locked_2")}><i:lock/></span>
							}
						</button>
						<button class="icon-btn dw-smore tp-press tp-btn" aria-haspopup="dialog"
							aria-label={tr!("phone.shell.actions_for", name = &space.name)}
							title={tr!("phone.shell.actions_for", name = &space.name)}
							on:click={PhoneAction::SessionActions(space.id)}><i:more/></button>
						<button class="icon-btn dw-sadd tp-press tp-btn"
							aria-label={tr!("stage.tabrow.new_tab_in", name = &space.name)}
							title={tr!("stage.tabrow.new_tab_in", name = &space.name)}
							on:click={PhoneAction::NewTab(space.id)}><i:plus/></button>
					</div>
					if !space.folded {
						{|doc, parent| tab_list(doc, parent, &space.tabs, cards, false)}
					}
				</section>
			}
		</div>
	);
	ui.set_attr(slot(ui, "tn-dw-parked"), "hidden", next.parked == 0);
	ui.set_attr(slot(ui, "tn-dw-carly"), "hidden", !next.carly);
	ui.set_text(slot(ui, "tn-dw-count"), next.parked.format_into(&mut std::fmt::NumBuffer::new()));
	ui.set_text(slot(ui, "tn-dw-files"), next.files.as_deref().unwrap_or_default());
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Entry {
	Tab(u64),
	Pane(u64),
	Card(u64),
}

/// A split tab's siblings are independently swipeable rows. Keep their
/// wrappers and gesture leases while the title, chips or selection change.
fn tab_list(ui: &mut Document, parent: NodeId, tabs: &[TabItem], cards: bool, top: bool) -> NodeId {
	let list = ui!(retain ui, parent =>
		<div class="dw-tabs" class:dw-top={top} role="list"
			aria-label={top.then(|| tr!("phone.shell.needs_you"))}>
			if tabs.is_empty() {
				<div class="dw-none">{tr!("phone.shell.no_tabs")}</div>
			}
		</div>
	);
	let rows = tabs.iter().flat_map(|tab| {
		let id = tab.row.id;
		let entry = if cards {
			Entry::Card(id)
		} else {
			Entry::Tab(id)
		};
		let panes = if cards { &[][..] } else { tab.panes.as_slice() };
		std::iter::once((list, entry, (tab, None))).chain(
			panes
				.iter()
				.map(move |p| (list, Entry::Pane(p.id), (tab, Some(p)))),
		)
	});
	ui.reconcile_children(
		list,
		rows,
		|doc, parent, &entry, &(tab, pane)| {
			if let Entry::Card(_) = entry {
				let root = doc.create(Tag::Button);
				doc.append(parent, root);
				draw_card(doc, root, tab);
				return root;
			}
			let wrap = super::phone_swipe::wrap(doc, parent);
			let row = draw_row(doc, wrap, tab, pane);
			let id = tab.row.id;
			let pane = pane.map(|p| p.id);
			super::phone_swipe::actions(doc, wrap, row, vec![
				super::phone_swipe::Act::new(tr!("phone.shell.park"), "park", move |app| match pane {
					Some(id) => park_panes(app, &[id]),
					None => park_tab(app, id),
				}),
				super::phone_swipe::Act::new(tr!("phone.shell.close"), "close", move |app| {
					close_swiped(app, pane.map_or(Target::Tab(id), Target::Pane));
				}),
			]);
			wrap
		},
		|doc, root, entry, &(tab, pane)| match entry {
			Entry::Card(_) => draw_card(doc, root, tab),
			_ => {
				draw_row(doc, root, tab, pane);
			},
		},
	);
	list
}

fn draw_row(ui: &mut Document, wrap: NodeId, tab: &TabItem, pane: Option<&PaneItem>) -> NodeId {
	let row = &tab.row;
	let tone = tab.mark.as_ref().filter(|m| m.needs).map(|m| m.tone);
	let tab_id = row.id;
	if let Some(pane) = pane {
		let label = tr!("phone.shell.pane_of_tab", pane = &pane.label, tab = &row.title);
		let label = match &pane.mark {
			Some(m) => tr!("phone.shell.tab_status", label = &label, status = &m.words),
			None => label,
		};
		let last = tab.panes.last().is_some_and(|p| p.id == pane.id);
		return ui!(retain ui, wrap =>
			<button class="dw-pane tp-press ph-sw-row" class:on={pane.on && row.on} class:last={last}
				class:need={tone.is_some()} data-tone={tone} role="listitem" aria-label={label}
				on:click={PhoneAction::ShowPane(tab_id, pane.id)}>
				<span class="dw-dk" memo={pane.card}>
					{deck::IconStack(&Deck { cards: vec![pane.card], ..Deck::default() })}
				</span>
				<span class="dw-tt">{pane.label.as_str()}</span>
				if let Some(m) = pane.mark.as_ref().filter(|m| m.needs) {
					<span class="dw-mark" data-tone={m.tone}>{m.words.as_str()}</span>
				}
				if let Some(start) = pane.clock { {start} }
			</button>
		);
	}
	let sub = tab.sub.as_str();
	let mut label = if sub.is_empty() {
		row.title.clone()
	} else {
		tr!("phone.shell.tab_description", title = &row.title, sub = sub)
	};
	if let Some(m) = &tab.mark {
		label = tr!("phone.shell.tab_status", label = &label, status = &m.words);
	}
	if row.muted {
		label =
			tr!("phone.shell.tab_status", label = &label, status = &tr!("core.tabbar.alerts_off"));
	}
	ui!(retain ui, wrap =>
		<button class="dw-tab tp-press ph-sw-row" role="listitem" class:on={row.on}
			class:need={tone.is_some()} data-tone={tone} data-tc={row.color.map(|c| c.key())}
			aria-current={if row.on { "true" } else { "false" }} aria-label={label}
			on:click={PhoneAction::ShowTab(tab_id)}
			on:pointerdown={move |doc, ev| tab_hold(doc, ev, tab_id)}>
			<span class="dw-dk">{deck::IconStack(&row.deck)}</span>
			<span class="dw-tx">
				<span class="dw-tt">{row.title.as_str()}</span>
				<span class="dw-sub" class:run={tab.runs}>{sub}</span>
			</span>
			if row.muted { <span class="dw-mute" aria-hidden="true"><i:bell-off/></span> }
			<span class="tn-tc" aria-hidden="true"/>
			if let Some(m) = &tab.chip {
				<span class="dw-mark" data-tone={m.tone}>{m.words.as_str()}</span>
			}
			if let Some(start) = tab.clock { {start} }
		</button>
	)
}

fn tab_hold(doc: &mut Document, ev: &mut Event, tab: u64) {
	if ev.button == PointerButton::Secondary {
		ev.stop();
		let mut ev = ev.clone();
		super::defer(doc, move |app| {
			if let Some(index) = app.session.tab_index(tab) {
				tabbar::tab_press(app, index, &mut ev);
			}
		});
	}
}

/// The clock owns its timer. Pruning the row cancels it; closing the
/// drawer stops ticking, and the next presentation samples elapsed time.
impl PatchChild for Start {
	fn patch_child(self, doc: &mut Document, old: Option<NodeId>) -> Option<NodeId> {
		let clock = old.unwrap_or_else(|| {
			let clock = doc.create(Tag::Span);
			doc.add_class(clock, "dw-time");
			doc.set_attr(clock, "aria-hidden", "true");
			clock
		});
		self.tick(doc, clock);
		Some(clock)
	}
}

impl Start {
	fn tick(self, doc: &mut Document, clock: NodeId) {
		let elapsed = self.elapsed();
		doc.set_text(clock, &clock_text(elapsed));
		doc.debounce(clock, clock_next(elapsed), move |doc| {
			let drawer = slot(doc, "tn-drawer");
			if doc.has_class(drawer, "tn-dw") || doc.has_class(drawer, "ph-drag") {
				self.tick(doc, clock);
			}
		});
	}
}

/// A thumbnail is drawn directly on its keyed card. No DOM scan or
/// index-to-pane table is needed after a reorder.
fn draw_card(ui: &mut Document, root: NodeId, tab: &TabItem) {
	let row = &tab.row;
	let tab_id = row.id;
	let sub = tab.sub.as_str();
	let tone = tab.mark.as_ref().filter(|m| m.needs).map(|m| m.tone);
	let mut label = if let Some(m) = &tab.mark {
		tr!(
			"phone.shell.tab_description_with_status",
			title = &row.title,
			sub = sub,
			status = &m.words
		)
	} else {
		tr!("phone.shell.tab_description", title = &row.title, sub = sub)
	};
	if row.muted {
		label =
			tr!("phone.shell.tab_status", label = &label, status = &tr!("core.tabbar.alerts_off"));
	}
	let mut shot = NodeId::default();
	ui!(patch ui, root =>
		<button class="dw-tcard tp-press" class:on={row.on} data-tab={tab_id.to_string()}
			class:need={tone.is_some()} data-tone={tone} data-tc={row.color.map(|c| c.key())}
			aria-current={if row.on { "true" } else { "false" }}
			aria-label={label}
			on:click={PhoneAction::ShowTab(tab_id)}
			on:pointerdown={move |doc, ev| tab_hold(doc, ev, tab_id)}>
			<span ref={&mut shot} class="dw-shot" class:blank={tab.shot.is_none()}>
				<span class="dw-big">
					if tab.shot.is_none() { {deck::IconStack(&row.deck)} }
				</span>
				if let Some(m) = &tab.mark {
					<span class="dw-mark" data-tone={m.tone}>{m.words.as_str()}</span>
				}
			</span>
			<span class="dw-cap">
				<span class="dw-dk">{deck::IconStack(&row.deck)}</span>
				<span class="dw-tx">
					<span class="dw-tt">{row.title.as_str()}</span><span class="dw-sub">{sub}</span>
				</span>
				if row.muted { <span class="dw-mute" aria-hidden="true"><i:bell-off/></span> }
				if row.panes > 1 {
					<span class="dw-np" title={tr!("phone.shell.pane_count", count = row.panes)}>{row.panes}</span>
				}
			</span>
		</button>
	);
	if let Some(thumb) = &tab.shot {
		ui.set_painted(shot, Cover(thumb.clone()));
	} else {
		ui.clear_painted(shot);
	}
}

/// How much a card's picture is enlarged past fitting its width: it shows
/// the pane's top-left, readable, as a live card would (the Watch card's
/// too, [`super::phone_watch`]).
pub(super) const COVER_ZOOM: f32 = 1.6;

/// A card's picture: its tab's focused pane fitted to the card's width,
/// enlarged by [`COVER_ZOOM`] from its top-left and cropped to the card.
struct Cover(super::thumbs::Thumb);

impl stencil_ui::Painted for Cover {
	fn paint(&mut self, cx: &mut stencil_ui::PaintCx<'_>) {
		let card = cx.content;
		cx.scene.push_clip(card.raw(), stencil_ui::gfx::Radii::ZERO);
		cx.content = stencil_ui::PxRect::new(stencil_ui::gfx::Rect::from_origin_size(
			card.raw().origin(),
			card.raw().size() * COVER_ZOOM,
		));
		self.0.paint(cx);
		cx.content = card;
		cx.scene.pop_clip();
	}
}

/// The drawer's mounted parts (its search fills them).
pub(super) fn drawer_parts(app: &Tern) -> Drawer {
	Drawer {
		find:    slot(&app.ui, "tn-dw-find"),
		nav:     slot(&app.ui, "tn-dw-nav"),
		results: slot(&app.ui, "tn-dw-results"),
	}
}

/// Opens the drawer with its tabs as cards (Overview).
pub(super) fn show_cards(app: &mut Tern) {
	open(app);
	if !app.phone_ui.bar.cards {
		toggle_cards(app);
	}
}

/// Shows the drawer's tabs as cards, or as rows again: the shown tab's
/// picture is taken first, so its card shows it as it is now.
fn toggle_cards(app: &mut Tern) {
	app.phone_ui.bar.cards = !app.phone_ui.bar.cards;
	touch::haptic(app, Haptic::Selection);
	if app.phone_ui.bar.cards
		&& let Some((tab, panes)) = app.stage.laid().map(|(tab, panes)| (tab, panes.to_vec()))
	{
		super::thumbs::take(app, tab, &panes);
		// The still develops at the next paint: list it once it has.
		let root = slot(&app.ui, "tn-drawer");
		app.ui.after_for(root, 80.0, move |doc| {
			doc.emit(root, PhoneAction::RefreshCards);
		});
	}
	sync_drawer(app);
}

/// Folds session `id`'s tabs away in the drawer, or shows them.
fn fold(app: &mut Tern, id: u64) {
	let folded = app.session.space_of(id).is_some_and(|s| s.folded);
	app.session.set_folded(id, !folded);
	touch::haptic(app, Haptic::Selection);
	app.render();
}

/// Parks tab `id`'s panes (its row's swipe): they wait in Parked for
/// later, and the tab goes.
fn park_tab(app: &mut Tern, id: u64) {
	let Some(leaves) = app.session.tab_by_id(id).map(|t| t.root.leaves()) else {
		return;
	};
	park_panes(app, &leaves);
}

/// Parks `panes` (their row's swipe): they wait in Parked for later.
fn park_panes(app: &mut Tern, panes: &[u64]) {
	for &pane in panes {
		super::park::park(app, pane);
	}
	touch::haptic(app, Haptic::Light);
	app.render();
}

/// Closes `target` (its row's swipe), asking first when it runs something;
/// a locked session refuses.
fn close_swiped(app: &mut Tern, target: Target) {
	guard::close(app, target);
	app.render();
}

/// Closes the drawer on pane `pane` of tab `index`.
fn show_pane(app: &mut Tern, index: usize, pane: u64) {
	close(app);
	app.session.select_tab(index);
	app.session.focus(pane);
	app.render();
}

/// Closes the drawer on tab `index` (another session's switches to it).
fn show_tab(app: &mut Tern, index: usize) {
	close(app);
	app.session.select_tab(index);
	app.render();
}

/// Closes the drawer on a new tab in session `id`.
fn new_tab_in(app: &mut Tern, id: u64) {
	if app.session.space_of(id).is_none() {
		return;
	}
	close(app);
	if id != app.session.space {
		app.session.switch_space(id);
	}
	Command::NewTab.run(app);
}

/// Opens the drawer, or closes it when open.
fn toggle(app: &mut Tern) {
	if app.phone_ui.bar.open {
		close(app);
	} else {
		open(app);
	}
}

/// Android Back after transient dismissal: closes the open drawer, else
/// goes up a level of a child page ([`super::phone_nav::back`]), else (at
/// the pane's root) opens the drawer.
pub fn back(app: &mut Tern) -> bool {
	if !app.phone_ui.bar.on {
		return false;
	}
	app.phone_ui.bar.press = None;
	end_drag(app);
	if super::phone_hosts::is_open(app) {
		super::phone_hosts::close(app);
		return true;
	}
	if !app.phone_ui.bar.open && super::phone_nav::back(app) {
		return true;
	}
	toggle(app);
	true
}

/// Whether the drawer covers the panes.
pub const fn drawer_open(app: &Tern) -> bool {
	app.phone_ui.bar.open
}

/// Slides the drawer in, the keyboard in it; transient menus, the palette
/// and the inbox close.
pub fn open(app: &mut Tern) {
	if !app.phone_ui.bar.on || app.phone_ui.bar.open {
		return;
	}
	menus::close(app);
	palette::close(app);
	if inbox::is_open(app) {
		inbox::close(app);
	}
	sync_drawer(app);
	app.phone_ui.bar.prev = app
		.ui
		.focused()
		.filter(|&f| !within(app, f, slot(&app.ui, "tn-drawer")));
	set_open(app, true);
	let root = slot(&app.ui, "tn-drawer");
	app.ui.focus(root);
}

/// Slides the drawer out and gives the keyboard back to what had it.
pub fn close(app: &mut Tern) {
	if !app.phone_ui.bar.open {
		return;
	}
	super::phone_search::end(app);
	super::phone_swipe::close(app);
	set_open(app, false);
	let prev = app.phone_ui.bar.prev.take();
	stage::return_focus(app, prev);
}

/// Reveals the current session's head, then the selected tab, before the
/// drawer slides in, never on a live refresh: another view can have picked
/// them while it was closed.
fn reveal_tab(ui: &mut Document, root: NodeId) {
	for selector in [".dw-space.on .dw-sh", ".dw-tab.on, .dw-tcard.on"] {
		if let Some(&row) = ui
			.query_all_in(root, selector)
			.expect("drawer selection")
			.first()
		{
			ui.scroll_into_view_within(row, root, stencil_ui::ScrollBlock::Nearest);
		}
	}
}

/// Shows the drawer open or closed; a closed one hides from assistive tech
/// and the keyboard once it slid out of sight.
fn set_open(app: &mut Tern, open: bool) {
	app.phone_ui.bar.open = open;
	app.phone_ui.bar.seq = app.phone_ui.bar.seq.wrapping_add(1);
	stop_settling(app);
	let [root, scrim, win] = moving(app);
	let edge = slot(&app.ui, "tn-ph-edge");
	let menu = slot(&app.ui, "tn-ph-menu");
	let ui = &mut app.ui;
	// Only these four surfaces change. An ancestor state on <html> makes
	// the transcript participate in every drawer transition's restyle.
	for node in [win, root, scrim, edge] {
		ui.toggle_class(node, "tn-dw", open);
	}
	ui.set_attr(menu, "aria-expanded", if open { "true" } else { "false" });
	ui.set_attr(root, "aria-hidden", if open { "false" } else { "true" });
	// Modal only while open: closed, it keeps its box under the window card,
	// and a standing `aria-modal` read as an open sheet over the whole screen
	// (kit toasts hold while one covers their spot).
	ui.set_attr(root, "aria-modal", if open { "true" } else { "false" });
	if open {
		ui.remove_attr(root, "hidden");
		if app.phone_ui.bar.settle_ms == 0.0 {
			reveal_tab(ui, root);
		}
		return;
	}
	if ui
		.focused()
		.is_some_and(|f| f == root || ui.ancestors(f).any(|a| a == root))
	{
		ui.blur();
	}
	let seq = app.phone_ui.bar.seq;
	app.ui
		.after_for(root, SLIDE_MS.max(app.phone_ui.bar.settle_ms), move |doc| {
			doc.emit(root, PhoneAction::HideDrawer(seq));
		});
}

/// Whether `node` is `root` or inside it.
fn within(app: &Tern, node: NodeId, root: NodeId) -> bool {
	node == root || app.ui.ancestors(node).any(|a| a == root)
}

/// Closes the drawer and runs `command` (a row's).
fn run(app: &mut Tern, command: Command) {
	close(app);
	command.run(app);
}

// ------------------------------------------------------------------ dragging

/// The parts a drag moves: the drawer, the scrim, and the window's card.
fn moving(app: &Tern) -> [NodeId; 3] {
	[slot(&app.ui, "tn-drawer"), slot(&app.ui, "tn-ph-scrim"), slot(&app.ui, "tn-ph-win")]
}

/// A press on the edge strip: in a child page the page follows the
/// pointer off ([`super::phone_nav::edge_down`]); at the pane's root the
/// drawer follows it out.
fn edge_down(app: &mut Tern, ev: &mut Event) {
	if !app.phone_ui.bar.on || app.phone_ui.bar.open || ev.button != PointerButton::Primary {
		return;
	}
	if super::phone_nav::edge_down(app, ev) {
		return;
	}
	begin(app, 0.0, ev.x, ev.time);
}

/// The pointer moving on the edge strip: an edge pop's, else the drawer's.
fn edge_move(app: &mut Tern, ev: &Event, won: bool) {
	if !super::phone_nav::edge_move(app, ev) {
		press_move(app, ev.x, ev.time, won);
	}
}

/// The pointer let go of the edge strip: an edge pop's, else the drawer's.
fn edge_up(app: &mut Tern) {
	if !super::phone_nav::edge_up(app) {
		release(app);
	}
}

/// The system took the edge strip's pointer: an edge pop's, else the
/// drawer's.
fn edge_cancel(app: &mut Tern) {
	if !super::phone_nav::edge_cancel(app) {
		cancel(app);
	}
}

/// A press on the open drawer or the scrim: a drag once it travels sideways
/// toward the edge ([`press_move`]).
fn press(app: &mut Tern, button: PointerButton, x: f32, y: f32) {
	if app.phone_ui.bar.open && button == PointerButton::Primary {
		app.phone_ui.bar.press = Some(stencil_math::Vec2::new(x, y));
	}
}

/// The pointer moving after a press: follows a drag, or starts one once the
/// gesture arena gave the drawer or scrim (`data-gesture-drag="left"`) the
/// press, past the slop toward the edge.
fn press_move(app: &mut Tern, x: f32, time: f64, won: bool) {
	if app.phone_ui.bar.drag.is_some() {
		follow_drag(app, x, time);
		return;
	}
	let Some(at) = app.phone_ui.bar.press else {
		return;
	};
	if !won {
		return;
	}
	app.phone_ui.bar.press = None;
	begin(app, 1.0, x, time);
	if let Some(drag) = &mut app.phone_ui.bar.drag {
		drag.x0 = at.x;
	}
	follow_drag(app, x, time);
}

/// Starts a drag at `from` (how far out the drawer is).
fn begin(app: &mut Tern, from: f32, x: f32, time: f64) {
	stop_settling(app);
	sync_drawer(app);
	let root = slot(&app.ui, "tn-drawer");
	app.ui.remove_attr(root, "hidden");
	for node in moving(app) {
		app.ui.add_class(node, "ph-drag");
	}
	if !app.phone_ui.bar.open {
		reveal_tab(&mut app.ui, root);
	}
	let width = app.ui.rect(root).raw().w.max(1.0);
	app.phone_ui.bar.drag = Some(Drag::new(from, x, width, time));
}

/// Moves the drawer with the pointer at `x` (document time `t`).
fn follow_drag(app: &mut Tern, x: f32, t: f64) {
	let Some(mut drag) = app.phone_ui.bar.drag else {
		return;
	};
	drag.follow(x, t);
	app.phone_ui.bar.drag = Some(drag);
	let (at, width) = (drag.at, drag.width);
	let [root, scrim, win] = moving(app);
	let ui = &mut app.ui;
	// The window slides off the drawer as a card, shrinking and rounding;
	// the drawer comes from a little behind.
	ui.style(root)
		.set(P::Transform, Transform::translate_x((at - 1.0) * width * DEPTH));
	ui.style(scrim).set(P::Opacity, at);
	let scale = 1.0 - SHRINK * at;
	ui.style(win)
		.set(P::Transform, [Transform::translate_x(at * width), Transform::scale(scale)])
		.radius(ROUND * at);
}

/// The pointer let go: a drag settles open or closed (by speed past
/// [`FLING`], else by how far out it is) on a spring carrying the finger's
/// velocity ([`settle`]), with a light impact when it changed; a press that
/// never dragged is forgotten (a tap on the scrim closes on its click).
fn release(app: &mut Tern) {
	app.phone_ui.bar.press = None;
	let Some(drag) = app.phone_ui.bar.drag else {
		return;
	};
	let open = drag.settles_open(FLING);
	let changed = open != app.phone_ui.bar.open;
	settle(app, &drag, open);
	if changed {
		touch::haptic(app, Haptic::Light);
	}
}

/// Lands a released `drag` open or closed on a spring from where the finger
/// left the drawer, at the finger's speed: smooth, a little bounce on a hard
/// fling open (WWDC18 *Designing Fluid Interfaces*). The parts keep
/// `.ph-drag` (no CSS transition) while the spring runs, then rest on the
/// open state's own styles.
fn settle(app: &mut Tern, drag: &Drag, open_it: bool) {
	let to = if open_it { 1.0 } else { 0.0 };
	let x0 = f64::from(drag.at) - to;
	let width = drag.width.max(1.0);
	let v0 = f64::from(drag.speed()) * 1000.0 / f64::from(width);
	let springy = x0.abs() >= 1e-3 || v0.abs() >= 1e-2;
	let zeta = if open_it && v0 > HARD_FLING {
		FLING_ZETA
	} else {
		1.0
	};
	let spring = SpringParams::from_response(SETTLE_RESPONSE, zeta);
	let mut runs: [(Vec<_>, f64); 3] = Default::default();
	if springy {
		for (part, run) in runs.iter_mut().enumerate() {
			*run = fling::spring_frames_from(
				spring,
				DVec2::new(x0, 0.0),
				DVec2::new(v0, 0.0),
				SAMPLE_HZ,
				|o| {
					#[expect(clippy::cast_possible_truncation, reason = "a drawer's progress")]
					let at = (to + o.x) as f32;
					drawer_frame(part, at, width)
				},
			);
		}
	}
	let ms = runs[0].1;
	app.phone_ui.bar.settle_ms = ms;
	app.phone_ui.bar.drag = None;
	for node in moving(app) {
		app.ui
			.style(node)
			.clear(P::Transform)
			.clear(P::Opacity)
			.clear(P::BorderRadius);
	}
	match (open_it, app.phone_ui.bar.open) {
		(true, false) => open(app),
		(false, true) => close(app),
		// Slid back without changing: a closed drawer hides once it lands.
		(false, false) => set_open(app, false),
		(true, true) => stop_settling(app),
	}
	app.phone_ui.bar.settle_ms = 0.0;
	if !springy {
		for node in moving(app) {
			app.ui.remove_class(node, "ph-drag");
		}
		return;
	}
	let nodes = moving(app);
	for (node, (keys, ms)) in nodes.into_iter().zip(runs) {
		app.ui.add_class(node, "ph-drag");
		let anim = app
			.ui
			.animate(node, keys, timing(ms, TimingFunction::Linear, Fill::Backwards));
		app.phone_ui.bar.settling.push(anim);
	}
	let seq = app.phone_ui.bar.seq;
	let root = slot(&app.ui, "tn-drawer");
	app.ui.after_for(root, ms, move |doc| {
		doc.emit(root, PhoneAction::StopSettling(seq));
	});
}

/// One frame of a settling spring for part `part` of [`moving`] with the
/// drawer `at` of the way out (`width` px wide): the drawer from a little
/// behind, the scrim's shade, the window's card sliding off as it shrinks.
/// Driving only `transform` / `opacity` keeps all three surfaces on the
/// compositor value-slot fast path without re-recording `#tn-ph-win` per frame.
fn drawer_frame(part: usize, at: f32, width: f32) -> Keyframe {
	match part {
		0 => Keyframe::new().set(P::Transform, Transform::translate_x((at - 1.0) * width * DEPTH)),
		1 => Keyframe::new().set(P::Opacity, at.clamp(0.0, 1.0)),
		_ => {
			let scale = 1.0 - SHRINK * at;
			Keyframe::new()
				.set(P::Transform, [Transform::translate_x(at * width), Transform::scale(scale)])
		},
	}
}

/// Stops a settling spring: the parts rest on the open state's styles and
/// take their CSS transitions again.
fn stop_settling(app: &mut Tern) {
	let runs = std::mem::take(&mut app.phone_ui.bar.settling);
	if runs.is_empty() {
		return;
	}
	for anim in runs {
		app.ui.anim_cancel(anim);
	}
	if app.phone_ui.bar.drag.is_none() {
		for node in moving(app) {
			app.ui.remove_class(node, "ph-drag");
		}
	}
}

/// The system took the pointer: keep the state from before the drag, never
/// treat cancellation as a fling. Android may finish a Back gesture next.
fn cancel(app: &mut Tern) {
	app.phone_ui.bar.press = None;
	end_drag(app);
}

/// Ends a drag: the drawer and the rest let go of the pointer's offsets and
/// slide from there to where the open state puts them.
fn end_drag(app: &mut Tern) {
	if app.phone_ui.bar.drag.take().is_none() {
		return;
	}
	for node in moving(app) {
		app.ui.remove_class(node, "ph-drag");
		app.ui
			.style(node)
			.clear(P::Transform)
			.clear(P::Opacity)
			.clear(P::BorderRadius);
	}
	if !app.phone_ui.bar.open {
		// Slid back in without opening: out of sight again once it lands.
		set_open(app, false);
	}
}

// ------------------------------------------------------------------ automation

/// What the shell shows (automation state): `back` names the levels above
/// where the focused pane is, root first.
pub fn state(app: &Tern) -> Value {
	let back: Vec<String> = super::phone_nav::here(app)
		.into_iter()
		.map(|c| c.label)
		.collect();
	json!({
		"on": app.phone_ui.bar.on,
		"client": client(app),
		"desk": desk(app),
		"unfolded": unfolded(app),
		"drawer": app.phone_ui.bar.open,
		"back": back,
		"hello": greets(app),
		"connecting": super::link::cold_host(&app.session).filter(|_| greets(app)).map(|h| &h.name),
	})
}

/// The phone shell's world command (see `world`).
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Script {
	/// Makes the window a client that runs no programs of its own, as the
	/// iOS app is: until a host is added, it offers to connect one.
	#[op("phone no-host")]
	NoHost,
	/// Relaunches onto a saved remote host at the address (`user@name`): the
	/// host the window showed last, on its way back, as the iOS app's cold
	/// launch finds it (its welcome reconnects; no Add remote host dialog).
	/// `remote state` moves it on.
	#[op("phone returning {address}")]
	Returning(String),
	/// Makes the window's screen a large Android one (bare: on), or not: a
	/// tablet, an unfolded foldable or a monitor in desktop mode. Wider than
	/// the shell, the phone client there wears the desktop's sizes.
	#[op("phone large [{on}]")]
	Large(Option<OnOff>),
	/// Opens the demo computer, as Try a demo does, and waits for its shell's
	/// prompt.
	#[cfg(unix)]
	#[op("phone demo")]
	Demo,
	/// Makes the window's screen a foldable phone's opened up (bare: on), or
	/// not: there, under 960 px either way, the phone client takes the shell
	/// at any width.
	#[op("phone unfolded [{on}]")]
	Unfolded(Option<OnOff>),
	/// Shows iOS's drag handles at the ends of text a finger selects, as the
	/// iOS app does.
	#[op("phone handles")]
	Handles,
	/// Has the software keyboard up (bare: on), or not, as the host would
	/// say; `size` gives the window the room it leaves.
	#[op("phone keyboard [{on}]")]
	Keyboard(Option<OnOff>),
	/// Makes the window the phone client, as the iOS app is (bare: on), or
	/// not: at most 600 px wide, it takes the phone shell.
	///
	/// Last, so `phone no-host` is never read as a switch.
	#[op("phone [{on}]")]
	Phone(Option<OnOff>),
}

/// Whether the demo computer shows, its shells at their prompts.
#[cfg(all(native, unix))]
fn demo_ready(app: &Tern) -> bool {
	let id = app.session.current_host();
	app.session
		.host(id)
		.is_some_and(|host| host.link.state == crate::session::hosts::HostState::Connected)
		&& app.session.host_spec(id).is_some_and(|spec| spec.is_demo())
		&& super::world::ready(app)
}

impl Script {
	/// Runs it and settles.
	#[cfg(native)]
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		match self {
			Self::NoHost => app.phone_ui.bar.hostless = true,
			Self::Returning(address) => {
				app.session
					.stage_host(address)
					.map_err(CommandError::Failed)?;
			},
			#[cfg(unix)]
			Self::Demo => {
				Command::TryDemo.run(app);
				return Ok(Settle::Until { done: demo_ready, then: 450.0 });
			},
			Self::Large(on) => app.phone_ui.bar.large = on.is_none_or(OnOff::on),
			Self::Unfolded(on) => app.phone_ui.bar.unfolded = on.is_none_or(OnOff::on),
			Self::Handles => {
				let mut host = *app.ui.host_config();
				host.caps.selection_handles = stencil_ui::SelectionHandles::Lollipop;
				host.caps.edit_menus = true;
				app.ui.set_host_config(host);
			},

			Self::Keyboard(on) => {
				super::phone_sheet::set_keyboard(app, on.is_none_or(OnOff::on));
			},
			Self::Phone(on) => app.phone_ui.bar.client = on.is_none_or(OnOff::on),
		}
		app.render();
		Ok(Settle::After(450.0))
	}
}
