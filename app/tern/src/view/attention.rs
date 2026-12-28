//! Attention on the phone shell ([`super::phone`]).
//!
//! - **The Attention sheet** (the bell, palette "Show needs-attention inbox",
//!   the drawer's Needs you row): a [`phone_sheet`] listing what needs you
//!   across every tab and session ([`crate::inbox`]), most urgent first:
//!   Waiting on you, Failed, Finished, Bells, each row the pane's app icon
//!   wearing the alert's badge, its label (and session when another), what
//!   happened and how long ago. Clear (leading) takes them all out, with Undo;
//!   Done or a swipe down closes it.
//!   - A row pushes its page inside the sheet: what happened as chips, the
//!     command in a code card (Run again · Copy), the tail of its output or the
//!     program's message. ⋯ holds its actions; Back (or the edge) returns to
//!     the list.
//!   - A row swiped left shows Open and Dismiss (a full swipe dismisses),
//!     swiped right Mute tab (a full swipe mutes); a long press offers the same
//!     with Copy detail. Opening a pane clears its entries, and the Undo toast
//!     says so.
//!   - Carly’s schedule follows the notifications, with a shortcut to each
//!     task’s history. Watches still offer Stop, undoable.
//!   - **Carly lives at its foot** ([`super::carly`] docks there): her pill
//!     asks about the listed entries, or the pane you came from. A long press
//!     on the bell or on `+` (or summoning her) opens the sheet with her field
//!     focused. Asked, her answer is a page in the sheet (steps, reply, Stop in
//!     her pill while she works; her shell code cards offer Run in the pane she
//!     was asked about); Chat opens her whole conversation as a tab.
//! - **Done in sight**: an agent finishing its turn in the pane you are looking
//!   at gets no banner and no entry; the top bar's tab icon draws a check, one
//!   glint runs along the bar's hairline and a success haptic plays (the
//!   desktop's screen-edge glow reads as Siri on a phone, so it stays off
//!   there).

use std::{
	cell::{Cell, RefCell},
	fmt::Write as _,
	rc::Rc,
};

use stencil_i18n::tr;
use stencil_kit::{MenuItem, ToastLevel};
use stencil_ui::{
	Document, EventKind, NodeId, PointerButton, Tag,
	css::{Property as P, Transform},
	ui,
};
use tern_icons::Icon;

use super::{
	Tern, carly,
	deck::{self, Card, Deck},
	inbox::{Row, look, plan_icon},
	menus, phone,
	phone_sheet::{self, Detent, Spec},
	reactive::{self, Change, Phase, Reaction},
	stage,
	touch::{self, Haptic},
};
use crate::{
	inbox::{Entry, done_parts, phrase},
	session::{Alert, Session},
};

pub(in crate::view) const ATTENTION: stencil_ui::Sheet =
	stencil_ui::sheet!("../../styles/attention.css");

pub(in crate::view) fn install(app: &mut Tern) {
	let top = phone::top_bar(app);
	reactive::install::<Attention>(&mut app.ui, top, ());
	// Undo outlives the sheet it came from.
	app.ui.on_action(top, |doc, act: &WatchCancel| {
		let id = act.id;
		let undone = Rc::clone(&act.undone);
		super::defer(doc, move |app| {
			if !undone.get() {
				carly::tasks::cancel(app, id);
				app.render();
			}
		});
		true
	});
}

impl Reaction for Attention {
	type Props = ();

	const PHASE: Phase = Phase::Effects;

	fn react(app: &mut Tern, _: NodeId, _: &(), _: Change) {
		sync_sight(app);
		sync_sheet(app);
	}
}

/// How long the tab icon wears its check after a finish in sight (ms).
const CHECK_MS: f64 = 1_600.0;
/// How long a stopped watch can come back (ms): the Undo toast's life.
const UNDO_MS: f64 = 5_500.0;
/// The width of one swipe action under a row (px).
const LANE: f32 = 84.0;
/// How far a swipe goes, as a share of the row's width, to commit its
/// furthest action.
const COMMIT: f32 = 0.6;
/// How many lines of output an entry's page shows.
const TAIL: usize = 12;
/// How long Copy says Copied (ms).
const COPIED_MS: f64 = 1_500.0;

#[derive(Clone, Copy)]
enum AttentionAction {
	Tap(u64),
	Open(u64),
	Dismiss(u64),
	Mute(u64),
	Stop(tern_carly::schedule::TaskId),
	Task(tern_carly::schedule::TaskId),
}

/// The phone's attention (a field of the app).
#[derive(Default)]
pub struct Attention {
	/// The pane in sight and how many turns its program finished.
	sight: Option<(u64, u32)>,
	/// The Attention sheet, while it shows.
	sheet: Option<Sheet>,
}

impl std::fmt::Debug for Attention {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Attention")
			.field("open", &self.sheet.is_some())
			.finish_non_exhaustive()
	}
}

/// The open Attention sheet.
struct Sheet {
	/// `.ps-sheet`.
	root:   NodeId,
	/// The page retained beneath the detail and answer pages.
	page:   NodeId,
	/// The entry whose page shows.
	entry:  Option<Row>,
	/// Carly's page shows.
	carly:  bool,
	/// Carly's turns when last looked at: one more, she was asked.
	turns:  usize,
	/// A press on a row that may swipe it.
	swipe:  Option<Swipe>,
	/// The row left open on its actions, and how far.
	opened: Option<(u64, f32)>,
	/// The Carly root's place before it docked here.
	home:   Option<NodeId>,
}

/// A press on a row's face.
#[derive(Clone, Copy)]
struct Swipe {
	/// The entry.
	seq:     u64,
	/// Where it went down.
	x0:      f32,
	/// The row's offset when it went down.
	base:    f32,
	/// The row's offset now.
	at:      f32,
	/// It moves the row (the gesture arena gave it the press, sideways).
	claimed: bool,
	/// It went past the commit point.
	past:    bool,
}

