//! The card a sheet wears on the plane, as stencil-app's agent canvas draws
//! a run's sheet.
//!
//! On top: its kind, what it was asked and how long its turn has run; at
//! its foot: what it does now and how many tools it ran; over it the fog
//! its ring washes it with (`--wp-fog`, which the core's [`super::write`]
//! sets), a glint the ring sweeps across it as it turns to the front, and
//! scan lines as a turn starts. The head stands in for its pane's header:
//! the sheet moves by it, and its double-click frames the sheet. Nothing of
//! its program's chrome for a whole window shows while it lies on the
//! plane, omp's welcome and its dock (the composer) included; both come
//! back while a surface shows it ([`super::xp`], workplane.css). A tile
//! wears a preview's head: what it shows, and whether its agent just wrote
//! it ([`Badge`]).
//!
//! A click on a sheet goes into it, as on stencil-app's front sheet, unless
//! it lands on a control, on the head or ends a selection; on a tile it
//! goes into the tile.

use std::time::Duration;

use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_term::{
	Document, Kind, Node,
	status::State,
	surface::part::{self, Chat},
};
use stencil_termview::GridMenu;
use stencil_ui::{
	Document as UiDoc, Event, EventKind, NodeId, PointerButton, RetainedComponent, TimerId, ui,
};
use tern_icons::Icon;

use super::{Stage, Tern, WorkplaneView, ring, xp};
use crate::{
	layout::Sheet,
	plugins::ops::agents,
	session::{Pane, Session, duration},
	view::menus,
};

/// How often the clocks of working sheets under a minute tick (ms), while
/// [`duration`] shows tenths (`12.3s`).
const TICK_MS: f64 = 200.0;
/// How often the clocks of working sheets at or past a minute tick (ms), once
/// [`duration`] shows whole seconds (`1m 02s`).
const TICK_SLOW_MS: f64 = 1000.0;
/// Elapsed threshold at which [`duration`] switches from tenths to whole
/// seconds.
const SLOW_AFTER: Duration = Duration::from_secs(60);

/// Clock refresh period for live sheets: 200 ms while any live sheet is under
/// a minute (where [`duration`] displays tenths), and 1000 ms once all live
/// sheets display whole seconds.
const fn tick_interval(sub_minute: bool) -> f64 {
	if sub_minute { TICK_MS } else { TICK_SLOW_MS }
}
/// What a click on a sheet or tile does not go in through: its controls,
/// its head and its resize grips.
const CONTROLS: &str = "button, a, input, textarea, select, [role='button'], [role='link'], \
                        [contenteditable], .wp-head, .wp-tile-head, .tn-pip-grip";

/// What a tile's agent did to the file it shows, until the user goes into
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(desktop), expect(dead_code, reason = "only desktop watches artifacts"))]
pub(super) enum Badge {
	/// Its agent wrote it while the plane watched.
	New,
	/// Its agent wrote it again while it hung.
	Updated,
}

/// What one Workplane put on its sheets' and tiles' panes.
#[derive(Debug, Default)]
pub(super) struct Chrome {
	/// Pane identities to release when a card leaves this plane.
	panes:             HashSet<u64>,
	/// The tiles whose files their agents just wrote.
	badges:            HashMap<u64, Badge>,
	/// Ticks the clocks while an agent works.
	pub(super) timer:  Option<TimerId>,
	/// Whether the window was occluded on the last [`sync`].
	pub(super) hidden: bool,
	/// Number of [`sync`] runs on this plane (tests).
	#[cfg(test)]
	pub(super) syncs:  usize,
}

/// Inputs borrowed only while presenting a pane on a plane.
struct CardProps<'a> {
	plane:   u64,
	session: &'a Session,
	block:   &'a Pane,
	sheet:   Option<&'a Sheet>,
	badge:   Option<Badge>,
	now:     jiff::Timestamp,
}

enum Face {
	Sheet(SheetFace),
	Tile { kind: TileKind, name: String, badge: Option<Badge> },
}

#[derive(Default)]
struct SheetFace {
	/// The transcript is expensive to walk. Re-read it only once per screen
	/// version.
	facts:   Option<(u64, Facts)>,
	title:   String,
	/// A completed turn keeps its last elapsed time.
	time:    String,
	/// Current turn's elapsed duration while [`Self::live`], used to choose
	/// [`TICK_MS`] under a minute vs [`TICK_SLOW_MS`] once in whole seconds.
	elapsed: Option<Duration>,
	live:    bool,
	kind:    String,
	act:     String,
	n:       String,
	arts:    usize,
}

