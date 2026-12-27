//! The tab card: what a tab tells when the pointer rests on it, in the tab
//! bar and the vertical list. A glass card beside the tab (`.tbc`,
//! `styles/tab-card.css`), over everything and never hit:
//!
//! - its name and shortcut, when it has a name ([`super::tabbar::tab_name`]);
//! - each of its blocks with its icon as the tab strip draws it
//!   ([`deck::Face`]) and its label, the first with the shortcut when the tab
//!   has no name;
//! - what their processes use together, on one row: CPU (in percent of one
//!   core, as process monitors print it) and memory, each with its icon and a
//!   gauge of what the tab may use (its resource limits, else the machine)
//!   whose gradient runs from calm to hot as it fills, the icon warning and
//!   alarming past [`LEVELS`] (`data-level`).
//!
//! **Timing**, a tooltip's: the pointer resting [`DELAY_MS`] on a tab shows
//! its card; while one shows, or for [`WARM_MS`] after one hid, another tab's
//! shows at once. Leaving the tab hides it; a press, key or scroll hides it
//! until the pointer leaves the tab. The tab's tooltip stays silent while its
//! card shows: its `title` says the same in words for assistive technology
//! ([`super::tabbar::tooltip`]).
//!
//! **Load.** While a card shows, a load session with the daemon of each host
//! the tab's terminals run on ([`LoadSession`]) sums every pane's program and
//! the processes below it there: at once, again after [`FIRST`] (the first
//! sample with CPU shares), then every [`EVERY`]. Figures read `–` until
//! measured; daemons too old to measure (below
//! [`crate::daemon::wire::LOAD_LEVEL`]) leave the row out.

use std::time::Duration;

use stencil_kit::{Kbds, shortcut_keys};
use stencil_math::Vec2;
use stencil_ui::{
	Document, EventKind, NodeId, PxRect, Sheet, TimerId,
	gfx::Rect,
	input::HoverWatch,
	placement::{Overflow, Side},
	top_layer::{Anchor, AnchorPlacement, AnchorSizing, InputTrap, LayerTier},
	ui,
};
use tern_icons::Icon;

use super::{
	Tern,
	deck::{self, Card},
	procs::units,
	services::Capability,
	tabdrag::List,
};
use crate::{
	daemon::client::{Client, LoadSession},
	limits::Limits,
	session::hosts::{self, HostId},
};

/// How long (ms) the pointer rests on a tab before its card shows.
const DELAY_MS: f64 = 350.0;
/// How long (ms) after a card hid the next one shows without a rest.
const WARM_MS: f64 = 200.0;
/// The interval to the second sample, the first with CPU shares.
const FIRST: Duration = Duration::from_millis(300);
/// The interval after that.
const EVERY: Duration = Duration::from_secs(2);
/// The share of what the tab may use past which a figure warns, and past
/// which it alarms.
const LEVELS: (f32, f32) = (0.6, 0.85);
/// CPU (percent of one core) from which the CPU figure is full and alarms,
/// whatever the tab may use.
const HOT_CPU: f32 = 200.0;
/// Room between the tab and its card (CSS px).
const GAP: f32 = 6.0;
/// The card's least room from the window's edges (CSS px).
const EDGE: f32 = 8.0;

/// The tab under the pointer, its card and what measures it.
#[derive(Default)]
pub struct TabCard {
	/// The tab row under the pointer.
	hover:      Option<Hover>,
	/// Shows its card once the pointer rested ([`DELAY_MS`]).
	timer:      Option<TimerId>,
	/// The card showing.
	tooltip:    Option<NodeId>,
	/// Until when (document ms) the next card shows at once ([`WARM_MS`]).
	warm_until: f64,
	/// The row a press, key or scroll silenced until the pointer leaves it.
	silenced:   Option<NodeId>,
	/// The sessions measuring the tab's panes, one per host.
	measures:   Vec<Measure>,
	/// The session's version they last followed: they follow the tab again
	/// only once it may have changed.
	measured:   Option<u64>,
	/// What they measured together.
	load:       Option<Load>,
}