/// What the list shows.
#[derive(Clone, Debug, PartialEq)]
struct List {
	/// The entries by group, most urgent group first.
	groups: Vec<(Group, Vec<Item>)>,
	/// Carly's schedule and active watches, below the notifications.
	plans:  Vec<carly::tasks::Plan>,
	/// The sessions the entries come from.
	spaces: usize,
}

/// How urgent an entry is: the list's groups, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
	/// A program waits on you.
	Waiting,
	/// Something failed.
	Failed,
	/// Something finished.
	Finished,
	/// A bell rang.
	Bells,
}

impl Group {
	/// The group of `alert`.
	const fn of(alert: Alert) -> Self {
		match alert {
			Alert::Waiting => Self::Waiting,
			Alert::Done(0) | Alert::Finished => Self::Finished,
			Alert::Done(_) | Alert::Exited(_) | Alert::Failed => Self::Failed,
			Alert::Bell => Self::Bells,
		}
	}

	/// Its heading.
	fn title(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Waiting => tr!("phone.attention.waiting_on_you"),
			Self::Failed => tr!("phone.attention.failed"),
			Self::Finished => tr!("phone.attention.finished"),
			Self::Bells => tr!("phone.attention.bells"),
		}
	}
}

/// An entry as a row shows it.
#[derive(Clone, Debug, PartialEq)]
struct Item {
	/// The entry.
	row:     Row,
	/// Its pane's session when another one, else empty.
	session: String,
	/// The pane's program, its app icon.
	face:    Option<Card>,
}

// ------------------------------------------------------------------ open

/// Whether the Attention sheet shows.
pub const fn is_open(app: &Tern) -> bool {
	app.phone_ui.attention.sheet.is_some()
}

/// Whether Carly is docked at the Attention sheet's foot.
pub const fn holds_carly(app: &Tern) -> bool {
	is_open(app)
}

/// Opens the Attention sheet (phone shell only); `ask`: with Carly's field
/// focused, the keyboard up.
pub fn open(app: &mut Tern, ask: bool) {
	if !phone::on(app) {
		return;
	}
	super::banners::stow(app);
	if !is_open(app) {
		phone_sheet::open(
			app,
			Spec::new(tr!("phone.attention.needs_you"))
				.class("at-sheet")
				.skins(&[super::banners::SHEET, ATTENTION])
				.at(Detent::Medium)
				.on_close(closed),
			build,
		);
		touch::haptic(app, Haptic::Light);
	}
	sync_sheet(app);
	if ask {
		carly::open(app);
	}
}

/// Opens or closes the Attention sheet (the bell).
pub fn toggle(app: &mut Tern) {
	if is_open(app) {
		phone_sheet::close(app);
	} else {
		open(app, false);
	}
}

/// A long press on the bell or on `+`: the sheet with Carly's field
/// focused and the keyboard up (a long press is no tap, so the host is asked
/// for it), a medium impact.
pub fn hold(app: &mut Tern) {
	touch::haptic(app, Haptic::Medium);
	if !carly::offered(app) {
		open(app, false);
		return;
	}
	open(app, true);
	super::softkeys::resume(app, true);
	app.ui.raise_keyboard();
}

/// Fills the sheet: Clear before the title, Chat and ⋯ before Done, the list,
/// and Carly docked at the foot.
fn build(app: &mut Tern, parts: phone_sheet::Parts) {
	let offered = carly::offered(app);
	let ui = &mut app.ui;
	ui.on_action(parts.root, |doc, action: &AttentionAction| {
		let action = *action;
		super::defer(doc, move |app| match action {
			AttentionAction::Tap(seq) => tap(app, seq),
			AttentionAction::Open(pane) => open_pane(app, pane),
			AttentionAction::Dismiss(seq) => dismiss(app, seq),
			AttentionAction::Mute(pane) => mute(app, pane),
			AttentionAction::Stop(id) => stop_watch(app, id),
			AttentionAction::Task(id) => {
				phone_sheet::close(app);
				super::prefs::open_carly_tasks(app, Some(id));
			},
		});
		true
	});
	let clear = ui!(retain ui, parts.root =>
		<button id="tn-at-clear" class="at-clear" type="button" title={tr!("phone.attention.clear_what_s_listed")}
			on:click={|doc, _| crate::view::defer(doc, clear_all)}>{tr!("phone.attention.clear")}</button>
	);
	let chat = ui!(retain ui, parts.root =>
		<button class="at-hb at-chat" type="button" title={tr!("phone.attention.carly_s_whole_conversation")}
			on:click={|doc, _| crate::view::defer(doc, chat)}>{tr!("phone.attention.chat")}</button>
	);
	let more = ui!(retain ui, parts.root =>
		<button class="at-hb at-more" type="button" aria-label={tr!("phone.attention.more")} title={tr!("phone.attention.more")}
			aria-haspopup="menu" on:click={|doc, ev| {
				ev.stop();
				let anchor = ev.current;
				super::defer(doc, move |app| more_menu(app, anchor));
			}}><i:more/></button>
	);
	let first = ui.children(parts.start).first().copied();
	ui.insert_before(parts.start, clear, first);
	ui.insert_before(parts.end, chat, Some(parts.done));
	ui.insert_before(parts.end, more, Some(parts.done));
	let dock = ui!(retain ui, parts.foot => <div class="at-dock"/>);
	ui.set_attr(chat, "hidden", !offered);
	ui.set_attr(dock, "hidden", !offered);
	// Carly docks at the foot; she goes back where she was once it closes.
	let carly = carly::root(app);
	let home = app.ui.parent(carly);
	app.ui.append(dock, carly);
	app.ui.add_class(carly, "at-in");
	app.phone_ui.attention.sheet = Some(Sheet {
		root: parts.root,
		page: parts.page,
		entry: None,
		carly: false,
		turns: carly::turns(app),
		swipe: None,
		opened: None,
		home,
	});
	if offered {
		carly::reveal(app);
	}
}

