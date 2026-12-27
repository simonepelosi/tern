//! Needs-you cards: what waits on you or failed ([`crate::needs`]) shown as
//! stacks of glass cards, one per [`Group`], until each is resolved.
//!
//! **On the stage** (desktop; the phone keeps its banners) the stacks stand
//! at the top right under the bar, below the temporary banners' stack and
//! Carly while she shows ([`place`]), over the stage without pushing it (a
//! push would resize every pane's terminal); over a native web view they cut
//! holes in it. Stacks run oldest first, failures last; past [`MAX_STACKS`]
//! one pill says how many more and opens the Notification Center. They hide
//! while the Notification Center shows: its Needs you section
//! ([`Shelf::Center`]) lists every live item, put off and snoozed ones too,
//! with this same surface ([`sync_center`]).
//!
//! A stack **at rest** shows its front card (the longest waiting) with its
//! next two cards as edges behind it, and the count of its items on the
//! front card's icon. A click on a folded stack unfolds it
//! into its group: a header with the type's name, Show less and × (Later,
//! all of them), then every card oldest first. A card shows its pane's app
//! icon wearing the alert's badge, what it asks, where (tab · app), a third
//! muted line, and a live clock counting up on the document clock (muted,
//! warning from 30 s, error from 2 min with the eyebrow "Waiting N min").
//! Hovering it shows × (Later), › (expand in place: a live preview of the
//! pane, the answers as full-width rows, a reply field when typed text can
//! answer) and Options ▾ (the ask's own answers, then Peek, Go to tab,
//! Snooze 10 min, Mute this tab, Allow all N for folded identical asks), and
//! **locates** it: its tab and, when visible, its pane wear a highlight. A
//! click on a card's body peeks at its pane ([`super::summon::peek`]), a
//! double click goes to its tab. Dragging a stack right (a press or two
//! fingers) past the swipe's threshold puts all of it off for later.
//!
//! **Motion** ([`motion`]): a stack folding or unfolding, cards and stacks
//! coming and going, and the selection moving between cards travel from
//! where they showed; the stylesheet moves what a state alone decides (a
//! card opening, the eyebrow, the clock's colors, the hover controls).
//!
//! Cards land without motion while you type (`.quiet`,
//! [`super::summon::typing`]); every card's buttons and keys take presses
//! only [`ARM_MS`] after it lands or moves (`.armed`). An answer from a card
//! says so (✓) for [`crate::needs::ANSWERED_MS`] before the card leaves. One
//! timer ticks the clocks while any shows; another wakes the model when a
//! snooze ends or an outcome was said ([`crate::needs::Needs::next_wake`]).
//!
//! **Keyboard**: [`focus`] puts the keys in the stage's stacks, the Center
//! hands its Needs you section the keys it gets ([`key`], [`enter`]). ↑↓
//! move through stops (a folded stack is one, an unfolded group's cards are
//! each one, an expanded card's rows and reply field next), Home/End; Space
//! unfolds a stack or expands a card; → expands, ← collapses then folds;
//! Enter picks (a permission's Allow once, else expands, else peeks; a
//! highlighted row; the reply); ⇧Enter the second answer; 1–9 the answer by
//! number; ⌘Enter or P peeks; O, the context-menu key or ⇧F10 open Options;
//! ⌫ puts the card off, ⌘⌫ its whole group; Tab goes through the card's
//! buttons; Esc steps back out one level, last of all back to the pane.

mod card;
mod motion;

use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_kit::{
	MenuItem,
	gesture::{SwipeFollow, SwipeStep},
};
use stencil_ui::{
	Code, Document, Event, EventKind, Key as UiKey, Modifiers, NodeId, PointerButton, Sheet,
	SwipeDirection, SwipeKind, TimerId,
	css::{Property as P, Transform},
	sheet, ui,
};
use stencil_window::grammar::Grammar;
use tern_icons::Icon;

pub use self::card::{Act, Choice};
use self::card::{CardNodes, Face, Primary};
use super::{
	Tern, banners,
	commands::Command,
	inbox, menus, phone,
	reactive::{self, Change, Phase, Reaction},
	stage, summon, tabbar, vtabs,
};
use crate::{
	attention::Answer,
	needs::{Group, Key, Shelf, Stack},
};

pub(in crate::view) const SHEET: Sheet = sheet!("../../../styles/needs.css");
const HOST: &str = "tn-needs";

pub(in crate::view) fn install(app: &mut Tern) {
	reactive::install::<Needs>(&mut app.ui, app.needs.stage.root, ());
}

impl Reaction for Needs {
	type Props = ();

	const PHASE: Phase = Phase::Overlays;
	const SHEET: Option<(&'static str, &'static Sheet)> = Some((HOST, &SHEET));
	const SKINS: &'static [Sheet] = &[banners::SHEET];

	fn react(app: &mut Tern, _: NodeId, _: &(), _: Change) {
		let _span = tracing::trace_span!("needs_sync").entered();
		let home = crate::session::home_dir();
		sync_surface(app, Shelf::Stage, &home);
		sync_center_in(app, &home);
		schedule(app);
		locate(app);
	}
}

/// Most stacks on the stage; more show as one pill.
pub const MAX_STACKS: usize = 4;
/// A card's buttons and keys take presses this long after it lands or moves
/// (ms).
pub const ARM_MS: f64 = 400.0;
/// Space between what stands above the stacks and them (px).
const GAP: f32 = 10.0;

/// The needs-you model and the surfaces showing it (`Tern::needs`).
#[derive(Debug, Default)]
pub struct Needs {
	/// What waits on you ([`crate::needs`]), synced before the stage.
	pub model: crate::needs::Needs,
	/// The stage's stacks.
	stage:     Surface,
	/// The Notification Center's Needs you section, while it shows.
	center:    Surface,
	/// The clocks' next tick.
	tick:      Option<TimerId>,
	/// The render at the model's next wake, and when.
	wake:      Option<(f64, TimerId)>,
	/// The tab and pane ids the located card's pane highlights.
	located:   Option<(Option<u64>, u64)>,
}

/// Where a selection enters a surface ([`enter`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum At {
	/// Its first stop.
	First,
	/// Its last stop.
	Last,
	/// The stop showing this item (the first when it shows none).
	Key(Key),
}

/// What a key did in a surface ([`key`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
	/// It took the key.
	Handled,
	/// The selection went up past the first stop (the Center: the section
	/// above); the surface holds none now.
	Above,
	/// The selection went down past the last stop; the surface holds none now.
	Below,
	/// Esc at the outermost level: the keys leave (the Center closes).
	Out,
	/// Not its key.
	Ignored,
}

/// One surface's nodes and view state.
#[derive(Debug, Default)]
struct Surface {
	/// `.tn-nd`; `NodeId::default()` while unmounted.
	root:     NodeId,
	/// The stacks' container.
	list:     NodeId,
	/// The "N more" pill (the stage).
	more:     Option<NodeId>,
	/// The mounted stacks, in order.
	stacks:   Vec<StackNodes>,
	/// The mounted cards, by their front item.
	cards:    HashMap<Key, CardNodes>,
	/// Groups unfolded.
	unfolded: HashSet<Group>,
	/// The card expanded in place.
	expanded: Option<Key>,
	/// The selected card (a folded stack's front for the stack).
	sel:      Option<Key>,
	/// The highlighted row of the selected card expanded (its rows, then
	/// its reply field).
	row:      Option<usize>,
	/// The card the pointer rests on.
	hover:    Option<Key>,
	/// What shows, as the model gave it.
	shown:    Vec<Stack>,
	/// Stacks past [`MAX_STACKS`].
	overflow: usize,
	/// Its motion: the travels under way, what leaves.
	motion:   motion::Motion,
}

impl Surface {
	/// Whether it is mounted.
	fn mounted(&self) -> bool {
		self.root != NodeId::default()
	}

	/// Whether stack `st` shows folded (more than one card, not unfolded).
	fn folded(&self, st: &Stack) -> bool {
		st.cards.len() > 1 && !self.unfolded.contains(&st.group)
	}

	/// The selection's stops in order: a folded stack's front, an unfolded
	/// group's every card.
	fn stops(&self) -> Vec<Key> {
		self
			.shown
			.iter()
			.flat_map(|st| {
				let n = if self.folded(st) { 1 } else { st.cards.len() };
				st.cards.iter().take(n).map(crate::needs::Card::front)
			})
			.collect()
	}

	/// The card showing item `key` (its front, its stack's index).
	fn card_of(&self, key: Key) -> Option<(usize, &crate::needs::Card)> {
		self.shown.iter().enumerate().find_map(|(i, st)| {
			st.cards
				.iter()
				.find(|c| c.keys.contains(&key))
				.map(|c| (i, c))
		})
	}

	/// Every item card `front` stands for.
	fn keys_of(&self, front: Key) -> Vec<Key> {
		self
			.card_of(front)
			.map_or_else(|| vec![front], |(_, c)| c.keys.clone())
	}

	/// The stack of `group`'s items.
	fn stack(&self, group: Group) -> Option<&Stack> {
		self.shown.iter().find(|st| st.group == group)
	}
}

/// One stack's nodes.
#[derive(Debug)]
struct StackNodes {
	/// Its group.
	group: Group,
	/// `.tn-nd-stack`.
	root:  NodeId,
	/// Its header (unfolded).
	head:  NodeId,
	/// The cards' container.
	cards: NodeId,
}

/// Pointer and two-finger gesture owned by a stack.
#[derive(Default)]
struct StackHand {
	/// A press on it.
	press:   Option<Press>,
	/// A two-finger swipe it claimed.
	swipe:   SwipeFollow<()>,
	/// A drag just let go of it: the click its release makes is no click.
	dragged: bool,
}