/// A tab row under the pointer.
#[derive(Clone, Copy)]
struct Hover {
	/// The tab.
	tab:        u64,
	/// Its row: a strip's tab button or a vertical list's row.
	node:       NodeId,
	/// The list it is in: the card goes under a strip's tab, beside a
	/// vertical list's row.
	list:       List,
	/// [`stencil_ui::input::InputState::dismissals`] as the pointer came:
	/// a press, key or scroll before the card shows keeps it from showing.
	dismissals: u64,
}

const TAB_CARD: Sheet = stencil_ui::sheet!("../../styles/tab-card.css");

pub(in crate::view) fn install(app: &mut Tern) {
	app.subscribe_tracked(super::tabbar::strip(app), &[Capability::Procs], poll);
}

/// What a tab's processes use together, and the machines they run on.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Load {
	/// Percent of one core; `None` until a sample measured CPU.
	cpu:    Option<f32>,
	/// Resident memory in bytes.
	memory: u64,
	/// The machines' logical CPUs.
	cores:  usize,
	/// The machines' physical memory in bytes.
	total:  u64,
}

/// One host's session measuring the tab's panes there.
struct Measure {
	/// The host.
	host:    HostId,
	/// The session with its daemon.
	session: LoadSession,
	/// Its interval: [`FIRST`] until a sample measured CPU, then [`EVERY`].
	every:   Duration,
}

/// Has tab `tab`'s row `root` in `list` show the tab's card while the
/// pointer rests on it. Read the shortcut from the retained row at paint
/// time: reordering a tab can change its shortcut without replacing it.
///
/// No other view reads the card, and it draws itself: the pointer crossing
/// the tabs presents nothing else.
pub fn watch(ui: &mut Document, root: NodeId, tab: u64, list: List) {
	ui.on_event(root, EventKind::PointerEnter, move |doc, _| {
		let dismissals = doc.input().dismissals();
		super::defer_tracked(doc, move |app| {
			enter(app, Hover { tab, node: root, list, dismissals });
		});
	});
	ui.on_event(root, EventKind::PointerLeave, move |doc, _| {
		super::defer_tracked(doc, move |app| leave(app, root));
	});
}

/// Hides the card showing after a press, key or scroll, or while a menu is
/// open.
pub fn dismiss(app: &mut Tern) {
	let (Some(_), Some(hover)) = (app.tabcard.tooltip, &app.tabcard.hover) else {
		return;
	};
	if app.ui.input().dismissals() != hover.dismissals || super::menus::is_open(app) {
		app.tabcard.silenced = Some(hover.node);
		close(app);
	}
}

/// Brings the card showing up to date with its tab after a render, or
/// hides it ([`dismiss`]).
pub fn sync(app: &mut Tern) {
	dismiss(app);
	let (Some(root), Some(hover)) = (app.tabcard.tooltip, &app.tabcard.hover) else {
		return;
	};
	if !live(app, hover.node) {
		// Its list rebuilt the row: the new row under the pointer takes the
		// card over ([`enter`]); none did by the next frame, it goes.
		app.ui.after_for(root, 0.0, move |doc| {
			doc.emit(root, CheckLive);
		});
		return;
	}
	draw(app);
}

/// Takes what the load sessions measured (they wake the window as process
/// replies) and shows it.
pub fn poll(app: &mut Tern) {
	let card = &mut app.tabcard;
	if card.measures.is_empty() {
		return;
	}
	let mut load: Option<Load> = None;
	let mut slowed = false;
	for m in &mut card.measures {
		let Some((seq, loads)) = m.session.latest() else {
			continue;
		};
		if seq > 1 && m.every != EVERY {
			m.every = EVERY;
			slowed = true;
		}
		let sum = load.get_or_insert(Load { cpu: None, memory: 0, cores: 0, total: 0 });
		sum.cores += loads.cores;
		sum.total += loads.memory;
		for pane in loads.panes {
			sum.memory += pane.memory;
			if let Some(share) = pane.cpu {
				*sum.cpu.get_or_insert(0.0) += share;
			}
		}
	}
	if slowed {
		card.measured = None;
	}
	if slowed || load != card.load {
		card.load = load;
		draw(app);
	}
}

