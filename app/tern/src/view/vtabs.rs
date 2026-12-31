//! Tab orientation (⇧⌘S, [`TabOrientation`]) and the vertical tab list.
//!
//! **The rule, per layout.** Horizontal puts the tabs along the top in the
//! layout's own tab bar: `#tabbar` (`tabbar`). Vertical puts every
//! session's tabs down the left edge, grouped by session in switcher order
//! (switching sessions never reorders them; the list scrolls to the active
//! row instead, [`reveal_active`]), each row a Deck icon (its tiles wearing
//! their panes' states), the title (a glint sweeping it while the pane it
//! names works, [`Deck::working`]), the shortcut where it fits and the color
//! label, with a filter at the foot. With remote hosts in the window the list
//! spans hosts: each remote host heads its sessions with its name and
//! connection — a steady dot while live, a shimmer while reconnecting, a
//! red dot and Retry once it gave up — and a press on the head opens the
//! host popover ([`super::hosts`]). This Mac's sessions come first, headed
//! by its name only while another host has sessions too (one still
//! connecting or failed leaves them unnamed). Float, tiles, studio and dock
//! get a vertical tab column of the list: `#sidebar` shown at the window's
//! left edge with only the list and the filter, the tab bar keeping its
//! tools (and the traffic lights) but not its tabs; studio adds a
//! Preferences gear before the filter. Rail's bar is already a column of
//! the current session's tabs: horizontal keeps it, vertical swaps it for
//! the grouped list in the same place and keeps the bar as the column's
//! head, one row under the traffic lights (account, session button, `+`,
//! Files, bell; no host button, as the host heads name it). The column can
//! auto-hide to a strip at the edge, which
//! ⌘B turns on and off (`super::sidebar`).
//!
//! **Grouping** ([`TabGrouping`], the button at the filter's end, Settings
//! and the palette): the list groups by session, or by git remote, directory
//! or status ([`crate::session::grouping`]). Those are derived, so the
//! session's own actions are off there: dragging tabs and heads, `+`,
//! dropping a pane on a head and ⌥↑↓.
//!
//! **Sorting** ([`TabSorting`], in the same places): each group's tabs keep
//! their sessions' order, or go by status or title; sorted, a tab is dragged
//! to another session or out of the window, but not among its own.
//!
//! A tab whose group, status or title changes moves by itself in a list that
//! goes by it, so it moves only once the change held for [`HOLD_MS`] (a title
//! a program keeps animating moves nothing), and never under the pointer, the
//! keyboard focus or a menu ([`arrange`]).
//!
//! The filter fuzzy-matches titles (kit `fuzzy`) and marks the hits with a
//! tint, never a heavier weight, so matched text keeps its width. Groups
//! without hits hide; a folded group with hits opens while filtering.
//! ↵ in the filter opens the first hit, Esc clears it (then returns to the
//! terminal).
//!
//! A press on another session's row switches to it, unless
//! [`crate::settings::CrossSessionClick::Stay`] holds it: then the row
//! flashes and the current session stays; a double click still switches.
//! Dragging a row moves its tab within its session's group or onto another
//! session's on the same host, and dragging a
//! group's head moves the whole session among its host's: the switcher
//! order, which restarts keep ([`super::tabdrag`]). ⌥↑↓ on a focused head
//! moves its session too. Grouped by session, a pane dropped on the list's
//! empty space gets a new tab in the session it was dropped on ([`landing`]).
//!
//! Switching animates FLIP-style: every tab measures where it was, the
//! chrome switches, and each tab travels from its old place into its new
//! one on `transform` and `opacity`.
//!
//! The list re-lays out with motion: when filtering, folding or tabs
//! coming and going change it,
//! the rows and group heads that stay slide to their new places
//! ([`SETTLE_MS`], ease-out, no overshoot), rows that go fade out where
//! they were ([`FADE_OUT_MS`], on a layer over the list, `.tn-vt-ghosts`)
//! and rows that come fade in ([`FADE_IN_MS`]) as the others slide past.

use std::{
	cmp::Ordering,
	collections::{HashMap, HashSet},
};

use stencil_files::sort::natural_cmp;
use stencil_kit::{
	FieldAction, FieldHandle, ListboxRow, Menu, MenuItem, NavGroup, NavGroupAction, NavGroupHandle,
	SearchField,
	motion::{FlipMotion, Keyframe, OUT, flip, timing},
};
use stencil_ui::{
	Document, Event, EventKind, ExitTransition, InlineStyle, Key, NodeId, PointerButton,
	ScrollBlock, ScrollPhase, Sheet, Tag, TimerId,
	anim::Fill,
	css::{Keyword, Property, Transform},
	gfx::{Rect, Vec2},
	ui,
};
use tern_icons::Icon;

use super::{
	Tern,
	deck::Deck,
	panedrag,
	reactive::{self, Change, Phase, Reaction},
	tabbar,
	tabdrag::{self, List},
	tabrow,
};

/// Exists while the list consumes vertical wheels for tab navigation.
#[derive(Default)]
struct WheelTabs {
	travel:   f32,
	switched: bool,
}

/// What a mounted group is.
struct Mounted(GroupKey);

pub(in crate::view) fn install(app: &mut Tern) {
	reactive::install::<Vtabs>(&mut app.ui, app.vtabs.list, ());
}

impl Reaction for Vtabs {
	type Props = ();

	const PHASE: Phase = Phase::Layout;
	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("tn-vtabs", &tabbar::TABS));
	const SKINS: &'static [Sheet] = &[super::hosts::HOSTS];

	fn react(app: &mut Tern, _: NodeId, _: &(), _: Change) {
		sync(app);
	}
}
use crate::{
	limits::Limits,
	program,
	session::{
		Session, Tab, TabColor,
		grouping::{GroupKey, SideGroup, TabStatus},
		hosts::{self, HostId, HostState, host_of},
	},
	settings::{Layout, TabGrouping, TabOrientation, TabSorting},
};

/// FLIP travel duration (ms).
const TRAVEL_MS: f64 = 460.0;
/// Stagger between traveling tabs (ms).
const STAGGER_MS: f64 = 16.0;
/// How long rows and heads take to slide to their new places when the list
/// changes (ms).
const SETTLE_MS: f64 = 300.0;
/// How long a row that goes takes to fade out (ms).
const FADE_OUT_MS: f64 = 90.0;
/// How long a row that comes takes to fade in (ms).
const FADE_IN_MS: f64 = 120.0;
/// How long a tab holds a new group, status or title before its row moves
/// (ms): an approval given at once doesn't bounce the row to Blocked and back.
const HOLD_MS: f64 = 600.0;

/// Vertical travel (CSS px) one trackpad gesture over the list gathers
/// before it switches tab
/// ([`Settings::wheel_tabs`](crate::settings::Settings)).
const WHEEL_STEP: f32 = 24.0;

/// Borrowed by the retained row for one layout pass.
struct Row {
	/// Tab id.
	tab:    u64,
	/// Title.
	title:  String,
	/// Its color label.
	color:  Option<TabColor>,
	/// Its resource limits (a gauge shows while it has any).
	limits: Limits,
	/// Its alerts are muted (a crossed bell shows).
	muted:  bool,
	/// Filter hits in the title.
	hits:   Vec<usize>,
	/// The active tab of the current session.
	on:     bool,
	/// Picked with other tabs ([`tabbar::picked`]).
	picked: bool,
	/// Its deck.
	deck:   Deck,
	/// Its title is a name ([`tabbar::tab_name`]): its `title` heads its
	/// blocks with it ([`tabbar::tooltip`]).
	named:  bool,
	/// Its blocks' labels ([`Session::tab_labels`]): its `title`'s lines.
	labels: Vec<String>,
	/// Its place among the numbered tabs ([`Session::numbered_tabs`]: what
	/// its shortcut and number pick); `None` for a tab they leave out
	/// (another session's, unless the numbers run through every session).
	nth:    Option<usize>,
	/// Its second line.
	line:   Option<tabrow::Line>,
	/// Its session's name, where its group doesn't say it; empty where it or
	/// the title does, or the window has one session.
	from:   String,
}

/// One host's head ([`heads`]).
struct Head {
	/// The host.
	host:  HostId,
	/// Its name.
	name:  String,
	/// Its connection.
	state: HostState,
	/// It is this machine.
	local: bool,
}

/// One group.
struct Group {
	/// What it is.
	key:     GroupKey,
	/// Its head's icon.
	icon:    Option<Icon>,
	/// Its name.
	name:    String,
	/// Its color label (session groups only).
	color:   Option<TabColor>,
	/// What its name abbreviates.
	full:    Option<String>,
	/// The current session, or the group holding the active tab.
	current: bool,
	/// Its tabs (matching the filter).
	rows:    Vec<Row>,
	/// All its tabs, filter aside.
	total:   usize,
	/// Folded unless a filter temporarily opens it.
	folded:  bool,
}

/// Sidebar tab navigation, filtering and wheel gestures.
#[derive(Default)]
pub struct Vtabs {
	/// The list owns keyboard navigation, drag and row reconciliation.
	list:  NodeId,
	/// Holds the filter row and, above it, the Restart to update and Send to
	/// cloud buttons.
	foot:  NodeId,
	/// The field's kit handle supplies value, focus and clear.
	field: Option<FieldHandle>,
	/// Where each tab is listed, while the list derives it.
	shown: HashMap<u64, Listed>,
	/// What `shown` is arranged by.
	by:    (TabGrouping, TabSorting),
	/// Lists the tabs again once a waiting change may show.
	timer: Option<TimerId>,
}

/// What a row goes by, which takes on a change once it held for [`HOLD_MS`].
struct Held<T> {
	shown: T,
	/// What it is since, and when that came (`ui.now`).
	next:  Option<(T, f64)>,
}

impl<T: PartialEq> Held<T> {
	const fn new(shown: T) -> Self {
		Self { shown, next: None }
	}

	/// Takes in that it is `new` at `now`, to show unless `pinned`. While a
	/// change waits, how long it has yet to hold (ms).
	fn update(&mut self, new: T, now: f64, pinned: bool) -> Option<f64> {
		let next = self.next.take();
		if self.shown == new {
			return None;
		}
		let since = next
			.filter(|(next, _)| *next == new)
			.map_or(now, |(_, since)| since);
		let left = since + HOLD_MS - now;
		if left <= 0.0 && !pinned {
			self.shown = new;
			return None;
		}
		self.next = Some((new, since));
		Some(left)
	}
}

/// What a tab is sorted by in its group ([`TabSorting`]).
#[derive(PartialEq)]
enum SortKey {
	/// Its place in its session.
	Own,
	Status(TabStatus),
	/// Its title past the glyph a program animates ([`program::past_glyph`]).
	Title(String),
}

impl SortKey {
	fn cmp(&self, other: &Self) -> Ordering {
		match (self, other) {
			(Self::Status(a), Self::Status(b)) => a.cmp(b),
			(Self::Title(a), Self::Title(b)) => natural_cmp(a.as_bytes(), b.as_bytes()),
			_ => Ordering::Equal,
		}
	}
}

/// A tab's place in a list that is grouped or sorted.
struct Listed {
	/// The group it is listed in.
	group:  Held<GroupKey>,
	/// What sorts it there. Held apart: a title a program keeps changing
	/// doesn't keep its tab from another group.
	sort:   Held<SortKey>,
	/// That group is a guess, its remote still to be read
	/// ([`Session::group_unread`]).
	unread: bool,
}

impl Listed {
	/// Whether the row is to move.
	const fn waits(&self) -> bool {
		self.group.next.is_some() || self.sort.next.is_some()
	}
}

/// What a tab's row shows of it.
struct Face {
	deck:  Deck,
	/// Its title.
	title: String,
	/// The title is a name ([`tabbar::tab_name`]).
	named: bool,
}

impl Face {
	/// Tab `tab`'s. A plugin's `tern.chrome.tab_title` titles it where it
	/// gives one.
	fn of(s: &Session, plugins: &crate::plugins::Window, tab: &Tab) -> Self {
		let deck = Deck::of(s, tab);
		let name = tabbar::tab_name(s, plugins, tab);
		let named = name.is_some();
		let title = name.unwrap_or_else(|| {
			if s.settings.layout == Layout::Studio {
				s.tab_caption(tab)
			} else {
				s.tab_title(tab)
			}
		});
		let title = deck.beside(title);
		Self { deck, title, named }
	}
}

/// Mounts the list host into the sidebar.
pub fn mount_list(app: &mut Tern, side: NodeId) {
	let ui = &mut app.ui;
	let list = ui!(retain ui, side => <nav class="tn-vt" aria-label={stencil_i18n::tr!("core.vtabs.tabs_by_session")}/>);
	tabrow::listen(ui, list);
	ui.on_event(list, EventKind::KeyDown, move |doc, ev| {
		list_key(doc, list, ev);
	});
	let ghosts = ui!(retain ui, side => <div class="tn-vt tn-vt-ghosts" aria-hidden="true"/>);
	ui.attach_component_sheets(ghosts, "tn-vt-ghosts", &[tabbar::TABS]);
	tabdrag::attach(ui, list, List::Vertical);
	panedrag::attach_empty(ui, list, landing);
	ui.on_event(list, EventKind::Wheel, wheel);
	// The changes held back while the list was pointed at show together.
	for kind in [EventKind::PointerLeave, EventKind::FocusOut] {
		ui.on_event(list, kind, |doc, _| {
			super::defer_tracked(doc, let_go);
		});
	}
	app.vtabs.list = list;
}