/// Which keys the surface must claim before dispatching its command.
#[derive(Clone, Copy, Default)]
struct NeedsKeyState {
	has_sel:   bool,
	has_stops: bool,
}

#[derive(Clone)]
enum Action {
	OpenCenter,
	Fold(Group),
	LaterGroup(Group),
	Body(Key),
	Go(Key),
	Hover(Key, bool),
	Later(Key),
	Expand(Key),
	Options(Key, Option<(f32, f32)>),
	Row(Key, usize),
	Run(Key, Act),
	Key(UiKey, Modifiers, NodeId),
	Tick,
	Wake,
}

fn dispatch(app: &mut Tern, shelf: Shelf, root: NodeId, action: Action) {
	if surface(app, shelf).root != root || !app.ui.contains(root) {
		return;
	}
	match action {
		Action::OpenCenter => inbox::open(app, inbox::Select::Needs),
		Action::Fold(group) => fold(app, shelf, group),
		Action::LaterGroup(group) => later_group(app, shelf, group),
		Action::Body(front) => body(app, shelf, front),
		Action::Go(front) => {
			if armed(app, shelf, front) && !plate(app, shelf, front) {
				go_to(app, shelf, front.pane());
			}
		},
		Action::Hover(front, over) => {
			if over && plate(app, shelf, front) {
				return;
			}
			let sf = surface_mut(app, shelf);
			if over {
				sf.hover = Some(front);
			} else if sf.hover == Some(front) {
				sf.hover = None;
			}
			locate(app);
		},
		Action::Later(front) => {
			if armed(app, shelf, front) {
				match folded_front(app, shelf, front) {
					Some(group) => later_group(app, shelf, group),
					None => later_card(app, shelf, front),
				}
			}
		},
		Action::Expand(front) => {
			if armed(app, shelf, front) {
				toggle_expand(app, shelf, front, false);
			}
		},
		Action::Options(front, at) => {
			if at.is_some() || armed(app, shelf, front) {
				options(app, shelf, front, at);
			}
		},
		Action::Row(front, i) => pick_row(app, shelf, front, i),
		Action::Run(front, act) => {
			if armed(app, shelf, front) {
				run(app, shelf, front, act);
			}
		},
		Action::Key(k, m, target) => {
			let edge = key(app, shelf, k, m, target);
			if edge == Edge::Out && shelf == Shelf::Stage {
				give_back(app);
			}
			if shelf == Shelf::Center && matches!(edge, Edge::Above | Edge::Below | Edge::Out) {
				inbox::needs_edge(app, edge);
			}
		},
		Action::Tick => {
			app.needs.tick = None;
			tick(app);
			schedule(app);
		},
		Action::Wake => {
			app.needs.wake = None;
			app.render();
		},
	}
}

/// A press on a stack.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Press {
	/// Where it went down (window px).
	x0:       f32,
	/// Where it went down (window px).
	y0:       f32,
	/// Once the gesture arena gave the stack the press: sideways (it
	/// follows).
	sideways: bool,
}

/// The surface on `shelf`.
const fn surface(app: &Tern, shelf: Shelf) -> &Surface {
	match shelf {
		Shelf::Stage => &app.needs.stage,
		Shelf::Center => &app.needs.center,
	}
}

/// The surface on `shelf`, to change.
const fn surface_mut(app: &mut Tern, shelf: Shelf) -> &mut Surface {
	match shelf {
		Shelf::Stage => &mut app.needs.stage,
		Shelf::Center => &mut app.needs.center,
	}
}

/// Mounts the stage's (empty) stacks into `<body>`.
pub fn mount(app: &mut Tern) {
	let ui = &mut app.ui;
	let body = ui.body();
	let mut root = NodeId::default();
	let mut ghosts = NodeId::default();
	let mut list = NodeId::default();
	let mut more = NodeId::default();
	ui!(retain ui, body =>
		<div ref={&mut root} id="needs" class="tn-nd stage" role="region" aria-label={tr!("stage.needs.needs_you")} tabindex="-1" hidden>
			<div ref={&mut ghosts} class="tn-nd-ghosts" aria-hidden="true"/>
			<div ref={&mut list} class="tn-nd-list" role="list"/>
			<button ref={&mut more} class="tn-nd-pill" tabindex="-1" on:click={Action::OpenCenter} hidden/>
		</div>
	);
	ui.set_native_hole(more, true);
	// Over the stage in its tier, under every menu, sheet and modal; a
	// passive notice, never what Escape closes.
	ui.show_top_layer(
		root,
		stencil_ui::top_layer::LayerTier::StageOverlay,
		stencil_ui::top_layer::InputTrap::None,
	);
	ui.set_layer_key_scope(root, stencil_ui::top_layer::KeyScope::Passive);
	// Presenting shows it: empty, it waits hidden for its first stack.
	ui.set_attr(root, "hidden", true);
	wire_root(ui, Shelf::Stage, root);
	app.needs.stage = Surface {
		root,
		list,
		more: Some(more),
		motion: motion::Motion::on(ghosts),
		..Surface::default()
	};
}

/// Mounts the Center's surface into `host`.
fn mount_center(app: &mut Tern, host: NodeId) {
	let ui = &mut app.ui;
	let mut ghosts = NodeId::default();
	let mut list = NodeId::default();
	let root = ui!(retain ui, host =>
		<div class="tn-nd center" tabindex="-1">
			<div ref={&mut ghosts} class="tn-nd-ghosts" aria-hidden="true"/>
			<div ref={&mut list} class="tn-nd-list" role="list" aria-label={tr!("stage.needs.needs_you")}/>
		</div>
	);
	ui.attach_component_sheets(root, HOST, &[SHEET, banners::SHEET]);
	wire_root(ui, Shelf::Center, root);
	app.needs.center =
		Surface { root, list, motion: motion::Motion::on(ghosts), ..Surface::default() };
}

/// The keys reaching a surface's root, or a card's button or field in it.
fn wire_root(ui: &mut Document, shelf: Shelf, root: NodeId) {
	ui.set_state(root, NeedsKeyState::default());
	ui.on_action(root, move |doc, action: &Action| {
		let action = action.clone();
		super::defer(doc, move |app| dispatch(app, shelf, root, action));
		true
	});
	ui.on(root, EventKind::KeyDown, move |doc, ev| {
		let Some(k) = ev.key else {
			return;
		};
		let m = ev.mods;
		let target = ev.target;
		if !key_should_dispatch(doc, shelf, root, k, m, target, ev) {
			return;
		}
		doc.emit(root, Action::Key(k, m, target));
	});
}

/// Mounts the Center's Needs you surface into [`inbox::needs_host`] (again
/// when the host changed) and brings it up to the model; drops it while the
/// Center is closed. Opening calls this before handing over the keys.
pub fn sync_center(app: &mut Tern) {
	let home = crate::session::home_dir();
	sync_center_in(app, &home);
	schedule(app);
}

/// [`sync_center`] with the home directory paths shorten under.
fn sync_center_in(app: &mut Tern, home: &std::path::Path) {
	let c = &app.needs.center;
	if let Some(host) = inbox::needs_host(app) {
		if !c.mounted() || !app.ui.contains(c.root) || app.ui.parent(c.root) != Some(host) {
			if c.mounted() && app.ui.contains(c.root) {
				app.ui.remove(c.root);
			}
			mount_center(app, host);
		}
		sync_surface(app, Shelf::Center, home);
	} else if c.mounted() {
		if app.ui.contains(c.root) {
			app.ui.remove(c.root);
		}
		app.needs.center = Surface::default();
	}
}

/// What a surface shows: each stack's group, whether it is folded, and its
/// cards' fronts and faces.
type Plan = Vec<(Group, bool, Vec<(Key, Face)>)>;

/// Brings surface `shelf` up to the model: stacks and cards mounted, moved
/// and dropped by key, each filled with only what changed.
fn sync_surface(app: &mut Tern, shelf: Shelf, home: &std::path::Path) {
	if !surface(app, shelf).mounted() {
		return;
	}
	let off = shelf == Shelf::Stage && (phone::on(app) || inbox::is_open(app));
	let mut stacks = if off {
		Vec::new()
	} else {
		app.needs.model.stacks(shelf)
	};
	let overflow = if shelf == Shelf::Stage && stacks.len() > MAX_STACKS {
		let n = stacks.len() - MAX_STACKS;
		stacks.truncate(MAX_STACKS);
		n
	} else {
		0
	};
	let had = surface(app, shelf).sel.is_some();
	let had_focus = focused_in(app, shelf);
	let previous = {
		let sf = surface_mut(app, shelf);
		sf.unfolded
			.retain(|g| stacks.iter().any(|st| st.group == *g && st.cards.len() > 1));
		let front = |k: Key| {
			stacks
				.iter()
				.flat_map(|st| &st.cards)
				.find(|c| c.keys.contains(&k))
				.map(crate::needs::Card::front)
		};
		sf.expanded = sf.expanded.and_then(front);
		let sel = sf.sel.and_then(front);
		if sel != sf.sel {
			sf.row = None;
		}
		sf.sel = sel;
		sf.hover = sf.hover.and_then(front);
		let previous = std::mem::replace(&mut sf.shown, stacks);
		sf.overflow = overflow;
		// What was selected went: the selection takes the first stop.
		if had && sf.sel.is_none() {
			sf.sel = sf.stops().first().copied();
		}
		previous
	};
	let plan = plan(app, shelf, home);
	// Only a change to what is laid out moves anything: where things show is
	// read before it, and they travel from there after it.
	let shape = motion::shape(&plan);
	let before = motion::changes(app, shelf, &shape).then(|| motion::before(app, shelf));
	let cue = apply(app, shelf, plan, &previous);
	if let Some(before) = &before {
		// A pane can change the kind of help it needs without changing its
		// card key. Move the live cards first: an exit may free a whole
		// stack synchronously, including any controls still inside it.
		motion::lift(app, shelf, &shape, before);
		order(app, shelf, &shape);
	}
	let sf = surface(app, shelf);
	let (root, empty) = (sf.root, sf.shown.is_empty());
	if had_focus && app.ui.focused().is_none() {
		if !empty {
			app.ui.focus(root);
		} else if shelf == Shelf::Center {
			inbox::focus_list(app);
		}
	}
	if shelf == Shelf::Stage {
		// What leaves the stage still shows on it, except under the Center:
		// its cards are the column's then, the stage's go at once.
		app.ui.toggle_class(root, "away", off);
		let hidden = empty && overflow == 0 && !motion::leaving(app, shelf);
		app.ui.set_attr(root, "hidden", hidden);
		if let Some(more) = app.needs.stage.more {
			let keys = Command::Inbox.shortcut();
			app.ui
				.set_text(more, &format!("{} · {keys}", tr!("stage.needs.more", count = overflow)));
			app.ui.set_attr(
				more,
				"aria-label",
				tr!("stage.needs.more_label", count = overflow, keys = &keys),
			);
			app.ui.set_attr(more, "hidden", overflow == 0);
		}
		// Nothing left to hold the keys: they go back to the pane.
		if empty && had_focus {
			app.needs.stage.sel = None;
			app.ui.blur();
			stage::focus_grid(app);
		}
	}
	motion::settle(app, shelf, before, &cue, shape);
	restyle(app, shelf);
}