enum TileKind {
	Web,
	File,
	Term,
}

struct Card {
	plane: u64,
	pane:  u64,
	face:  Face,
}

#[derive(Clone, Copy)]
enum CardAction {
	Enter,
	Frame,
	Close,
}

impl RetainedComponent for Card {
	type Action = CardAction;
	type Props<'a> = Option<CardProps<'a>>;
	type State = Option<Self>;

	fn mount(doc: &mut UiDoc, root: NodeId, props: Self::Props<'_>) -> (NodeId, Self::State) {
		// The stage owns the pane. Its card owns only the slots it patches
		// here, never the block's body, its composer or its resize grips.
		doc.on_event(root, EventKind::Click, enter);
		let mut state = None;
		Self::patch(doc, root, &mut state, props);
		(root, state)
	}

	fn patch(_: &mut UiDoc, _: NodeId, state: &mut Self::State, props: Self::Props<'_>) {
		let Some(props) = props else {
			*state = None;
			return;
		};
		let block = props.block;
		let face = if let Some(sheet) = props.sheet {
			let mut face = match state.take() {
				Some(Self { plane, face: Face::Sheet(face), .. }) if plane == props.plane => face,
				_ => SheetFace::default(),
			};
			face.update(props.session, sheet, block, props.now);
			Face::Sheet(face)
		} else {
			let kind = if block.page().is_some() {
				TileKind::Web
			} else if block.file().is_some() {
				TileKind::File
			} else {
				TileKind::Term
			};
			Face::Tile { kind, name: block.label(), badge: props.badge }
		};
		*state = Some(Self { plane: props.plane, pane: block.id, face });
	}

	fn render(doc: &mut UiDoc, root: NodeId, state: &mut Self::State) {
		let face = state.as_ref().map(|card| &card.face);
		let live = matches!(face, Some(Face::Sheet(sheet)) if sheet.live);
		ui!(patch doc, root =>
			<section class:wp-sheet={matches!(face, Some(Face::Sheet(_)))}
				class:wp-tile={matches!(face, Some(Face::Tile { .. }))} class:live={live}>
				if let Some(Face::Sheet(sheet)) = face {
					<div class="wp-head"
						on:pointerdown={move |doc, ev| press(doc, root, ev)}
						on:dblclick={|doc, ev| {
							ev.stop();
							doc.emit(ev.current, CardAction::Frame);
						}}>
						<i class="dot"/>
						<span class="kind">{sheet.kind.as_str()}</span>
						<span class="title" title={sheet.title.as_str()}>
							{tr!("stage.workplane.sheet_title", title = sheet.title.as_str())}
						</span>
						<span class="grow"/>
						<span class="arts" class:on={sheet.arts > 0}>
							<i:doc/>
							<span>{sheet.arts}</span>
						</span>
						<span class="time">{sheet.time.as_str()}</span>
					</div>
					<div class="wp-foot" aria-hidden="true">
						<i class="spin"/>
						<span class="act">{sheet.act.as_str()}</span>
						<span class="n">{sheet.n.as_str()}</span>
					</div>
					<div class="wp-fog" aria-hidden="true"/>
					<div class="wp-glint" aria-hidden="true"/>
					<div class="wp-scan t" aria-hidden="true"/>
					<div class="wp-scan b" aria-hidden="true"/>
				} else if let Some(Face::Tile { kind, name, badge }) = face {
					<div class="wp-tile-head">
						match kind {
							TileKind::Web => <i:globe/>,
							TileKind::File => <i:doc/>,
							TileKind::Term => <i:terminal/>,
						}
						<span class="name">{name.as_str()}</span>
						<span class="badge" class:on={badge.is_some()}>
							{match badge {
								Some(Badge::New) => tr!("stage.workplane.badge_new"),
								Some(Badge::Updated) => tr!("stage.workplane.badge_updated"),
								None => "".into(),
							}}
						</span>
					</div>
				}
			</section>
		);
	}