/// Moves the sessions measuring on `host` to its new connection `client`
/// ([`super::reconnect`]).
pub fn reattach(app: &mut Tern, host: HostId, client: &Client) {
	for m in &mut app.tabcard.measures {
		if m.host == host {
			m.session.reattach(client);
		}
	}
}

/// The pointer entered a tab's row: its card shows once it rests there, at
/// once while another shows or just hid. A row its list rebuilt under the
/// pointer takes over the same tab's card.
fn enter(app: &mut Tern, hover: Hover) {
	let card = &mut app.tabcard;
	if card.silenced == Some(hover.node) || card.hover.as_ref().is_some_and(|h| h.node == hover.node)
	{
		return;
	}
	if let Some(previous) = card.hover
		&& card.tooltip.is_some()
		&& previous.tab == hover.tab
	{
		let node = hover.node;
		let old = previous.node;
		// The card that shows stays: the rebuilt row's arrival is no press.
		card.hover = Some(Hover { dismissals: previous.dismissals, ..hover });
		if live(app, old) {
			HoverWatch::<NodeId>::suppress_tooltip(&mut app.ui, old, false);
		}
		HoverWatch::<NodeId>::suppress_tooltip(&mut app.ui, node, true);
		draw(app);
		return;
	}
	let warm = card.tooltip.is_some() || app.ui.now < card.warm_until;
	forget(app);
	app.tabcard.hover = Some(hover);
	if warm {
		open(app, true);
	} else {
		let node = hover.node;
		app.tabcard.timer = Some(app.ui.after_for(node, DELAY_MS, move |doc| {
			super::defer_tracked(doc, move |app| {
				if app.tabcard.hover.is_some_and(|h| h.node == node) {
					app.tabcard.timer = None;
					open(app, false);
				}
			});
		}));
	}
}

/// The pointer left row `node`: its card hides, unless its list rebuilt it
/// (the new row takes over, [`enter`]).
fn leave(app: &mut Tern, node: NodeId) {
	let card = &mut app.tabcard;
	if card.silenced == Some(node) {
		card.silenced = None;
	}
	if card.hover.as_ref().is_some_and(|h| h.node == node) && live(app, node) {
		forget(app);
	}
}

/// Shows the card of the tab under the pointer (`warm`: at once, without
/// rising in) and starts measuring it.
fn open(app: &mut Tern, warm: bool) {
	let Some((node, dismissals)) = app.tabcard.hover.as_ref().map(|h| (h.node, h.dismissals)) else {
		return;
	};
	if app.ui.input().dismissals() != dismissals {
		app.tabcard.silenced = Some(node);
		return;
	}
	if !live(app, node) || super::menus::is_open(app) {
		return;
	}
	let ui = &mut app.ui;
	let body = ui.body();
	let root = ui!(retain ui, body =>
		<div class="tbc" class:warm={warm} role="tooltip" aria-hidden="true"/>
	);
	ui.attach_component_sheets(root, "tn-tab-card", &[TAB_CARD]);
	// Over everything, passive: the tooltip tier, no Escape, no trap.
	ui.show_top_layer(root, LayerTier::Tooltip, InputTrap::None);
	// Over a browser block's native page too.
	ui.set_native_hole(root, true);
	ui.on_action::<CheckLive>(root, move |doc, _| {
		super::defer_tracked(doc, move |app| {
			if app.tabcard.tooltip == Some(root)
				&& app.tabcard.hover.is_some_and(|h| !live(app, h.node))
			{
				forget(app);
			}
		});
		true
	});
	HoverWatch::<NodeId>::suppress_tooltip(ui, node, true);
	app.tabcard.tooltip = Some(root);
	draw(app);
}

/// Hides the card showing and stops measuring; the next card shows at once
/// for [`WARM_MS`].
fn close(app: &mut Tern) {
	let card = &mut app.tabcard;
	card.measures.clear();
	card.measured = None;
	card.load = None;
	let Some(root) = card.tooltip.take() else {
		return;
	};
	card.warm_until = app.ui.now + WARM_MS;
	if app.ui.contains(root) {
		app.ui.remove(root);
	}
	if let Some(hover) = card.hover
		&& live(app, hover.node)
	{
		HoverWatch::<NodeId>::suppress_tooltip(&mut app.ui, hover.node, false);
	}
}