/// What surface `shelf`'s cards show, stack by stack.
fn plan(app: &Tern, shelf: Shelf, home: &std::path::Path) -> Plan {
	let sf = surface(app, shelf);
	let model = &app.needs.model;
	sf.shown
		.iter()
		.map(|st| {
			let folded = sf.folded(st);
			let count: usize = st.cards.iter().map(|c| c.keys.len()).sum();
			let cards = st
				.cards
				.iter()
				.enumerate()
				.filter_map(|(i, c)| {
					let item = model.item(c.front())?;
					let expanded = sf.expanded == Some(c.front());
					let badge = if folded && i == 0 { count } else { 0 };
					Some((c.front(), Face::of(app, item, c.keys.len(), badge, expanded, home)))
				})
				.collect();
			(st.group, folded, cards)
		})
		.collect()
}

/// Mounts and updates the live stacks and cards, moving each card to its
/// new owner before any old stack leaves. Returns what came, for the motion.
fn apply(app: &mut Tern, shelf: Shelf, plan: Plan, previous: &[Stack]) -> motion::Cue {
	let now = app.ui.now;
	let quiet = summon::typing(app);
	let list = surface(app, shelf).list;
	let mut cue = motion::Cue { quiet, ..motion::Cue::default() };
	for (si, (group, folded, cards)) in plan.into_iter().enumerate() {
		let at = if let Some(at) = surface(app, shelf)
			.stacks
			.iter()
			.position(|s| s.group == group)
		{
			at
		} else {
			let nodes = mount_stack(app, shelf, list, group);
			cue.stacks.push(group);
			let sf = surface_mut(app, shelf);
			sf.stacks.push(nodes);
			sf.stacks.len() - 1
		};
		// Keep the live stacks in plan order, the departing ones at the end.
		if si != at {
			surface_mut(app, shelf).stacks.swap(si, at);
		}
		let st = &surface(app, shelf).stacks[si];
		let (root, head, holder) = (st.root, st.head, st.cards);
		let was_open = app.ui.has_class(root, "open");
		let multi = cards.len() > 1;
		let open = multi && !folded;
		let ui = &mut app.ui;
		ui.toggle_class(root, "folded", folded);
		ui.toggle_class(root, "open", open);
		ui.toggle_class(root, "multi", multi);
		// A third card deepens a folded stack by a second edge.
		ui.toggle_class(root, "deep", folded && cards.len() > 2);
		if open != was_open {
			let fresh = cue.stacks.contains(&group);
			if !fresh {
				cue.toggled.push((group, open));
			}
			motion::head(app, shelf, head, open, fresh);
		}
		let ui = &mut app.ui;
		let count: usize = cards.iter().map(|(_, f)| f.panes).sum();
		ui.set_attr(
			root,
			"aria-label",
			tr!("stage.needs.stack_label", name = group.name().as_ref(), count = count),
		);
		ui.set_attr(root, "aria-expanded", if folded { "false" } else { "true" });
		let old_count = previous
			.iter()
			.find(|st| st.group == group)
			.map_or(0, |st| st.cards.iter().map(|card| card.keys.len()).sum::<usize>());
		for (ci, (front, face)) in cards.into_iter().enumerate() {
			let fresh = !surface(app, shelf).cards.contains_key(&front);
			if fresh {
				let c = card::mount(&mut app.ui, holder, front, now + ARM_MS);
				app.ui.toggle_class(c.root, "quiet", quiet);
				surface_mut(app, shelf).cards.insert(front, c);
				arm_later(app, shelf, front, ARM_MS);
				cue.cards.push(front);
			}
			let Needs { model, stage, center, .. } = &mut *app.needs;
			let sf = match shelf {
				Shelf::Stage => stage,
				Shelf::Center => center,
			};
			let c = sf
				.cards
				.get_mut(&front)
				.expect("the card was mounted above");
			if !fresh && app.ui.parent(c.root) != Some(holder) {
				app.ui.lift(c.root);
				app.ui.append(holder, c.root);
			}
			let moved = !fresh && c.spot != (si, ci);
			c.spot = (si, ci);
			if moved {
				c.armed_at = now + ARM_MS;
				app.ui.remove_class(c.root, "armed");
			}
			app.ui.toggle_class(c.root, "front", folded && ci == 0);
			let is_plate = folded && ci > 0;
			c.plate = is_plate;
			app.ui.toggle_class(c.root, "plate", is_plate);
			// Its depth as an edge of a folded stack: the first, the second,
			// or unseen under them.
			app.ui.toggle_class(c.root, "e1", folded && ci == 1);
			app.ui.toggle_class(c.root, "e2", folded && ci == 2);
			app.ui.toggle_class(c.root, "far", folded && ci > 2);
			let count_node = card::patch(&mut app.ui, c, &face, shelf == Shelf::Stage);
			if let Some(item) = model.item(front) {
				card::tick(&mut app.ui, c, item, now);
			}
			if !fresh && !quiet && !was_open && face.count > old_count {
				motion::bump(&mut app.ui, count_node);
			}
			if moved {
				arm_later(app, shelf, front, ARM_MS);
			}
		}
	}
	cue
}

/// Once departures are out of the way, move only siblings out of order.
fn order(app: &mut Tern, shelf: Shelf, shape: &motion::Shape) {
	fn place(ui: &mut Document, parent: NodeId, node: NodeId, index: usize) {
		let before = ui.children(parent).get(index).copied();
		if before != Some(node) {
			ui.lift(node);
			ui.insert_before(parent, node, before);
		}
	}

	let sf = match shelf {
		Shelf::Stage => &app.needs.stage,
		Shelf::Center => &app.needs.center,
	};
	for (i, (stack, (_, _, keys))) in sf.stacks.iter().zip(shape).enumerate() {
		place(&mut app.ui, sf.list, stack.root, i);
		for (j, key) in keys.iter().enumerate() {
			place(&mut app.ui, stack.cards, sf.cards[key].root, j);
		}
	}
}

/// Mounts the stack of `group` into `list` and wires its header and the
/// hand on it.
fn mount_stack(app: &mut Tern, shelf: Shelf, list: NodeId, group: Group) -> StackNodes {
	let ui = &mut app.ui;
	let root = ui.create(stencil_ui::Tag::Div);
	ui.append(list, root);
	let mut head = NodeId::default();
	let mut all = NodeId::default();
	let mut cards = NodeId::default();
	ui!(patch ui, root =>
		<div class="tn-nd-stack" role="listitem">
			<div ref={&mut head} class="tn-nd-head" hidden>
				<span class="tn-nd-hn">{group.name().into_owned()}</span>
				<button class="tn-nd-less" tabindex="-1" on:click={Action::Fold(group)}>{tr!("stage.needs.show_less")}</button>
				<button ref={&mut all} class="tn-nd-all" tabindex="-1" aria-label={tr!("stage.needs.later_all")}
					title={tr!("stage.needs.later_all")} on:click={Action::LaterGroup(group)}><i:x/></button>
			</div>
			<div ref={&mut cards} class="tn-nd-cards" role="list"/>
		</div>
	);
	ui.add_class(root, &format!("g-{}", group.key()));
	ui.set_attr(root, "data-group", group.key());
	if shelf == Shelf::Stage {
		ui.set_native_hole(root, true);
		ui.set_native_hole(all, true);
	}
	// The arena gives the stack a press going sideways past the slop, over
	// the tap of the card under it and a scroller's pan.
	ui.set_attr(root, "data-gesture-drag", "x");
	ui.set_state(root, StackHand::default());
	ui.on(root, EventKind::PointerDown, move |doc, ev| {
		press(doc, root, ev);
	});
	ui.on(root, EventKind::PointerMove, move |doc, ev| {
		drag(doc, root, ev);
	});
	ui.on(root, EventKind::PointerUp, move |doc, ev| {
		release(doc, group, root, ev);
	});
	ui.on(root, EventKind::PointerCancel, move |doc, _| {
		cancel_press(doc, root);
	});
	ui.on(root, EventKind::Swipe, move |doc, ev| {
		swipe(doc, group, root, ev);
	});
	StackNodes { group, root, head, cards }
}