	fn action(doc: &mut UiDoc, _: NodeId, state: &mut Self::State, action: &CardAction) -> bool {
		let Some(card) = state else {
			return false;
		};
		let (plane, pane, action) = (card.plane, card.pane, *action);
		super::super::defer(doc, move |app| {
			if app.session.workplane_of(pane) != Some(plane) {
				return;
			}
			match action {
				CardAction::Enter => click(app, pane),
				CardAction::Frame => super::frame(app, plane, pane),
				CardAction::Close => {
					super::super::guard::close(app, super::super::guard::Target::Pane(pane));
				},
			}
		});
		true
	}
}

impl Chrome {
	/// Takes what it put on the panes away, as its Workplane goes.
	pub(super) fn release(&self, ui: &mut UiDoc, stage: &Stage, plane: u64) {
		for &pane in &self.panes {
			take_off(ui, stage, plane, pane);
		}
	}

	/// A sheet can move to a different tab while this plane is hidden.
	/// Release its pane there and then, not when this tab next shows.
	pub(super) fn prune(
		&mut self,
		ui: &mut UiDoc,
		stage: &Stage,
		plane: u64,
		tab: &crate::session::Tab,
	) {
		self.panes.retain(|&pane| {
			let keep = tab.on_plane(pane);
			if !keep {
				take_off(ui, stage, plane, pane);
			}
			keep
		});
		self.badges.retain(|&pane, _| tab.on_plane(pane));
	}

	/// Badges tile `pane`: its agent just wrote the file it shows.
	#[cfg_attr(not(desktop), expect(dead_code, reason = "only desktop watches artifacts"))]
	pub(super) fn badge(&mut self, pane: u64, badge: Badge) {
		self.badges.insert(pane, badge);
	}

	/// Clears tile `pane`'s badge: the user went into it.
	pub(super) fn seen(&mut self, pane: u64) {
		self.badges.remove(&pane);
	}
}

/// The ring's back chip names the sheet by its prompt.
pub(super) fn title(app: &Tern, pane: u64) -> Option<&str> {
	let root = app.stage.pane_root(pane)?;
	let card = app.ui.component_state::<Card>(root)?.as_ref()?;
	match &card.face {
		Face::Sheet(sheet) if !sheet.title.is_empty() => Some(&sheet.title),
		_ => None,
	}
}

/// A pane may already have moved to another plane by the time its old
/// owner is released. Leave the new owner's card intact.
fn take_off(ui: &mut UiDoc, stage: &Stage, plane: u64, pane: u64) {
	if let Some(root) = stage.pane_root(pane)
		&& let Some(Some(card)) = ui.component_state::<Card>(root)
		&& card.plane == plane
	{
		xp::restore(ui, root, plane);
		ui.patch_component::<Card>(root, None);
	}
}

/// Follows the session for Workplane `id`, which shows: each sheet and tile
/// wears its card, saying what its block does now.
pub(super) fn sync(app: &mut Tern, id: u64) {
	let Tern { ui, stage, session, .. } = app;
	let Some(tab) = session
		.tabs
		.iter()
		.find(|t| t.root == crate::layout::Node::Leaf(id))
	else {
		return;
	};
	let Some(view) = stage.registered_mut::<WorkplaneView>(id) else {
		return;
	};
	let view_root = view.root;
	let mut chrome = std::mem::take(&mut view.chrome);
	chrome.hidden = ui.occluded();
	#[cfg(test)]
	{
		chrome.syncs += 1;
	}
	chrome.prune(ui, stage, id, tab);
	let now = stencil_time::clock::now();
	let mut live = false;
	let mut sub_minute = false;
	for sheet in &tab.sheets {
		for pane in sheet.panes() {
			let (Some(root), Some(block)) = (stage.pane_root(pane), session.pane(pane)) else {
				continue;
			};
			chrome.panes.insert(pane);
			let props = Some(CardProps {
				plane: id,
				session,
				block,
				sheet: (sheet.pane == pane).then_some(sheet),
				badge: chrome.badges.get(&pane).copied(),
				now,
			});
			if ui.component_state::<Card>(root).is_some() {
				ui.patch_component::<Card>(root, props);
			} else {
				ui.mount_component::<Card>(root, props);
			}
			if let Some(Some(Card { face: Face::Sheet(sheet), .. })) = ui.component_state::<Card>(root)
				&& sheet.live
			{
				live = true;
				sub_minute |= sheet.elapsed.is_none_or(|d| d < SLOW_AFTER);
			}
		}
	}
	if live && !chrome.hidden {
		if chrome.timer.is_none() {
			let delay = tick_interval(sub_minute);
			chrome.timer = Some(ui.after_for(view_root, delay, move |doc| {
				doc.emit(view_root, super::WorkplaneAction::TickChrome);
			}));
		}
	} else if let Some(timer) = chrome.timer.take() {
		ui.cancel_timer_for(view_root, timer);
	}
	stage
		.registered_mut::<WorkplaneView>(id)
		.expect("mounted plane")
		.chrome = chrome;
}