/// The sheet closed: Carly goes back where she was, and closes.
fn closed(app: &mut Tern) {
	let Some(sheet) = app.phone_ui.attention.sheet.take() else {
		return;
	};
	app.carly.aside = None;
	let carly = carly::root(app);
	app.ui.remove_class(carly, "at-in");
	if let Some(home) = sheet.home.filter(|&h| app.ui.contains(h)) {
		app.ui.append(home, carly);
	} else {
		let body = app.ui.body();
		app.ui.append(body, carly);
	}
	carly::close(app);
	app.render();
}

// ------------------------------------------------------------------ sync

/// A question sent from the docked pill opens its answer immediately.
pub(super) fn asked(app: &mut Tern) {
	let turns = carly::turns(app);
	if let Some(sheet) = app.phone_ui.attention.sheet.as_mut() {
		let push = turns > sheet.turns && !sheet.carly;
		sheet.turns = turns;
		if push {
			push_carly(app);
		}
	}
}

/// Follows the inbox while the sheet shows, and Carly's answers.
fn sync_sheet(app: &mut Tern) {
	let Some(sheet) = app.phone_ui.attention.sheet.as_ref() else {
		return;
	};
	if !phone_sheet::is_open(app) || !app.ui.contains(sheet.root) {
		closed(app);
		return;
	}
	asked(app);
	let entries = list(app);
	fill(app, &entries);
}

/// What the list shows now.
fn list(app: &Tern) -> List {
	let s = &app.session;
	let mut groups: Vec<(Group, Vec<Item>)> = Vec::new();
	let mut spaces = Vec::new();
	for e in s.inbox.entries() {
		let Some(row) = Row::of(s, e) else {
			continue;
		};
		let space = s.pane_tab(e.pane).map(|t| t.space);
		if let Some(space) = space
			&& !spaces.contains(&space)
		{
			spaces.push(space);
		}
		let session = space
			.filter(|&id| id != s.space)
			.and_then(|id| s.space_of(id))
			.map_or_default(|sp| sp.name.clone());
		let face = s
			.pane(e.pane)
			.map(|p| Card { mark: None, ..Card::of(s, p) });
		let group = Group::of(e.alert);
		let item = Item { row, session, face };
		match groups.iter_mut().find(|(g, _)| *g == group) {
			Some((_, items)) => items.push(item),
			None => groups.push((group, vec![item])),
		}
	}
	groups.sort_by_key(|(g, _)| *g);
	let mut plans = carly::tasks::plans(app);
	plans.retain(|p| !(p.watch && p.paused));
	List { groups, plans, spaces: spaces.len() }
}

/// Builds the list from `want`, keeping its scroll.
fn fill(app: &mut Tern, want: &List) {
	let Some(sheet) = app.phone_ui.attention.sheet.as_mut() else {
		return;
	};
	let page = sheet.page;
	let contains = |seq| {
		want
			.groups
			.iter()
			.any(|(_, items)| items.iter().any(|i| i.row.seq == seq))
	};
	sheet.opened = sheet.opened.filter(|&(seq, _)| contains(seq));
	sheet.swipe = sheet.swipe.filter(|s| contains(s.seq));
	let total: usize = want.groups.iter().map(|(_, items)| items.len()).sum();
	let ui = &mut app.ui;
	if let Some(clear) = ui.get_element_by_id("tn-at-clear") {
		ui.set_attr(clear, "disabled", total == 0);
	}
	ui!(retain ui, page =>
		<div class="at-list">
			if total == 0 {
				<div class="at-empty" role="status">
					<span class="at-empty-ic" aria-hidden="true"><i:check/></span>
					<h3 class="at-empty-t">{tr!("phone.attention.nothing_needs_you")}</h3>
					<p class="at-empty-s">{tr!("phone.attention.agents_waiting_on_you_failed_exits_long_commands")}</p>
				</div>
			}
			for (group, items) in &want.groups, key = *group as u8 {
				<div>
					<h3 class="ps-section at-sec">{group.title()}<span class="at-n">{items.len()}</span></h3>
					{|doc, parent| entry_group(doc, parent, *group, items)}
				</div>
			}
			if !want.plans.is_empty() {
				<h3 class="ps-section at-sec">{tr!("phone.inbox.carly_schedule")}</h3>
				<div class="ps-group" role="group" aria-label={tr!("phone.inbox.carly_schedule")}>
					for (plan, detail) in want.plans.iter().map(|p| (p, p.detail())), key = plan.id {
						<div class="at-task">
							<button class="at-task-link tp-press" type="button" on:click={AttentionAction::Task(plan.id)}>
								<span class="at-task-ic" class:bad={plan.failing.is_some() && !plan.running} aria-hidden="true"><i:{plan_icon(plan)}/></span>
								<span class="at-task-tx">
									<span class="at-task-t">{&plan.title}</span>
									if !detail.is_empty() {
										<span class="at-task-s">{detail.as_ref()}</span>
									}
								</span>
								if let Some(time) = &plan.next {
									<span class="at-task-w">{time}</span>
								}
								<span class="ps-chev" aria-hidden="true"><i:chev-r/></span>
							</button>
							if plan.watch {
								<button class="at-stop tp-press tp-btn" type="button"
									aria-label={tr!("phone.attention.stop_watching_pane", title = &plan.title)}
									on:click={AttentionAction::Stop(plan.id)}>{tr!("phone.attention.stop")}</button>
							}
						</div>
					}
				</div>
			}
		</div>
	);
	// The title counts what's listed.
	let sub = match (total, want.spaces) {
		(0, _) => None,
		(n, 0 | 1) => Some(tr!("phone.attention.listed", count = n)),
		(n, s) => Some(tr!("phone.attention.across_sessions", count = n, sessions = s)),
	};
	if phone_sheet::depth(app) == 1 {
		phone_sheet::retitle(app, tr!("phone.attention.needs_you"), sub);
	}
	// Carly's pill names what she'd be asked about.
	app.carly.aside = (total > 0).then(|| aside(&want.groups));
}