/// Card `front` takes presses `after` ms from now (`.armed`).
fn arm_later(app: &mut Tern, shelf: Shelf, front: Key, after: f64) {
	let Some(root) = surface(app, shelf).cards.get(&front).map(|c| c.root) else {
		return;
	};
	struct Arming(TimerId);
	if let Some(timer) = app.ui.take_state::<Arming>(root) {
		app.ui.cancel_timer_for(root, timer.0);
	}
	let timer = app.ui.after_for(root, after, move |doc| {
		let _ = doc.take_state::<Arming>(root);
		doc.add_class(root, "armed");
	});
	app.ui.set_state(root, Arming(timer));
}

/// Whether card `front` stands behind a folded stack's front, as its edge.
fn plate(app: &Tern, shelf: Shelf, front: Key) -> bool {
	surface(app, shelf)
		.cards
		.get(&front)
		.is_some_and(|c| c.plate)
}

/// Whether card `front` takes presses ([`ARM_MS`] after it landed or moved).
fn armed(app: &Tern, shelf: Shelf, front: Key) -> bool {
	surface(app, shelf)
		.cards
		.get(&front)
		.is_some_and(|c| c.armed_at <= app.ui.now)
}

/// Shows surface `shelf`'s selection: the selected card (`.sel`, shaded
/// while the keys are there), its highlighted row (`.hl`), and the located
/// pane.
fn restyle(app: &mut Tern, shelf: Shelf) {
	let Tern { ui, needs, .. } = &mut *app;
	let sf = match shelf {
		Shelf::Stage => &needs.stage,
		Shelf::Center => &needs.center,
	};
	let has_sel = sf.sel.is_some();
	let has_stops = !sf.shown.is_empty();
	let root = sf.root;
	if root != NodeId::default() {
		ui.set_state(root, NeedsKeyState { has_sel, has_stops });
	}
	let (sel, row) = (sf.sel, sf.row);
	for (&k, c) in &sf.cards {
		let on = sel == Some(k);
		ui.toggle_class(c.root, "sel", on);
		if let Some(holder) = card::answers_host(ui, c) {
			for i in 0..ui.children(holder).len() {
				let button = ui.children(holder)[i];
				ui.toggle_class(button, "hl", on && row == Some(i));
			}
		}
	}
	locate(app);
}

/// The DOM nodes representing `target`'s tab and pane (bar tab, vertical
/// tab row, visible pane root).
fn locate_nodes(app: &Tern, target: Option<(Option<u64>, u64)>) -> Vec<NodeId> {
	let Some((tab, pane)) = target else {
		return Vec::new();
	};
	let mut nodes = Vec::new();
	if let Some(tab) = tab {
		nodes.extend(
			tabbar::tab_nodes(app)
				.into_iter()
				.filter(|&(id, _)| id == tab)
				.map(|(_, n)| n),
		);
		nodes.extend(vtabs::row(app, tab));
	}
	nodes.extend(app.stage.pane_root(pane));
	nodes
}

/// Highlights where the card the pointer rests on (else the selected one,
/// while the keys are in its surface) lives: its tab in the bar and the
/// vertical list, and its pane when visible.
fn locate(app: &mut Tern) {
	let target = app
		.needs
		.stage
		.hover
		.or(app.needs.center.hover)
		.or_else(|| {
			[Shelf::Stage, Shelf::Center]
				.into_iter()
				.find(|&s| focused_in(app, s))
				.and_then(|s| surface(app, s).sel)
		})
		.map(|key| {
			let pane = key.pane();
			(app.session.pane_tab(pane).map(|t| t.id), pane)
		});
	let prev = std::mem::replace(&mut app.needs.located, target);
	if prev == target {
		for n in locate_nodes(app, target) {
			app.ui.add_class(n, "tn-nd-locate");
		}
		return;
	}
	let next = locate_nodes(app, target);
	for n in locate_nodes(app, prev) {
		if !next.contains(&n) && app.ui.contains(n) {
			app.ui.remove_class(n, "tn-nd-locate");
		}
	}
	for n in next {
		app.ui.add_class(n, "tn-nd-locate");
	}
}

/// Arms the clocks' tick while any shows, and a render at the model's next
/// wake (an outcome said, a snooze due).
fn schedule(app: &mut Tern) {
	let now = app.ui.now;
	if app.needs.tick.is_none() {
		// An expanded card's preview follows its pane every second too.
		let expanded = [&app.needs.stage, &app.needs.center]
			.into_iter()
			.any(|sf| sf.expanded.is_some())
			.then_some(1000.0);
		let next = [&app.needs.stage, &app.needs.center]
			.into_iter()
			.flat_map(|sf| sf.cards.keys())
			.filter(|&&k| card::ticks(k))
			.filter_map(|&k| app.needs.model.item(k))
			.map(|i| 1000.0 - i.waited(now) % 1000.0)
			.chain(expanded)
			.min_by(f64::total_cmp);
		if let Some(ms) = next {
			let owner = app.needs.stage.root;
			let timer = app.ui.after_for(owner, ms.max(16.0), move |doc| {
				doc.emit(owner, Action::Tick);
			});
			app.needs.tick = Some(timer);
		}
	}
	let wake = app.needs.model.next_wake(now);
	if app.needs.wake.map(|(at, _)| at) != wake {
		let owner = app.needs.stage.root;
		if let Some((_, timer)) = app.needs.wake.take() {
			app.ui.cancel_timer_for(owner, timer);
		}
		if let Some(at) = wake {
			let timer = app.ui.after_for(owner, at - now, move |doc| {
				doc.emit(owner, Action::Wake);
			});
			app.needs.wake = Some((at, timer));
		}
	}
}

/// The clocks' tick: every card's clock, eyebrow and tone, and an expanded
/// card's preview.
fn tick(app: &mut Tern) {
	// The popover can finish exiting between presentation turns.
	if app.needs.center.mounted() && !app.ui.contains(app.needs.center.root) {
		app.needs.center = Surface::default();
	}
	if [&app.needs.stage, &app.needs.center]
		.into_iter()
		.any(|sf| sf.expanded.is_some())
	{
		let home = crate::session::home_dir();
		for shelf in [Shelf::Stage, Shelf::Center] {
			if surface(app, shelf).expanded.is_some() {
				sync_surface(app, shelf, &home);
			}
		}
	}
	let now = app.ui.now;
	let Needs { model, stage, center, .. } = &mut *app.needs;
	for sf in [stage, center] {
		if sf.expanded.is_some() {
			continue;
		}
		for c in sf.cards.values() {
			if let Some(item) = model.item(c.key) {
				card::tick(&mut app.ui, c, item, now);
			}
		}
	}
}

/// Places the stage's stacks below the banners' stack (while it holds
/// cards), else below Carly, else under the bar (the sheet's top). Runs in
/// the post-layout fit, after the banners placed themselves.
pub fn place(app: &mut Tern) {
	let root = app.needs.stage.root;
	if !app.ui.contains(root) {
		return;
	}
	let banners = app.ui.rect_now(super::banners::root(app)).raw();
	let below = if banners.h > 0.0 {
		Some(banners.y + banners.h)
	} else {
		super::carly::bottom(app).map(|y| y + GAP)
	};
	match below {
		Some(y) => {
			let top = y / app.ui.node(root).style().computed.zoom();
			app.ui.style(root).set(P::Top, top);
		},
		None => {
			app.ui.style(root).clear(P::Top);
		},
	}
}

/// You pressed in pane `pane` or sent its program input (the pane's press,
/// the grid's input): a card waiting on it leaves the stage while the pane
/// stays in sight ([`crate::needs::Needs::attend`]).
pub fn attend(app: &mut Tern, pane: u64) {
	if app.needs.model.attend(pane) {
		app.render();
	}
}

/// Whether the keyboard is in the needs-you stacks: the stage's, or a card's
/// button or field in the Center's section. Overlays that hold the keys ask
/// ([`stage::focus_grid`]).
pub fn focused(app: &Tern) -> bool {
	focused_in(app, Shelf::Stage) || focused_in(app, Shelf::Center)
}

/// Whether the keyboard is in surface `shelf`.
fn focused_in(app: &Tern, shelf: Shelf) -> bool {
	let root = surface(app, shelf).root;
	surface(app, shelf).mounted() && app.ui.focused().is_some_and(|f| within(app, f, root))
}

/// Whether `node` is `root` or inside it.
fn within_doc(doc: &Document, node: NodeId, root: NodeId) -> bool {
	node == root || doc.ancestors(node).any(|n| n == root)
}

/// Whether `node` is `root` or inside it.
fn within(app: &Tern, node: NodeId, root: NodeId) -> bool {
	within_doc(&app.ui, node, root)
}

/// Puts the keys in the stage's stacks, the first stack's front card
/// selected (⇧⌘I); false when the stage shows none.
pub fn focus(app: &mut Tern) -> bool {
	let sf = &mut app.needs.stage;
	let Some(&first) = sf.stops().first() else {
		return false;
	};
	sf.sel = Some(first);
	sf.row = None;
	let root = sf.root;
	app.ui.focus(root);
	restyle(app, Shelf::Stage);
	true
}

/// The item selected in surface `shelf` (a folded stack's front for the
/// stack).
pub const fn selected(app: &Tern, shelf: Shelf) -> Option<Key> {
	surface(app, shelf).sel
}