fn press(doc: &mut UiDoc, root: NodeId, ev: &mut Event) {
	if ev.button == PointerButton::Auxiliary {
		ev.prevent();
		ev.stop();
		doc.emit(ev.current, CardAction::Close);
		return;
	}
	if ev.button == PointerButton::Secondary || (cfg!(target_os = "macos") && ev.mods.secondary) {
		ev.stop();
	}
	if let Some(Some(card)) = doc.component_state::<Card>(root) {
		let pane = card.pane;
		let mut ev = ev.clone();
		super::super::defer(doc, move |app| head_press(app, pane, &mut ev));
	}
}

/// Listen for clicks only while the pane actually wears a card. Its
/// ordinary block listeners still own controls, selections and XP.
fn enter(doc: &mut UiDoc, ev: &mut Event) {
	if ev.button != PointerButton::Primary
		|| !matches!(doc.component_state::<Card>(ev.current), Some(Some(_)))
		|| doc.has_class(ev.current, "xp")
		|| doc.closest(ev.target, CONTROLS).is_some()
		|| !stencil_ui::input::selection_text(doc).is_empty()
	{
		return;
	}
	ev.stop();
	doc.emit(ev.current, CardAction::Enter);
}

/// A press on sheet `pane`'s head: it takes the focus and moves by the
/// primary button; the secondary opens its block's menu.
fn head_press(app: &mut Tern, pane: u64, ev: &mut stencil_ui::Event) {
	let secondary =
		ev.button == PointerButton::Secondary || (cfg!(target_os = "macos") && ev.mods.secondary);
	super::grab(app, pane, ev);
	if secondary {
		menus::pane_menu(app, pane, GridMenu { x: ev.x, y: ev.y, ..GridMenu::default() });
	}
}

/// A click on pane `pane` on the plane: a sheet or tile goes in, unless it
/// landed on a control or the head, ended a selection or a surface shows it
/// already; a sheet its ring turned away turns back to the front.
fn click(app: &mut Tern, pane: u64) {
	let Some(id) = app
		.session
		.workplane_of(pane)
		.filter(|&plane| plane != pane)
	else {
		return;
	};
	if app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.is_some_and(|view| view.xp.is_open())
	{
		return;
	}
	let tile = app.session.tile(pane).is_some();
	if !tile && ring::press_sheet(app, id, pane) {
		return;
	}
	let target = if tile {
		if let Some(view) = app
			.stage
			.registered_mut::<crate::view::workplane::WorkplaneView>(id)
		{
			view.chrome.seen(pane);
		}
		xp::Target::Tile(pane)
	} else {
		xp::Target::Sheet(pane)
	};
	xp::open(app, id, target);
}