/// Something that held rows where they were went (the pointer, the focus, a
/// menu, a drag): lists again the tabs whose change waits.
pub fn let_go(app: &mut Tern) {
	if app.vtabs.shown.values().any(Listed::waits) {
		sync(app);
	}
}

/// Where `pane` dropped at `ev` on the list's empty space lands: the session
/// around the pointer, else (between sessions, below the last) the nearest
/// one above on the pane's host, as a pane cannot move to another. Nowhere
/// while the list is grouped another way: its groups are no sessions.
fn landing(doc: &Document, ev: &Event, pane: u64) -> Option<panedrag::Landing> {
	let list = ev.current;
	let entry = doc
		.inclusive_ancestors(ev.target)
		.find(|&n| doc.parent(n) == Some(list));
	let (space, group) = match entry {
		Some(entry) => sessions(doc, list).find(|(_, group)| group.root == entry),
		None => sessions(doc, list)
			.filter(|&(space, group)| {
				let at = doc.rect_now(group.root).raw();
				// The filter hides groups without hits: they have no box.
				host_of(space) == host_of(pane) && at.h > 0.0 && at.y <= ev.y
			})
			.last(),
	}?;
	Some(panedrag::Landing { space: Some(space), lit: Some(group.head) })
}

/// The sidebar's foot. Restart to update and Send to cloud go above its
/// filter row, so the filter doesn't move when they appear.
pub const fn foot(app: &Tern) -> NodeId {
	app.vtabs.foot
}

/// Mounts the filter row into the sidebar: the field, and a Preferences
/// gear before it that only the studio layout shows. Returns the field's
/// place in the row.
pub fn mount_filter(app: &mut Tern, side: NodeId) -> NodeId {
	let ui = &mut app.ui;
	let mut field_slot = None;
	let foot = ui!(retain ui, side => <div class="tn-vt-foot"/>);
	let root = ui!(retain ui, foot =>
		<div class="tn-vt-find">
			<button class="icon-btn tn-vt-gear" title={super::commands::Command::Preferences.title()} aria-label={stencil_i18n::tr!("core.vtabs.preferences")}
				on:click={|doc, _| super::defer(doc, |app| super::prefs::open(app, None))}><i:gear/></button>
			<span ref={&mut field_slot} class="tn-vt-q"/>
			<button class="icon-btn tn-vt-by" title={stencil_i18n::tr!("core.vtabs.group_and_sort_side_tabs")} aria-label={stencil_i18n::tr!("core.vtabs.group_and_sort_side_tabs")} aria-haspopup="menu"
				on:click={|doc, ev| {
					let button = ev.current;
					super::defer(doc, move |app| {
						let items = arrange_items(app);
						super::menus::toggle_above(app, button, Menu::default().items(items), false);
					});
				}}><i:list-tree/></button>
		</div>
	);
	ui.attach_component_sheets(foot, "tn-vt-foot", &[tabbar::TABS]);
	ui.attach_component_sheets(root, "tn-vt-find", &[tabbar::TABS]);
	let field_host = field_slot.expect("mounted filter field slot");
	let search = SearchField::default()
		.placeholder(stencil_i18n::tr!("core.vtabs.filter_tabs"))
		.label(stencil_i18n::tr!("core.vtabs.filter_tabs"))
		.host_escape(true);
	let search = ui.mount_component::<SearchField>(field_host, search);
	let field = ui
		.component_state::<SearchField>(search)
		.expect("tab filter")
		.field();
	ui.on_action::<FieldAction>(field.root, |doc, act| {
		if matches!(act, FieldAction::Input(_)) {
			super::defer(doc, sync);
			return true;
		}
		false
	});
	ui.on_event(field.input, EventKind::KeyDown, |doc, ev| {
		let key = ev.key;
		if matches!(key, Some(Key::Enter | Key::Escape)) {
			ev.prevent();
			ev.stop();
			super::defer(doc, move |app| filter_key(app, key));
		}
	});
	app.vtabs.field = Some(field);
	app.vtabs.foot = foot;
	field_host
}

/// With [`Settings::wheel_tabs`](crate::settings::Settings) on, a wheel
/// over the list selects the next or previous listed tab (down: next)
/// instead of scrolling it, wrapping. A mouse wheel moves one tab a notch;
/// a trackpad gesture moves one tab once it travels [`WHEEL_STEP`], and its
/// coast none, so a swipe never skips tabs. Sideways travel scrolls as ever.
fn wheel(doc: &mut Document, ev: &mut Event) {
	let Some(gesture) = doc.state_mut::<WheelTabs>(ev.current) else {
		return;
	};
	if ev.precise && ev.phase == ScrollPhase::Began {
		*gesture = WheelTabs::default();
	}
	let d = ev.delta;
	if d.y.abs() <= d.x.abs() {
		return;
	}
	// Consume every vertical sample, including the motion before the
	// threshold and the coast after the switch, before default scrolling.
	ev.prevent();
	if ev.momentum != ScrollPhase::None {
		return;
	}
	let step = if ev.precise {
		if gesture.switched {
			return;
		}
		gesture.travel += d.y;
		if gesture.travel.abs() < WHEEL_STEP {
			return;
		}
		// Without phases (most Linux and Windows trackpads) each further
		// `WHEEL_STEP` moves on.
		gesture.switched = ev.phase != ScrollPhase::None;
		std::mem::take(&mut gesture.travel)
	} else {
		d.y
	};
	super::defer(doc, move |app| wheel_step(app, step));
}

fn wheel_step(app: &mut Tern, step: f32) {
	let listed: Vec<usize> = listed_indices(app).collect();
	let Some(n) = isize::try_from(listed.len()).ok().filter(|&n| n > 0) else {
		return;
	};
	let at = listed.iter().position(|&i| i == app.session.nav.active);
	let to = match at.and_then(|a| isize::try_from(a).ok()) {
		Some(from) => (from + if step > 0.0 { 1 } else { -1 }).rem_euclid(n),
		None if step > 0.0 => 0,
		None => n - 1,
	};
	let Some(&index) = usize::try_from(to).ok().and_then(|to| listed.get(to)) else {
		return;
	};
	app.session.select_tab(index);
	app.render();
}

/// `.tn-vt`, the list host.
pub const fn list(app: &Tern) -> NodeId {
	app.vtabs.list
}

/// Whether the list keeps tabs in their sessions' own order, which dragging
/// among them and Move up and down change: it does unless it is grouped
/// another way or sorted.
pub fn ordered(app: &Tern) -> bool {
	let settings = &app.session.settings;
	!vertical(app)
		|| settings.tab_grouping == TabGrouping::Session && settings.tab_sorting == TabSorting::Manual
}

/// Groups the side tabs by `by`.
pub fn group_by(app: &mut Tern, by: TabGrouping) {
	if app.session.settings.tab_grouping == by {
		return;
	}
	tabdrag::cancel(app);
	app.session.settings.tab_grouping = by;
	app.session.save_settings();
	app.render();
}

/// Sorts each group's side tabs by `by`.
pub fn sort_by(app: &mut Tern, by: TabSorting) {
	if app.session.settings.tab_sorting == by {
		return;
	}
	tabdrag::cancel(app);
	app.session.settings.tab_sorting = by;
	app.session.save_settings();
	app.render();
}

/// The menu of how the list is arranged.
fn arrange_items(app: &Tern) -> Vec<MenuItem> {
	let settings = &app.session.settings;
	let (group, sort) = (settings.tab_grouping, settings.tab_sorting);
	let mut items = vec![MenuItem::section(stencil_i18n::tr!("files_carly.explorer.group_by"))];
	items.extend(TabGrouping::ALL.into_iter().map(|to| {
		MenuItem::new(to.localized_label())
			.radio(to == group)
			.on_click(move |doc: &mut Document| super::defer(doc, move |app| group_by(app, to)))
	}));
	items.push(MenuItem::separator());
	items.push(MenuItem::section(stencil_i18n::tr!("files_carly.files_menu.sort_by")));
	items.extend(TabSorting::ALL.into_iter().map(|to| {
		MenuItem::new(to.localized_label())
			.radio(to == sort)
			.on_click(move |doc: &mut Document| super::defer(doc, move |app| sort_by(app, to)))
	}));
	items
}

/// Iterate the live kit slots, never an independently ordered node table.
fn mounted(ui: &Document, list: NodeId) -> impl Iterator<Item = (&GroupKey, NavGroupHandle)> + '_ {
	ui.children(list).iter().filter_map(|&node| {
		Some((&ui.state::<Mounted>(node)?.0, *ui.component_state::<NavGroup>(node)?))
	})
}

/// The mounted groups that are sessions, by space id.
fn sessions(ui: &Document, list: NodeId) -> impl Iterator<Item = (u64, NavGroupHandle)> + '_ {
	mounted(ui, list).filter_map(|(key, h)| Some((key.session()?, h)))
}

fn group_rows(ui: &Document, group: NavGroupHandle) -> impl Iterator<Item = (u64, NodeId)> + '_ {
	ui.children(group.items)
		.iter()
		.filter_map(|&node| Some((tabrow::id(ui, node)?, node)))
}

fn rows(app: &Tern) -> impl Iterator<Item = (u64, NodeId)> + '_ {
	mounted(&app.ui, list(app)).flat_map(|(_, handle)| group_rows(&app.ui, handle))
}

fn listed_indices(app: &Tern) -> impl Iterator<Item = usize> + '_ {
	mounted(&app.ui, list(app))
		.filter(|(_, h)| !h.collapsed(&app.ui))
		.flat_map(|(_, h)| group_rows(&app.ui, h))
		.filter_map(|(id, _)| app.session.tab_index(id))
}

/// Session `space`'s tabs in the order their rows show, but those in folded
/// groups.
pub fn listed_in(app: &Tern, space: u64) -> Vec<u64> {
	listed_indices(app)
		.map(|i| &app.session.tabs[i])
		.filter(|tab| tab.space == space)
		.map(|tab| tab.id)
		.collect()
}

/// The tab `step` places along from the active one, wrapping, among the
/// current session's or, `across`, all of them: in the order the side tabs
/// show them, filter and folds aside.
pub fn cycled(app: &Tern, step: isize, across: bool) -> Option<usize> {
	let s = &app.session;
	if ordered(app) {
		return if across {
			s.cycled_tab_across(step)
		} else {
			s.cycled_tab(step)
		};
	}
	let tabs: Vec<usize> = arranged(s, &app.vtabs)
		.into_iter()
		.flat_map(|group| group.tabs)
		.filter(|&i| across || s.tabs[i].space == s.space)
		.collect();
	s.along(&tabs, step)
}

/// Activates the tab [`cycled`] names.
pub fn cycle(app: &mut Tern, step: isize, across: bool) {
	if let Some(index) = cycled(app, step, across) {
		app.session.select_tab(index);
	}
}

/// The list's groups, filter aside.
pub fn keys(app: &Tern) -> Vec<GroupKey> {
	if app.session.settings.tab_grouping == TabGrouping::Session {
		let spaces = app.session.spaces.iter();
		return spaces.map(|sp| GroupKey::Session(sp.id)).collect();
	}
	let mut keys: Vec<GroupKey> = Vec::new();
	for Listed { group, .. } in app.vtabs.shown.values() {
		if !keys.contains(&group.shown) {
			keys.push(group.shown.clone());
		}
	}
	keys
}

/// Session `space`'s mounted group; none while the list is grouped another
/// way, as for everything here that goes by session.
pub fn group(app: &Tern, space: u64) -> Option<NavGroupHandle> {
	sessions(&app.ui, list(app)).find_map(|(id, h)| (id == space).then_some(h))
}

fn group_head(app: &Tern, key: &GroupKey) -> Option<NodeId> {
	mounted(&app.ui, list(app)).find_map(|(k, h)| (k == key).then_some(h.head))
}

/// Mounted tab rows in a session, in drag order.
pub fn rows_of(app: &Tern, space: u64) -> Vec<(u64, NodeId)> {
	sessions(&app.ui, list(app))
		.filter(|(id, _)| *id == space)
		.flat_map(|(_, h)| group_rows(&app.ui, h))
		.collect()
}

/// Mounted session groups on one host, in drag order.
pub fn groups_of(app: &Tern, host: HostId) -> Vec<(u64, NodeId)> {
	sessions(&app.ui, list(app))
		.filter_map(|(space, h)| (host_of(space) == host).then_some((space, h.root)))
		.collect()
}

/// The session whose group shows at `at` (window px), and the group's head.
/// Heads and rows still moving to a new place count where they show, but
/// for a held tab's.
pub fn group_at(app: &Tern, at: Vec2) -> Option<(u64, NodeId)> {
	let (ui, list) = (&app.ui, list(app));
	if !ui.rect_now(list).raw().contains(at) {
		return None;
	}
	let shows = |node| ui.rect_now(node).raw().contains(at);
	sessions(ui, list)
		.find(|&(_, h)| {
			shows(h.head)
				|| !h.collapsed(ui)
					&& group_rows(ui, h).any(|(_, row)| !ui.has_class(row, "lifted") && shows(row))
		})
		.or_else(|| sessions(ui, list).find(|(_, h)| shows(h.root)))
		.map(|(space, h)| (space, h.head))
}

/// The sidebar row for a tab, if visible in the current filter.
pub fn row(app: &Tern, tab: u64) -> Option<NodeId> {
	rows(app).find_map(|(id, node)| (id == tab).then_some(node))
}