/// Selects `at` in surface `shelf` (the Center keeps its own focus and hands
/// this surface the keys, [`key`]); false when it shows nothing.
pub fn enter(app: &mut Tern, shelf: Shelf, at: At) -> bool {
	let sf = surface_mut(app, shelf);
	let stops = sf.stops();
	let pick = match at {
		At::First => stops.first().copied(),
		At::Last => stops.last().copied(),
		At::Key(k) => sf
			.card_of(k)
			.map(|(_, c)| c.front())
			.filter(|f| stops.contains(f))
			.or_else(|| stops.first().copied()),
	};
	let Some(pick) = pick else {
		return false;
	};
	sf.sel = Some(pick);
	sf.row = None;
	reveal(app, shelf);
	restyle(app, shelf);
	true
}

/// Clears surface `shelf`'s selection (the Center's moved elsewhere).
pub fn leave(app: &mut Tern, shelf: Shelf) {
	let sf = surface_mut(app, shelf);
	sf.sel = None;
	sf.row = None;
	restyle(app, shelf);
}

/// Scrolls the selected card into view.
fn reveal(app: &mut Tern, shelf: Shelf) {
	let sf = surface(app, shelf);
	if let Some(root) = sf.sel.and_then(|k| sf.cards.get(&k)).map(|c| c.root) {
		app.ui
			.scroll_into_view(root, stencil_ui::ScrollBlock::Nearest);
	}
}

/// The stage's stacks give the keys back: no selection, the pane's grid
/// focused.
fn give_back(app: &mut Tern) {
	app.needs.stage.sel = None;
	app.needs.stage.row = None;
	app.ui.blur();
	restyle(app, Shelf::Stage);
	stage::focus_grid(app);
}

/// Returns whether `ev` should be dispatched to [`key_code`], applying
/// `ev.prevent()`/`ev.stop()` synchronously.
fn key_should_dispatch(
	doc: &Document,
	shelf: Shelf,
	root: NodeId,
	k: UiKey,
	m: Modifiers,
	target: NodeId,
	ev: &mut Event,
) -> bool {
	if m.alt || m.secondary {
		return false;
	}
	let st = doc
		.state::<NeedsKeyState>(root)
		.copied()
		.unwrap_or_default();
	if !st.has_sel {
		let (take, dispatch) = match k {
			UiKey::Up | UiKey::Down | UiKey::Home | UiKey::End if !m.primary => {
				(st.has_stops, st.has_stops)
			},
			UiKey::Escape if shelf == Shelf::Stage => (true, true),
			UiKey::Escape => (false, true),
			_ => (false, false),
		};
		if take {
			ev.prevent();
			ev.stop();
		}
		return dispatch;
	}
	let inside = target != root && within_doc(doc, target, root);
	let field = inside && doc.has_class(target, "tn-nd-reply");
	let button = inside && !field;
	let take = takes_card_key(k, m, field, button);
	if take {
		ev.prevent();
		ev.stop();
	}
	take
}

/// The list and a focused control use the same synchronous key gate,
/// before a typed command can be delivered to the pane.
pub(super) fn takes_card_key(k: UiKey, m: Modifiers, field: bool, button: bool) -> bool {
	match k {
		UiKey::Escape if m == Default::default() => true,
		UiKey::Tab | UiKey::Down | UiKey::Up if !m.primary => true,
		UiKey::Home | UiKey::End if !field => true,
		UiKey::Space if !field && !button => true,
		UiKey::Right | UiKey::Left if !field => true,
		UiKey::Enter if m.primary => true,
		UiKey::Enter if button => false,
		UiKey::Enter => true,
		UiKey::Char('p' | 'P' | 'o' | 'O') if !m.primary && !field => true,
		UiKey::F(10) if m.shift && !m.primary => true,
		UiKey::Other(Code::ContextMenu) => true,
		UiKey::Char('1'..='9') if !m.primary && !field => true,
		UiKey::Backspace | UiKey::Delete if !field => true,
		_ => false,
	}
}

/// A key delivered by the surface or the Center's keyboard owner.
pub(super) fn key(app: &mut Tern, shelf: Shelf, k: UiKey, m: Modifiers, target: NodeId) -> Edge {
	let root = surface(app, shelf).root;
	let inside = target != root && within(app, target, root);
	let field = inside && app.ui.has_class(target, "tn-nd-reply");
	let button = inside && !field;
	let Some(sel) = surface(app, shelf).sel else {
		return match k {
			UiKey::Up | UiKey::Down | UiKey::Home | UiKey::End if !m.primary => {
				if enter(app, shelf, At::First) {
					Edge::Handled
				} else {
					Edge::Ignored
				}
			},
			UiKey::Escape => Edge::Out,
			_ => Edge::Ignored,
		};
	};
	match k {
		UiKey::Escape if m == Default::default() => escape(app, shelf, sel, inside),
		UiKey::Tab if !m.primary => {
			tab(app, shelf, sel, m.shift);
			Edge::Handled
		},
		UiKey::Down if !m.primary => step(app, shelf, sel, true),
		UiKey::Up if !m.primary => step(app, shelf, sel, false),
		UiKey::Home | UiKey::End if !field => {
			let at = if k == UiKey::Home {
				At::First
			} else {
				At::Last
			};
			enter(app, shelf, at);
			focus_home(app, shelf);
			Edge::Handled
		},
		UiKey::Space if !field && !button => {
			match folded_front(app, shelf, sel) {
				Some(group) => unfold(app, shelf, group),
				None => toggle_expand(app, shelf, sel, true),
			}
			Edge::Handled
		},
		UiKey::Right if !field => {
			if surface(app, shelf).expanded != Some(sel) {
				toggle_expand(app, shelf, sel, true);
			}
			Edge::Handled
		},
		UiKey::Left if !field => {
			back(app, shelf, sel);
			Edge::Handled
		},
		UiKey::Enter if m.primary => {
			if armed(app, shelf, sel) {
				run(app, shelf, sel, Act::Peek);
			}
			Edge::Handled
		},
		UiKey::Enter if button => Edge::Ignored,
		UiKey::Enter if field => {
			submit(app, shelf, sel);
			Edge::Handled
		},
		UiKey::Enter if m.shift => {
			if armed(app, shelf, sel) {
				let second = item_answers(app, sel)
					.into_iter()
					.find(|c| c.act == Act::Answer(Answer::Session));
				if let Some(c) = second {
					run(app, shelf, sel, c.act);
				}
			}
			Edge::Handled
		},
		UiKey::Enter => {
			pick(app, shelf, sel);
			Edge::Handled
		},
		UiKey::Char('p' | 'P') if !m.primary && !field => {
			if armed(app, shelf, sel) {
				run(app, shelf, sel, Act::Peek);
			}
			Edge::Handled
		},
		UiKey::Char('o' | 'O') if !m.primary && !field => {
			options(app, shelf, sel, None);
			Edge::Handled
		},
		UiKey::F(10) if m.shift && !m.primary => {
			options(app, shelf, sel, None);
			Edge::Handled
		},
		UiKey::Other(Code::ContextMenu) => {
			options(app, shelf, sel, None);
			Edge::Handled
		},
		UiKey::Char(d @ '1'..='9') if !m.primary && !field => {
			if armed(app, shelf, sel) {
				let n = d
					.to_digit(10)
					.and_then(|d| usize::try_from(d).ok())
					.map_or(0, |d| d - 1);
				if let Some(c) = item_answers(app, sel).into_iter().nth(n) {
					run(app, shelf, sel, c.act);
				}
			}
			Edge::Handled
		},
		UiKey::Backspace | UiKey::Delete if !field => {
			if armed(app, shelf, sel) {
				if m.primary {
					if let Some(group) = app.needs.model.item(sel).map(|i| i.group) {
						later_group(app, shelf, group);
					}
				} else {
					later_card(app, shelf, sel);
				}
			}
			Edge::Handled
		},
		_ => Edge::Ignored,
	}
}

/// Esc with card `sel` selected: a button or field gives the keys back to
/// the surface, an expanded card collapses, an unfolded group folds, else
/// the keys leave.
fn escape(app: &mut Tern, shelf: Shelf, sel: Key, inside: bool) -> Edge {
	if inside {
		focus_home(app, shelf);
		surface_mut(app, shelf).row = None;
		restyle(app, shelf);
		return Edge::Handled;
	}
	if surface(app, shelf).expanded == Some(sel) {
		toggle_expand(app, shelf, sel, false);
		return Edge::Handled;
	}
	let group = surface(app, shelf)
		.card_of(sel)
		.map(|(i, _)| surface(app, shelf).shown[i].group);
	if let Some(group) = group.filter(|g| surface(app, shelf).unfolded.contains(g)) {
		fold(app, shelf, group);
		return Edge::Handled;
	}
	if shelf == Shelf::Center {
		leave(app, shelf);
	}
	Edge::Out
}

/// A card's button or field gives the keys back to surface `shelf`'s root
/// (Esc, ↑↓ out of the reply field), which takes them from there; in the
/// Center its edges hand them to the column ([`inbox::needs_edge`]).
fn focus_home(app: &mut Tern, shelf: Shelf) {
	let root = surface(app, shelf).root;
	let Some(f) = app.ui.focused() else {
		return;
	};
	if f != root && within(app, f, root) {
		app.ui.focus(root);
	}
}