/// Forgets the tab under the pointer: its card hides, or will not show.
fn forget(app: &mut Tern) {
	close(app);
	if let (Some(hover), Some(timer)) = (app.tabcard.hover.take(), app.tabcard.timer.take())
		&& app.ui.contains(hover.node)
	{
		app.ui.cancel_timer_for(hover.node, timer);
	}
}

/// The layout pass positions the card. Never force layout while updating it.
fn draw(app: &mut Tern) {
	let (Some(root), Some(hover)) = (app.tabcard.tooltip, app.tabcard.hover) else {
		return;
	};
	// A load reply can arrive between detaching the old row and handing
	// this card to its replacement. CheckLive owns that handoff.
	if !live(app, hover.node) {
		return;
	}
	if app.tabcard.measured != Some(app.session.version) {
		measure(app, hover.tab);
	}
	let s = &app.session;
	let Some(tab) = s.tabs.iter().find(|t| t.id == hover.tab) else {
		forget(app);
		return;
	};
	let name = super::tabbar::tab_name(s, &app.plugins, tab);
	let keys = super::tabrow::keys(&app.ui, hover.node);
	let panes = tab
		.blocks()
		.into_iter()
		.filter_map(|id| s.pane(id))
		.map(|pane| {
			let card = Card::of(s, pane);
			(card, card.beside(pane.label()))
		});
	let measuring = !app.tabcard.measures.is_empty();
	let load = app.tabcard.load;
	let doc = &mut app.ui;
	let mut gauges = None::<NodeId>;
	ui!(patch doc, root =>
		<div>
			if let Some(label) = name.as_deref() {
				<div class="tbc-head">
					<span class="tbc-name">{label}</span>
					if !keys.is_empty() {
						<Kbds class="tbc-keys" props={Kbds::default().keys(&shortcut_keys(&keys))}/>
					}
				</div>
			}
			for (i, (card, label)) in panes.enumerate(), key = card.pane {
				<div class="tbc-pane">
					<span class="tbc-ic">{deck::Face(&card)}</span>
					<span class="tbc-label">{label.as_str()}</span>
					if i == 0 && name.is_none() && !keys.is_empty() {
						<Kbds class="tbc-keys" props={Kbds::default().keys(&shortcut_keys(&keys))}/>
					}
				</div>
			}
			if measuring { <div ref={&mut gauges} class="tbc-load"/> }
		</div>
	);
	if let Some(row) = gauges {
		let (cpu_share, mem_share) = shares(load, tab.limits);
		let cpu = load
			.and_then(|l| l.cpu)
			.map_or_else(|| String::from("–"), cpu_text);
		let memory = load.map_or_else(|| String::from("–"), |l| units::size(l.memory));
		let figures = [(Icon::Cpu, cpu, cpu_share), (Icon::Ram, memory, mem_share)];
		ui!(patch doc, row =>
			<div>
				for (icon, text, share) in figures, key = icon {
					<span class="tbc-fig" data-level={level(share)}>
						<span class="tbc-ico"><Icon props={icon}/></span>
						<span class="tbc-v">{text.as_str()}</span>
						<span class="tbc-g"><span class="tbc-gf" style:--v={share.unwrap_or(0.0).clamp(0.0, 1.0)}/></span>
					</span>
				}
			</div>
		);
	}
}

fn level(share: Option<f32>) -> Option<&'static str> {
	let share = share?;
	if share >= LEVELS.1 {
		Some("bad")
	} else {
		(share >= LEVELS.0).then_some("warn")
	}
}

/// Keeps the card anchored beside its row ([`stencil_window::Doc::fit`]):
/// the layout pass places it where the row ends up, after the strip
/// followed its scroll. Replaces the anchor only when it changed.
pub fn fit(app: &mut Tern) {
	let (Some(root), Some(Hover { node: host, list, .. })) =
		(app.tabcard.tooltip, app.tabcard.hover)
	else {
		return;
	};
	if !live(app, host) || !app.ui.contains(root) {
		return;
	}
	let dock = (super::shell::layout(app) == Some(crate::settings::Layout::Dock))
		.then(|| super::tabbar::strip(app));
	let spec = anchor(&app.ui, host, list, dock);
	app.ui
		.set_layer_anchor_sizing(root, Some(spec), AnchorSizing::Fixed(Overflow::Flip));
}