impl SheetFace {
	fn update(&mut self, session: &Session, sheet: &Sheet, block: &Pane, now: jiff::Timestamp) {
		let version = block
			.term
			.as_ref()
			.or(block.ended.as_ref())
			.map(|term| term.screen().version());
		match version {
			Some(v) if self.facts.as_ref().is_none_or(|(seen, _)| *seen != v) => {
				let facts = agents::chat(block).map_or_default(|surface| Facts::of(surface.doc()));
				self.facts = Some((v, facts));
			},
			None => self.facts = None,
			Some(_) => {},
		}
		let empty = Facts::default();
		let facts = self.facts.as_ref().map_or(&empty, |(_, facts)| facts);
		// A document outlives its program as that left it.
		self.live =
			block.alive() && (block.working() || facts.working.is_some() || facts.running > 0);
		self.elapsed = block
			.signals
			.since
			.filter(|_| self.live)
			.map(|since| Duration::try_from(now.duration_since(since)).unwrap_or_default());
		if let Some(elapsed) = self.elapsed {
			self.time = duration(elapsed);
		}
		self.act = if self.live && facts.running > 0 {
			tr!("stage.workplane.waiting_on", count = facts.running)
		} else if self.live {
			facts
				.working
				.as_ref()
				.filter(|label| !label.is_empty())
				.cloned()
				.unwrap_or_else(|| tr!("stage.workplane.working").into_owned())
		} else {
			match block.state() {
				Some(State::Blocked) => tr!("stage.workplane.needs_you").into_owned(),
				Some(State::Error) => tr!("stage.workplane.failed").into_owned(),
				Some(State::Done) => tr!("stage.workplane.done").into_owned(),
				_ if block.agent.prompt.is_some() => tr!("stage.workplane.starting").into_owned(),
				_ if facts.prompt.is_some() || !self.time.is_empty() => {
					tr!("stage.workplane.done").into_owned()
				},
				_ => tr!("stage.workplane.ready").into_owned(),
			}
		};
		self.kind = if block.is_agent() {
			tr!("stage.workplane.kind_agent")
		} else {
			tr!("stage.workplane.kind_shell")
		}
		.into_owned();
		self.arts = sheet
			.tiles
			.iter()
			.filter(|t| session.pane(t.pane).is_some_and(|p| p.file().is_some()))
			.count();
		if let Some(prompt) = facts
			.prompt
			.as_deref()
			.or_else(|| block.agent.prompt.as_ref().map(|p| p.text()))
		{
			prompt.clone_into(&mut self.title);
		} else {
			self.title = block.label();
		}
		self.n = match facts.tools {
			0 => String::new(),
			count => tr!("stage.workplane.tools", count = count),
		};
	}
}

/// What a sheet's card reads of its omp's document.
#[derive(Clone, Debug, Default, PartialEq)]
struct Facts {
	/// The first prompt it was given.
	prompt:  Option<String>,
	/// The label of its working row while a turn runs (`omp.working`).
	working: Option<String>,
	/// How many of its subagents run.
	running: usize,
	/// How many tools it ran.
	tools:   usize,
}

impl Facts {
	/// Reads `doc`: its transcript (`main`), its subagents ([`ring::running`])
	/// and its dock.
	fn of(doc: &Document) -> Self {
		let mut facts = Self { running: ring::running(doc), ..Self::default() };
		if let Some(main) = doc.get("main") {
			facts.walk(doc, main);
		}
		if let Some(dock) = doc.get("dock") {
			let working = find(doc, dock, &|n| role(n) == "omp.working");
			facts.working = working.map(|row| {
				find(doc, row, &|n| role(n) == "omp.working.label")
					.map_or_default(|label| text(doc, label))
			});
		}
		facts
	}

	/// Takes in what `node` and its subtree say.
	fn walk(&mut self, doc: &Document, node: &Node) {
		if part::chat(node) == Some(Chat::Prompt) && self.prompt.is_none() {
			// What was asked, not the card's time or its tools' row.
			let said = doc
				.children(node)
				.find(|n| n.kind() == Kind::Md)
				.or_else(|| {
					doc.children(node)
						.find(|n| n.kind() == Kind::Text && role(n).is_empty())
				})
				.map(|n| text(doc, n))
				.filter(|t| !t.is_empty());
			self.prompt = said;
		}
		if node.kind() == Kind::Tool || (node.kind() == Kind::Card && part::omp_tool(node).is_some())
		{
			self.tools += 1;
		}
		for child in doc.children(node) {
			self.walk(doc, child);
		}
	}
}

/// `node`'s omp role, else empty.
fn role(node: &Node) -> &str {
	node
		.prop("role")
		.and_then(|r| r.as_str())
		.unwrap_or_default()
}

/// The first node at or under `node` that `hit` takes.
fn find<'a>(doc: &'a Document, node: &'a Node, hit: &dyn Fn(&Node) -> bool) -> Option<&'a Node> {
	if hit(node) {
		return Some(node);
	}
	doc.children(node).find_map(|child| find(doc, child, hit))
}