/// ↓ (`down`) or ↑ with card `sel` selected: through an expanded card's rows
/// and reply field, then on to the next stop; past the ends, out (the
/// Center) or nowhere (the stage).
fn step(app: &mut Tern, shelf: Shelf, sel: Key, down: bool) -> Edge {
	let sf = surface(app, shelf);
	let rows = if sf.expanded == Some(sel) {
		sf.cards.get(&sel).map_or(0, |c| {
			card::buttons(&app.ui, c).len() + usize::from(card::reply(&app.ui, c).is_some())
		})
	} else {
		0
	};
	let row = sf.row;
	let next_row = match (row, down) {
		(None, true) if rows > 0 => Some(Some(0)),
		(Some(i), true) if i + 1 < rows => Some(Some(i + 1)),
		(Some(0), false) => Some(None),
		(Some(i), false) => Some(Some(i - 1)),
		_ => None,
	};
	if let Some(row) = next_row {
		set_row(app, shelf, sel, row);
		return Edge::Handled;
	}
	let stops = sf.stops();
	let at = stops.iter().position(|&k| k == sel).unwrap_or(0);
	let to = if down {
		at.checked_add(1).filter(|&i| i < stops.len())
	} else {
		at.checked_sub(1)
	};
	match to {
		Some(i) => {
			let sf = surface_mut(app, shelf);
			sf.sel = Some(stops[i]);
			sf.row = None;
			focus_home(app, shelf);
			reveal(app, shelf);
			restyle(app, shelf);
			Edge::Handled
		},
		None if shelf == Shelf::Center => {
			leave(app, shelf);
			if down { Edge::Below } else { Edge::Above }
		},
		None => Edge::Handled,
	}
}

/// Highlights row `row` of card `sel` (its reply field past its rows: the
/// field takes the keys), or none.
fn set_row(app: &mut Tern, shelf: Shelf, sel: Key, row: Option<usize>) {
	surface_mut(app, shelf).row = row;
	let field = surface(app, shelf)
		.cards
		.get(&sel)
		.filter(|c| row.is_some_and(|r| r == card::buttons(&app.ui, c).len()))
		.and_then(|c| card::reply(&app.ui, c));
	match field {
		Some(reply) => app.ui.focus(reply),
		None => focus_home(app, shelf),
	}
	restyle(app, shelf);
}

/// Tab (`back`: ⇧Tab) through card `sel`'s buttons and field, round through
/// the surface itself.
fn tab(app: &mut Tern, shelf: Shelf, sel: Key, back: bool) {
	let Some(controls) = surface(app, shelf)
		.cards
		.get(&sel)
		.map(|c| card::controls(&app.ui, c))
	else {
		return;
	};
	let at = app
		.ui
		.focused()
		.and_then(|f| controls.iter().position(|&n| n == f));
	let to = match (at, back) {
		(None, false) => Some(0),
		(None, true) => controls.len().checked_sub(1),
		(Some(i), false) => (i + 1 < controls.len()).then_some(i + 1),
		(Some(i), true) => i.checked_sub(1),
	};
	match to.and_then(|i| controls.get(i)) {
		Some(&n) => app.ui.focus(n),
		None => focus_home(app, shelf),
	}
}

/// ← with card `sel` selected: an expanded card collapses, else its
/// unfolded group folds.
fn back(app: &mut Tern, shelf: Shelf, sel: Key) {
	if surface(app, shelf).expanded == Some(sel) {
		toggle_expand(app, shelf, sel, false);
		return;
	}
	if let Some(group) = surface(app, shelf)
		.card_of(sel)
		.map(|(i, _)| surface(app, shelf).shown[i].group)
	{
		fold(app, shelf, group);
	}
}

/// Enter with card `sel` selected: its highlighted row, else its primary
/// action (a permission's Allow once; a question, plan or sign-in expands
/// with its first row highlighted; else Peek).
fn pick(app: &mut Tern, shelf: Shelf, sel: Key) {
	if !armed(app, shelf, sel) {
		return;
	}
	if let Some(row) = surface(app, shelf).row {
		pick_row(app, shelf, sel, row);
		return;
	}
	let Some(item) = app.needs.model.item(sel) else {
		return;
	};
	match card::primary(item) {
		Primary::Act(act) => run(app, shelf, sel, act),
		Primary::Expand => {
			surface_mut(app, shelf).expanded = Some(sel);
			app.render();
			// Its first row, else its reply field (the row after the last).
			set_row(app, shelf, sel, Some(0));
		},
	}
}

/// Card `front`'s row `i` picked (a click, Enter on it).
fn pick_row(app: &mut Tern, shelf: Shelf, front: Key, i: usize) {
	if !armed(app, shelf, front) {
		return;
	}
	let Some(act) = app
		.needs
		.model
		.item(front)
		.and_then(|item| card::rows(item).into_iter().nth(i))
		.map(|c| c.act)
	else {
		return;
	};
	run(app, shelf, front, act);
}

/// The reply typed in card `front`'s field goes to its pane, with a Return.
fn submit(app: &mut Tern, shelf: Shelf, front: Key) {
	let Some(field) = surface(app, shelf)
		.cards
		.get(&front)
		.and_then(|c| card::reply(&app.ui, c))
	else {
		return;
	};
	let text = app.ui.input_value(field).to_owned();
	if text.is_empty() || !armed(app, shelf, front) {
		return;
	}
	let now = app.ui.now;
	if app.needs.model.reply(&mut app.session, front, &text, now) {
		app.ui.set_input_value(field, "");
		focus_home(app, shelf);
		app.render();
	}
}

/// The answers item `key` offers.
fn item_answers(app: &Tern, key: Key) -> Vec<Choice> {
	app.needs.model.item(key).map_or_default(card::answers)
}

/// A click on card `front`'s body: a folded stack's front or an edge behind
/// it unfolds it, else it peeks at the pane. A drag's release is no click.
fn body(app: &mut Tern, shelf: Shelf, front: Key) {
	let group = app.needs.model.item(front).map(|i| i.group);
	if let Some(group) = group
		&& let Some(root) = stack_mut(app, shelf, group).map(|st| st.root)
		&& let Some(mut hand) = app.ui.take_state::<StackHand>(root)
	{
		let dragged = std::mem::take(&mut hand.dragged);
		app.ui.set_state(root, hand);
		if dragged {
			return;
		}
	}
	if !armed(app, shelf, front) {
		return;
	}
	let sf = surface(app, shelf);
	let folded = sf
		.card_of(front)
		.map(|(i, _)| &sf.shown[i])
		.filter(|st| sf.folded(st))
		.map(|st| st.group);
	match folded {
		Some(group) => unfold(app, shelf, group),
		None => run(app, shelf, front, Act::Peek),
	}
}

/// The group whose folded stack card `front` fronts, if it does.
fn folded_front(app: &Tern, shelf: Shelf, front: Key) -> Option<Group> {
	let sf = surface(app, shelf);
	sf.card_of(front)
		.map(|(i, _)| &sf.shown[i])
		.filter(|st| sf.folded(st) && st.cards[0].front() == front)
		.map(|st| st.group)
}

/// Unfolds `group`'s stack.
fn unfold(app: &mut Tern, shelf: Shelf, group: Group) {
	surface_mut(app, shelf).unfolded.insert(group);
	app.render();
}

/// Folds `group`'s stack; a selection in it goes to its front.
fn fold(app: &mut Tern, shelf: Shelf, group: Group) {
	let sf = surface_mut(app, shelf);
	sf.unfolded.remove(&group);
	let front = sf.stack(group).map(|st| st.cards[0].front());
	let inside = sf
		.sel
		.and_then(|k| sf.card_of(k))
		.is_some_and(|(i, _)| sf.shown[i].group == group);
	if inside {
		sf.sel = front;
		sf.row = None;
	}
	app.render();
}

/// Expands card `front` in place, or collapses it; `keyed`: from the keys
/// (it becomes the selection).
fn toggle_expand(app: &mut Tern, shelf: Shelf, front: Key, keyed: bool) {
	let sf = surface_mut(app, shelf);
	sf.expanded = if sf.expanded == Some(front) {
		None
	} else {
		Some(front)
	};
	sf.row = None;
	if keyed {
		sf.sel = Some(front);
	}
	app.render();
	focus_home(app, shelf);
}

/// × on card `front`: put off for later (a failure's entry dismissed).
fn later_card(app: &mut Tern, shelf: Shelf, front: Key) {
	motion::put_off(app, shelf, &[front]);
	for k in surface(app, shelf).keys_of(front) {
		app.needs.model.close(&mut app.session, k);
	}
	app.render();
}

/// Every card of `group`'s stack put off for later (its header's ×, ⌘⌫, a
/// swipe).
fn later_group(app: &mut Tern, shelf: Shelf, group: Group) {
	let keys: Vec<Key> = surface(app, shelf)
		.stack(group)
		.map_or_default(|st| st.cards.iter().flat_map(|c| c.keys.clone()).collect());
	motion::put_off(app, shelf, &keys);
	for k in keys {
		app.needs.model.close(&mut app.session, k);
	}
	app.render();
}

/// Runs `act` for card `front` (every item it folds).
fn run(app: &mut Tern, shelf: Shelf, front: Key, act: Act) {
	let keys = surface(app, shelf).keys_of(front);
	let pane = front.pane();
	let now = app.ui.now;
	match act {
		Act::Answer(answer) => {
			for k in keys {
				app.needs.model.answer(&mut app.session, k, answer, now);
			}
		},
		Act::AllowAll => {
			for k in keys {
				app.needs
					.model
					.answer(&mut app.session, k, Answer::Once, now);
			}
		},
		Act::SendReturn => {
			for k in keys {
				app.needs.model.send_return(&mut app.session, k, now);
			}
		},
		Act::Peek => {
			leave_for(app, shelf);
			summon::peek(app, pane);
			return;
		},
		Act::GoTo => {
			go_to(app, shelf, pane);
			return;
		},
		Act::Snooze => {
			for k in keys {
				app.needs.model.snooze(k, now);
			}
		},
		Act::Mute => {
			if let Some(tab) = app.session.pane_tab(pane).map(|t| t.id) {
				app.session.mute_tab(tab, true);
			}
		},
		Act::Copy(code) => app.session.out.copy(code),
		Act::Open(url) => app.system.open_url(url),
	}
	app.render();
}