/// What the listed entries tell Carly with a question from the sheet.
fn aside(groups: &[(Group, Vec<Item>)]) -> String {
	let mut out = String::from("\nThe user asks from the Needs you list, which shows:\n");
	for (group, items) in groups {
		for item in items {
			let (line, _) = item.row.line();
			let _ = writeln!(
				out,
				"- {}: {} (pane {}): {line}",
				group.title(),
				item.row.label,
				item.row.pane
			);
		}
	}
	out
}

fn entry_group(ui: &mut Document, parent: NodeId, group: Group, items: &[Item]) -> NodeId {
	let title = tr!("phone.attention.group_count", heading = group.title(), count = items.len());
	let root = ui!(retain ui, parent => <div class="ps-group" role="group" aria-label={title}/>);
	ui.reconcile_children(
		root,
		items.iter().map(|item| (root, item.row.seq, item)),
		|doc, parent, _, item| {
			let node = doc.create(Tag::Div);
			doc.append(parent, node);
			patch_row(doc, node, item);
			node
		},
		|doc, node, _, item| patch_row(doc, node, item),
	);
	root
}

/// One entry, including the lanes behind its swiping face.
fn patch_row(ui: &mut Document, root: NodeId, item: &Item) {
	let row = &item.row;
	let (kind, tone) = look(row.alert);
	let (line, _) = row.line();
	let label = item
		.face
		.as_ref()
		.map_or_else(|| row.label.clone(), |f| f.beside(row.label.clone()));
	let (seq, pane) = (row.seq, row.pane);
	let deck = item
		.face
		.map(|card| Deck { cards: vec![card], ..Deck::default() });
	let mut meta = String::new();
	if row.count > 1 {
		meta.push_str(&tr!("phone.attention.repeated", count = row.count));
		meta.push(' ');
	}
	if let Some(ago_str) = &row.ago {
		meta.push_str(ago_str);
	}
	let spoken = tr!(
		"phone.attention.item_accessibility",
		label = &label,
		line = &line,
		phrase = phrase(row.alert)
	);
	ui!(patch ui, root =>
		<div id={format!("tn-at-row-{seq}")} class="at-row" data-seq={seq.to_string()}>
			<div class="at-lane at-lane-r" aria-hidden="true">
				<button class="at-act mute" type="button" tabindex="-1" on:click={AttentionAction::Mute(pane)}>{tr!("phone.attention.mute")}</button>
			</div>
			<div class="at-lane at-lane-l" aria-hidden="true">
				<button class="at-act open" type="button" tabindex="-1" on:click={AttentionAction::Open(pane)}>{tr!("phone.attention.open")}</button>
				<button class="at-act dismiss" type="button" tabindex="-1" on:click={AttentionAction::Dismiss(seq)}>{tr!("phone.attention.dismiss")}</button>
			</div>
			<button class="at-face tp-press" type="button" aria-label={spoken} data-gesture-drag="x"
				on:click={AttentionAction::Tap(seq)}
				on:pointerdown={move |doc, ev| {
					let (button, x, y) = (ev.button, ev.x, ev.y);
					if button == PointerButton::Secondary {
						ev.prevent();
						ev.stop();
					}
					super::defer(doc, move |app| press(app, seq, button, x, y));
				}}
				on:pointermove={|doc, ev| {
					let won = doc.gesture_won(ev.current);
					if won {
						ev.prevent();
						ev.stop();
					}
					let x = ev.x;
					super::defer(doc, move |app| drag(app, x, won));
				}}
				on:pointerup={|doc, _| super::defer(doc, release)}
				on:pointercancel={move |doc, _| super::defer(doc, move |app| settle(app, seq, 0.0))}>
				<span class="at-ic" aria-hidden="true">
					if let Some(stack) = &deck { {deck::IconStack(stack)} }
					<span class={format!("tn-bn-k {tone}")}><Icon props={kind}/></span>
				</span>
				<span class="at-tx">
					<span class="at-hd">
						<span class="at-t">{label}</span>
						<span class="at-ses">{&item.session}</span>
						<span class="at-ago">{meta.trim()}</span>
					</span>
					<span class="at-det">{line}</span>
				</span>
				<span class="ps-chev" aria-hidden="true"><i:chev-r/></span>
			</button>
		</div>
	);
}

// ------------------------------------------------------------------ rows

/// Resolve only the row a finger is moving. The keyed list owns its nodes.
fn row_of(app: &Tern, seq: u64) -> Option<(NodeId, NodeId)> {
	let row = app.ui.get_element_by_id(&format!("tn-at-row-{seq}"))?;
	let face = app
		.ui
		.children(row)
		.iter()
		.copied()
		.find(|&n| app.ui.has_class(n, "at-face"))?;
	Some((row, face))
}

/// A tap on a row: its page, unless it closes a row left open (a swipe's
/// lift clicks nothing, [`drag`]).
fn tap(app: &mut Tern, seq: u64) {
	let Some(sheet) = app.phone_ui.attention.sheet.as_ref() else {
		return;
	};
	if let Some((open, _)) = sheet.opened {
		settle(app, open, 0.0);
		return;
	}
	push_entry(app, seq);
}

/// A press on a row's face: a long one opens its menu, a sideways one swipes.
fn press(app: &mut Tern, seq: u64, button: PointerButton, x: f32, y: f32) {
	if button == PointerButton::Secondary {
		row_menu(app, seq, x, y);
		return;
	}
	if button != PointerButton::Primary {
		return;
	}
	let Some(sheet) = app.phone_ui.attention.sheet.as_mut() else {
		return;
	};
	let base = sheet
		.opened
		.filter(|(s, _)| *s == seq)
		.map_or(0.0, |(_, at)| at);
	sheet.swipe = Some(Swipe { seq, x0: x, base, at: base, claimed: false, past: false });
}