#[derive(Clone, Copy)]
struct CheckLive;

/// CPU in percent of one core: one decimal below 10 %, whole above.
fn cpu_text(cpu: f32) -> String {
	if cpu < 10.0 {
		format!("{}%", units::share(cpu))
	} else {
		format!("{cpu:.0}%")
	}
}

/// The shares of what the tab may use that its CPU and memory fill: of its
/// resource limits, else of the machines; `None` until measured.
#[expect(clippy::cast_precision_loss, reason = "a gauge's share")]
fn shares(load: Option<Load>, limits: Limits) -> (Option<f32>, Option<f32>) {
	let Some(load) = load else {
		return (None, None);
	};
	let cores = limits
		.cpus
		.map_or(load.cores as f32, |n| f32::from(n.get()));
	let cpu = load.cpu.filter(|_| cores > 0.0).map(|cpu| {
		if cpu >= HOT_CPU {
			1.0
		} else {
			cpu / (100.0 * cores)
		}
	});
	let room = limits
		.memory_mib
		.map_or(load.total, |mib| u64::from(mib.get()) << 20);
	let memory = (room > 0).then_some(load.memory as f32 / room as f32);
	(cpu, memory)
}

/// Where the card stands beside row `host`, for the layout pass to place
/// inside the window: under a strip's tab, over the dock's capsule
/// (`dock`, holding the tab) at the tab's left edge, right of a vertical
/// list's row. Reads the row's last laid-out box only.
fn anchor(ui: &Document, host: NodeId, list: List, dock: Option<NodeId>) -> AnchorPlacement {
	let size = ui.box_size(host);
	match list {
		List::Bar => match dock.filter(|&d| ui.ancestors(host).any(|a| a == d)) {
			Some(dock) => {
				// The capsule's band at the tab's columns.
				let top = ui.offset_in(host, dock).y;
				let band = Rect::new(0.0, -top, size.w, ui.box_size(dock).h);
				AnchorPlacement {
					anchor: Anchor::Local {
						node:   host,
						rect:   PxRect::new(band),
						offset: Vec2::ZERO,
					},
					prefer: Side::Above,
					gap:    GAP + 2.0,
					margin: EDGE,
				}
			},
			None => AnchorPlacement {
				anchor: Anchor::Node(host),
				prefer: Side::Below,
				gap:    GAP,
				margin: EDGE,
			},
		},
		List::Vertical => AnchorPlacement {
			// The row's top right corner, the card's top left past the gap.
			anchor: Anchor::Local {
				node:   host,
				rect:   PxRect::new(Rect::new(size.w, 0.0, 0.0, 0.0)),
				offset: Vec2::new(GAP, 0.0),
			},
			prefer: Side::Below,
			gap:    0.0,
			margin: EDGE,
		},
	}
}

/// Measures tab `tab`'s terminals: one session per host they run on, each
/// told the panes there and its interval (unchanged runs send nothing).
fn measure(app: &mut Tern, tab: u64) {
	let Tern { session: s, tabcard, .. } = app;
	tabcard.measured = Some(s.version);
	let mut hosts: Vec<(HostId, Vec<u64>)> = Vec::new();
	let blocks = s.tabs.iter().find(|t| t.id == tab).map(|t| t.blocks());
	for id in blocks.into_iter().flatten() {
		if s.pane(id).is_none_or(|p| p.term.is_none()) {
			continue;
		}
		let host = hosts::host_of(id);
		if let Some((_, panes)) = hosts.iter_mut().find(|(h, _)| *h == host) {
			panes.push(hosts::native(id));
		} else {
			hosts.push((host, vec![hosts::native(id)]));
		}
	}
	let measures = &mut tabcard.measures;
	measures.retain(|m| hosts.iter().any(|&(h, _)| h == m.host));
	for (host, panes) in hosts {
		if !measures.iter().any(|m| m.host == host)
			&& let Some(client) = s.screen_client(host).filter(|c| c.runs_load())
		{
			measures.push(Measure { host, session: client.load_session(), every: FIRST });
		}
		if let Some(m) = measures.iter().find(|m| m.host == host) {
			m.session.run(true, m.every, panes);
		}
	}
}