/// The keys leave surface `shelf` for a pane: the stage's give them back,
/// the Center closes.
fn leave_for(app: &mut Tern, shelf: Shelf) {
	match shelf {
		Shelf::Stage => {
			let sf = &mut app.needs.stage;
			sf.sel = None;
			sf.row = None;
			let root = sf.root;
			let has_stops = !sf.stops().is_empty();
			if root != NodeId::default() {
				app.ui
					.set_state(root, NeedsKeyState { has_sel: false, has_stops });
			}
			if focused_in(app, Shelf::Stage) {
				app.ui.blur();
			}
		},
		Shelf::Center => inbox::close(app),
	}
}

/// Goes to pane `pane`'s tab (a double click, Go to tab).
fn go_to(app: &mut Tern, shelf: Shelf, pane: u64) {
	leave_for(app, shelf);
	if app.session.is_summoned(pane) {
		app.session.send_back(pane);
	}
	app.session.focus(pane);
	app.render();
	stage::focus_grid(app);
}

/// Opens card `front`'s Options at viewport `at`, else under its Options
/// button: the ask's own answers with their keys (and Allow all N for folded
/// identical approvals), then Peek and Go to tab, then Snooze 10 min and
/// Mute this tab.
fn options(app: &mut Tern, shelf: Shelf, front: Key, at: Option<(f32, f32)>) {
	let Some(item) = app.needs.model.item(front) else {
		return;
	};
	let group = item.group;
	let root = surface(app, shelf).root;
	let panes = surface(app, shelf).keys_of(front).len();
	let item_of = |c: Choice| {
		let act = c.act;
		let mut it = MenuItem::new(c.label).on_click(move |doc| {
			doc.emit(root, Action::Run(front, act.clone()));
		});
		if !c.keys.is_empty() {
			it = it.keys(&c.keys);
		}
		it
	};
	let mut items: Vec<MenuItem> = card::answers(item).into_iter().map(item_of).collect();
	let answerable = item.prompt.as_ref().is_some_and(|p| p.answerable());
	if group == Group::Approvals && panes > 1 && answerable {
		items.push(item_of(Choice {
			label: tr!("stage.needs.allow_all", count = panes),
			keys:  String::new(),
			act:   Act::AllowAll,
		}));
	}
	if !items.is_empty() {
		items.push(MenuItem::separator());
	}
	let peek =
		Choice { label: tr!("stage.needs.peek").into_owned(), keys: "P".into(), act: Act::Peek };
	items.push(item_of(peek));
	items.push(item_of(Choice {
		label: tr!("stage.needs.go_to_tab").into_owned(),
		keys:  String::new(),
		act:   Act::GoTo,
	}));
	items.push(MenuItem::separator());
	if group != Group::Failed {
		items.push(item_of(Choice {
			label: tr!("stage.needs.snooze").into_owned(),
			keys:  String::new(),
			act:   Act::Snooze,
		}));
	}
	items.push(item_of(Choice {
		label: tr!("stage.needs.mute_this_tab").into_owned(),
		keys:  String::new(),
		act:   Act::Mute,
	}));
	let opt = surface(app, shelf)
		.cards
		.get(&front)
		.map(|c| inbox::child(&app.ui, c.root, "tn-nd-opt"));
	let menu = match (at, opt) {
		(Some((x, y)), _) => Some(menus::open_at(app, x, y, items)),
		(None, Some(opt)) => menus::toggle_below(app, opt, items),
		(None, None) => None,
	};
	if let Some(menu) = menu {
		app.ui.add_class(menu.root, "tn-nd-menu");
	}
}

/// `group`'s mounted stack on surface `shelf`, to change.
fn stack_mut(app: &mut Tern, shelf: Shelf, group: Group) -> Option<&mut StackNodes> {
	surface_mut(app, shelf)
		.stacks
		.iter_mut()
		.find(|st| st.group == group)
}

/// A primary press on a stack (not on a button or field) may drag it right.
fn press(doc: &mut Document, root: NodeId, ev: &mut Event) {
	if ev.button != PointerButton::Primary {
		return;
	}
	if doc.closest(ev.target, "button, input").is_some() {
		return;
	}
	ev.keep_focus();
	let mut hand = doc.take_state::<StackHand>(root).unwrap_or_default();
	hand.dragged = false;
	if !hand.swipe.is_held() {
		hand.press = Some(Press { x0: ev.x, y0: ev.y, sideways: false });
	}
	doc.set_state(root, hand);
}

/// The pointer moving with a press on a stack: once the gesture arena gave
/// the stack the press ([`stencil_ui::Document::gesture_won`]), it follows.
fn drag(doc: &mut Document, root: NodeId, ev: &Event) {
	let Some(mut hand) = doc.take_state::<StackHand>(root) else {
		return;
	};
	let Some(Press { x0, y0, sideways }) = hand.press else {
		doc.set_state(root, hand);
		return;
	};
	if !sideways {
		if !doc.gesture_won(root) {
			doc.set_state(root, hand);
			return;
		}
		hand.press = Some(Press { x0, y0, sideways: true });
		doc.set_state(root, hand);
		doc.add_class(root, "held");
	} else {
		doc.set_state(root, hand);
	}
	follow(doc, root, ev.x - x0);
}

/// The press on a stack let go: dragged right past the swipe's threshold,
/// every card in it is put off; shorter, it springs back.
fn release(doc: &mut Document, group: Group, root: NodeId, ev: &Event) {
	if ev.button != PointerButton::Primary {
		return;
	}
	let Some(mut hand) = doc.take_state::<StackHand>(root) else {
		return;
	};
	let Some(Press { x0, sideways, .. }) = hand.press.take() else {
		doc.set_state(root, hand);
		return;
	};
	if !sideways {
		doc.set_state(root, hand);
		return;
	}
	hand.dragged = true;
	doc.set_state(root, hand);
	let swipe = doc.host_config().tuning.swipe;
	if ev.x - x0 >= swipe.commit * swipe.distance {
		doc.emit(root, Action::LaterGroup(group));
	}
	// Short of it, or still there (the Center keeps what is put off): back
	// to its place. A stack that left goes on from the hand's offset.
	spring(doc, root);
}

fn cancel_press(doc: &mut Document, root: NodeId) {
	let Some(mut hand) = doc.take_state::<StackHand>(root) else {
		return;
	};
	let took = hand.press.take().is_some();
	doc.set_state(root, hand);
	if took {
		spring(doc, root);
	}
}

/// Two fingers swiping right over a stack take it along; the engine's
/// verdict as they lift puts it off or springs it back.
fn swipe(doc: &mut Document, group: Group, root: NodeId, ev: &mut Event) {
	let tuning = doc.host_config().tuning.swipe;
	let right = ev.swipe == Some(SwipeDirection::Right);
	let mut hand = doc.take_state::<StackHand>(root).unwrap_or_default();
	let free = hand.press.is_none() && !hand.swipe.is_held();
	let step = hand.swipe.step(ev, tuning);
	let handled = match step {
		SwipeStep::Begin if free && right => {
			hand.swipe.claim(());
			doc.set_state(root, hand);
			doc.add_class(root, "held");
			true
		},
		SwipeStep::Follow((), reach) => {
			doc.set_state(root, hand);
			follow(doc, root, reach.travel);
			true
		},
		SwipeStep::Commit(()) => {
			doc.set_state(root, hand);
			spring(doc, root);
			doc.emit(root, Action::LaterGroup(group));
			true
		},
		SwipeStep::Cancel(()) => {
			doc.set_state(root, hand);
			spring(doc, root);
			true
		},
		SwipeStep::Discrete if free && right && ev.swipe_kind == SwipeKind::Fingers => {
			doc.set_state(root, hand);
			doc.emit(root, Action::LaterGroup(group));
			true
		},
		_ => {
			doc.set_state(root, hand);
			false
		},
	};
	if handled {
		ev.prevent();
		ev.stop();
	}
}

/// Moves a stack `dx` window px right of its place (left only a little,
/// resisting), fading as it goes.
fn follow(doc: &mut Document, root: NodeId, dx: f32) {
	let (w, zoom) = (doc.rect(root).raw().w.max(1.0), doc.current_zoom(root));
	let x = if dx < 0.0 { dx * 0.2 } else { dx };
	let gone = (x / w).clamp(0.0, 1.0);
	doc.style(root)
		.set(P::Transform, Transform::translate_x(x / zoom))
		.set(P::Opacity, gone.mul_add(-0.7, 1.0));
}

/// A stack let go short of putting it off goes back to its place.
fn spring(doc: &mut Document, root: NodeId) {
	if let Some(mut hand) = doc.take_state::<StackHand>(root) {
		hand.swipe.take();
		hand.press = None;
		doc.set_state(root, hand);
	}
	doc.remove_class(root, "held");
	doc.style(root).clear(P::Transform).clear(P::Opacity);
}