/// The finger moving on a row: once the gesture arena gave the row the
/// press (sideways past the slop) it takes the row along, the lanes showing
/// under it (and another row left open closes); up or down it leaves the
/// press to the sheet, which drags or scrolls.
fn drag(app: &mut Tern, x: f32, won: bool) {
	let Some(mut s) = app
		.phone_ui
		.attention
		.sheet
		.as_ref()
		.and_then(|sh| sh.swipe)
	else {
		return;
	};
	let dx = x - s.x0;
	if !s.claimed {
		// Won, the row keeps the pointer wherever it goes and its lift
		// clicks nothing.
		if !won {
			return;
		}
		s.claimed = true;
		let other = app
			.phone_ui
			.attention
			.sheet
			.as_ref()
			.and_then(|sh| sh.opened)
			.filter(|&(open, _)| open != s.seq);
		if let Some((open, _)) = other {
			settle(app, open, 0.0);
		}
	}
	let Some((row, face)) = row_of(app, s.seq) else {
		return;
	};
	let w = app.ui.rect(row).raw().w.max(1.0);
	s.at = (s.base + dx).clamp(-w, w);
	let past = s.at.abs() > w * COMMIT;
	if past != s.past {
		s.past = past;
		touch::haptic(app, Haptic::Light);
	}
	app.ui.add_class(row, "swiping");
	app.ui.toggle_class(row, "left", s.at < 0.0);
	app.ui.toggle_class(row, "full", past);
	app.ui
		.style(face)
		.set(P::Transform, Transform::translate_x(s.at));
	if let Some(sheet) = app.phone_ui.attention.sheet.as_mut() {
		sheet.swipe = Some(s);
	}
}

/// The finger lifted: past the commit point the furthest action runs (Dismiss
/// left, Mute right), past half a lane the row stays open on its actions,
/// short of that it springs back.
fn release(app: &mut Tern) {
	let Some(s) = app
		.phone_ui
		.attention
		.sheet
		.as_mut()
		.and_then(|sh| sh.swipe.take())
	else {
		return;
	};
	if !s.claimed {
		return;
	}
	if s.past {
		if s.at < 0.0 {
			dismiss(app, s.seq);
		} else if let Some(entry) = app.session.inbox.entries().iter().find(|e| e.seq == s.seq) {
			let pane = entry.pane;
			mute(app, pane);
		}
		return;
	}
	let rest = if s.at < -LANE * 0.5 {
		-LANE * 2.0
	} else if s.at > LANE * 0.5 {
		LANE
	} else {
		0.0
	};
	settle(app, s.seq, rest);
}

/// Puts row `seq` at `at` (0: closed) on a smooth spring (`.at-settle`).
fn settle(app: &mut Tern, seq: u64, at: f32) {
	let Some((row, face)) = row_of(app, seq) else {
		return;
	};
	if let Some(sheet) = app.phone_ui.attention.sheet.as_mut() {
		sheet.swipe = None;
		sheet.opened = (at != 0.0).then_some((seq, at));
	}
	let ui = &mut app.ui;
	ui.remove_class(row, "swiping");
	ui.remove_class(row, "full");
	ui.toggle_class(row, "left", at < 0.0);
	ui.toggle_class(row, "opened", at != 0.0);
	if at == 0.0 {
		ui.style(face).clear(P::Transform);
	} else {
		ui.style(face).set(P::Transform, Transform::translate_x(at));
	}
}

/// A long press on a row: Open pane · Copy detail (when it has one), then
/// Mute tab · Dismiss.
fn row_menu(app: &mut Tern, seq: u64, x: f32, y: f32) {
	let Some(e) = app
		.session
		.inbox
		.entries()
		.iter()
		.find(|e| e.seq == seq)
		.cloned()
	else {
		return;
	};
	touch::haptic(app, Haptic::Medium);
	let pane = e.pane;
	let detail = e.detail;
	let mut items = vec![
		MenuItem::new(tr!("phone.attention.open_pane"))
			.lead(Icon::Open)
			.on_click(move |doc| crate::view::defer(doc, move |app| open_pane(app, pane))),
	];
	if !detail.is_empty() {
		items.push(
			MenuItem::new(tr!("phone.attention.copy_detail"))
				.lead(Icon::Copy)
				.on_click(move |doc| {
					let detail = detail.clone();
					crate::view::defer(doc, move |app| copy(app, detail));
				}),
		);
	}
	items.extend([
		MenuItem::separator(),
		MenuItem::new(tr!("phone.attention.mute_tab"))
			.lead(Icon::Bell)
			.on_click(move |doc| crate::view::defer(doc, move |app| mute(app, pane))),
		MenuItem::new(tr!("phone.attention.dismiss"))
			.lead(Icon::X)
			.on_click(move |doc| crate::view::defer(doc, move |app| dismiss(app, seq))),
	]);
	menus::open_at(app, x, y, items);
}

// ------------------------------------------------------------------ actions

/// Dismisses entry `seq` (its row closes up).
fn dismiss(app: &mut Tern, seq: u64) {
	app.session.dismiss_entry(seq);
	app.render();
}

/// Mutes pane `pane`'s tab: its entries go, and nothing it does is recorded
/// until Undo lets it through again.
fn mute(app: &mut Tern, pane: u64) {
	let Some((tab, name)) = app
		.session
		.pane_tab(pane)
		.map(|t| (t.id, app.session.tab_title(t)))
	else {
		return;
	};
	let taken = app.session.mute_tab(tab, true);
	touch::haptic(app, Haptic::Rigid);
	app.render();
	let taken = Rc::new(RefCell::new(Some(taken)));
	phone_sheet::undo_toast(app, &tr!("phone.attention.muted_alerts", name = &name), move |app| {
		app.session.mute_tab(tab, false);
		if let Some(taken) = taken.borrow_mut().take() {
			app.session.restore_entries(taken);
		}
		app.render();
	});
}