/// Whether row `node` is still in the document.
fn live(app: &Tern, node: NodeId) -> bool {
	app.ui.contains(node) && app.ui.is_attached(node)
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use stencil_ui::css::Property;

	use super::*;
	use crate::{session::Session, settings::Settings};

	/// The pointer crossing the tabs shows and hides their card without
	/// presenting the window's other views.
	#[test]
	fn the_pointer_over_the_tabs_presents_no_view() {
		use stencil_ui::{InputEvent, Modifiers, Pointer, ScrollPhase};

		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.session.new_tab();
		app.render();
		for now in [0.0, 2000.0, 4000.0] {
			stencil_window::update(&mut app, now);
		}
		let presents = super::super::reactive::count_presents(&mut app);
		let hover = |app: &mut Tern, at: Vec2| {
			app.ui.handle_input(InputEvent::PointerMove {
				x:       at.x,
				y:       at.y,
				pointer: Pointer::MOUSE,
				mods:    Modifiers::default(),
			});
			app.drain_deferred();
		};
		let rest = |app: &mut Tern, until: f64| {
			app.ui.update(until);
			app.ui.run_callbacks();
			app.drain_deferred();
		};
		let rows = app.ui.query_all("#tabbar .tt").unwrap();
		for &row in &rows {
			let at = app.ui.rect(row).raw().center();
			hover(&mut app, at);
			assert_eq!(app.tabcard.hover.map(|h| h.node), Some(row));
		}
		rest(&mut app, 4000.0 + 2.0 * DELAY_MS);
		assert!(app.tabcard.tooltip.is_some(), "the card shows once the pointer rests");
		hover(&mut app, Vec2::new(640.0, 500.0));
		assert!(app.tabcard.tooltip.is_none(), "it goes as the pointer leaves");

		let at = app.ui.rect(rows[0]).raw().center();
		hover(&mut app, at);
		rest(&mut app, 4000.0 + 4.0 * DELAY_MS);
		assert!(app.tabcard.tooltip.is_some());
		app.ui.handle_input(InputEvent::Wheel {
			x:        at.x,
			y:        at.y,
			dx:       0.0,
			dy:       10.0,
			precise:  false,
			phase:    ScrollPhase::None,
			momentum: ScrollPhase::None,
			mods:     Modifiers::default(),
		});
		app.drain_deferred();
		assert!(app.tabcard.tooltip.is_none(), "a wheel tick alone dismisses the card");
		assert_eq!(presents.get(), 0);
	}

	/// A render with the card showing reads no layout (that would force
	/// style and layout in the middle of it); the frame's fit puts the card
	/// beside its tab.
	#[test]
	fn a_sync_leaves_placing_the_card_to_the_frame() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		stencil_window::update(&mut app, 0.0);
		let row = app.ui.query_all("#tabbar .tt").unwrap()[0];
		let tab = app.session.tabs[0].id;
		let dismissals = app.ui.input().dismissals();
		app.tabcard.hover = Some(Hover { tab, node: row, list: List::Bar, dismissals });
		open(&mut app, true);
		stencil_window::update(&mut app, 100.0);
		let body = app.ui.body();
		app.ui.style(body).set(Property::Opacity, 0.99);
		let flushes = app.ui.flush_times().flushes;
		sync(&mut app);
		assert_eq!(app.ui.flush_times().flushes, flushes, "the sync laid nothing out");
		stencil_window::update(&mut app, 200.0);
		let card = app.tabcard.tooltip.expect("the card shows");
		let (r, under) = (app.ui.rect(card).raw(), app.ui.rect(row).raw());
		assert!(r.w > 0.0 && r.h > 0.0, "{r:?}");
		assert!(r.y >= under.y + under.h || r.y + r.h <= under.y, "{r:?} beside {under:?}");
		assert!(r.x < under.x + under.w && r.x + r.w > under.x, "{r:?} over {under:?}");
	}
}