/// Whether the vertical list shows: vertical tabs, but never under the phone
/// shell, whose tabs run along its bottom bar.
pub fn vertical(app: &Tern) -> bool {
	app.session.settings.tabs == TabOrientation::Vertical && !super::phone::on(app)
}

/// Whether the tabs run down a column (the vertical list, rail's bar), where
/// a tab moves up and down instead of left and right.
pub fn column(app: &Tern) -> bool {
	vertical(app) || super::shell::layout(app) == Some(Layout::Rail)
}

/// The host heads, in host order: every remote host's (one connecting or
/// failed still shows its state and Retry), and this machine's only while
/// another host has sessions; sessions all on this machine go unnamed.
fn heads(s: &Session) -> Vec<Head> {
	s.hosts()
		.iter()
		.filter(|h| s.named(h))
		.map(|h| Head {
			host:  h.id,
			name:  h.name.clone(),
			state: h.link.state.clone(),
			local: h.is_local(),
		})
		.collect()
}

/// Where each tab is listed ([`Vtabs::shown`]): where it belongs, but a
/// change waits until it held for [`HOLD_MS`] and until nothing the user is
/// about to act on would move. A remote read for the first time shows at once.
fn arrange(app: &mut Tern, faces: &HashMap<u64, Face>) {
	let list = list(app);
	let timer = app.vtabs.timer.take();
	if let Some(timer) = timer {
		app.ui.cancel_timer_for(list, timer);
	}
	let s = &app.session;
	let by = (s.settings.tab_grouping, s.settings.tab_sorting);
	let mut before = std::mem::take(&mut app.vtabs.shown);
	if std::mem::replace(&mut app.vtabs.by, by) != by {
		before.clear();
	}
	if by == (TabGrouping::Session, TabSorting::Manual) {
		return;
	}
	let held = super::menus::is_open(app)
		|| tabdrag::lifted(app)
		|| app.ui.hovered_within(list).is_some()
		|| app.ui.focused_within(list).is_some();
	let now = app.ui.now;
	let mut wait: Option<f64> = None;
	let mut look_in = |left: Option<f64>| {
		// What holds a row longer says when it goes ([`let_go`]).
		let left = left.filter(|&left| left > 0.0);
		wait = wait.into_iter().chain(left).reduce(f64::min);
	};
	for tab in &s.tabs {
		let (key, unread) = (s.group_key(tab), s.group_unread(tab));
		let sort = match by.1 {
			TabSorting::Manual => SortKey::Own,
			TabSorting::Status => SortKey::Status(s.tab_status(tab)),
			TabSorting::Name => SortKey::Title(program::past_glyph(&faces[&tab.id].title).to_owned()),
		};
		let listed = match before.remove(&tab.id) {
			Some(mut was) => {
				if unread {
					// It moved to a directory not read yet.
					was.group.next = None;
				} else if was.unread {
					was.group = Held::new(key);
				} else {
					look_in(was.group.update(key, now, held));
				}
				was.unread &= unread;
				look_in(was.sort.update(sort, now, held));
				was
			},
			None => Listed { group: Held::new(key), sort: Held::new(sort), unread },
		};
		app.vtabs.shown.insert(tab.id, listed);
	}
	app.vtabs.timer = wait.map(|ms| {
		app.ui.after_for(list, ms, |doc| {
			super::defer(doc, |app| {
				app.vtabs.timer = None;
				sync(app);
			});
		})
	});
}

/// The session's groups with the tabs listed in each, in the list's order:
/// where [`arrange`] listed them, unless the grouping or sorting changed
/// since.
fn arranged(s: &Session, vtabs: &Vtabs) -> Vec<SideGroup> {
	let current = vtabs.by == (s.settings.tab_grouping, s.settings.tab_sorting);
	let listed = |tab: &Tab| vtabs.shown.get(&tab.id).filter(|_| current);
	let mut groups = s.side_groups(|tab| {
		listed(tab).map_or_else(|| s.group_key(tab), |listed| listed.group.shown.clone())
	});
	let sort = |i: usize| listed(&s.tabs[i]).map(|listed| &listed.sort.shown);
	for group in &mut groups {
		// Stable: equals keep their sessions' order.
		group.tabs.sort_by(|&a, &b| match (sort(a), sort(b)) {
			(Some(a), Some(b)) => a.cmp(b),
			// One not listed yet goes last.
			(a, b) => b.is_some().cmp(&a.is_some()),
		});
	}
	groups
}

/// The groups for the session and `query`, in the list's order
/// ([`Session::side_groups`]): the order stays put as sessions are
/// switched. `faces`: every tab's. `picked`: the tabs picked together
/// ([`tabbar::picked`]). `vtabs`: where the tabs are listed ([`arranged`]).
fn groups(
	s: &Session,
	mut faces: HashMap<u64, Face>,
	query: &str,
	picked: &[u64],
	vtabs: &Vtabs,
) -> Vec<Group> {
	// The numbers follow the sessions' order in every grouping: a shortcut
	// keeps its tab when a status moves the row.
	let numbers: HashMap<usize, usize> = s
		.numbered_tabs()
		.into_iter()
		.enumerate()
		.map(|(nth, i)| (i, nth))
		.collect();
	arranged(s, vtabs)
		.into_iter()
		.filter_map(|group| {
			let session = group.key.session();
			let total = group.tabs.len();
			let shown = |i: usize| s.tabs[i].space == s.space && i == s.nav.active;
			let current =
				session.map_or_else(|| group.tabs.iter().any(|&i| shown(i)), |space| space == s.space);
			let rows: Vec<Row> = group
				.tabs
				.into_iter()
				.filter_map(|i| {
					let tab = &s.tabs[i];
					let Face { deck, title, named } = faces.remove(&tab.id)?;
					let option = ListboxRow { label: title, ..ListboxRow::default() };
					let hits = option.matches(query)?.hits;
					let line = tabrow::Line::of(s, &deck);
					let from = if session.is_none() && s.spaces.len() > 1 {
						s.space_of(tab.space)
							.filter(|sp| sp.name != option.label)
							.map_or_default(|sp| sp.name.clone())
					} else {
						String::new()
					};
					Some(Row {
						tab: tab.id,
						title: option.label,
						color: tab.color,
						limits: tab.limits,
						muted: s.inbox.muted(tab.id),
						hits,
						on: shown(i),
						picked: picked.contains(&tab.id),
						deck,
						named,
						labels: s.tab_labels(tab),
						nth: numbers.get(&i).copied(),
						line,
						from,
					})
				})
				.collect();
			let color = session
				.and_then(|space| s.space_of(space))
				.and_then(|sp| sp.color);
			let keep = query.is_empty() || !rows.is_empty();
			keep.then(|| Group {
				folded: query.is_empty() && s.group_folded(&group.key),
				key: group.key,
				icon: group.icon,
				name: group.name,
				color,
				full: group.full,
				current,
				rows,
				total,
			})
		})
		.collect()
}