/// Clear: every listed entry goes, with Undo.
fn clear_all(app: &mut Tern) {
	let seqs: Vec<u64> = app.session.inbox.entries().iter().map(|e| e.seq).collect();
	if seqs.is_empty() {
		return;
	}
	let taken = app.session.take_entries(&seqs);
	touch::haptic(app, Haptic::Rigid);
	app.render();
	restore_toast(app, &tr!("phone.attention.cleared_count", count = taken.len()), taken);
}

/// An Undo toast saying `text` that brings `taken` back.
fn restore_toast(app: &mut Tern, text: &str, taken: Vec<Entry>) {
	let taken = Rc::new(RefCell::new(Some(taken)));
	phone_sheet::undo_toast(app, text, move |app| {
		if let Some(taken) = taken.borrow_mut().take() {
			app.session.restore_entries(taken);
		}
		app.render();
	});
}

/// Opens pane `pane` (switching tab and session): the sheet sinks, its
/// entries clear, and the Undo toast says so.
fn open_pane(app: &mut Tern, pane: u64) {
	let seqs: Vec<u64> = app
		.session
		.inbox
		.entries()
		.iter()
		.filter(|e| e.pane == pane)
		.map(|e| e.seq)
		.collect();
	let label = app.session.pane(pane).map_or_default(|p| p.label());
	let taken = app.session.take_entries(&seqs);
	touch::haptic(app, Haptic::Light);
	phone_sheet::close(app);
	app.session.focus(pane);
	app.render();
	stage::focus_grid(app);
	if !taken.is_empty() {
		restore_toast(app, &tr!("phone.attention.cleared_item", label = &label), taken);
	}
}

/// Puts `text` on the clipboard.
fn copy(app: &mut Tern, text: String) {
	app.session.out.copy(text);
	touch::haptic(app, Haptic::Selection);
	app.render();
}

/// Stops Carly watching task `id`: it goes at once and can come back while
/// the Undo toast shows; then it's cancelled for good.
fn stop_watch(app: &mut Tern, id: tern_carly::schedule::TaskId) {
	carly::tasks::set_paused(app, id, true);
	touch::haptic(app, Haptic::Rigid);
	app.render();
	let undone = Rc::new(Cell::new(false));
	let back = Rc::clone(&undone);
	phone_sheet::undo_toast(app, &tr!("phone.attention.carly_stopped_watching"), move |app| {
		back.set(true);
		carly::tasks::set_paused(app, id, false);
		app.render();
	});
	let top = phone::top_bar(app);
	app.ui.after_for(top, UNDO_MS, move |doc| {
		doc.emit(top, WatchCancel { id, undone });
	});
}

struct WatchCancel {
	id:     tern_carly::schedule::TaskId,
	undone: Rc<Cell<bool>>,
}

// ------------------------------------------------------------------ pages

/// Marks the page that owns the header actions and Carly's dock.
fn mark_page(app: &mut Tern) {
	let Some(sheet) = app.phone_ui.attention.sheet.as_ref() else {
		return;
	};
	let (root, entry, carly) = (sheet.root, sheet.entry.is_some(), sheet.carly);
	let ui = &mut app.ui;
	ui.toggle_class(root, "at-entry-page", entry && !carly);
	ui.toggle_class(root, "at-carly-page", carly);
}

/// Pushes entry `seq`'s page.
fn push_entry(app: &mut Tern, seq: u64) {
	let s = &app.session;
	let Some(row) = s
		.inbox
		.entries()
		.iter()
		.find(|e| e.seq == seq)
		.and_then(|e| Row::of(s, e))
	else {
		return;
	};
	let sub = sub_of(s, row.pane);
	let label = row.label.clone();
	if let Some(sheet) = app.phone_ui.attention.sheet.as_mut() {
		sheet.entry = Some(row.clone());
	}
	phone_sheet::push(app, label.clone(), move |app, page| entry_page(app, page, &row));
	phone_sheet::retitle(app, label, sub);
	phone_sheet::on_leave(app, |app| {
		if let Some(sheet) = app.phone_ui.attention.sheet.as_mut() {
			sheet.entry = None;
		}
		mark_page(app);
	});
	mark_page(app);
}

/// Pane `pane`'s session and directory, under its page's title.
fn sub_of(s: &Session, pane: u64) -> Option<String> {
	let p = s.pane(pane)?;
	let space = s
		.pane_tab(pane)
		.and_then(|t| s.space_of(t.space))
		.map(|sp| sp.name.clone());
	let place = s.place(p).label;
	Some(match space {
		Some(space) => format!("{space} · {place}"),
		None => place,
	})
}