/// The needs-you items and both surfaces for `state`.
pub fn state(app: &Tern) -> serde_json::Value {
	let now = app.ui.now;
	let items: Vec<serde_json::Value> = app
		.needs
		.model
		.items()
		.iter()
		.map(|i| {
			serde_json::json!({
				"pane": i.key.pane(),
				"failed": matches!(i.key, Key::Failed(..)),
				"type": i.group.key(),
				"title": i.title,
				"waited": (i.waited(now) / 1000.0).floor(),
				"later": i.later,
				"snoozed": i.snoozed.map(|until| ((until - now) / 1000.0).ceil()),
				"in_sight": i.in_sight,
				"answered": match i.answered {
					Some(crate::needs::Answered::Says(o, _)) => Some(o.label().into_owned()),
					_ => None,
				},
				"stage": i.on(Shelf::Stage),
			})
		})
		.collect();
	let focus = if focused_in(app, Shelf::Stage) {
		Some("stage")
	} else if focused_in(app, Shelf::Center) {
		Some("center")
	} else {
		None
	};
	serde_json::json!({
		"items": items,
		"focus": focus,
		"stage": surface_state(app, Shelf::Stage),
		"center": surface(app, Shelf::Center).mounted().then(|| surface_state(app, Shelf::Center)),
	})
}

/// Surface `shelf` for `state`: its stacks (type, folded, cards with their
/// panes, title, expanded, selected, armed), the selection and its row, the
/// stacks past the stage's room.
fn surface_state(app: &Tern, shelf: Shelf) -> serde_json::Value {
	let sf = surface(app, shelf);
	let now = app.ui.now;
	let stacks: Vec<serde_json::Value> = sf
		.shown
		.iter()
		.map(|st| {
			let cards: Vec<serde_json::Value> = st
				.cards
				.iter()
				.map(|c| {
					let front = c.front();
					serde_json::json!({
						"panes": c.keys.iter().map(|k| k.pane()).collect::<Vec<_>>(),
						"title": app.needs.model.item(front).map(|i| i.title.clone()),
						"expanded": sf.expanded == Some(front),
						"selected": sf.sel == Some(front),
						"armed": sf.cards.get(&front).is_some_and(|n| n.armed_at <= now),
					})
				})
				.collect();
			serde_json::json!({
				"type": st.group.key(),
				"folded": sf.folded(st),
				"unfolded": sf.unfolded.contains(&st.group),
				"cards": cards,
			})
		})
		.collect();
	serde_json::json!({
		"stacks": stacks,
		"selected": sf.sel.map(Key::pane),
		"row": sf.row,
		"overflow": sf.overflow,
	})
}

/// The `needs` world commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Op {
	/// Ages every needs-you item by this many seconds (headless clocks stand
	/// still).
	#[op("needs age {seconds}")]
	Age(u32),
	/// Puts the keys in the stage's needs-you stacks, as ⇧⌘I does.
	#[op("needs focus")]
	Focus,
}

impl Op {
	/// Runs it; `needs focus` fails when the stage shows no stack.
	pub fn run(self, app: &mut Tern) -> Result<(), String> {
		match self {
			Self::Age(seconds) => {
				app.needs.model.age(f64::from(seconds) * 1000.0);
				app.render();
			},
			Self::Focus => {
				if !focus(app) {
					return Err(tr!("stage.needs.none_on_stage").into_owned());
				}
			},
		}
		Ok(())
	}
}

#[cfg(all(test, native))]
mod tests {
	use stencil_term::{Inbox, Screen, Terminal};

	use super::*;
	use crate::{
		session::{Session, tests::Played},
		settings::{ReduceMotion, Settings},
	};

	#[test]
	fn a_late_permission_sheet_updates_the_waiting_card_without_a_focus_change() {
		let mut session = Session::new(Settings::default(), std::env::temp_dir(), true);
		let pane = session.focus_id().expect("the focused pane");
		let output = Inbox::new();
		let screen = Screen::with_config(80, 24, stencil_term::Config {
			surfaces: true,
			..stencil_term::Config::default()
		});
		session.pane_mut(pane).unwrap().term = Some(Terminal::remote(screen, Played, &output));
		let mut app = Tern::new(session);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		let play = |app: &mut Tern, bytes: &[u8]| {
			output.push(bytes);
			// A headless poll wakes unrelated services that force a full render.
			app.resume_session();
			app.render_stale_screens();
		};
		play(
			&mut app,
			b"\x1b_tsp;o;{\"id\":\"s1\",\"mode\":\"inline\",\"role\":\"omp.session\"}\x1b\\",
		);
		play(&mut app, b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":1,\"ops\":[\n			[\"add\",\"main\",\"s1\",null,{\"id\":\"main\",\"k\":\"col\",\"c\":[{\"id\":\"tool\",\"k\":\"row\",\"p\":{\"role\":\"omp.tool\",\"status\":\"pending\",\"title\":\"Backup\"}}]}],\n			[\"add\",\"dock\",\"s1\",null,{\"id\":\"dock\",\"k\":\"col\",\"c\":[{\"id\":\"composer\",\"k\":\"col\",\"p\":{\"role\":\"omp.editor\"}}]}]]}\x1b\\");
		// The program reports it waits on a permission, then paints its sheet in
		// the next frame, as the ACP chat does on a `session/request_permission`.
		play(&mut app, b"\x1b]7501;state=blocked:kind=permission:msg=UnN1biBscw==\x07");
		assert_eq!(app.needs.model.item(Key::Waits(pane)).map(|i| i.group), Some(Group::Approvals));
		play(&mut app, b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":2,\"ops\":[[\"add\",\"dialog\",\"dock\",null,{\"id\":\"dialog\",\"k\":\"col\",\"p\":{\"role\":\"omp.dock.dialog\"},\"c\":[{\"id\":\"perm\",\"k\":\"col\",\"p\":{\"role\":\"omp.overlay.permission\"},\"c\":[{\"id\":\"q\",\"k\":\"md\",\"p\":{\"role\":\"omp.ask.question\",\"md\":\"Run ls?\"}},{\"id\":\"actions\",\"k\":\"row\",\"p\":{\"role\":\"omp.actions\"},\"c\":[{\"id\":\"deny\",\"k\":\"row\",\"p\":{\"role\":\"omp.btn\",\"title\":\"Deny\",\"tone\":\"accent\"},\"c\":[{\"id\":\"deny.l\",\"k\":\"text\",\"p\":{\"text\":\"Deny\"}}]},{\"id\":\"allow\",\"k\":\"row\",\"p\":{\"role\":\"omp.btn\",\"title\":\"Allow\"},\"c\":[{\"id\":\"allow.l\",\"k\":\"text\",\"p\":{\"text\":\"Allow\"}}]}]}]}]}]]}\x1b\\");
		let sheet = app
			.ui
			.query_all("[data-role='omp.overlay.permission']")
			.expect("selector");
		assert_eq!(
			sheet.len(),
			1,
			"the focused chat shows the approval sheet without a focus change"
		);
		let buttons = app
			.ui
			.query_all("[data-role='omp.overlay.permission'] [data-role='omp.btn']")
			.expect("selector");
		assert_eq!(buttons.len(), 2, "Allow and Deny are drawn in the sheet");
		let key = Key::Waits(pane);
		let item = app.needs.model.item(key).expect("the wait");
		let prompt = item
			.prompt
			.as_ref()
			.expect("the structured permission prompt");
		assert_eq!(prompt.kind, crate::attention::AskKind::Permission);
		assert_eq!(prompt.options, ["Allow", "Deny"]);
		assert!(!item.reply, "the card asks with buttons, not a reply field");
		app.ui.update(ARM_MS);
		let root = app.needs.stage.cards[&key].root;
		let expand = inbox::child(&app.ui, root, "tn-nd-more");
		assert!(app.ui.click(expand));
		app.drain_deferred();
		let card = &app.needs.stage.cards[&key];
		assert_eq!(card::buttons(&app.ui, card).len(), 2, "Allow and Deny rows in the card");
		assert!(card::reply(&app.ui, card).is_none(), "no reply field");
	}

	#[test]
	fn a_wait_changing_stacks_keeps_its_reply_and_updates_its_actions() {
		// With synchronous exits a departing stack has no grace frame
		// in which a surviving card can be rescued from its subtree.
		let settings = Settings { reduce_motion: ReduceMotion::On, ..Settings::default() };
		let mut session = Session::new(settings, std::env::temp_dir(), true);
		let pane = session.focus_id().unwrap();
		let feed = Inbox::new();
		session.pane_mut(pane).unwrap().term =
			Some(Terminal::remote(Screen::new(80, 24), Played, &feed));
		let mut app = Tern::new(session);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let report = |app: &mut Tern, bytes: &[u8]| {
			app.stage.reclaim_terms(&mut app.session);
			feed.push(bytes);
			app.session.poll();
			app.render();
		};
		report(&mut app, b"\x1b]7501;state=blocked:kind=question:app=omp:msg=V2hpY2ggb25lPw==\x07");
		app.ui.update(ARM_MS);
		let key = Key::Waits(pane);
		let root = app.needs.stage.cards[&key].root;
		assert!(app.ui.text_content(root).contains("Which one?"));
		let expand = inbox::child(&app.ui, root, "tn-nd-more");
		assert!(app.ui.click(expand));
		app.drain_deferred();
		let field = card::reply(&app.ui, &app.needs.stage.cards[&key]).unwrap();
		app.ui.set_input_value(field, "my reply");

		report(&mut app, b"\x1b]7501;state=blocked:kind=auth:app=omp:msg=QUJDRC0xMjM0\x07");
		app.ui.update(2.0 * ARM_MS);
		let card = &app.needs.stage.cards[&key];
		assert!(app.ui.text_content(card.root).contains("ABCD-1234"));
		let reply = card::reply(&app.ui, card).unwrap();
		assert_eq!(app.ui.input_value(reply), "my reply");
		let [copy] = card::buttons(&app.ui, card) else {
			panic!("the sign-in offers Copy code");
		};
		assert!(app.ui.click(*copy));
		app.drain_deferred();
		assert_eq!(app.ui.copied(), Some("ABCD-1234"));
	}
}