/// Patch the list from the session. Only the live boxes needed for a
/// transition survive from the previous layout, and only for this pass.
fn sync(app: &mut Tern) {
	let _span = tracing::trace_span!("vertical_tabs").entered();
	let list = list(app);
	let vertical = vertical(app);
	if vertical && app.session.settings.wheel_tabs {
		if app.ui.state::<WheelTabs>(list).is_none() {
			app.ui.set_state(list, WheelTabs::default());
		}
	} else {
		app.ui.take_state::<WheelTabs>(list);
	}
	let html = app.ui.root();
	let was_vertical = app.ui.has_class(html, "tabs-v");
	if vertical && app.ui.has_class(html, "tabs-h") {
		app.ui.add_class(list, "turn");
	}
	app.ui.toggle_class(html, "tabs-v", vertical);
	app.ui.toggle_class(html, "tabs-h", !vertical);
	if was_vertical != vertical {
		// Toggle Sidebar claims its keys only with a tab column.
		super::keys::refresh_editor_keys(app);
	}
	if !vertical {
		return;
	}
	let input = app.vtabs.field.expect("mounted tab filter").input;
	let label = if app.session.settings.tab_grouping == TabGrouping::Session {
		stencil_i18n::tr!("core.vtabs.tabs_by_session")
	} else {
		stencil_i18n::tr!("core.tabbar.tabs")
	};
	app.ui.patch_attr(list, "aria-label", label);
	app.session.watch_remotes();
	let faces = app
		.session
		.tabs
		.iter()
		.map(|tab| (tab.id, Face::of(&app.session, &app.plugins, tab)))
		.collect();
	arrange(app, &faces);
	let query = app.ui.input_value(input).trim();
	let mut groups = groups(&app.session, faces, query, &tabbar::picked(app), &app.vtabs);
	let heads = heads(&app.session);
	let empty = groups.is_empty().then(|| {
		if query.is_empty() {
			stencil_i18n::tr!("core.vtabs.no_tabs")
		} else {
			stencil_i18n::tr!("core.vtabs.no_tabs_match_value1", value1 = query).into()
		}
	});
	let old = rows(app).find_map(|(id, node)| app.ui.has_class(node, "on").then_some(id));
	let active = groups
		.iter()
		.flat_map(|g| &g.rows)
		.find(|r| r.on)
		.map(|r| r.tab);
	let selected = !was_vertical || old != active;
	if was_vertical
		&& selected
		&& let Some(group) = groups.iter_mut().find(|g| g.current)
		&& app.session.group_folded(&group.key)
	{
		app.session
			.fold_groups(std::slice::from_ref(&group.key), false);
		group.folded = false;
	}
	let held = app
		.ui
		.focused()
		.filter(|&f| app.ui.inclusive_ancestors(f).any(|n| n == list));
	let held_tab = held.and_then(|node| tabrow::id(&app.ui, node));
	// Geometry reads are for motion, not for deciding what to patch. No
	// synchronous layout on a title, focus or output update in place.
	let moving = was_vertical
		&& (!mounted(&app.ui, list)
			.map(|(key, h)| (key, h.collapsed(&app.ui), group_rows(&app.ui, h).count()))
			.eq(groups.iter().map(|g| (&g.key, g.folded, g.rows.len())))
			|| !rows(app)
				.map(|(id, _)| id)
				.eq(groups.iter().flat_map(|g| g.rows.iter().map(|r| r.tab)))
			|| app.ui.children(list).len()
				!= heads.len() + groups.len() + usize::from(empty.is_some()));
	let was = moving.then(|| {
		// Where each part shows, off its place where a drag that just
		// dropped left it ([`tabdrag::shift`]).
		let zoom = app.ui.zoom_of(list);
		let mut was = HashMap::new();
		for (key, node) in parts(app) {
			let at = tabdrag::shift(app, node);
			let shown = Vec2::new(zoom.window(at.x), zoom.window(at.y));
			was.insert(key, app.ui.rect(node).raw() + shown);
		}
		lift(app, &groups, &was);
		was
	});
	render(&mut app.ui, list, &heads, &groups, empty.as_deref());
	let items = list_items(&app.ui, list);
	let active_row = active
		.and_then(|id| row(app, id))
		.filter(|n| items.contains(n));
	let cursor = held
		.filter(|n| items.contains(n))
		.or_else(|| {
			held_tab
				.and_then(|t| row(app, t))
				.filter(|n| items.contains(n))
		})
		.or(active_row)
		.or_else(|| items.first().copied());
	for node in items {
		app.ui
			.patch_attr(node, "tabindex", if Some(node) == cursor { "0" } else { "-1" });
	}
	if held.is_some()
		&& held != cursor
		&& let Some(to) = cursor
	{
		stencil_kit::focus::focus(&mut app.ui, to);
	}
	if selected && let Some(group) = groups.iter().find(|g| g.current) {
		for node in [group_head(app, &group.key), active_row]
			.into_iter()
			.flatten()
		{
			app.ui.scroll_into_view(node, ScrollBlock::Nearest);
		}
	}
	if let Some(was) = was {
		let zoom = app.ui.current_zoom(list);
		let local = |r: Rect| Rect::from_origin_size(r.origin() / zoom, r.size() / zoom);
		let motion = FlipMotion::Eased(timing(SETTLE_MS, OUT, Fill::Backwards));
		let fade_in = timing(FADE_IN_MS, OUT, Fill::Backwards);
		for (key, node) in parts(app) {
			let to = local(app.ui.rect(node).raw());
			if let Some(&from) = was.get(&key) {
				if let Some((_, ms)) = motion.play(&mut app.ui, node, local(from), to) {
					tabdrag::carries(app, node, ms);
				}
			} else {
				flip(&mut app.ui, node, to, to, 0.0, fade_in);
			}
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Part {
	Row(u64),
	Head(GroupKey),
}

fn parts(app: &Tern) -> Vec<(Part, NodeId)> {
	mounted(&app.ui, list(app))
		.flat_map(|(key, group)| {
			std::iter::once((Part::Head(key.clone()), group.head))
				.chain(group_rows(&app.ui, group).map(|(id, node)| (Part::Row(id), node)))
		})
		.collect()
}

/// Rows that leave the filter or close finish their fade in the sidebar's
/// overlay. Move a surviving row clear of a disappearing parent before its
/// key changes destination.
fn lift(app: &mut Tern, groups: &[Group], was: &HashMap<Part, Rect>) {
	let list = list(app);
	let side = app.ui.parent(list).expect("tab sidebar");
	let layer = app
		.ui
		.children(side)
		.iter()
		.copied()
		.find(|&node| app.ui.has_class(node, "tn-vt-ghosts"))
		.expect("mounted tab exits");
	let origin = app.ui.rect(layer).raw();
	let zoom = app.ui.zoom_of(layer);
	let stays: HashSet<_> = groups
		.iter()
		.flat_map(|g| g.rows.iter().map(|r| r.tab))
		.collect();
	let old = mounted(&app.ui, list)
		.map(|(key, h)| (!groups.iter().any(|g| g.key == *key), h))
		.collect::<Vec<_>>();
	for (removed, group) in old {
		for (tab, node) in group_rows(&app.ui, group).collect::<Vec<_>>() {
			if stays.contains(&tab) {
				if removed {
					app.ui.append(list, node);
				}
				continue;
			}
			let r = was[&Part::Row(tab)];
			if r.h <= 0.0 {
				continue;
			}
			let ui = &mut app.ui;
			ui.append(layer, node);
			ui.set_style(
				node,
				InlineStyle::new()
					.with(Property::Position, Keyword::Absolute)
					.with(Property::Left, zoom.local(r.x - origin.x))
					.with(Property::Top, zoom.local(r.y - origin.y))
					.with(Property::Width, zoom.local(r.w))
					.with(Property::Height, zoom.local(r.h)),
			);
			ui.exit_node(node, ExitTransition::fade(FADE_OUT_MS));
		}
	}
}

#[derive(PartialEq, Eq, Hash)]
enum ListKey {
	Host(HostId),
	Group(GroupKey),
	Empty,
}

enum Entry<'a> {
	Host(&'a Head),
	Group(&'a Group),
	Empty(&'a str),
}

fn render(ui: &mut Document, list: NodeId, heads: &[Head], groups: &[Group], empty: Option<&str>) {
	// A connecting or failed host has a heading even with no sessions.
	let mut entries = Vec::with_capacity(groups.len() + heads.len() + usize::from(empty.is_some()));
	let mut next = 0;
	for group in groups {
		let host = group.key.host();
		if let Some(at) = heads[next..].iter().position(|h| h.host == host) {
			for head in &heads[next..=next + at] {
				entries.push((list, ListKey::Host(head.host), Entry::Host(head)));
			}
			next += at + 1;
		}
		entries.push((list, ListKey::Group(group.key.clone()), Entry::Group(group)));
	}
	for head in &heads[next..] {
		entries.push((list, ListKey::Host(head.host), Entry::Host(head)));
	}
	if let Some(text) = empty {
		entries.push((list, ListKey::Empty, Entry::Empty(text)));
	}
	ui.reconcile_children(
		list,
		entries,
		|ui, parent, _, entry| {
			let root = if let Entry::Group(group) = entry {
				mount_group(ui, parent, group)
			} else {
				let root = ui.create(Tag::Div);
				ui.append(parent, root);
				root
			};
			patch_entry(ui, root, entry);
			root
		},
		|ui, root, _, entry| patch_entry(ui, root, entry),
	);
	// A single key domain spans every group's items slot. Moves preserve
	// row focus, pointer capture, title ink and the tile stack.
	let destinations = mounted(ui, list)
		.zip(groups)
		.map(|((_, h), group)| (h.items, group))
		.collect::<Vec<_>>();
	let tabs = destinations
		.into_iter()
		.flat_map(|(items, group)| group.rows.iter().map(move |row| (items, row.tab, row)));
	ui.reconcile_children(
		list,
		tabs,
		|doc, parent, &tab, row| {
			let root = tabrow::mount(doc, parent, tab, List::Vertical);
			patch_row(doc, root, row);
			root
		},
		|doc, root, _, row| patch_row(doc, root, row),
	);
}

fn patch_row(doc: &mut Document, root: NodeId, row: &Row) {
	tabrow::patch(doc, root, tabrow::Row {
		tab:     row.tab,
		title:   &row.title,
		named:   row.named,
		labels:  &row.labels,
		color:   row.color,
		limits:  &row.limits,
		muted:   row.muted,
		deck:    &row.deck,
		on:      row.on,
		picked:  row.picked,
		nth:     row.nth,
		content: tabrow::Content::Vertical {
			hits: &row.hits,
			line: row.line.as_ref(),
			from: &row.from,
		},
	});
}

fn mount_group(ui: &mut Document, parent: NodeId, group: &Group) -> NodeId {
	if let Some(space) = group.key.session() {
		return mount_session(ui, parent, group, space);
	}
	let mut head = NavGroup::default().label(&group.name);
	if let Some(icon) = group.icon {
		head = head.icon(icon);
	}
	let h = head.mount(ui, parent);
	ui.set_state(h.root, Mounted(group.key.clone()));
	ui.attach_component_sheets(h.items, "tn-vt-items", &[tabbar::TABS]);
	let key = group.key.clone();
	ui.on_action::<NavGroupAction>(h.root, move |doc, action| {
		if let NavGroupAction::Toggle(folded) = *action {
			let key = key.clone();
			super::defer(doc, move |app| {
				app.session.fold_groups(&[key], folded);
				app.render();
			});
		}
		true
	});
	ui.on_event(h.head, EventKind::PointerDown, |doc, ev| {
		// Not a session's menu: what the list is arranged by is what a derived
		// group has to offer.
		if ev.button == PointerButton::Secondary {
			ev.prevent();
			ev.stop();
			let (x, y) = (ev.x, ev.y);
			super::defer(doc, move |app| {
				let items = arrange_items(app);
				super::menus::open_at(app, x, y, items);
			});
		}
	});
	h.root
}

fn mount_session(ui: &mut Document, parent: NodeId, group: &Group, space: u64) -> NodeId {
	let h = NavGroup::default()
		.label(&group.name)
		.action((
			Icon::Plus,
			&stencil_i18n::tr!("core.vtabs.new_tab"),
			&stencil_i18n::tr!("core.vtabs.new_tab_in_this_session"),
		))
		.mount(ui, parent);
	let dot = ui.create(Tag::Span);
	ui.add_class(dot, "tn-tc");
	ui.set_attr(dot, "part", "tc");
	ui.set_attr(dot, "aria-hidden", "true");
	ui.insert_before(h.head, dot, Some(h.label));
	ui.set_state(h.root, Mounted(group.key.clone()));
	ui.attach_component_sheets(h.items, "tn-vt-items", &[tabbar::TABS]);
	ui.on_action::<NavGroupAction>(h.root, move |doc, action| {
		let action = *action;
		super::defer(doc, move |app| match action {
			NavGroupAction::Action => {
				// The shown session keeps its active tab: switching back to
				// the tab it was last left on would start the new tab in that
				// tab's directory instead of the focused pane's.
				if space != app.session.space {
					app.session.switch_space(space);
				}
				if space == app.session.space {
					super::commands::Command::NewTab.run(app);
				}
			},
			NavGroupAction::Toggle(folded) => app.session.set_folded(space, folded),
		});
		true
	});
	panedrag::attach_space(ui, h.head, Some(space));
	let head = h.head;
	ui.on_event(h.head, EventKind::PointerDown, move |doc, ev| {
		// The secondary button opens the session's menu (a ⌃-click stays
		// the head's fold); the document's press handler would close it as
		// a press outside.
		if ev.button == PointerButton::Secondary {
			ev.prevent();
			ev.stop();
			let (x, y) = (ev.x, ev.y);
			super::defer(doc, move |app| super::menus::session_menu(app, space, head, x, y));
			return;
		}
		let event = ev.clone();
		super::defer(doc, move |app| tabdrag::arm_session(app, space, &event));
	});
	h.root
}

fn patch_entry(ui: &mut Document, root: NodeId, entry: &Entry<'_>) {
	match entry {
		Entry::Group(group) => {
			let h = *ui.component_state::<NavGroup>(root).expect("session group");
			ui.toggle_class(root, "g-sp-cur", group.current);
			ui.toggle_class(root, "g-sp", !group.current);
			match group.color {
				Some(color) => ui.patch_attr(root, "data-sc-g", color.key()),
				None => ui.remove_attr(root, "data-sc-g"),
			}
			tabbar::color(ui, h.head, group.color);
			if ui.text_content(h.label) != group.name {
				ui.set_text(h.label, &group.name);
			}
			if let Some(full) = &group.full {
				ui.add_class(root, "g-path");
				ui.patch_attr(h.head, "title", full);
			}
			h.set_count(ui, group.total);
			h.set_collapsed(ui, group.folded);
			ui!(patch ui, h.items =>
				<div>
					if group.rows.is_empty() {
						<div class="tn-vt-none">{stencil_i18n::tr!("core.vtabs.no_tabs")}</div>
					}
				</div>
			);
		},
		Entry::Host(head) => patch_head(ui, root, head),
		Entry::Empty(text) => {
			ui!(patch ui, root => <div class="tn-vt-none">{*text}</div>);
		},
	}
}

/// The list's keyboard items in order: host names, group heads and rows
/// that show.
fn list_items(ui: &Document, list: NodeId) -> Vec<NodeId> {
	let mut out = Vec::new();
	let mut stack: Vec<NodeId> = ui.children(list).iter().rev().copied().collect();
	while let Some(n) = stack.pop() {
		if ui.has_class(n, "nav-row")
			|| ui.has_class(n, "nav-head")
			|| ui.has_class(n, "tn-vt-host-name")
		{
			out.push(n);
			continue;
		}
		// A folded group's rows are not shown.
		if ui.has_class(n, "nav-items") && ui.parent(n).is_some_and(|g| ui.has_class(g, "collapsed"))
		{
			continue;
		}
		stack.extend(ui.children(n).iter().rev().copied());
	}
	out
}

/// Focuses the active tab's row (else the list's first item).
pub fn focus_list(app: &mut Tern) {
	let list = app.vtabs.list;
	let items = list_items(&app.ui, list);
	let to = app
		.session
		.tab()
		.map(|t| t.id)
		.and_then(|t| row(app, t))
		.or_else(|| items.first().copied());
	if let Some(to) = to {
		stencil_kit::focus::focus(&mut app.ui, to);
	}
	// An auto-hidden column slides out while focus is in it.
	super::sidebar::sync(app);
}

/// The list's keys: ↑↓ Home End move between its items (the moved-to one
/// becomes the Tab stop), ⌥↑↓ on a session's head moves the session up or
/// down among its host's, Esc puts back a tab or session being dragged,
/// else returns to the terminal. A row's ↵ / Space opens its tab (its own
/// handler).
fn list_key(doc: &mut Document, list: NodeId, ev: &mut Event) {
	let m = ev.mods;
	if m.alt && !(m.primary || m.secondary || m.shift) {
		let step = match ev.key {
			Some(Key::Up) => Some(-1),
			Some(Key::Down) => Some(1),
			_ => None,
		};
		if let Some(step) = step
			&& let Some(focused) = doc.focused()
			&& doc.has_class(focused, "nav-head")
		{
			ev.prevent();
			ev.stop();
			super::defer(doc, move |app| {
				move_session_key(app, step, focused);
			});
			return;
		}
	}
	if m.primary || m.secondary || m.alt {
		return;
	}
	if ev.key == Some(Key::Escape) {
		ev.prevent();
		ev.stop();
		super::defer(doc, |app| {
			// A press on a head or row focused it: its drag goes back first.
			if tabdrag::cancel(app) {
				return;
			}
			app.ui.blur();
			super::stage::focus_grid(app);
		});
		return;
	}
	let items = list_items(doc, list);
	let Some(focused) = doc.focused().filter(|f| items.contains(f)) else {
		return;
	};
	let Some(at) = items.iter().position(|&n| n == focused) else {
		return;
	};
	let Some(next) = stencil_kit::list_jump(ev, at, items.len(), stencil_kit::ListboxQuery::Empty)
	else {
		return;
	};
	ev.prevent();
	ev.stop();
	for &i in &items {
		doc.patch_attr(i, "tabindex", if i == items[next] { "0" } else { "-1" });
	}
	stencil_kit::focus::focus(doc, items[next]);
}

/// ⌥↑ / ⌥↓ with a session's head focused: moves the session one place up
/// or down among its host's (wrapping), keeping its head focused.
fn move_session_key(app: &mut Tern, step: isize, focused: NodeId) {
	let Some(space) =
		sessions(&app.ui, list(app)).find_map(|(space, h)| (h.head == focused).then_some(space))
	else {
		return;
	};
	app.session.move_space(space, step);
	app.render();
	let Some(head) = group(app, space).map(|h| h.head) else {
		return;
	};
	for i in list_items(&app.ui, app.vtabs.list) {
		app.ui
			.set_attr(i, "tabindex", if i == head { "0" } else { "-1" });
	}
	stencil_kit::focus::focus(&mut app.ui, head);
	app.ui.scroll_into_view(head, ScrollBlock::Nearest);
}

/// Host identity and focus survive connection and retry transitions.
fn patch_head(ui: &mut Document, root: NodeId, head: &Head) {
	let host = head.host;
	let (class, state) = match &head.state {
		HostState::Connected => ("tn-vt-host", String::new()),
		HostState::Connecting | HostState::Resuming | HostState::Reconnecting { .. } => {
			("tn-vt-host busy", head.state.describe())
		},
		HostState::Stalled => {
			("tn-vt-host busy", stencil_i18n::tr!("core.vtabs.no_answer").into_owned())
		},
		HostState::Verify(_) => {
			("tn-vt-host", stencil_i18n::tr!("core.vtabs.verify_its_key").into_owned())
		},
		HostState::Failed(_) => {
			("tn-vt-host failed", stencil_i18n::tr!("core.vtabs.disconnected").into_owned())
		},
	};
	let title = stencil_i18n::tr!(
		"core.vtabs.value1_value2_host_details",
		value1 = head.name.as_str(),
		value2 = stencil_i18n::Arg::display(&(head.state.describe()))
	);
	let mut dot = None;
	ui!(patch ui, root =>
		<div class={class}>
			<button class="tn-vt-host-name" title={title} aria-label={stencil_i18n::tr!("core.vtabs.host_value1", value1 = head.name.as_str())} aria-haspopup="dialog"
				on:click={move |doc, ev| {
					let r = doc.rect(ev.target).raw();
					super::defer(doc, move |app| super::hosts::open_popover(app, host, r.x, r.y + r.h + 4.0));
				}}>
				<span ref={&mut dot} aria-hidden="true"/>
				<span class="nm">{&head.name}</span>
			</button>
			if head.local && matches!(head.state, HostState::Connected) {
				<span class="tn-vt-local">
					<span class="tn-vt-host-st">{hosts::this_machine_label()}</span>
				</span>
			} else if !state.is_empty() {
				<span class="tn-vt-host-st">{state}</span>
			}
			if matches!(head.state, HostState::Failed(_)) {
				<button class="tn-vt-host-retry" title={stencil_i18n::tr!("core.vtabs.reconnect_to_value1", value1 = head.name.as_str())} aria-label={stencil_i18n::tr!("core.vtabs.retry")}
					on:click={move |doc, _| {
						super::defer(doc, move |app| {
							#[cfg(native)]
							app.session.retry_host(host);
							app.render();
						});
					}}><i:refresh/></button>
			}
		</div>
	);
	super::hosts::set_dot(ui, dot.expect("mounted host dot"), &head.state);
}

/// The filter's keys: ↵ opens the first hit, Esc clears (then leaves).
fn filter_key(app: &mut Tern, key: Option<Key>) {
	match key {
		Some(Key::Enter) => {
			let first = listed_indices(app).next();
			if let Some(index) = first {
				app.session.select_tab(index);
				app.render();
				super::stage::focus_grid(app);
			}
		},
		Some(Key::Escape) => {
			let input = app.vtabs.field.expect("mounted tab filter").input;
			if app.ui.input_value(input).is_empty() {
				app.ui.blur();
				super::stage::focus_grid(app);
			} else {
				if let Some(field) = app.vtabs.field {
					field.set_value(&mut app.ui, "");
				}
				sync(app);
			}
		},
		_ => {},
	}
}

/// Types `query` into the filter (automation).
pub fn set_filter(app: &mut Tern, query: &str) {
	if let Some(field) = app.vtabs.field {
		field.set_value(&mut app.ui, query);
	}
	sync(app);
}

/// Every visible tab element by tab id: the vertical rows, else the tab
/// bar's buttons.
fn tab_nodes(app: &Tern) -> Vec<(u64, NodeId)> {
	if vertical(app) {
		rows(app).collect()
	} else {
		super::tabbar::tab_nodes(app)
	}
}

/// Switches the orientation, the tabs traveling from their old places to
/// their new ones.
pub fn toggle(app: &mut Tern) {
	let mut from: Vec<(u64, Rect)> = Vec::new();
	for (tab, node) in tab_nodes(app) {
		let r = app.ui.rect(node).raw();
		if r.w > 0.0 && r.h > 0.0 {
			from.push((tab, r));
		}
	}
	let tabs = app.session.settings.tabs.toggled();
	app.session.set_tab_orientation(tabs);
	app.render();
	let mut delay = 0.0;
	for (tab, node) in tab_nodes(app) {
		let to = app.ui.rect(node).raw();
		if to.w <= 0.0 || to.h <= 0.0 {
			continue;
		}
		// The travel is in the tab's px, at the frame's zoom.
		let zoom = app.ui.zoom_of(node);
		let (d, fade) = from
			.iter()
			.find(|(t, _)| *t == tab)
			.map_or((Vec2::new(-16.0, 0.0), 0.0_f32), |(_, r)| (r.origin() - to.origin(), 0.55_f32));
		let (dx, dy) = (f64::from(zoom.local(d.x)), f64::from(zoom.local(d.y)));
		let keys = vec![
			Keyframe::new()
				.set(Property::Transform, Transform::translate(dx, dy))
				.set(Property::Opacity, fade),
			Keyframe::new()
				.set(Property::Transform, Transform::translate(0.0, 0.0))
				.set(Property::Opacity, 1.0_f32),
		];
		let mut t = timing(TRAVEL_MS, OUT, Fill::Backwards);
		t.delay = delay;
		app.ui.animate(node, keys, t);
		delay += STAGGER_MS;
	}
}

#[cfg(all(test, native))]
pub(in crate::view) mod tests {
	use std::path::PathBuf;

	use super::*;
	use crate::settings::Settings;

	/// A window with tabs down the side and a remote host that failed to
	/// connect, with no sessions there.
	fn app() -> (Tern, HostId) {
		let settings = Settings { tabs: TabOrientation::Vertical, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		let host = app.session.stage_host("me@devbox").expect("a host");
		app.session
			.set_host_state(host, HostState::Failed(String::from("timed out")));
		app.render();
		(app, host)
	}

	/// The host heads the list shows, by their names' labels.
	fn shown_heads(app: &Tern) -> Vec<String> {
		app.ui
			.query_all(".tn-vt-host-name")
			.expect("parses")
			.into_iter()
			.filter_map(|n| app.ui.attr(n, "aria-label")?.text().map(|t| t.into_owned()))
			.collect()
	}

	/// The Retry buttons the heads show.
	fn retries(app: &Tern) -> usize {
		app.ui.query_all(".tn-vt-host-retry").expect("parses").len()
	}

	#[test]
	fn a_failed_host_without_sessions_leaves_this_machine_unnamed() {
		let (app, host) = app();
		let remote = app.session.host(host).expect("the host").name.clone();
		assert_eq!(shown_heads(&app), [format!("Host {remote}")], "only the remote host's head");
		assert_eq!(retries(&app), 1, "its head offers Retry");
	}

	#[test]
	fn the_local_label_fits_in_full_or_disappears_without_shortening_the_name() {
		let settings = Settings { tabs: TabOrientation::Vertical, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1024.0, 600.0, 1.0);
		app.render();
		let head = Head {
			host:  hosts::LOCAL,
			name:  String::from("Workstation-MacBook-Pro"),
			state: HostState::Connected,
			local: true,
		};
		let ui = &mut app.ui;
		render(ui, app.vtabs.list, &[head], &[], None);
		let name = ui.query_all(".tn-vt-host-name .nm").expect("parses")[0];
		let label = ui.query_all(".tn-vt-host-st").expect("parses")[0];
		let slot = ui.parent(label).expect("local label slot");
		let sidebar = app.regions.sidebar;
		ui.style(sidebar).set(Property::Width, 400.0);
		ui.update(1000.0);

		// Measure the platform's label and font instead of assuming a particular
		// pixel width.
		let name_width = ui.rect(name).raw().w;
		let label_width = ui.rect(label).raw().w;
		let fit = (ui.rect(sidebar).raw().w - ui.rect(slot).raw().w + label_width).ceil();
		for (width, visible) in [(fit - 1.0, false), (fit, true)] {
			ui.style(sidebar).set(Property::Width, width);
			ui.update(ui.now + 16.0);
			assert_eq!(ui.rect(name).raw().w, name_width);
			let r = ui.rect(label).raw();
			assert_eq!(r.w, label_width);
			// Hit testing respects the clip, unlike the label's layout box.
			for x in [r.x + 0.5, r.x + r.w - 0.5] {
				let hit = ui.hit_test(x, r.y + r.h / 2.0);
				assert_eq!(hit == Some(label), visible, "label edge at {x} in {width}px sidebar");
			}
		}
	}

	#[test]
	fn a_long_host_name_keeps_retry_inside_the_column() {
		let settings = Settings { tabs: TabOrientation::Vertical, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1024.0, 600.0, 1.0);
		let host = app
			.session
			.stage_host("deploy@build-runner-eu-west-2.internal.example.com")
			.expect("a host");
		app.session
			.set_host_state(host, HostState::Failed(String::from("timed out")));
		app.render();
		app.ui.update(1000.0);
		let mut rect = |sel: &str| {
			let nodes = app.ui.query_all(sel).expect("parses");
			app.ui.rect(nodes[0]).raw()
		};
		let (head, retry) = (rect(".tn-vt-host"), rect(".tn-vt-host-retry"));
		assert!(retry.x + retry.w <= head.x + head.w, "Retry stays inside its head");
	}

	#[test]
	fn sessions_on_another_host_name_this_machine_first() {
		let (mut app, host) = app();
		app.session.set_host_state(host, HostState::Connected);
		app.session.new_space_on(host, Some(String::from("remote")));
		app.render();
		let local = app
			.session
			.host(hosts::LOCAL)
			.expect("this machine")
			.name
			.clone();
		let remote = app.session.host(host).expect("the host").name.clone();
		assert_eq!(shown_heads(&app), [format!("Host {local}"), format!("Host {remote}")]);
		assert_eq!(retries(&app), 0);
	}

	/// The activity lines the side tabs show, top to bottom.
	fn activity_lines(app: &Tern) -> Vec<String> {
		app.ui
			.query_all(".tn-vt .nav-row .act")
			.expect("parses")
			.into_iter()
			.map(|n| app.ui.text_content(n))
			.collect()
	}

	/// The focused pane's terminal now holds `output` as its program wrote it.
	fn print(app: &mut Tern, output: &[u8]) {
		let id = app.session.focus_id().expect("a pane");
		print_to(app, id, output);
	}

	/// Pane `id`'s terminal now holds `output` as its program wrote it.
	pub(in crate::view) fn print_to(app: &mut Tern, id: u64, output: &[u8]) {
		let mut screen = stencil_term::Screen::new(80, 24);
		screen.feed(output);
		let inbox = stencil_term::Inbox::new();
		let link = crate::session::tests::Played;
		let pane = app.session.pane_mut(id).expect("the pane");
		pane.term = Some(stencil_term::Terminal::remote(screen, link, &inbox));
		app.render();
	}

	/// The tab bar's tab's second line and its label.
	fn bar_tab(app: &Tern) -> (String, String) {
		let [(_, tab)] = super::super::tabbar::tab_nodes(app)[..] else {
			panic!("one tab in the bar")
		};
		let [sub] = app.ui.query_all_in(tab, ".sub").expect("parses")[..] else {
			panic!("one second line")
		};
		let label = app
			.ui
			.attr(tab, "aria-label")
			.and_then(|v| v.text().map(|t| t.into_owned()))
			.unwrap_or_default();
		(app.ui.text_content(sub), label)
	}

	/// With the setting on, an agent's side tab says under its name what it
	/// reports doing while it works or waits on you (its row and its label),
	/// and so does its Rail tab, but not a pill, which has no second line;
	/// off, or once the agent finishes, the row keeps its one line.
	#[test]
	fn an_agent_tab_says_what_it_is_doing_while_it_works_when_set() {
		let settings = Settings { tabs: TabOrientation::Vertical, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		// "Running the checkout tests"
		let working = b"\x1b]7501;state=working:app=omp:msg=UnVubmluZyB0aGUgY2hlY2tvdXQgdGVzdHM=\x07";
		print(&mut app, working);
		assert!(activity_lines(&app).is_empty(), "off by default");

		app.session.settings.tab_activity = true;
		app.render();
		assert_eq!(activity_lines(&app), ["Running the checkout tests"]);
		let rows = app.ui.query_all(".tn-vt .nav-row.act-on").expect("parses");
		let &[row] = rows.as_slice() else {
			panic!("one row says it, not {}", rows.len())
		};
		let spoken = app
			.ui
			.attr(row, "aria-label")
			.and_then(|v| v.text().map(|t| t.into_owned()));
		assert!(
			spoken
				.as_deref()
				.is_some_and(|s| s.ends_with(", Running the checkout tests")),
			"{spoken:?}"
		);

		// "Allow edit?"
		print(&mut app, b"\x1b]7501;state=blocked:kind=permission:app=omp:msg=QWxsb3cgZWRpdD8=\x07");
		assert_eq!(activity_lines(&app), ["Allow edit?"]);

		app.session.settings.tabs = TabOrientation::Horizontal;
		app.session.settings.layout = Layout::Rail;
		app.render();
		let (sub, label) = bar_tab(&app);
		assert_eq!(sub, "Allow edit?");
		assert!(label.ends_with(", Allow edit?"), "{label:?}");
		app.session.settings.layout = Layout::Float;
		app.render();
		let (sub, label) = bar_tab(&app);
		assert_ne!(sub, "Allow edit?", "a pill keeps its own line");
		assert!(!label.contains("Allow edit?"), "{label:?}");
		app.session.settings.tabs = TabOrientation::Vertical;

		// A background job's child record, reporting only its title
		// ("Build the docs"), over a root record that says nothing.
		print(
			&mut app,
			b"\x1b]7501;state=working:app=omp\x07\x1b]7501;id=jobs/1:state=working:title=QnVpbGQgdGhlIGRvY3M=\x07",
		);
		assert_eq!(activity_lines(&app), ["Build the docs"]);

		print(&mut app, b"\x1b]7501;state=done:app=omp:msg=RG9uZQ==\x07");
		assert!(activity_lines(&app).is_empty(), "a finished agent is not doing anything");
		assert!(
			app.ui
				.query_all(".tn-vt .nav-row.act-on")
				.expect("parses")
				.is_empty()
		);
	}

	/// omp reports that it works without saying at what; the step on its
	/// working row, over its composer, stands in under the tab's name. The
	/// row's default label and a step left up while it waits do not, and
	/// text it does report comes first.
	#[test]
	fn a_silent_omp_tab_says_the_step_over_its_composer() {
		let settings =
			Settings { tabs: TabOrientation::Vertical, tab_activity: true, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		let id = app.session.focus_id().expect("a pane");
		let (inbox, _written) = crate::session::tests::heard_pane(&mut app.session, id);
		let play = |app: &mut Tern, output: &str| {
			inbox.push(output.as_bytes());
			app.session.poll();
			app.render();
			activity_lines(app)
		};
		let tsp = |verb: &str, body: serde_json::Value| format!("\x1b_tsp;{verb};{body}\x1b\\");
		let label = |seq: u64, text: &str| {
			let ops = serde_json::json!([["set", "label", {"spans": [{"t": text}]}]]);
			tsp("f", serde_json::json!({"sf": "s1", "s": seq, "ops": ops}))
		};
		let open = tsp("o", serde_json::json!({"id": "s1", "mode": "inline", "role": "omp.session"}));
		let dock = serde_json::json!([["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": [
			{"id": "working", "k": "row", "p": {"role": "omp.working"}, "c": [
				{"id": "label", "k": "shimmer", "p": {
					"role": "omp.working.label",
					"spans": [{"t": "Working…"}],
				}},
			]},
		]}]]);
		let dock = tsp("f", serde_json::json!({"sf": "s1", "s": 1, "ops": dock}));
		let working = "\x1b]7501;state=working:app=omp\x07";
		assert_eq!(play(&mut app, &format!("{open}{dock}{working}")), ["Working"], "no step yet");

		assert_eq!(play(&mut app, &label(2, "Reading the parser")), ["Reading the parser"]);
		assert_eq!(play(&mut app, &label(3, "Running the tests")), ["Running the tests"]);

		app.session.settings.tabs = TabOrientation::Horizontal;
		app.session.settings.layout = Layout::Rail;
		app.render();
		let (sub, spoken) = bar_tab(&app);
		assert_eq!(sub, "Running the tests");
		assert!(spoken.ends_with(", Running the tests"), "{spoken:?}");
		inbox.push(b"output");
		app.session.poll();
		app.render_screens();
		assert_eq!(bar_tab(&app), (sub, spoken), "output alone changes no line");
		app.session.settings.tabs = TabOrientation::Vertical;

		let blocked = "\x1b]7501;state=blocked:kind=permission:app=omp\x07";
		assert_eq!(play(&mut app, blocked), ["Needs approval"]);
		// "Build the docs"
		let said = "\x1b]7501;state=working:app=omp:msg=QnVpbGQgdGhlIGRvY3M=\x07";
		assert_eq!(play(&mut app, said), ["Build the docs"]);
		assert_eq!(play(&mut app, working), ["Running the tests"]);
		let close = tsp("x", serde_json::json!({"id": "s1", "keep": true}));
		assert_eq!(
			play(&mut app, &close),
			["Working"],
			"a closed chat's step is not the next program's"
		);
	}

	/// The step speaks for the agent: after its own text, before its jobs'
	/// and for whichever block of a split says the tab's line.
	#[test]
	fn a_step_speaks_before_a_job_and_from_an_unfocused_block() {
		let settings =
			Settings { tabs: TabOrientation::Vertical, tab_activity: true, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		let id = app.session.focus_id().expect("a pane");
		app.session.split(crate::layout::Axis::Row);
		assert_ne!(app.session.focus_id(), Some(id));
		let (inbox, _written) = crate::session::tests::heard_pane(&mut app.session, id);
		let play = |app: &mut Tern, output: &str| {
			inbox.push(output.as_bytes());
			app.session.poll();
			app.render();
			activity_lines(app)
		};
		let tsp = |verb: &str, body: serde_json::Value| format!("\x1b_tsp;{verb};{body}\x1b\\");
		let open = tsp("o", serde_json::json!({"id": "s1", "mode": "inline", "role": "omp.session"}));
		let dock = serde_json::json!([["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": [
			{"id": "label", "k": "shimmer", "p": {"role": "omp.working.label", "text": "Reading"}},
		]}]]);
		let dock = tsp("f", serde_json::json!({"sf": "s1", "s": 1, "ops": dock}));
		play(&mut app, &format!("{open}{dock}"));
		// "Job", "Own"
		let job = "\x1b]7501;id=jobs/1:state=working:msg=Sm9i\x07";
		assert_eq!(play(&mut app, "\x1b]7501;state=working:app=omp\x07"), ["Reading"]);
		assert_eq!(play(&mut app, job), ["Reading"], "the agent before its job");
		assert_eq!(play(&mut app, "\x1b]7501;state=working:msg=T3du\x07"), ["Own"]);
		assert_eq!(play(&mut app, "\x1b]7501;state=idle\x07"), ["Job"], "only the job works");
		assert_eq!(play(&mut app, "\x1b]7501;state=error\x07"), ["Failed"]);
	}

	/// The one side tab's label.
	fn row_label(app: &Tern) -> String {
		let [row] = app.ui.query_all(".tn-vt .nav-row").expect("parses")[..] else {
			panic!("one side tab")
		};
		let label = app.ui.attr(row, "aria-label").expect("a label");
		label.text().expect("text").into_owned()
	}

	/// A step or a notification of any length, whatever it hides, reaches
	/// the side tab and its label as one clean line of a bounded length.
	#[test]
	fn a_long_disguised_step_or_notification_is_cut_and_cleaned() {
		let settings =
			Settings { tabs: TabOrientation::Vertical, tab_activity: true, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		let id = app.session.focus_id().expect("a pane");
		app.session.split(crate::layout::Axis::Row);
		let (inbox, _written) = crate::session::tests::heard_pane(&mut app.session, id);
		let disguised =
			|lead: &str| format!("{lead}\u{202e}\u{2066}\r\n\u{7}{}", "long words ".repeat(1000));
		let check = |app: &Tern, lead: &str| {
			let lines = activity_lines(app);
			let [line] = &lines[..] else {
				panic!("one line, not {}", lines.len())
			};
			assert!(line.starts_with(&format!("{lead} long words long")), "{line:?}");
			assert!(line.ends_with('…'), "{line:?}");
			assert!(line.len() <= crate::attention::LINE_LIMIT, "{} bytes", line.len());
			let hidden = |c: char| c.is_control() || stencil_term::status::invisible(c);
			assert!(!line.contains(hidden), "{line:?}");
			let label = row_label(app);
			assert!(label.ends_with(&format!(", {line}")), "{label:?}");
			assert!(!label.contains(hidden), "{label:?}");
		};

		let tsp = |verb: &str, body: serde_json::Value| format!("\x1b_tsp;{verb};{body}\x1b\\");
		let open = tsp("o", serde_json::json!({"id": "s1", "mode": "inline", "role": "omp.session"}));
		let step = disguised("Reading");
		let dock = serde_json::json!([["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": [
			{"id": "label", "k": "shimmer", "p": {"role": "omp.working.label", "text": step}},
		]}]]);
		let dock = tsp("f", serde_json::json!({"sf": "s1", "s": 1, "ops": dock}));
		inbox.push(format!("{open}{dock}\x1b]7501;state=working:app=omp\x07").as_bytes());
		app.session.poll();
		app.render();
		check(&app, "Reading");

		let notice = disguised("Allow edit?");
		app.session
			.record(id, crate::session::Alert::Waiting, notice);
		app.render();
		check(&app, "Allow edit?");
	}

	/// With no text from the agent the side tab words its state, which its
	/// label speaks once; Rail keeps its state and directory.
	#[test]
	fn a_silent_agents_tab_says_its_state() {
		let settings =
			Settings { tabs: TabOrientation::Vertical, tab_activity: true, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.session.rename_tab(Some("build"));

		print(&mut app, b"\x1b]7501;state=blocked:kind=permission:app=omp\x07");
		assert_eq!(activity_lines(&app), ["Needs approval"]);
		assert_eq!(row_label(&app), "build · Needs approval");
		print(&mut app, b"\x1b]7501;state=error:app=omp:msg=QnVpbGQgZmFpbGVk\x07");
		assert_eq!(activity_lines(&app), ["Build failed"]);
		assert_eq!(row_label(&app), "build · failed, Build failed");

		app.session.settings.tabs = TabOrientation::Horizontal;
		app.session.settings.layout = Layout::Rail;
		app.render();
		assert_eq!(bar_tab(&app).0, "Build failed");
		print(&mut app, b"\x1b]7501;state=blocked:kind=permission:app=omp\x07");
		let (sub, label) = bar_tab(&app);
		assert!(sub.starts_with("Waiting for you · "), "{sub:?}");
		assert_eq!(label, "build · waiting for you");
	}

	/// In a split, the most pressing block that has a line speaks for the
	/// tab, the focused one among equals.
	#[test]
	fn the_most_pressing_block_of_a_split_speaks_for_its_tab() {
		let settings =
			Settings { tabs: TabOrientation::Vertical, tab_activity: true, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.session.rename_tab(Some("build"));
		let other = app.session.focus_id().expect("a pane");
		app.session.split(crate::layout::Axis::Row);
		let focused = app.session.focus_id().expect("a pane");
		assert_ne!(other, focused);
		// "Focused", "Other"
		let working = b"\x1b]7501;state=working:msg=Rm9jdXNlZA==\x07";
		print_to(&mut app, focused, working);
		print_to(&mut app, other, b"\x1b]7501;state=working:msg=T3RoZXI=\x07");
		assert_eq!(activity_lines(&app), ["Focused"]);

		print_to(&mut app, other, b"\x1b]7501;state=blocked:kind=question\x07");
		assert_eq!(activity_lines(&app), ["Has a question"]);

		// Progress (OSC 9;4) that paused marks the tab but asks nothing.
		print_to(&mut app, other, b"\x1b]9;4;4;50\x07");
		assert_eq!(activity_lines(&app), ["Focused"]);

		// A plain command's failure marks the tab but has nothing to say.
		print_to(&mut app, other, b"");
		app.session
			.record(other, crate::session::Alert::Done(1), String::from("make · exit 1"));
		app.render();
		assert_eq!(activity_lines(&app), ["Focused"]);
		print_to(&mut app, focused, b"\x1b]7501;state=working\x07");
		assert_eq!(activity_lines(&app), ["Working"]);
		assert_eq!(row_label(&app), "build · failed, Working");
	}

	/// A window with tabs down the side and twelve more sessions of four
	/// tabs each, more than the column shows; the last one made is current.
	fn long_list() -> Tern {
		let settings = Settings { tabs: TabOrientation::Vertical, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1024.0, 600.0, 1.0);
		for n in 0..12 {
			app.session.new_space(Some(format!("session {n}")));
			for _ in 0..3 {
				app.session.new_tab();
			}
		}
		app.render();
		app.ui.update(1000.0);
		app.ui.update(2000.0);
		app
	}

	/// The group heads in list order, by space id.
	fn order(app: &Tern) -> Vec<u64> {
		sessions(&app.ui, list(app))
			.map(|(space, _)| space)
			.collect()
	}

	/// Whether the active tab's row and its group's head show whole in the
	/// list.
	fn active_shows(app: &mut Tern) -> bool {
		let tab = app.session.tab().expect("a tab").id;
		let head = group(app, app.session.space).map(|h| h.head);
		let bounds = app.ui.rect(app.vtabs.list).raw();
		[head, row(app, tab)].into_iter().all(|node| {
			node.is_some_and(|node| {
				let r = app.ui.rect(node).raw();
				r.y >= bounds.y && r.y + r.h <= bounds.y + bounds.h
			})
		})
	}

	/// Switching sessions leaves the groups in switcher order; the list
	/// scrolls to the session switched to instead, down and back up.
	#[test]
	fn switching_sessions_keeps_their_order() {
		let mut app = long_list();
		let switcher: Vec<u64> = app.session.spaces.iter().map(|sp| sp.id).collect();
		assert_eq!(order(&app), switcher, "the groups in switcher order");
		assert!(active_shows(&mut app), "the current session, last in the list, shows");

		app.session.switch_space(switcher[0]);
		app.render();
		app.ui.update(3000.0);
		assert_eq!(order(&app), switcher, "switching moved no group");
		assert!(active_shows(&mut app), "the list scrolled up to the first session");
	}

	/// A list longer than the column scrolls rather than squeezing its
	/// groups; a finger dragged up from another session's row pans it and
	/// selects nothing, and a tap on that row selects its tab.
	#[test]
	fn a_finger_pans_a_long_list_and_a_tap_selects() {
		use stencil_ui::{InputEvent, Modifiers, Pointer, PointerButton, PointerType};

		let mut app = long_list();
		// The first session current, so the list rests near its top.
		app.session.switch_space(app.session.spaces[0].id);
		app.render();
		app.ui.update(3000.0);
		app.drain_deferred();
		let list = app.vtabs.list;
		let rest = app.ui.node(list).scroll[1];
		assert!(app.ui.max_scroll(list)[1] > 0.0, "the long list overflows the column");
		let heads = mounted(&app.ui, list)
			.map(|(_, h)| h.head)
			.collect::<Vec<_>>();
		for head in heads {
			assert!(app.ui.rect(head).raw().h >= 20.0, "no group is squeezed");
		}

		let (space, active) = (app.session.space, app.session.nav.active);
		let bounds = app.ui.rect(list).raw();
		let rows = rows(&app).collect::<Vec<_>>();
		let (tab, row) = rows
			.into_iter()
			.find(|&(tab, node)| {
				let r = app.ui.rect(node).raw();
				let other = app
					.session
					.tabs
					.iter()
					.any(|t| t.id == tab && t.space != space);
				other && r.y > bounds.y + 150.0 && r.y + r.h < bounds.y + bounds.h
			})
			.expect("another session's row shows");
		let r = app.ui.rect(row).raw();
		let c = r.center();
		let pointer = Pointer {
			kind: PointerType::Touch,
			id: 1,
			pressure: 0.5,
			primary: true,
			..Pointer::MOUSE
		};
		let (button, mods) = (PointerButton::Primary, Modifiers::default());
		let input = |app: &mut Tern, ev| {
			let handled = app.ui.handle_input(ev);
			app.drain_deferred();
			handled
		};

		input(&mut app, InputEvent::PointerDown { x: c.x, y: c.y, button, clicks: 1, pointer, mods });
		input(&mut app, InputEvent::PointerMove { x: c.x, y: c.y - 60.0, pointer, mods });
		input(&mut app, InputEvent::PointerMove { x: c.x, y: c.y - 120.0, pointer, mods });
		assert!(app.ui.node(list).scroll[1] > rest, "the finger panned the list");
		input(&mut app, InputEvent::PointerUp { x: c.x, y: c.y - 120.0, button, pointer, mods });
		app.render();
		assert_eq!(
			(app.session.space, app.session.nav.active),
			(space, active),
			"the pan selected nothing"
		);

		app.ui.update(4000.0);
		app.drain_deferred();
		let r = app.ui.rect(row).raw();
		let c = r.center();
		input(&mut app, InputEvent::PointerDown { x: c.x, y: c.y, button, clicks: 1, pointer, mods });
		input(&mut app, InputEvent::PointerUp { x: c.x, y: c.y, button, pointer, mods });
		app.render();
		let index = app.session.tab_index(tab).expect("the tab");
		assert_eq!(app.session.nav.active, index, "the tap selected the row's tab");
	}

	/// With the setting on, a trackpad swipe down the list selects the next
	/// tab once, however far it travels, and a mouse notch up the previous;
	/// off, the same swipe scrolls the list.
	#[test]
	fn a_wheel_over_the_list_switches_tabs_when_set() {
		use stencil_ui::{InputEvent, Modifiers, ScrollPhase};

		let mut app = long_list();
		app.session.switch_space(app.session.spaces[0].id);
		app.render();
		app.ui.update(3000.0);
		app.drain_deferred();
		let list = app.vtabs.list;
		let b = app.ui.rect(list).raw();
		let c = b.center();
		let wheel = |app: &mut Tern, dy: f32, precise: bool, phase: ScrollPhase| {
			let momentum = ScrollPhase::None;
			let mods = Modifiers::default();
			let ev = InputEvent::Wheel { x: c.x, y: c.y, dx: 0.0, dy, precise, phase, momentum, mods };
			app.ui.handle_input(ev);
			app.drain_deferred();
			app.render();
		};
		let swipe = |app: &mut Tern| {
			wheel(app, 10.0, true, ScrollPhase::Began);
			for _ in 0..20 {
				wheel(app, 30.0, true, ScrollPhase::Changed);
			}
			wheel(app, 0.0, true, ScrollPhase::Ended);
		};

		app.session.settings.wheel_tabs = true;
		app.render();
		let first = app.session.nav.active;
		let order = listed_indices(&app).collect::<Vec<_>>();
		let at = order
			.iter()
			.position(|&i| i == first)
			.expect("active listed");
		let rest = app.ui.node(list).scroll[1];
		swipe(&mut app);
		assert_eq!(app.session.nav.active, order[at + 1], "one swipe moved one tab down");
		assert_eq!(app.ui.node(list).scroll[1], rest, "the swipe did not scroll the list");

		wheel(&mut app, -100.0, false, ScrollPhase::None);
		assert_eq!(app.session.nav.active, first, "a notch up went back");

		app.session.settings.wheel_tabs = false;
		app.render();
		let rest = app.ui.node(list).scroll[1];
		swipe(&mut app);
		assert_eq!(app.session.nav.active, first, "off, the swipe selected nothing");
		assert!(app.ui.node(list).scroll[1] > rest, "off, the swipe scrolled the list");
	}

	/// With the side tabs numbered across sessions, the rows count from the
	/// top through every session and each number's shortcut shows that row's
	/// tab, in whichever session it is; switching sessions renumbers nothing.
	/// Off, or with the tabs along the top, the numbers are the current
	/// session's own.
	#[test]
	fn tab_numbers_run_through_every_session_when_set() {
		use super::super::{keymap::Action, keys};

		/// Each listed row's tab index and number, in list order.
		fn numbers(app: &Tern) -> Vec<(usize, Option<usize>)> {
			rows(app)
				.map(|(id, root)| {
					(app.session.tab_index(id).expect("a listed tab"), tabrow::number(&app.ui, root))
				})
				.collect()
		}

		let mut app = long_list();
		let last = app.session.space;
		app.session.settings.global_tab_numbers = true;
		app.render();
		let rows = numbers(&app);
		let counted: Vec<Option<usize>> = (0..rows.len()).map(Some).collect();
		assert_eq!(rows.iter().map(|r| r.1).collect::<Vec<_>>(), counted);

		// The fifth row is another session's tab: its number reaches it.
		let (fifth, _) = rows[4];
		assert_ne!(app.session.tabs[fifth].space, last, "the fifth row is not the current session's");
		keys::run(&mut app, Action::Tab(4));
		assert_eq!(app.session.nav.active, fifth);
		assert_eq!(app.session.space, app.session.tabs[fifth].space, "the session followed");
		assert_eq!(numbers(&app), rows, "switching sessions renumbered nothing");
		keys::run(&mut app, Action::LastTab);
		assert_eq!(Some(app.session.nav.active), rows.last().map(|r| r.0));
		assert_eq!(app.session.space, last);

		// Off: only the current session's rows are numbered, from one.
		app.session.settings.global_tab_numbers = false;
		app.render();
		let own = app.session.space_tabs(last);
		let numbered: Vec<(usize, Option<usize>)> = numbers(&app)
			.into_iter()
			.filter(|r| r.1.is_some())
			.collect();
		let expected: Vec<(usize, Option<usize>)> =
			own.iter().enumerate().map(|(n, &i)| (i, Some(n))).collect();
		assert_eq!(numbered, expected);
		keys::run(&mut app, Action::Tab(0));
		assert_eq!(app.session.nav.active, own[0]);

		// Along the top only the current session's tabs show: the setting
		// waits for the side tabs.
		app.session.settings.global_tab_numbers = true;
		app.session.settings.tabs = TabOrientation::Horizontal;
		keys::run(&mut app, Action::Tab(1));
		assert_eq!(app.session.nav.active, own[1]);
	}

	/// A double click on a tab's row opens its rename field.
	#[test]
	fn double_clicking_a_row_opens_rename_popover() {
		use stencil_ui::{InputEvent, Modifiers, Pointer, PointerButton};

		let settings = Settings { tabs: TabOrientation::Vertical, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1024.0, 600.0, 1.0);
		app.render();
		app.ui.update(1000.0);
		let id = app.session.tabs[0].id;
		let c = app
			.ui
			.rect(row(&app, id).expect("the tab's row"))
			.raw()
			.center();
		let (pointer, mods, button) = (Pointer::MOUSE, Modifiers::default(), PointerButton::Primary);
		for clicks in [1, 2] {
			app.ui.handle_input(InputEvent::PointerDown {
				x: c.x,
				y: c.y,
				button,
				clicks,
				pointer,
				mods,
			});
			app.drain_deferred();
			app.ui
				.handle_input(InputEvent::PointerUp { x: c.x, y: c.y, button, pointer, mods });
			app.drain_deferred();
			app.render();
		}
		assert!(super::super::menus::editing(&app), "a double click opens the rename field");
	}

	/// Two sessions, `home` with two tabs and `other` with one, grouped by
	/// status, nothing reported; the tabs by id, `other`'s shown.
	fn by_status() -> (Tern, [u64; 3]) {
		let settings = Settings {
			tabs: TabOrientation::Vertical,
			tab_grouping: TabGrouping::Status,
			..Settings::default()
		};
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.session.new_tab();
		app.session.new_space(Some(String::from("other")));
		let tabs: Vec<u64> = app.session.tabs.iter().map(|t| t.id).collect();
		let at = |app: &mut Tern, now| {
			app.ui.update(now);
			app.drain_deferred();
			app.render();
		};
		at(&mut app, 1000.0);
		at(&mut app, 3000.0);
		(app, tabs.try_into().expect("three tabs"))
	}

	/// The groups shown: each one's name and its rows' tabs.
	fn shown(app: &Tern) -> Vec<(String, Vec<u64>)> {
		mounted(&app.ui, app.vtabs.list)
			.map(|(_, h)| {
				let rows = group_rows(&app.ui, h).map(|(id, _)| id).collect();
				(app.ui.text_content(h.label), rows)
			})
			.collect()
	}

	fn groups_are(app: &Tern, want: &[(&str, &[u64])]) {
		let want: Vec<_> = want
			.iter()
			.map(|&(name, tabs)| (name.to_owned(), tabs.to_vec()))
			.collect();
		assert_eq!(shown(app), want);
	}

	/// Tab `tab`'s pane reports `state`.
	fn report(app: &mut Tern, tab: u64, state: &str) {
		let pane = app.session.tab_by_id(tab).expect("the tab").focus;
		print_to(app, pane, format!("\x1b]7501;state={state}:app=omp\x07").as_bytes());
	}

	/// The app clock reaches `now` (ms).
	fn pass(app: &mut Tern, now: f64) {
		app.ui.update(now);
		app.drain_deferred();
		app.render();
	}

	/// A row moves to its new status once that held, so a prompt approved at
	/// once leaves it where it is.
	#[test]
	fn a_row_moves_to_a_status_that_lasts() {
		let (mut app, [a, b, c]) = by_status();
		groups_are(&app, &[("No status", &[a, b, c])]);
		report(&mut app, b, "blocked");
		pass(&mut app, 3300.0);
		groups_are(&app, &[("No status", &[a, b, c])]);
		report(&mut app, b, "working");
		pass(&mut app, 3700.0);
		groups_are(&app, &[("No status", &[a, b, c])]);
		pass(&mut app, 4000.0);
		groups_are(&app, &[("Working", &[b]), ("No status", &[a, c])]);
	}

	/// Under the pointer rows stay where they are, whatever their tabs
	/// report, and nothing keeps waking the window for it; as it leaves they
	/// move together.
	#[test]
	fn rows_stay_under_the_pointer() {
		use stencil_ui::{InputEvent, Modifiers, Pointer};

		let (mut app, [a, b, c]) = by_status();
		let point = |app: &mut Tern, x: f32, y: f32| {
			let (pointer, mods) = (Pointer::MOUSE, Modifiers::default());
			app.ui
				.handle_input(InputEvent::PointerMove { x, y, pointer, mods });
			app.drain_deferred();
			app.render();
		};
		let on = app.ui.rect(row(&app, a).expect("listed")).raw().center();
		point(&mut app, on.x, on.y);
		report(&mut app, b, "blocked");
		report(&mut app, c, "error");
		for now in [4000.0, 5000.0, 9000.0] {
			pass(&mut app, now);
			groups_are(&app, &[("No status", &[a, b, c])]);
		}
		assert!(app.vtabs.timer.is_none());
		point(&mut app, 900.0, 400.0);
		groups_are(&app, &[("Blocked", &[b]), ("Failed", &[c]), ("No status", &[a])]);
	}

	/// A menu keeps rows where they are as the pointer does, with no timer
	/// running for it; as it closes they move.
	#[test]
	fn rows_stay_while_a_menu_is_open() {
		let (mut app, [a, b, c]) = by_status();
		let items = arrange_items(&app);
		super::super::menus::open_at(&mut app, 400.0, 300.0, items);
		app.render();
		report(&mut app, b, "blocked");
		pass(&mut app, 4000.0);
		pass(&mut app, 5000.0);
		groups_are(&app, &[("No status", &[a, b, c])]);
		assert!(app.vtabs.timer.is_none());
		super::super::menus::close(&mut app);
		app.render();
		groups_are(&app, &[("Blocked", &[b]), ("No status", &[a, c])]);
	}

	/// Next and previous tab step through the rows as they show: within the
	/// session, and on through every one of them.
	#[test]
	fn next_tab_follows_the_rows() {
		let (mut app, [a, b, c]) = by_status();
		report(&mut app, c, "blocked");
		report(&mut app, b, "working");
		pass(&mut app, 4000.0);
		pass(&mut app, 5000.0);
		groups_are(&app, &[("Blocked", &[c]), ("Working", &[b]), ("No status", &[a])]);
		let index = app.session.tab_index(c).expect("the tab");
		app.session.select_tab(index);
		let mut step = |step: isize, across: bool| {
			cycle(&mut app, step, across);
			app.session.tab().expect("a tab").id
		};
		assert_eq!([step(1, true), step(1, true), step(1, true)], [b, a, c]);
		assert_eq!(step(-1, true), a, "round the end");
		assert_eq!([step(1, false), step(1, false)], [b, a], "`c` is another session's");

		// Another grouping's order counts at once, before the list shows it.
		app.session.settings.tab_grouping = TabGrouping::Directory;
		assert_eq!(cycled(&app, 1, true), app.session.tab_index(b));
	}

	/// A `cd` in another tab waits as a status does, and leaves the row where
	/// it was when it goes straight back.
	#[test]
	fn a_row_moves_to_a_directory_that_lasts() {
		let (mut app, [a, b, c]) = by_status();
		group_by(&mut app, TabGrouping::Directory);
		let was = shown(&app);
		let cd = |app: &mut Tern, tab: u64, dir: &str| {
			let pane = app.session.tab_by_id(tab).expect("the tab").focus;
			app.session.pane_mut(pane).expect("the pane").dir.path = PathBuf::from(dir);
			app.render();
		};
		let home = app.session.focused().expect("a pane").dir.path.clone();
		cd(&mut app, b, "/srv/app");
		pass(&mut app, 3300.0);
		cd(&mut app, b, home.to_str().expect("utf-8"));
		pass(&mut app, 4000.0);
		assert_eq!(shown(&app), was);
		cd(&mut app, b, "/srv/app");
		pass(&mut app, 4700.0);
		let rows: Vec<Vec<u64>> = shown(&app).into_iter().map(|(_, rows)| rows).collect();
		assert!(rows.contains(&vec![b]) && rows.contains(&vec![a, c]), "{rows:?}");
	}

	/// Shift picks the rows between the active tab's and the one clicked as
	/// they are listed, not the tabs between them in their session, which
	/// may be out of sight: closing one closes what was picked.
	#[test]
	fn shift_picks_the_rows_between() {
		use stencil_ui::Modifiers;

		let (mut app, [a, b, _]) = by_status();
		let home = app.session.spaces[0].id;
		app.session.switch_space(home);
		app.session.new_tab();
		let d = app.session.tab().expect("the new tab").id;
		for (tab, state) in [(a, "blocked"), (b, "working"), (d, "blocked")] {
			report(&mut app, tab, state);
		}
		pass(&mut app, 4000.0);
		pass(&mut app, 5000.0);
		assert_eq!(shown(&app)[0].1, [a, d]);
		let index = app.session.tab_index(a).expect("the tab");
		tabbar::click(&mut app, index, Modifiers { shift: true, ..Modifiers::default() }, 1);
		assert_eq!(tabbar::picked(&app), [a, d], "not `b`, which lies between them in its session");
	}

	/// The active tab out of sight, ⌘ adds a row to it rather than leaving
	/// it, and Shift picks nothing unseen: its click opens the row.
	#[test]
	fn a_row_is_picked_beside_a_tab_out_of_sight() {
		use stencil_ui::Modifiers;

		let (mut app, [a, b, _]) = by_status();
		let home = app.session.spaces[0].id;
		app.session.switch_space(home);
		let active = app.session.tab().expect("a tab").id;
		let other = if active == a { b } else { a };
		report(&mut app, active, "blocked");
		pass(&mut app, 4000.0);
		pass(&mut app, 5000.0);
		let blocked = keys(&app)
			.into_iter()
			.find(|key| matches!(key, GroupKey::Status(_, status) if status.key() == "blocked"));
		app.session.fold_groups(&[blocked.expect("a group")], true);
		app.render();
		assert_eq!(listed_in(&app, home), [other]);
		let index = app.session.tab_index(other).expect("the tab");
		let add = Modifiers {
			primary: cfg!(target_os = "macos"),
			secondary: !cfg!(target_os = "macos"),
			..Modifiers::default()
		};
		tabbar::click(&mut app, index, add, 1);
		assert_eq!(tabbar::picked(&app).len(), 2);
		assert_eq!(app.session.tab().expect("a tab").id, active);
		let shift = Modifiers { shift: true, ..Modifiers::default() };
		tabbar::click(&mut app, index, shift, 1);
		assert_eq!(app.session.tab().expect("a tab").id, other);
	}

	/// Sorted by status, the most urgent tab leads its session, equals in
	/// their own order; by name, digits count as numbers. The tabs' order
	/// and numbers stay as they were.
	#[test]
	fn a_groups_tabs_sort_by_status_or_name() {
		let (mut app, [a, b, c]) = by_status();
		let home = app.session.spaces[0].id;
		app.session.rename_space(home, String::from("home"));
		app.session.switch_space(home);
		app.session.new_tab();
		let d = app.session.tab().expect("the new tab").id;
		for (tab, name) in [(a, "build 10"), (b, "deploy"), (d, "build 9")] {
			app.session.name_tab(tab, Some(name));
		}
		group_by(&mut app, TabGrouping::Session);
		let own: &[(&str, &[u64])] = &[("home", &[a, b, d]), ("other", &[c])];
		groups_are(&app, own);
		let numbered = app.session.numbered_tabs();

		sort_by(&mut app, TabSorting::Name);
		groups_are(&app, &[("home", &[d, a, b]), ("other", &[c])]);
		assert!(!ordered(&app));
		report(&mut app, b, "working");
		report(&mut app, d, "blocked");
		sort_by(&mut app, TabSorting::Status);
		groups_are(&app, &[("home", &[d, b, a]), ("other", &[c])]);
		group_by(&mut app, TabGrouping::Directory);
		let (_, rows) = shown(&app).remove(0);
		assert_eq!(rows, [d, b, a, c], "within any group");

		assert_eq!(app.session.numbered_tabs(), numbered);
		group_by(&mut app, TabGrouping::Session);
		sort_by(&mut app, TabSorting::Manual);
		groups_are(&app, own);
		assert!(ordered(&app));
	}

	/// The glyph a program heads its title with is no part of its name, and
	/// however slowly it turns, the row stays.
	#[test]
	fn a_status_glyph_does_not_sort() {
		let (mut app, [a, b, _]) = by_status();
		group_by(&mut app, TabGrouping::Session);
		app.session.name_tab(a, Some("beta"));
		app.session.name_tab(b, Some("✳ alpha"));
		sort_by(&mut app, TabSorting::Name);
		assert_eq!(shown(&app)[0].1, [b, a]);
		let mut now = 3000.0;
		for (one, other) in [("⠂ b", "⠐ a"), ("⠐ b", "⠂ a"), ("✳ b", "⠂ a")] {
			app.session.name_tab(a, Some(one));
			app.session.name_tab(b, Some(other));
			app.render();
			for _ in 0..2 {
				now += 700.0;
				pass(&mut app, now);
			}
			assert_eq!(shown(&app)[0].1, [b, a], "{one}, {other}");
		}
	}

	/// A title a program keeps changing moves no row; one that stays does.
	#[test]
	fn an_animated_title_moves_no_row() {
		let (mut app, [a, b, _]) = by_status();
		let title = |app: &mut Tern, tab: u64, text: &str| {
			app.session.name_tab(tab, Some(text));
			app.render();
		};
		title(&mut app, a, "m");
		title(&mut app, b, "n");
		group_by(&mut app, TabGrouping::Session);
		sort_by(&mut app, TabSorting::Name);
		assert_eq!(shown(&app)[0].1, [a, b]);
		let mut now = 3000.0;
		for frame in ["z 1", "z 2", "z 3", "z 4", "z 5"] {
			title(&mut app, a, frame);
			now += 300.0;
			pass(&mut app, now);
			assert_eq!(shown(&app)[0].1, [a, b], "{frame}");
		}
		pass(&mut app, now + 700.0);
		assert_eq!(shown(&app)[0].1, [b, a], "it settled");
	}

	/// A title that never settles doesn't keep its tab from the group it
	/// belongs to: an agent that asks shows under Blocked.
	#[test]
	fn an_animated_title_reaches_its_group() {
		let (mut app, [a, ..]) = by_status();
		sort_by(&mut app, TabSorting::Name);
		report(&mut app, a, "blocked");
		let mut now = 3000.0;
		for frame in 0..6 {
			app.session.name_tab(a, Some(&format!("z {frame}")));
			app.render();
			now += 200.0;
			pass(&mut app, now);
		}
		let (name, rows) = &shown(&app)[0];
		assert_eq!((name.as_str(), rows.as_slice()), ("Blocked", &[a][..]));
	}

	/// The list of another grouping is derived: a press on a row or a head
	/// lifts nothing, and a tab's number and session stay what they were.
	#[test]
	fn a_derived_group_takes_no_drag() {
		use stencil_ui::{InputEvent, Modifiers, Pointer};

		let (mut app, [a, b, c]) = by_status();
		report(&mut app, b, "working");
		pass(&mut app, 4000.0);
		groups_are(&app, &[("Working", &[b]), ("No status", &[a, c])]);
		let tabs: Vec<u64> = app.session.tabs.iter().map(|t| t.id).collect();
		let (pointer, mods, button) = (Pointer::MOUSE, Modifiers::default(), PointerButton::Primary);
		let head = mounted(&app.ui, app.vtabs.list)
			.next()
			.expect("a group")
			.1
			.head;
		for node in [row(&app, a).expect("listed"), head] {
			let Vec2 { x, y } = app.ui.rect(node).raw().center();
			for ev in [
				InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods },
				InputEvent::PointerMove { x, y: y + 60.0, pointer, mods },
			] {
				app.ui.handle_input(ev);
				app.drain_deferred();
				app.render();
			}
			assert!(app.ui.query_all(".lifted").expect("parses").is_empty());
			app.ui
				.handle_input(InputEvent::PointerUp { x, y: y + 60.0, button, pointer, mods });
			app.drain_deferred();
			app.render();
		}
		assert_eq!(app.session.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), tabs);
		assert!(
			app.ui
				.query_all(".tn-vt [part=action]")
				.expect("parses")
				.is_empty(),
			"a derived group makes no tab"
		);

		// A row says the session its group doesn't, unless its title does.
		let label = |app: &Tern, tab| {
			let row = row(app, tab).expect("listed");
			app.ui
				.attr(row, "aria-label")
				.and_then(|v| v.text().map(|t| t.into_owned()))
				.expect("a label")
		};
		let home = app.session.spaces[0].id;
		app.session.rename_space(home, String::from("home"));
		app.session.name_tab(a, Some("review"));
		app.render();
		assert_eq!(label(&app, a), "review, home");
		assert_eq!(label(&app, c), "other");
		group_by(&mut app, TabGrouping::Session);
		assert_eq!(label(&app, a), "review", "the session's head says it");
	}

	/// Regrouping keeps the row the keyboard is on focused, folds nothing it
	/// didn't, and opens the group of a tab that is switched to.
	#[test]
	fn regrouping_keeps_the_focused_row_and_its_folds() {
		let (mut app, [a, b, c]) = by_status();
		let focused = row(&app, a).expect("listed");
		stencil_kit::focus::focus(&mut app.ui, focused);
		for by in TabGrouping::ALL {
			group_by(&mut app, by);
			assert_eq!(app.ui.focused(), row(&app, a), "{by:?}");
		}
		app.ui.blur();
		super::super::commands::Command::CollapseAllSessions.run(&mut app);
		app.render();
		let folded = |app: &Tern| {
			mounted(&app.ui, app.vtabs.list)
				.map(|(_, h)| h.collapsed(&app.ui))
				.collect::<Vec<_>>()
		};
		assert_eq!(folded(&app), [true]);
		group_by(&mut app, TabGrouping::Session);
		assert_eq!(folded(&app), [false, false], "sessions keep their own folds");
		group_by(&mut app, TabGrouping::Status);
		assert_eq!(folded(&app), [true]);
		let index = app.session.tab_index(b).expect("the tab");
		app.session.select_tab(index);
		app.render();
		assert_eq!(folded(&app), [false], "its tab is shown");
		groups_are(&app, &[("No status", &[a, b, c])]);
	}

	#[test]
	fn a_session_heads_plus_button_runs_the_new_tab_override() {
		let settings = Settings { tabs: TabOrientation::Vertical, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.session.set_wake(stencil_thread::Wake::Noop);
		let first = app.session.space;
		let second = app.session.new_space(Some(String::from("second")));
		assert_eq!(app.session.space, second);

		let click_plus = |app: &mut Tern, space: u64| {
			app.render();
			let button = app
				.ui
				.query_all("[part=action]")
				.expect("action buttons")
				.into_iter()
				.find(|&b| {
					app.ui.inclusive_ancestors(b).any(|n| {
						app.ui
							.state::<Mounted>(n)
							.is_some_and(|group| group.0 == GroupKey::Session(space))
					})
				})
				.expect("the session head's + button");
			assert!(app.ui.click(button));
			app.drain_deferred();
			app.render();
		};
		let toasts = |app: &Tern| {
			app.ui
				.children(app.ui.body())
				.iter()
				.copied()
				.filter(|&n| app.ui.has_class(n, "toast"))
				.map(|n| app.ui.text_content(n))
				.collect::<Vec<_>>()
		};

		// With no override, the button opens a tab in its own session.
		click_plus(&mut app, first);
		assert_eq!(app.session.space, first);
		assert_eq!(app.session.space_tabs(first).len(), 2);
		assert_eq!(app.session.space_tabs(second).len(), 1);
		assert!(toasts(&app).is_empty());

		let dir = tempfile::tempdir().expect("tmp");
		crate::plugins::load_entry(
			&mut app,
			dir.path(),
			"probe",
			r#"
			local tern = require("tern")
			local calls = 0
			tern.override("new_tab", function(cx)
				calls = calls + 1
				cx:toast("info", "override " .. calls)
				return calls == 1
			end)
			"#,
		);

		// Returning true runs the override instead of the built-in.
		click_plus(&mut app, first);
		assert!(toasts(&app).iter().any(|t| t.contains("override 1")));
		assert_eq!(app.session.space_tabs(first).len(), 2);

		// Returning false falls through to the built-in.
		click_plus(&mut app, first);
		assert!(toasts(&app).iter().any(|t| t.contains("override 2")));
		assert_eq!(app.session.space_tabs(first).len(), 3);
	}
}