/// The text `node` and its subtree show, on one line.
fn text(doc: &Document, node: &Node) -> String {
	fn collect(doc: &Document, node: &Node, out: &mut String) {
		let own = node.text();
		if !own.is_empty() {
			out.push_str(own);
			out.push(' ');
		} else if let Some(spans) = node.prop("spans").and_then(|s| s.as_array()) {
			for span in spans {
				if let Some(t) = span.get("t").and_then(|t| t.as_str()) {
					out.push_str(t);
				}
			}
			out.push(' ');
		}
		for child in doc.children(node) {
			collect(doc, child, out);
		}
	}
	let mut out = String::new();
	collect(doc, node, &mut out);
	out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
	use serde_json::{Value, json};
	use stencil_term::{Config, Screen};

	use super::*;

	/// A screen whose omp surface holds `ops` (TSP `add`s under its regions
	/// `main` and `dock`).
	fn screen(ops: Value) -> Screen {
		let mut screen = Screen::with_config(80, 24, Config { surfaces: true, ..Config::default() });
		let mut send = |verb: &str, body: Value| {
			screen.feed(format!("\x1b_tsp;{verb};{body}\x1b\\").as_bytes());
		};
		send("o", json!({"id": "s1", "mode": "inline", "role": "omp.session"}));
		send(
			"f",
			json!({"sf": "s1", "s": 1, "ops": [
				["add", "main", "s1", null, {"id": "main", "k": "col"}],
				["add", "dock", "s1", null, {"id": "dock", "k": "col"}],
			]}),
		);
		send("f", json!({"sf": "s1", "s": 2, "ops": ops}));
		screen
	}

	/// What a card reads of the surface `ops` build.
	fn facts(ops: Value) -> Facts {
		Facts::of(screen(ops).surfaces().live().expect("surface").doc())
	}

	#[test]
	fn a_card_reads_the_first_prompt_the_working_row_and_what_its_agent_ran() {
		let facts = facts(json!([
			["add", "p", "main", null, { "id": "p", "k": "card", "p": { "role": "omp.user" },
				"c": [
					{ "id": "p.t", "k": "text", "p": { "role": "omp.user.time", "text": "17:50" } },
					{ "id": "p.0", "k": "md", "p": { "text": "Audit the  auth module" } },
				] }],
			["add", "q", "main", null, { "id": "q", "k": "card", "p": { "role": "omp.user" },
				"c": [{ "id": "q.0", "k": "md", "p": { "text": "Now add rate limiting" } }] }],
			["add", "t1", "main", null, { "id": "t1", "k": "card", "p": { "role": "omp.tool.read" } }],
			["add", "t2", "main", null, { "id": "t2", "k": "card", "p": { "role": "omp.tool.task" },
				"c": [
					{ "id": "a1", "k": "agent", "p": { "name": "Map", "status": "running" } },
					{ "id": "a2", "k": "agent", "p": { "name": "Audit", "status": "done" } },
					{ "id": "a3", "k": "agent", "p": { "name": "Rate", "status": "running" } },
				] }],
			["add", "w", "dock", null, { "id": "w", "k": "row", "p": { "role": "omp.working" },
				"c": [
					{ "id": "w.age", "k": "elapsed", "p": { "age": 3400 } },
					{ "id": "w.label", "k": "shimmer",
						"p": { "role": "omp.working.label", "text": "Watching 3 agents" } },
				] }],
		]));
		assert_eq!(facts, Facts {
			prompt:  Some(String::from("Audit the auth module")),
			working: Some(String::from("Watching 3 agents")),
			running: 2,
			tools:   2,
		});
	}

	#[test]
	fn a_card_without_a_turn_running_has_no_working_row() {
		let facts = facts(json!([
			["add", "r", "main", null, { "id": "r", "k": "card", "p": { "role": "omp.assistant" },
				"c": [{ "id": "r.0", "k": "md", "p": { "text": "Done." } }] }],
		]));
		assert_eq!(facts, Facts::default());
	}

	#[test]
	fn live_sheet_clock_interval_matches_duration_precision_boundary() {
		let under = SLOW_AFTER - Duration::from_millis(100);
		assert!(
			duration(under).contains('.'),
			"durations below SLOW_AFTER show tenths and need the fast tick: {}",
			duration(under)
		);
		assert!(
			!duration(SLOW_AFTER).contains('.'),
			"durations at SLOW_AFTER show whole seconds and can tick at 1 Hz: {}",
			duration(SLOW_AFTER)
		);
		assert!(tick_interval(true) < tick_interval(false));
	}
}