/// Fills an entry's page: chips, the command with Run again and Copy, the
/// tail of its output or the program's message.
fn entry_page(app: &mut Tern, page: NodeId, row: &Row) {
	let s = &app.session;
	let pane = s.pane(row.pane);
	let parts = done_parts(&row.detail);
	// The command: what the entry says, else the pane's last one.
	let command = parts
		.map(|(line, ..)| line.to_owned())
		.filter(|l| !l.is_empty())
		.or_else(|| {
			pane
				.and_then(|p| p.commands.last.as_ref())
				.filter(|_| matches!(row.alert, Alert::Done(_)))
				.map(|l| l.line.clone())
		});
	let took = parts.and_then(|(.., took)| took.map(str::to_owned));
	let output = pane
		.and_then(|p| p.term.as_ref())
		.filter(|_| command.is_some() || matches!(row.alert, Alert::Exited(_)))
		// An outline keeps no scrollback: it would copy only the output's end.
		.filter(|t| !t.with_screen_summary(|s| s.outline))
		.and_then(|t| t.screen().last_command_output())
		.filter(|o| !o.trim().is_empty());
	let busy = pane.is_some_and(crate::session::Pane::busy);
	let place = pane.map_or_default(|p| s.place(p).path);
	let (_, tone) = look(row.alert);
	let what = match row.alert {
		Alert::Done(status) | Alert::Exited(status) => {
			tr!("phone.attention.exit_status", status = status)
		},
		Alert::Waiting => tr!("phone.attention.status_waiting").into_owned(),
		Alert::Finished => tr!("phone.attention.status_finished").into_owned(),
		Alert::Failed => tr!("phone.attention.status_failed").into_owned(),
		Alert::Bell => tr!("phone.attention.status_bell").into_owned(),
	};
	let ui = &mut app.ui;
	let chips = ui!(retain ui, page => <div class="at-chips"/>);
	let chip = |ui: &mut Document, text: &str, class: &str| {
		let c = ui.create(Tag::Span);
		ui.append(chips, c);
		ui!(patch ui, c => <span class="at-chip">{text.to_owned()}</span>);
		ui.add_class(c, class);
	};
	chip(ui, &what, tone);
	if let Some(took) = &took {
		chip(ui, took, "n");
	}
	if let Some(ago) = &row.ago {
		chip(ui, &tr!("phone.attention.time_ago", time = ago), "n");
	}
	if row.count > 1 {
		chip(ui, &tr!("phone.attention.repeated", count = row.count), "n");
	}
	if !place.is_empty() {
		chip(ui, &place, "n");
	}
	// The program's own words, whole (a waiting agent's question, a message).
	if command.is_none() {
		let (line, _) = row.line();
		ui!(retain ui, page => <p class="at-msg">{line}</p>);
	}
	if let Some(command) = &command {
		phone_sheet::section(ui, page, &tr!("phone.attention.command"));
		let pane_id = row.pane;
		let run_line = command.clone();
		let copy_line = command.clone();
		let mut run = NodeId::default();
		let mut cp = NodeId::default();
		let mut cpl = NodeId::default();
		ui!(retain ui, page =>
			<div class="at-code">
				<div class="at-code-hd">
					<span class="at-code-l">"sh"</span>
					<span class="at-sp"/>
					<button ref={&mut run} class="at-code-b tp-press" type="button"
						on:click={move |doc, _| {
							let line = run_line.clone();
							crate::view::defer(doc, move |app| run_in(app, pane_id, &line));
						}}>
						<i:play/>{tr!("phone.attention.run_again")}
					</button>
					<button ref={&mut cp} class="at-code-b tp-press" type="button">
						<i:copy/><span ref={&mut cpl}>{tr!("phone.attention.copy")}</span>
					</button>
				</div>
				<pre class="at-code-x">{command.clone()}</pre>
			</div>
		);
		ui.set_attr(run, "hidden", busy);
		let label = cpl;
		ui.on(cp, EventKind::Click, move |doc, _| {
			let line = copy_line.clone();
			crate::view::defer(doc, move |app| copy(app, line));
			doc.set_text(label, &tr!("phone.attention.copied"));
			doc.debounce(label, COPIED_MS, move |doc| {
				doc.set_text(label, &tr!("phone.attention.copy"));
			});
		});
	}
	if let Some(output) = output {
		let lines: Vec<&str> = output.trim_end().lines().collect();
		let shown = lines.len().min(TAIL);
		let tail = lines[lines.len() - shown..].join("\n");
		let h = phone_sheet::section(ui, page, &tr!("phone.attention.last_output"));
		ui!(retain ui, h => <span class="at-n">{tr!("phone.attention.shown_lines", shown = shown, count = lines.len())}</span>);
		ui!(retain ui, page => <pre class="at-out">{tail}</pre>);
	}
}

/// Runs `line` at pane `pane`'s prompt (an entry's Run again, Run in on
/// Carly's code cards): the sheet sinks and the pane shows, running it.
///
/// The button may have been drawn long ago: a program that runs there by now
/// would take the line for its own input, so nothing is written to it and a
/// toast says why.
pub(super) fn run_in(app: &mut Tern, pane: u64, line: &str) {
	phone_sheet::close(app);
	app.session.focus(pane);
	let Some(p) = app.session.pane_mut(pane) else {
		app.render();
		return;
	};
	// What a lost link holds back, or a sleeping pane, is typed later, to
	// whatever runs then.
	let term = p.term.as_ref();
	let ready =
		!p.hibernated && !p.waking && term.is_some_and(|t| !t.deferring_input() && !t.input_held());
	// A program that rests between turns takes input too. After a reattach
	// the screen alone knows of a command its shell started without naming it.
	// Even without shell marks a program can own the screen or ask for a
	// password.
	let busy = p.busy()
		|| p.commands.running.is_some()
		|| p.is_agent()
		|| term.is_some_and(|t| {
			let screen = t.screen();
			screen.command_running()
				|| screen.alt_screen()
				|| screen.surfaces().live().is_some()
				|| t.password_input()
		});
	let Some(term) = p.term.as_mut().filter(|_| ready && !busy) else {
		let name = p.label();
		let why = if ready {
			tr!("phone.attention.not_run_busy", name = &name)
		} else {
			tr!("phone.attention.not_run_unready", name = &name)
		};
		touch::haptic(app, Haptic::Warning);
		// A warning shows even while an Undo toast is up.
		stencil_kit::toast_level(&mut app.ui, ToastLevel::Warning, &why, "");
		app.render();
		return;
	};
	term.write(format!("{line}\r").as_bytes());
	touch::haptic(app, Haptic::Light);
	app.render();
	stage::focus_grid(app);
}

/// The entry page's Ask Carly: a question about it, prefilled and sent.
fn ask_shown(app: &mut Tern) {
	let Some(row) = app
		.phone_ui
		.attention
		.sheet
		.as_ref()
		.and_then(|s| s.entry.clone())
	else {
		return;
	};
	let question = match Group::of(row.alert) {
		Group::Failed => tr!("phone.attention.ask_failed", label = &row.label),
		Group::Waiting => tr!("phone.attention.ask_waiting", label = &row.label),
		_ => tr!("phone.attention.ask_event", label = &row.label),
	};
	touch::haptic(app, Haptic::Light);
	carly::ask_about(app, row.pane, &question);
}

/// Opens the actions for the notification shown on the entry page.
fn more_menu(app: &mut Tern, more: NodeId) {
	let Some(row) = app
		.phone_ui
		.attention
		.sheet
		.as_ref()
		.and_then(|s| s.entry.clone())
	else {
		return;
	};
	let output = app
		.session
		.pane(row.pane)
		.and_then(|p| p.term.as_ref())
		// As in the entry's own preview ([`detail`]): never only its end.
		.filter(|t| !t.with_screen_summary(|s| s.outline))
		.and_then(|t| t.screen().last_command_output());
	let tab = app
		.session
		.pane_tab(row.pane)
		.map_or_default(|t| app.session.tab_title(t));
	let (pane, seq) = (row.pane, row.seq);
	let mut items = vec![
		MenuItem::new(tr!("phone.attention.open_pane"))
			.lead(Icon::Open)
			.on_click(move |doc| super::defer(doc, move |app| open_pane(app, pane))),
	];
	if carly::offered(app) {
		items.push(
			MenuItem::new(tr!("phone.attention.ask_carly"))
				.lead(Icon::Sparkle)
				.on_click(|doc| super::defer(doc, ask_shown)),
		);
	}
	if let Some(output) = output {
		items.push(
			MenuItem::new(tr!("phone.attention.copy_output"))
				.lead(Icon::Copy)
				.on_click(move |doc| {
					let output = output.clone();
					crate::view::defer(doc, move |app| copy(app, output));
				}),
		);
	}
	items.push(
		MenuItem::new(tr!("phone.attention.mute_alerts", tab = &tab))
			.lead(Icon::Bell)
			.on_click(move |doc| {
				crate::view::defer(doc, move |app| {
					phone_sheet::pop(app);
					mute(app, pane);
				});
			}),
	);
	items.push(
		MenuItem::new(tr!("phone.attention.dismiss"))
			.lead(Icon::X)
			.on_click(move |doc| {
				crate::view::defer(doc, move |app| {
					phone_sheet::pop(app);
					dismiss(app, seq);
				});
			}),
	);
	let r = app.ui.rect(more).raw();
	menus::open_at(app, r.right(), r.bottom() + 4.0, items);
}

/// Pushes Carly's page: her answer in the sheet, her pill under it.
fn push_carly(app: &mut Tern) {
	if let Some(sheet) = app.phone_ui.attention.sheet.as_mut() {
		sheet.carly = true;
	}
	phone_sheet::push(app, tr!("phone.attention.carly"), |_, _| {});
	phone_sheet::on_leave(app, |app| {
		if let Some(sheet) = app.phone_ui.attention.sheet.as_mut() {
			sheet.carly = false;
		}
		mark_page(app);
	});
	mark_page(app);
	touch::haptic(app, Haptic::Light);
}

/// Chat: Carly's whole conversation, as a tab.
fn chat(app: &mut Tern) {
	phone_sheet::close(app);
	carly::block::open(app);
}

// ------------------------------------------------------------------ in sight

/// Notices an agent finishing its turn in the pane in sight.
fn sync_sight(app: &mut Tern) {
	if !phone::on(app) {
		app.phone_ui.attention.sight = None;
		return;
	}
	let s = &app.session;
	let now = s.focused().map(|p| (p.id, p.signals.turns));
	let was = std::mem::replace(&mut app.phone_ui.attention.sight, now);
	if let (Some((pane, turns)), Some((before, then))) = (now, was)
		&& pane == before
		&& turns > then
		&& s.window_focused
	{
		finish_in_sight(app);
	}
}

/// The pane in sight finished a turn: the tab icon draws its check, the
/// bar glints once, a success haptic plays.
fn finish_in_sight(app: &mut Tern) {
	let Some((check, glint)) = check_parts(app) else {
		return;
	};
	let ui = &mut app.ui;
	ui.remove_class(check, "on");
	ui.remove_class(glint, "on");
	// The classes come back after layout on a fresh style, so their runs
	// restart.
	ui.after_layout(check, move |doc| {
		doc.add_class(check, "on");
		doc.add_class(glint, "on");
	});
	ui.debounce(check, CHECK_MS, move |doc| {
		doc.remove_class(check, "on");
		doc.remove_class(glint, "on");
	});
	touch::haptic(app, Haptic::Success);
}

/// The check and the glint, mounted into the top bar on first use.
fn check_parts(app: &mut Tern) -> Option<(NodeId, NodeId)> {
	let top = phone::top_bar(app);
	let menu = app.ui.parent(phone::deck_icon(app))?;
	let ui = &mut app.ui;
	let check = ui!(retain ui, menu =>
		<span class="at-check" aria-hidden="true"><span class="at-ring"/><span class="at-tick"><i:check/></span></span>
	);
	let glint = ui!(retain ui, top => <span class="at-glint" aria-hidden="true"/>);
	Some((check, glint))
}

/// The Attention sheet for `state`: open, the page, what's listed.
pub fn state(app: &Tern) -> serde_json::Value {
	app.phone_ui
		.attention
		.sheet
		.as_ref()
		.map_or(serde_json::Value::Null, |s| {
			serde_json::json!({
				"page": if s.carly { "carly" } else if s.entry.is_some() { "entry" } else { "list" },
				"entry": s.entry.as_ref().map(|r| r.seq),
				"rows": list(app).groups.into_iter().flat_map(|(_, rows)| rows.into_iter().map(|item| item.row.seq)).collect::<Vec<_>>(),
				"opened": s.opened.map(|(seq, _)| seq),
			})
		})
}
