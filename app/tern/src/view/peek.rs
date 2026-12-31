//! Tab peek and Mission Control: retained thumbnails of the tabs and their
//! blocks.
//!
//! Three levels ([`Level`]) on one continuous position: closed (0), peek
//! (1: a strip of the current session's tabs across the top of the panel,
//! the terminal pushed down by the strip's height) and Mission Control (2:
//! every block of every tab of every session, grouped by session, the
//! current one first, the terminal pushed out of the panel). Each tab shows
//! as its split layout pulled apart ([`explode`]): every block its own card
//! with a title row, the tab's title and color under them. The terminal surface
//! (`.tn-stage`) only ever moves by `transform`, and grids fit their
//! pre-transform layout box, so nothing reflows while it is away.
//!
//! Getting there: three fingers moving down anywhere over the window
//! (`EventKind::Swipe` from `InputEvent::FingerSwipe`; the tab bar is where
//! people start it) follow the fingers through the levels ([`position`]:
//! one level per [`LEVEL_PROGRESS`] of swipe progress) and settle on
//! release ([`settle`]); moving up goes back. ⌃⌥↓ toggles the peek, ⌃⌥↑
//! Mission Control (palette: “Peek at tabs”, “Mission Control”). Released
//! gestures settle on a spring from the fingers' speed; keyboard arrivals
//! ride a smooth one ([`ARRIVE`], going back on the quicker [`LEAVE`]),
//! retargeted from where the view stands and how fast it moves, so a key
//! pressed mid-way turns it around without a jump; every motion runs on
//! the document clock and stops ticking once it rests. Arrows move the
//! selection to the nearest card that way ([`nearest`]). ⏎ or a click
//! opens it: a strip card its tab, a
//! Mission Control block its session and tab with that block focused. The stage
//! zooms from the card into place (FLIP: it starts with the card's tab or
//! block on the card's rect and eases to its own). Esc closes. With
//! [`crate::settings::CrossSessionClick::Stay`] a click on another
//! session's card only selects it: ⏎ or a double click opens it.
//! Right-click or ⇧F10 opens the rename, move-to-session and guarded close
//! actions of the selected card's tab without activating it. Color labels
//! match the tab list, with a dot and a tinted thumbnail rim.
//!
//! Cards draw one retained frame per tab (recorded fragments the renderer
//! rasterizes at the card's scale), shared by the strip and Mission
//! Control, whose blocks each draw their own place in it.
//! [`super::thumbs`] owns the bounded cache: a tab's frame is the stage's
//! still of it as it last showed (taken as it left the stage, or as the
//! overlay opened over it), else one darkroom refresh job draws it: dirty
//! tabs rotate at 100 ms intervals while the overlay is still. Copies
//! and mirrors exist only while that tab settles and records; warm reopen
//! shows the previous frames immediately. Native bodies and frozen browser
//! pages use the same recording path. Closing drops the work scene and thaws
//! pages, but keeps the last successful images until replacement or eviction.
//! Strip cards draw splits as the tab lays them out, with the tab's Deck
//! icon, title and alert or busy state under each thumbnail; Mission
//! Control blocks carry their own tile, title and state. A zoomed tab shows
//! all its blocks; those its image lacks show their tile until drawn.

use stencil_i18n::tr;
use stencil_kit::{
	ListboxQuery, Selection, list_jump,
	motion::{Spring, fling::SpringParams},
};
use stencil_ui::{
	Document, Event, EventKind, Key, NodeId, PointerButton, ScrollPhase, SwipeDirection,
	css::{Length, Position, Property as P, TimingFunction, Transform, Value},
	ui,
};
use stencil_window::grammar::Grammar;

use super::{
	Tern, deck, menus,
	reactive::{self, Change, Phase, Reaction},
	stage, thumbs,
};
use crate::{
	layout::Rect,
	session::{Session, Tab, hosts::host_of},
};

const PEEK: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/peek.css");

/// Swipe progress that moves one level.
pub const LEVEL_PROGRESS: f32 = 0.5;
/// Fraction of a level a released gesture must have traveled to commit
/// it.
pub const COMMIT_LEVEL: f32 = 0.35;
/// Spring stiffness of a released gesture settling.
const STIFFNESS: f64 = 320.0;
/// Spring damping (a hair under critical: a whisper of overshoot).
const DAMPING: f64 = 33.0;
/// The zoom into a card (ms), on `--out`.
const ARRIVE_MS: f64 = 420.0;
/// Keyboard arrivals (deeper): a heavy surface's smooth spring, response
/// .4 s, no bounce.
const ARRIVE: (f64, f64) = (0.4, 0.0);
/// Going back toward the terminal: about half the arrival.
const LEAVE: (f64, f64) = (0.24, 0.0);
/// `--out`.
const OUT: TimingFunction = TimingFunction::CubicBezier(0.16, 1.0, 0.3, 1.0);
/// Inset of the strip and the grid from the panel's edges (px).
const PAD: f32 = 16.0;
/// Gap between cards (px).
const GAP: f32 = 12.0;
/// Label row under a thumbnail (px at the default font size: the row
/// follows the font size, `peek.css`).
const LABEL: f32 = 30.0;
/// Narrowest and widest strip thumbnails (px).
const STRIP_W: (f32, f32) = (150.0, 232.0);
/// Mission Control tabs: the narrowest a column gets and the widest a tab
/// grows (px). The grid has as many columns as fit at the narrowest, capped
/// at the busiest session's tab count.
const GRID_W: (f32, f32) = (230.0, 340.0);
/// Gap between a Mission Control tab's blocks (px).
const BLOCK_GAP: f32 = 6.0;
/// A Mission Control block's title row (px at the default font size: the
/// row follows the font size, `peek.css`).
const BLOCK_HEAD: f32 = 22.0;

/// How deep the view is (`peek close|strip|mission`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Grammar)]
pub enum Level {
	/// The terminal as usual.
	#[default]
	#[op("close")]
	Closed,
	/// The strip of the current session's tabs.
	#[op("strip")]
	Peek,
	/// Every tab of every session.
	#[op("mission")]
	Mission,
}

impl Level {
	/// The level's position on the gesture's axis.
	pub const fn at(self) -> f32 {
		match self {
			Self::Closed => 0.0,
			Self::Peek => 1.0,
			Self::Mission => 2.0,
		}
	}

	/// The level `n` steps deeper (negative: back), clamped.
	const fn stepped(self, n: i32) -> Self {
		let at = match self {
			Self::Closed => 0,
			Self::Peek => 1,
			Self::Mission => 2,
		};
		match at + n {
			i32::MIN..=0 => Self::Closed,
			1 => Self::Peek,
			_ => Self::Mission,
		}
	}

	/// Its name in `state`.
	const fn name(self) -> &'static str {
		match self {
			Self::Closed => "closed",
			Self::Peek => "peek",
			Self::Mission => "mission",
		}
	}
}

/// Which way a gesture moves through the levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
	/// Fingers down: towards Mission Control.
	Deeper,
	/// Fingers up: back to the terminal.
	Back,
}

impl Way {
	/// The way fingers moving `direction` go, if vertical.
	const fn of(direction: SwipeDirection) -> Option<Self> {
		match direction {
			SwipeDirection::Down => Some(Self::Deeper),
			SwipeDirection::Up => Some(Self::Back),
			SwipeDirection::Left | SwipeDirection::Right => None,
		}
	}

	/// `+1` deeper, `-1` back.
	const fn sign(self) -> i32 {
		match self {
			Self::Deeper => 1,
			Self::Back => -1,
		}
	}
}

/// Where a gesture from `from` going `way` is at `progress`: the level
/// position (0 closed … 2 Mission Control), one level per
/// [`LEVEL_PROGRESS`].
pub fn position(from: Level, way: Way, progress: f32) -> f32 {
	#[expect(clippy::cast_precision_loss, reason = "±1")]
	let sign = way.sign() as f32;
	(from.at() + sign * progress / LEVEL_PROGRESS).clamp(0.0, 2.0)
}

/// Where a gesture from `from` going `way` settles when the fingers lift at
/// `progress`: every level it traveled at least [`COMMIT_LEVEL`] of is taken.
///
/// `committed` is the engine's verdict (past `commit`, the document's
/// [`SwipeTuning::commit`](stencil_ui::SwipeTuning::commit), or flicked on): a
/// commit takes at least one level; a gesture it canceled past `commit` was
/// flicked back and returns to `from`.
pub fn settle(from: Level, way: Way, progress: f32, committed: bool, commit: f32) -> Level {
	if !committed && progress >= commit {
		return from;
	}
	let levels = progress / LEVEL_PROGRESS;
	#[expect(clippy::cast_possible_truncation, reason = "0..=3 levels")]
	let mut steps = (levels + (1.0 - COMMIT_LEVEL)).floor() as i32;
	if committed {
		steps = steps.max(1);
	}
	from.stepped(way.sign() * steps)
}

/// An arrow key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrow {
	/// ←.
	Left,
	/// →.
	Right,
	/// ↑.
	Up,
	/// ↓.
	Down,
}

/// The card an arrow selects from card `at` among cards laid out at
/// `rects` (x, y, w, h).
///
/// The nearest card wholly that way wins, then the one least off `at`'s
/// line: for ← → among the cards level with it, for ↑ ↓ with the distance
/// across counting double. With none, ← → step to the previous or next
/// card in order (a row continues into the next) and ↑ ↓ stay put.
pub fn nearest(rects: &[Rect], at: usize, arrow: Arrow) -> usize {
	let Some(&Rect { x, y, w, h }) = rects.get(at) else {
		return at.min(rects.len().saturating_sub(1));
	};
	// How far apart spans `a0..a1` and `b0..b1` are (0: they overlap).
	let apart = |a0: f32, a1: f32, b0: f32, b1: f32| (b0 - a1).max(a0 - b1).max(0.0);
	let best = rects
		.iter()
		.enumerate()
		.filter(|&(i, _)| i != at)
		.filter_map(|(i, &Rect { x: cx, y: cy, w: cw, h: ch })| {
			let across_x = apart(x, x + w, cx, cx + cw);
			let across_y = apart(y, y + h, cy, cy + ch);
			let off_x = (cx + cw / 2.0 - x - w / 2.0).abs();
			let off_y = (cy + ch / 2.0 - y - h / 2.0).abs();
			let (along, across, off) = match arrow {
				Arrow::Right if across_y <= 0.0 => (cx - x - w, 0.0, off_y),
				Arrow::Left if across_y <= 0.0 => (x - cx - cw, 0.0, off_y),
				Arrow::Down => (cy - y - h, across_x, off_x),
				Arrow::Up => (y - cy - ch, across_x, off_x),
				Arrow::Left | Arrow::Right => return None,
			};
			// The slack lets touching cards count.
			(along >= -1.0).then_some((i, along.max(0.0) + 2.0 * across, off))
		})
		.min_by(|a, b| a.1.total_cmp(&b.1).then(a.2.total_cmp(&b.2)))
		.map(|(i, ..)| i);
	match (best, arrow) {
		(Some(i), _) => i,
		(None, Arrow::Left) => at.saturating_sub(1),
		(None, Arrow::Right) => (at + 1).min(rects.len() - 1),
		(None, Arrow::Up | Arrow::Down) => at,
	}
}

/// Where a tab's blocks sit in its Mission Control card, `width` px wide:
/// its split layout pulled apart, `gap` px between blocks and a `head` px
/// title row over each.
///
/// `tiles` are the split tree's panes as fractions of a stage `aspect`
/// times as high as wide; `pips` are pictures in picture (pane, owner,
/// place) over them. Tiles keep one scale: the rows of titles and gaps
/// push the tiles under them down and the gaps push the tiles beside them
/// over, so a tab grows taller instead of squeezing a block; a tile
/// spanning several rows keeps the extra height under its content. A
/// picture in picture keeps its place over its owner's content. Returns
/// the card's height and each block's box (x, y, w, h px): tiles, then
/// pictures in picture.
pub fn explode(
	tiles: &[(u64, Rect)],
	pips: &[(u64, u64, Rect)],
	width: f32,
	aspect: f32,
	head: f32,
	gap: f32,
) -> (f32, Vec<(u64, Rect)>) {
	const EPS: f32 = 1e-4;
	let edges = |of: fn(&Rect) -> f32| {
		let mut v: Vec<f32> = tiles.iter().map(|(_, r)| of(r)).collect();
		v.sort_by(f32::total_cmp);
		v.dedup_by(|a, b| (*a - *b).abs() < EPS);
		v
	};
	let (xs, ys) = (edges(|r| r.x), edges(|r| r.y));
	// Tiles' leading edges before fraction `f`: the gaps (and title rows)
	// ahead of it.
	#[expect(clippy::cast_precision_loss, reason = "a handful of edges")]
	let ahead = |v: &[f32], f: f32| v.iter().filter(|&&e| e < f - EPS).count() as f32;
	#[expect(clippy::cast_precision_loss, reason = "a handful of edges")]
	let sw = (width - gap * xs.len().saturating_sub(1) as f32).max(0.0);
	let sh = sw * aspect;
	let x = |f: f32| f * sw + ahead(&xs, f) * gap;
	let y = |f: f32| f * sh + ahead(&ys, f) * (head + gap);
	let mut out: Vec<(u64, Rect)> = tiles
		.iter()
		.map(|&(id, r)| {
			let (x0, y0) = (x(r.x), y(r.y));
			(id, Rect { x: x0, y: y0, w: x(r.x + r.w) - gap - x0, h: y(r.y + r.h) - gap - y0 })
		})
		.collect();
	for &(id, owner, r) in pips {
		let Some(o) = tiles.iter().find(|t| t.0 == owner).map(|t| t.1) else {
			continue;
		};
		let (ox, oy) = (x(o.x), y(o.y) + head);
		out.push((id, Rect {
			x: ox + (r.x - o.x) * sw,
			y: oy + (r.y - o.y) * sh,
			w: r.w * sw,
			h: r.h * sh,
		}));
	}
	((y(1.0) - gap).max(0.0), out)
}

/// How the position moves.
#[derive(Clone, Copy, Debug, Default)]
enum Motion {
	/// At rest on [`Peek::level`].
	#[default]
	Still,
	/// Following the fingers.
	Held,
	/// Springing to the level's position: a released gesture's spring, or
	/// a key's ([`ARRIVE`], [`LEAVE`]).
	Spring {
		/// Position and velocity.
		spring: Spring,
		/// Document time of the last step (ms).
		last:   f64,
		/// Its stiffness and damping.
		params: SpringParams,
	},
	/// The stage zooming from a card's rect (relative to the panel: x, y,
	/// w, h) to its own, the overlay fading.
	Zoom {
		/// The card's thumbnail.
		from:  Rect,
		/// Document time it started (ms).
		start: f64,
	},
}

/// The destination of a retained option: a tab, or one block of it.
/// The document's keyed order is also the keyboard and accessibility order.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
	tab:  u64,
	pane: Option<u64>,
}

#[derive(Clone, Copy)]
struct Space(u64);

#[derive(Clone, Copy)]
enum Action {
	Prepare,
	Close,
	Menu(Target, f32, f32),
	Open(Target, u32),
}

/// Geometry of the open levels, from the panel's size.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Geometry {
	/// The stage's size (px).
	stage: stencil_math::Size,
	/// Strip thumbnail width (px).
	strip: f32,
	/// Strip height: how far the peek pushes the terminal (px).
	push:  f32,
	/// Mission Control columns.
	cols:  usize,
	/// Mission Control tab width (px).
	grid:  f32,
	/// Mission Control block title row (px).
	head:  f32,
}

/// The mounted views and their state.
#[derive(Default)]
pub struct Peek {
	/// `.tp`, over the stage in the panel.
	root:     NodeId,
	/// The level shown or settling on.
	level:    Level,
	/// The position shown (0 closed … 2 Mission Control).
	pos:      f32,
	/// How the position moves.
	motion:   Motion,
	/// The held gesture: where it started and which way it goes.
	gesture:  Option<(Level, Way)>,
	/// The selected card (index into the strip's cards or Mission
	/// Control's blocks).
	selected: Selection<usize>,
	/// The geometry last applied.
	geometry: Geometry,
}

impl Peek {
	/// `.tp`, which wears the grid face (`--tv-font`) for its thumbnails.
	pub const fn root(&self) -> NodeId {
		self.root
	}

	fn strip(&self, doc: &Document) -> NodeId {
		slot(doc, self.root, "tp-strip")
	}

	fn grid(&self, doc: &Document) -> NodeId {
		slot(doc, self.root, "tp-mc")
	}

	fn options<'a>(&self, doc: &'a Document) -> impl Iterator<Item = NodeId> + 'a {
		let mission = self.level == Level::Mission;
		let strip = (!mission).then(|| self.strip(doc));
		let grid = mission.then(|| self.grid(doc));
		strip
			.into_iter()
			.flat_map(move |strip| doc.children(strip).iter().copied())
			.chain(grid.into_iter().flat_map(move |grid| blocks(doc, grid)))
	}

	/// The selected index, defaulting to the first card.
	fn selected(&self) -> usize {
		self.selected.cursor().copied().unwrap_or(0)
	}

	/// Selects one card by its position in the current level.
	fn select(&mut self, at: usize) {
		self.selected.select_only(at);
	}

	fn selection(&self, doc: &Document) -> Option<(NodeId, Target)> {
		let node = self.options(doc).nth(self.selected())?;
		Some((node, *doc.state::<Target>(node)?))
	}
}

/// Resolve a template's direct child, never a descendant in a nested deck.
fn slot(doc: &Document, root: NodeId, class: &str) -> NodeId {
	doc.children(root)
		.iter()
		.copied()
		.find(|&node| doc.has_class(node, class))
		.expect("mounted overview slot")
}

fn clusters(doc: &Document, grid: NodeId) -> impl Iterator<Item = NodeId> + '_ {
	doc.children(grid)
		.iter()
		.flat_map(move |&group| doc.children(slot(doc, group, "tp-tabs")).iter().copied())
}

fn blocks(doc: &Document, grid: NodeId) -> impl Iterator<Item = NodeId> + '_ {
	clusters(doc, grid)
		.flat_map(move |cluster| doc.children(slot(doc, cluster, "tp-tv")).iter().copied())
}

impl Reaction for Peek {
	type Props = ();

	const PHASE: Phase = Phase::Overlays;
	const SCREENS: bool = true;
	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> = Some(("tn-peek", &PEEK));
	const SKINS: &'static [stencil_ui::Sheet] =
		&[super::tabbar::TABS, super::hosts::HOSTS, super::pip::PIP];

	fn react(app: &mut Tern, _: NodeId, (): &(), change: Change) {
		match change {
			Change::Screens => thumbs::schedule(app),
			Change::Full => {
				// Prune the bounded frame cache even with the overview closed.
				thumbs::sync(app);
				if is_open(app) && !zooming(app) {
					sync_geometry(app);
					sync_views(app);
				}
			},
		}
	}
}

pub(in crate::view) fn install(app: &mut Tern) {
	reactive::install::<Peek>(&mut app.ui, app.peek.root, ());
}

/// Whether the peek or Mission Control is open (or closing).
pub fn is_open(app: &Tern) -> bool {
	app.peek.level != Level::Closed || app.peek.pos > 0.0
}

/// Whether a card zooms into the stage now.
pub const fn zooming(app: &Tern) -> bool {
	matches!(app.peek.motion, Motion::Zoom { .. })
}

/// Mounts the overlay into the panel (after the stage) and the gesture
/// listener.
pub fn mount(app: &mut Tern) {
	let panel = app.regions.panel;
	let ui = &mut app.ui;
	let mut room = NodeId::default();
	let root = ui!(retain ui, panel =>
		<div class="tp" tabindex="-1" aria-label={tr!("stage.peek.tab_overview")}
			on:keydown={|doc, ev| keydown(doc, ev)}>
			<div class="tp-strip" role="listbox" aria-label={tr!("stage.peek.tabs_in_this_session")}/>
			<div class="tp-back" title={tr!("stage.peek.back_to_the_terminal_esc")} on:click={Action::Close}/>
			<div class="tp-mc" role="listbox" aria-label={tr!("stage.peek.every_block_by_session_and_tab")}/>
			<div ref={&mut room} class="tp-room" aria-hidden="true"/>
		</div>
	);
	ui.set_focus_boundary(root, true);
	ui.on_action(root, |doc, &action: &Action| {
		super::defer(doc, move |app| match action {
			Action::Prepare => {
				if is_open(app) || app.peek.gesture.is_some() {
					sync_geometry(app);
					thumbs::sync(app);
					thumbs::open(app);
					sync_views(app);
				}
			},
			Action::Close => go(app, Level::Closed, false),
			Action::Menu(target, x, y) => choose(app, target, Some((x, y)), 0),
			Action::Open(target, clicks) => choose(app, target, None, clicks),
		});
		true
	});
	ui.on_event(ui.body(), EventKind::Swipe, move |doc, ev| swipe(doc, root, ev));
	app.peek.root = root;
	thumbs::mount(app, room);
}

// ---------------------------------------------------------------- gesture

/// Three fingers moving up or down: claims the gesture when it has
/// somewhere to go, follows it and settles it.
fn swipe(doc: &mut Document, root: NodeId, ev: &mut Event) {
	let Some(way) = ev.swipe.and_then(Way::of) else {
		return;
	};
	if ev.phase == ScrollPhase::Began {
		// The claim is synchronous: use the presented level and the stage's
		// active tab context, without mirroring the session onto a listener.
		let mission = doc.has_class(root, "at-mission");
		let strip = doc.has_class(root, "at-peek");
		let room = match way {
			Way::Deeper => {
				!mission
					&& (strip
						|| doc
							.context::<super::ActivePane>(root)
							.is_some_and(|p| p.tab.is_some()))
			},
			Way::Back => mission || strip,
		};
		if !room {
			return;
		}
		ev.prevent();
	}
	let phase = ev.phase;
	let progress = ev.progress;
	crate::view::defer(doc, move |app| swipe_deferred(app, way, phase, progress));
}

fn swipe_deferred(app: &mut Tern, way: Way, phase: ScrollPhase, progress: f32) {
	let level = app.peek.level;
	match phase {
		ScrollPhase::Began => {
			let room = match way {
				Way::Deeper => level != Level::Mission,
				Way::Back => level != Level::Closed,
			};
			if !room || (app.session.tab().is_none() && level == Level::Closed) {
				return;
			}
			app.peek.gesture = Some((level, way));
			if level == Level::Closed {
				open_views(app);
			}
			app.peek.motion = Motion::Held;
		},
		ScrollPhase::Changed => {
			let Some((from, way)) = app.peek.gesture else {
				return;
			};
			let pos = position(from, way, progress);
			app.peek.pos = pos;
			app.peek.motion = Motion::Held;
			if pos > 1.0 && app.ui.children(app.peek.grid(&app.ui)).is_empty() {
				sync_views(app);
			} else {
				apply(app);
			}
		},
		ScrollPhase::Ended | ScrollPhase::Canceled => {
			let committed = phase == ScrollPhase::Ended;
			let (from, to) = match app.peek.gesture.take() {
				Some((from, way)) => {
					let commit = app.ui.host_config().tuning.swipe.commit;
					(from, settle(from, way, progress, committed, commit))
				},
				// A discrete three-finger swipe: one level, if there is one.
				None if committed => {
					let to = level.stepped(way.sign());
					if to == level || (app.session.tab().is_none() && level == Level::Closed) {
						return;
					}
					if level == Level::Closed {
						open_views(app);
					}
					(level, to)
				},
				None => return,
			};
			// Also short of the engine's commit, where the swipe is `Canceled`.
			if to != from {
				super::termlinks::interrupt(app);
			}
			go(app, to, true);
		},
		_ => {},
	}
}

// ------------------------------------------------------------ transitions

/// Opens `to` (or back to it) from wherever the view is; `spring`: settle
/// on the released gesture's spring instead of a key's ([`ARRIVE`],
/// [`LEAVE`]).
pub fn go(app: &mut Tern, to: Level, spring: bool) {
	let from = app.peek.level;
	if from == Level::Closed && to != Level::Closed {
		open_views(app);
		let root = app.peek.root;
		app.ui.show_top_layer(
			root,
			stencil_ui::top_layer::LayerTier::StageOverlay,
			stencil_ui::top_layer::InputTrap::None,
		);
		app.ui
			.set_layer_key_scope(root, stencil_ui::top_layer::KeyScope::Back);
		app.ui.on_layer_dismiss(root, |doc| {
			crate::view::defer(doc, |app| go(app, Level::Closed, false))
		});
	}
	app.peek.level = to;
	if to != Level::Closed {
		sync_views(app);
		// The selection starts on the active tab (its focused block).
		if from != to || app.peek.pos == 0.0 {
			select_active(app);
		}
		app.ui.focus(app.peek.root);
	}
	let now = app.ui.now;
	// From where the view stands, at the speed it moves: a key pressed
	// during a motion turns it around without a jump.
	let v = match app.peek.motion {
		Motion::Spring { spring, .. } => spring.v,
		_ => 0.0,
	};
	let params = if spring {
		SpringParams { k: STIFFNESS, c: DAMPING }
	} else {
		let (d, bounce) = if to.at() < app.peek.pos {
			LEAVE
		} else {
			ARRIVE
		};
		SpringParams::from_duration(d, bounce)
	};
	app.peek.motion =
		Motion::Spring { spring: Spring { x: f64::from(app.peek.pos), v }, last: now, params };
	apply(app);
	if to == Level::Closed && app.peek.pos == 0.0 {
		closed(app);
	}
}

/// ⌃⌥↓: the peek, or back to the terminal from it; from Mission Control,
/// back to the peek.
pub fn toggle_peek(app: &mut Tern) {
	let to = if app.peek.level == Level::Peek {
		Level::Closed
	} else {
		Level::Peek
	};
	if to == Level::Peek && app.session.tab().is_none() {
		return;
	}
	go(app, to, false);
}

/// ⌃⌥↑: Mission Control, or back to the terminal from it.
pub fn toggle_mission(app: &mut Tern) {
	let to = if app.peek.level == Level::Mission {
		Level::Closed
	} else {
		Level::Mission
	};
	go(app, to, false);
}

/// Opens `level` at rest, without motion (scenarios).
pub fn show(app: &mut Tern, level: Level) {
	go(app, level, false);
	app.peek.pos = level.at();
	app.peek.motion = Motion::Still;
	apply(app);
	if level == Level::Closed {
		closed(app);
	}
}

/// Activates tab `index` from its strip card's `thumb`: the stage zooms
/// from the thumbnail into its own rect while the overlay fades.
fn activate(app: &mut Tern, index: usize, thumb: NodeId) {
	let card = app.ui.rect(thumb).raw();
	app.session.select_tab(index);
	zoom_in(app, card, crate::layout::FULL);
}

/// Opens Mission Control's block `pane`: its session and tab, with it
/// focused. The stage zooms from the block's image into place while the
/// overlay fades.
fn open_block(app: &mut Tern, pane: u64, thumb: NodeId) {
	let card = app.ui.rect(thumb).raw();
	app.session.focus(pane);
	let stage = app.peek.geometry.stage;
	let place = app
		.session
		.tab()
		.and_then(|tab| place_of(tab, pane, stage))
		.unwrap_or(crate::layout::FULL);
	zoom_in(app, card, place);
}

/// Where pane `pane` shows on a `stage` px stage while tab `tab` is shown
/// (fractions).
fn place_of(tab: &Tab, pane: u64, stage: stencil_math::Size) -> Option<Rect> {
	if tab.zoomed && tab.focused_leaf() == pane {
		return Some(crate::layout::FULL);
	}
	let mut panes = tab.root.layout(crate::layout::FULL).0;
	panes.extend(super::pip::thumbs(tab, stage));
	panes.into_iter().find(|p| p.0 == pane).map(|p| p.1)
}

/// Closes onto the stage as it zooms in from an image at `card` (x, y,
/// width in window px) that shows the stage's `place` (fractions) at
/// its width; the overlay fades.
fn zoom_in(app: &mut Tern, card: Rect, place: Rect) {
	let panel = app.ui.rect(app.regions.panel).raw();
	app.peek.level = Level::Closed;
	app.render();
	if panel.w <= 0.0 || place.w <= 0.0 {
		app.peek.pos = 0.0;
		app.peek.motion = Motion::Still;
		apply(app);
		closed(app);
		return;
	}
	let k = card.w / (place.w * panel.w);
	let from = Rect {
		x: card.x - panel.x - place.x * panel.w * k,
		y: card.y - panel.y - place.y * panel.h * k,
		w: k,
		h: k,
	};
	app.peek.motion = Motion::Zoom { from, start: app.ui.now };
	apply(app);
}

/// Makes the overlay's views current before it shows; a tab swipe under
/// way or the parked panes' hand gives the stage up first.
fn open_views(app: &mut Tern) {
	super::tabswipe::settle(app);
	super::park::close_now(app);
	let root = app.peek.root;
	app.ui.after_layout(root, move |doc| {
		doc.emit(root, Action::Prepare);
	});
}

/// Back at the terminal: drops the thumbnails and gives the grid focus.
fn closed(app: &mut Tern) {
	app.ui.hide_top_layer(app.peek.root);
	app.peek.motion = Motion::Still;
	app.peek.pos = 0.0;
	clear_cards(app);
	apply(app);
	stage::focus_grid(app);
}

/// Selects the active tab's card, or in Mission Control its focused block.
fn select_active(app: &mut Tern) {
	let mut first = None;
	let mut focus = None;
	if let Some(tab) = app.session.tab() {
		for (at, node) in app.peek.options(&app.ui).enumerate() {
			if let Some(target) = app.ui.state::<Target>(node)
				&& target.tab == tab.id
			{
				first.get_or_insert(at);
				if target.pane.is_none_or(|id| id == tab.focus) {
					focus = Some(at);
					break;
				}
			}
		}
	}
	app.peek.select(focus.or(first).unwrap_or(0));
	mark_selected(app);
}

// ------------------------------------------------------------------ keys

/// Keys while the overlay has focus: arrows (or h/j/k/l) select, Home/End the
/// first or last card, ⏎ (Space) opens, Esc closes; Tab stays in the overlay;
/// ⌃⌥ chords and ⌘ chords go on to the app's shortcuts.
fn keydown(doc: &mut Document, ev: &mut Event) {
	let Some(key) = ev.key else {
		return;
	};
	if ev.mods.primary || ev.mods.secondary {
		return;
	}
	let handled = arrow_of(key, ev.mods).is_some()
		|| matches!(key, Key::Enter | Key::Space | Key::Home | Key::End | Key::Escape)
		|| matches!(key, Key::F(10) if ev.mods.shift);
	if handled {
		ev.prevent();
		ev.stop();
		let nav = ev.clone();
		crate::view::defer(doc, move |app| keydown_deferred(app, &nav));
	}
}

fn keydown_deferred(app: &mut Tern, ev: &Event) {
	let Some(key) = ev.key else {
		return;
	};
	if let Some(arrow) = arrow_of(key, ev.mods) {
		move_selection(app, arrow);
		return;
	}
	match key {
		Key::F(10) if ev.mods.shift => {
			if let Some((node, _)) = app.peek.selection(&app.ui) {
				let r = app.ui.rect(node).raw();
				card_menu(app, r.x, r.y + r.h);
			}
		},
		Key::Enter | Key::Space => open_selected(app),
		Key::Home | Key::End => {
			// Home and End have always worked with Shift or Option here.
			let mut nav = ev.clone();
			nav.mods.shift = false;
			nav.mods.alt = false;
			let count = app.peek.options(&app.ui).count();
			let at = list_jump(&nav, app.peek.selected(), count, ListboxQuery::Empty).unwrap_or(0);
			app.peek.select(at);
			mark_selected(app);
			reveal_selected(app);
		},
		Key::Escape => go(app, Level::Closed, false),
		_ => {},
	}
}

/// The direction `key` moves the selection: the arrows, or vi's h/j/k/l
/// without ⌥ or ⇧ (the overlay has no text field for letters to type into).
const fn arrow_of(key: Key, mods: stencil_ui::Modifiers) -> Option<Arrow> {
	let letter = !mods.alt && !mods.shift;
	match key {
		Key::Left => Some(Arrow::Left),
		Key::Right => Some(Arrow::Right),
		Key::Up => Some(Arrow::Up),
		Key::Down => Some(Arrow::Down),
		Key::Char('h') if letter => Some(Arrow::Left),
		Key::Char('j') if letter => Some(Arrow::Down),
		Key::Char('k') if letter => Some(Arrow::Up),
		Key::Char('l') if letter => Some(Arrow::Right),
		_ => None,
	}
}

/// Moves the selection to the card (or block) `arrow` points at
/// ([`nearest`]).
pub fn move_selection(app: &mut Tern, arrow: Arrow) {
	let Tern { ui, peek, .. } = app;
	// Resolve pending layout once, then walk the retained options in display
	// order.
	let _ = ui.rect(peek.root);
	let rects: Vec<Rect> = peek
		.options(ui)
		.map(|node| ui.rect_now(node).raw())
		.collect();
	peek.select(nearest(&rects, peek.selected(), arrow));
	mark_selected(app);
	reveal_selected(app);
}

/// Scrolls the selected card of the open level into view.
fn reveal_selected(app: &mut Tern) {
	if let Some((node, _)) = app.peek.selection(&app.ui) {
		stencil_kit::focus::reveal(&mut app.ui, node);
	}
}

/// Opens the selected card's tab, or the selected block.
pub fn open_selected(app: &mut Tern) {
	if let Some((node, target)) = app.peek.selection(&app.ui) {
		open(app, node, target);
	}
}

fn open(app: &mut Tern, node: NodeId, target: Target) {
	if let Some(pane) = target.pane {
		open_block(app, pane, slot(&app.ui, node, "tp-bt"));
	} else if let Some(index) = app.session.tab_index(target.tab) {
		activate(app, index, slot(&app.ui, node, "tp-thumb"));
	}
}

// ------------------------------------------------------------------ sync

/// Space ids in Mission Control order: the current one, then the others
/// as the switcher lists them.
fn spaces(s: &Session) -> impl Iterator<Item = u64> + '_ {
	std::iter::once(s.space).chain(s.spaces.iter().map(|sp| sp.id).filter(|&id| id != s.space))
}

/// Whether a refresh can run: gestures and every arrival/zoom freeze work.
pub fn resting(app: &Tern) -> bool {
	app.peek.level != Level::Closed && matches!(app.peek.motion, Motion::Still)
}

/// The stage resized ([`super::stage`]'s size observer): an open overview
/// lays its strip and grid out again for the new size.
pub fn stage_resized(app: &mut Tern, stage: stencil_ui::gfx::Size) {
	if is_open(app) && stage != app.peek.geometry.stage {
		sync_geometry(app);
		sync_views(app);
	}
}

/// Paid post-layout pass while the overview is open, every frame: advances
/// only the current darkroom job ([`thumbs::fit`], which needs the frame's
/// layout). A clean overlay schedules no periodic wake.
pub fn fit(app: &mut Tern) {
	if is_open(app) {
		thumbs::fit(app);
	}
}

/// The open level's tabs and the nodes holding their images: strip
/// cards' thumbnails, or Mission Control tabs' blocks.
fn images(app: &Tern) -> (NodeId, impl Iterator<Item = (u64, NodeId)> + '_) {
	let doc = &app.ui;
	let mission = app.peek.level == Level::Mission;
	let host = if mission {
		app.peek.grid(doc)
	} else {
		app.peek.strip(doc)
	};
	let tabs = mission
		.then_some(host)
		.into_iter()
		.flat_map(move |grid| clusters(doc, grid));
	let cards = (!mission)
		.then_some(host)
		.into_iter()
		.flat_map(move |strip| doc.children(strip).iter().copied());
	let part = if mission { "tp-tv" } else { "tp-thumb" };
	(
		host,
		tabs.chain(cards).map(move |node| {
			let target = doc.state::<Target>(node).expect("retained tab");
			(target.tab, slot(doc, node, part))
		}),
	)
}

/// Visible tab ids and the selection, without forcing layout.
pub fn candidates(app: &Tern) -> (Option<u64>, Vec<(u64, bool)>) {
	let selected = app.peek.selection(&app.ui).map(|(_, target)| target.tab);
	let (host, shown) = images(app);
	let viewport = app.ui.rect_now(host).raw();
	let tabs = shown
		.map(|(tab, node)| {
			let r = app.ui.rect_now(node).raw();
			let visible = r.w > 0.0
				&& r.h > 0.0
				&& r.x < viewport.x + viewport.w
				&& r.x + r.w > viewport.x
				&& r.y < viewport.y + viewport.h
				&& r.y + r.h > viewport.y;
			(tab, visible)
		})
		.collect();
	(selected, tabs)
}

/// The stage's size as the levels last measured it: the size the
/// darkroom draws a tab at.
pub const fn stage_size(app: &Tern) -> stencil_math::Size {
	app.peek.geometry.stage
}

/// Installs tab `tab`'s retained image on its strip card and its blocks
/// (each its place in it).
pub fn paint_tab(app: &mut Tern, tab: u64) {
	let Tern { ui, peek, thumbs, .. } = app;
	let is_tab = |doc: &Document, node| doc.state::<Target>(node).is_some_and(|t| t.tab == tab);
	if let Some(card) = ui
		.children(peek.strip(ui))
		.iter()
		.copied()
		.find(|&n| is_tab(ui, n))
	{
		let node = slot(ui, card, "tp-thumb");
		show_thumb(ui, node, thumbs.painter(tab));
	}
	let cluster = clusters(ui, peek.grid(ui)).find(|&n| is_tab(ui, n));
	if let Some(cluster) = cluster {
		let view = slot(ui, cluster, "tp-tv");
		for i in 0..ui.children(view).len() {
			let block = ui.children(view)[i];
			let pane = ui
				.state::<Target>(block)
				.and_then(|b| b.pane)
				.expect("retained block");
			let node = slot(ui, block, "tp-bt");
			show_thumb(ui, node, thumbs.pane_painter(tab, pane));
		}
	}
}

fn show_thumb(ui: &mut Document, node: NodeId, thumb: Option<thumbs::Thumb>) {
	let placeholder = slot(ui, node, "tp-placeholder");
	ui.toggle_class(placeholder, "off", thumb.is_some());
	match thumb {
		Some(thumb) => ui.set_painted(node, thumb),
		None => ui.clear_painted(node),
	}
}

/// Scenario readiness: current-geometry images for visible cards only.
/// Content arriving during capture does not make readiness wait forever.
pub fn ready(app: &Tern) -> bool {
	if !is_open(app) {
		return true;
	}
	if !resting(app) {
		return false;
	}
	// World evaluates readiness immediately after mounting, before the
	// first layout. Zero rectangles then mean "not measured", not "all
	// cards are offscreen": otherwise the empty visible set succeeds and
	// a cold overlay is photographed while its bounded queue still runs.
	let (host, mut shown) = images(app);
	if shown.any(|(_, node)| {
		!app.ui.node(host).layout().has_box
			|| !app.ui.node(node).layout().has_box
			|| app.ui.box_size(node).is_empty()
	}) {
		return false;
	}
	let (selected, mut cards) = candidates(app);
	cards.retain(|(_, visible)| *visible);
	cards.sort_by_key(|(id, _)| Some(*id) != selected);
	cards
		.into_iter()
		.take(thumbs::MAX_FRAMES)
		.all(|(id, _)| thumbs::ready(app, id))
}

/// Patches chrome independently of the shared images and darkroom.
fn sync_views(app: &mut Tern) {
	let _span = tracing::trace_span!("peek_views").entered();
	render_strip(app, true);
	if app.peek.level == Level::Mission || app.peek.pos > 1.0 {
		render_grid(app, true);
	}
	let count = app.peek.options(&app.ui).count();
	let selected = app.peek.selected().min(count.saturating_sub(1));
	app.peek.select(selected);
	mark_selected(app);
	thumbs::schedule(app);
	apply(app);
}

/// Measures the stage and lays out the strip and the grid's columns.
fn sync_geometry(app: &mut Tern) {
	let stencil_ui::gfx::Size { w, h } = app.ui.box_size(app.stage.root());
	let count = |space| {
		app.session
			.tabs
			.iter()
			.filter(|tab| tab.space == space)
			.count()
	};
	let n = count(app.session.space).max(1);
	#[expect(clippy::cast_precision_loss, reason = "a handful of tabs")]
	let nf = n as f32;
	let strip = ((w - 2.0 * PAD - GAP * (nf - 1.0)) / nf).clamp(STRIP_W.0, STRIP_W.1);
	let aspect = if w > 0.0 { h / w } else { 0.625 };
	let push = PAD + strip * aspect + LABEL * super::zoom::factor(app) + PAD * 0.5;
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "a small positive count"
	)]
	let fit = (((w - 2.0 * PAD + GAP) / (GRID_W.0 + GAP)).floor().max(1.0) as usize).min(6);
	// No more columns than the busiest session fills (two at least): a few
	// tabs share the row instead of keeping the width many would get.
	let busiest = spaces(&app.session)
		.skip(1)
		.map(count)
		.max()
		.unwrap_or(0)
		.max(n);
	let cols = fit.min(busiest.max(2));
	#[expect(clippy::cast_precision_loss, reason = "≤ 6 columns")]
	let colsf = cols as f32;
	let grid = ((w - 2.0 * PAD - GAP * (colsf - 1.0)) / colsf).min(GRID_W.1);
	let head = BLOCK_HEAD * super::zoom::factor(app);
	let geometry = Geometry { stage: stencil_math::Size { w, h }, strip, push, cols, grid, head };
	if app.peek.geometry == geometry {
		return;
	}
	app.peek.geometry = geometry;
	let root = app.peek.root;
	let ui = &mut app.ui;
	ui.style(root)
		.var("--tp-push", Length::Px(push))
		.var("--tp-strip-w", Length::Px(strip))
		.var("--tp-grid-w", Length::Px(grid))
		.var("--tp-grid-max", Length::Px(grid * colsf + GAP * (colsf - 1.0)));
	// Ready images stay on their keyed hosts while replacements settle.
	thumbs::geometry_changed(app);
	thumbs::sync(app);
}

/// The strip's animation and focus stay on each tab through a reorder.
fn render_strip(app: &mut Tern, visible: bool) {
	let Tern { ui, peek, session: s, thumbs, .. } = app;
	let host = peek.strip(ui);
	let s = &*s;
	let tabs: &[Tab] = if visible { &s.tabs } else { &[] };
	let cards = tabs
		.iter()
		.enumerate()
		.filter(|(_, tab)| tab.space == s.space)
		.enumerate()
		.map(|(i, (index, tab))| {
			let deck = deck::Deck::of(s, tab);
			let title = deck.beside(s.tab_title(tab));
			(i, index, tab, deck, title)
		});
	let Geometry { stage, strip: w, .. } = peek.geometry;
	let h = w * stage.h / stage.w.max(1.0);
	let (enter, menu) = open_keys();
	ui!(patch ui, host =>
		<div>
			for (i, index, tab, deck, title) in cards, key = tab.id {
				<div class="tp-card" role="option" aria-selected="false"
					aria-label={format!("{title}{}", deck::spoken(&deck.cards))}
					title={tr!(
						"stage.peek.tab_menu_f10",
						key_title = title.as_str(),
						shortcut = enter.as_str(),
						menu = menu.as_str()
					)}
					data-tc={tab.color.map(|color| color.key())}
					class:cur={index == s.nav.active} class:alert={s.tab_alert(tab).is_some()}
					on:pointerdown={|doc, ev| menu_press(doc, ev)}
					on:click={|doc, ev| click(doc, ev)}>
					{|doc, card| {
						doc.style(card).var("--i", i);
						let target = Target { tab: tab.id, pane: None };
						let thumb = thumbnail(doc, card, target, thumbs, &deck);
						doc.style(thumb).set(P::Width, w).set(P::Height, h);
						thumb
					}}
					<div class="tp-label">
						<span class="tp-dk">{deck::IconStack(&deck)}</span>
						{|doc, parent| path(doc, parent, &title)}
						<span class="tn-tc" aria-hidden="true"/>
					</div>
				</div>
			}
		</div>
	);
}

/// The placeholder belongs to the thumbnail. Only a new destination needs
/// to fetch the current frame; publications and eviction go through
/// `paint_tab`.
fn thumbnail(
	doc: &mut Document,
	card: NodeId,
	target: Target,
	thumbs: &thumbs::Thumbs,
	deck: &deck::Deck,
) -> NodeId {
	let class = if target.pane.is_some() {
		"tp-bt"
	} else {
		"tp-thumb"
	};
	let node = ui!(retain doc, card =>
		<div class={class} aria-hidden="true">
			<span class="tp-placeholder">{deck::IconStack(deck)}</span>
		</div>
	);
	if doc.state::<Target>(card) != Some(&target) {
		doc.set_state(card, target);
		let image = match target.pane {
			Some(pane) => thumbs.pane_painter(target.tab, pane),
			None => thumbs.painter(target.tab),
		};
		show_thumb(doc, node, image);
	}
	node
}

fn path(doc: &mut Document, parent: NodeId, title: &str) -> NodeId {
	let node = ui!(retain doc, parent => <span class="tp-t"/>);
	super::place::path(doc, node, title);
	node
}

/// One laid-out tab: session index, shared caption, height and each block's
/// box.
type Laid = (usize, String, f32, Vec<(u64, Rect)>);

/// The group key is the session. A tab or pane changing parents in this
/// view moves with its image, focus and handlers intact.
fn render_grid(app: &mut Tern, visible: bool) {
	let Tern { ui, peek, session: s, thumbs, .. } = app;
	let grid = peek.grid(ui);
	let g = peek.geometry;
	let s = &*s;
	let groups = visible
		.then(|| spaces(s))
		.into_iter()
		.flatten()
		.filter_map(|space| {
			let tabs: Vec<Laid> = s
				.tabs
				.iter()
				.enumerate()
				.filter(|(_, tab)| tab.space == space)
				.map(|(index, tab)| {
					let (height, boxes) = lay_out(tab, g);
					(index, s.tab_title(tab), height, boxes)
				})
				.collect();
			if tabs.is_empty() {
				return None;
			}
			let name = s.space_of(space).map_or("", |sp| sp.name.as_str());
			Some((space, name, tabs))
		});
	let mut view = NodeId::default();
	let (enter, menu) = open_keys();
	ui!(patch ui, grid =>
		<div>
			for (space, name, tabs) in groups, key = space {
				<section class="tp-group" aria-label={tr!("stage.tabrow.session", name = name)}>
					{|doc, group| heading(doc, group, s, space, name, &tabs)}
					<div class="tp-tabs">
						for (index, caption, height, boxes) in tabs, key = s.tabs[index].id {
							<div key-scope=tabs class="tp-tab" role="group"
								aria-label={&caption}
								data-tc={s.tabs[index].color.map(|color| color.key())}
								class:cur={index == s.nav.active}>
								<div ref={&mut view} class="tp-tv">
									for (target, rect, deck, title, alert) in block_rows(s, &s.tabs[index], &boxes), key = target.pane {
										<div key-scope=panes class="tp-blk" role="option" aria-selected="false"
											aria-label={format!("{title} in {caption}{}", deck::spoken(&deck.cards))}
											title={tr!(
												"stage.peek.tab_menu_f10",
												key_title = title.as_str(),
												shortcut = enter.as_str(),
												menu = menu.as_str()
											)}
											class:alert={alert} class:cur={index == s.nav.active && target.pane == Some(s.tabs[index].focus)}
											on:pointerdown={|doc, ev| menu_press(doc, ev)}
											on:click={|doc, ev| click(doc, ev)}>
											<div class="tp-bh">
												<span class="tp-dk">{deck::IconStack(&deck)}</span>
												{|doc, parent| path(doc, parent, &title)}
											</div>
											{|doc, block| {
												doc.style(block)
													.set(P::Left, rect.x).set(P::Top, rect.y)
													.set(P::Width, rect.w).set(P::Height, rect.h);
												thumbnail(doc, block, target, thumbs, &deck)
											}}
										</div>
									}
								</div>
								{|doc, cluster| {
									doc.set_state(cluster, Target { tab: s.tabs[index].id, pane: None });
									doc.style(view).set(P::Width, g.grid).set(P::Height, height);
									ui!(retain doc, cluster =>
										<div class="tp-cap">
											<span class="tn-tc" aria-hidden="true"/>
											{|doc, parent| path(doc, parent, &caption)}
											<span class="tp-ck">{(boxes.len() > 1).then(|| format!("{} blocks", boxes.len()))}</span>
										</div>
									)
								}}
							</div>
						}
					</div>
				</section>
			}
		</div>
	);
}

/// The keys that open the selected card and its tab menu.
fn open_keys() -> (String, String) {
	(super::keymap::chord_label("enter"), super::keymap::chord_label("shift+f10"))
}

fn block_rows<'a>(
	s: &'a Session,
	tab: &'a Tab,
	boxes: &'a [(u64, Rect)],
) -> impl Iterator<Item = (Target, Rect, deck::Deck, String, bool)> + 'a {
	boxes.iter().filter_map(move |&(pane, rect)| {
		let p = s.pane(pane)?;
		let deck = deck::Deck::pane(s, p);
		let title = deck.beside(p.label());
		let target = Target { tab: tab.id, pane: Some(pane) };
		Some((target, rect, deck, title, p.signals.alert.is_some()))
	})
}

fn heading(
	doc: &mut Document,
	group: NodeId,
	s: &Session,
	space: u64,
	name: &str,
	tabs: &[Laid],
) -> NodeId {
	doc.set_state(group, Space(space));
	let count = tabs.len();
	let blocks: usize = tabs
		.iter()
		.map(|(index, _, _, boxes)| boxes.len() + s.tabs[*index].plane_panes().count())
		.sum();
	let counts = format!(
		"{count} {} · {blocks} {}",
		if count == 1 { "tab" } else { "tabs" },
		if blocks == 1 { "block" } else { "blocks" }
	);
	let host = s.host(host_of(space)).filter(|h| s.named(h));
	let mut dot = NodeId::default();
	let head = ui!(retain doc, group =>
		<h3 class="tp-gh">
			<span class="tp-gn">{name}</span>
			if space == s.space {
				<span class="tp-gc">{tr!("stage.tabrow.current")}</span>
			}
			if let Some(host) = host {
				<span class="tp-gm">
					<span ref={&mut dot} aria-hidden="true"/><span class="nm">{&host.name}</span>
				</span>
			}
			<span class="tp-gk">{counts}</span>
		</h3>
	);
	if let Some(host) = host {
		super::hosts::set_dot(doc, dot, &host.link.state);
	}
	head
}

/// Tab `tab`'s blocks in its Mission Control card ([`explode`]): its
/// whole split layout, zoomed or not, and the pictures in picture it
/// shows, in reading order ([`Tab::blocks`]); and the blocks' height.
fn lay_out(tab: &Tab, g: Geometry) -> (f32, Vec<(u64, Rect)>) {
	let tiles = tab.root.layout(crate::layout::FULL).0;
	// A zoomed tab's pictures in picture float where they would unzoomed.
	let floats = if tab.zoomed {
		let mut whole = tab.clone();
		whole.zoomed = false;
		super::pip::thumbs(&whole, g.stage)
	} else {
		super::pip::thumbs(tab, g.stage)
	};
	let pips: Vec<(u64, u64, Rect)> = floats
		.into_iter()
		.filter_map(|(id, r)| tab.pip(id).map(|p| (id, p.owner, r)))
		.collect();
	let (sw, sh) = (g.stage.w, g.stage.h);
	let aspect = if sw > 0.0 { sh / sw } else { 0.625 };
	let (height, boxes) = explode(&tiles, &pips, g.grid, aspect, g.head, BLOCK_GAP);
	let order = tab
		.blocks()
		.into_iter()
		.filter_map(|id| boxes.iter().find(|b| b.0 == id).copied())
		.collect();
	(height, order)
}

fn is_menu_press(ev: &Event) -> bool {
	ev.button == PointerButton::Secondary || (cfg!(target_os = "macos") && ev.mods.secondary)
}

fn is_primary_click(ev: &Event) -> bool {
	ev.button == PointerButton::Primary && !(cfg!(target_os = "macos") && ev.mods.secondary)
}

fn menu_press(doc: &mut Document, ev: &mut Event) {
	if is_menu_press(ev)
		&& let Some(&target) = doc.state::<Target>(ev.current)
	{
		ev.prevent();
		ev.stop();
		doc.emit(ev.current, Action::Menu(target, ev.x, ev.y));
	}
}

fn click(doc: &mut Document, ev: &mut Event) {
	if is_primary_click(ev)
		&& let Some(&target) = doc.state::<Target>(ev.current)
	{
		ev.stop();
		doc.emit(ev.current, Action::Open(target, ev.clicks));
	}
}

/// Resolve an action against the current keyed order, not an index captured
/// before another session's tabs moved.
fn choose(app: &mut Tern, target: Target, menu: Option<(f32, f32)>, clicks: u32) {
	let picked = app
		.peek
		.options(&app.ui)
		.enumerate()
		.find(|&(_, node)| app.ui.state::<Target>(node) == Some(&target));
	let Some((at, node)) = picked else { return };
	if let Some((x, y)) = menu {
		app.peek.select(at);
		mark_selected(app);
		card_menu(app, x, y);
	} else if let Some(index) = app.session.tab_index(target.tab)
		&& opens(app, at, index, clicks)
	{
		open(app, node, target);
	}
}

/// Opens the selected tab's menu. Focus returns to the overview, including
/// when the action removes the selected tab.
fn card_menu(app: &mut Tern, x: f32, y: f32) {
	if let Some((anchor, target)) = app.peek.selection(&app.ui) {
		app.ui.focus(app.peek.root);
		menus::overview_tab(app, target.tab, anchor, x, y);
	}
}

/// Whether click `clicks` on card `at` of the open level, of tab `index`,
/// opens it: a primary click does, but a single one that
/// [`Session::holds_press`] (another session's card, set to stay) only
/// selects it; ⏎ or a double click opens it.
fn opens(app: &mut Tern, at: usize, index: usize, clicks: u32) -> bool {
	if clicks < 2 && app.session.holds_press(index) {
		app.peek.select(at);
		mark_selected(app);
		return false;
	}
	true
}

/// Release only the chrome. Successful frames stay in the shared cache.
fn clear_cards(app: &mut Tern) {
	render_strip(app, false);
	render_grid(app, false);
	thumbs::close(app);
}

/// Only the formerly selected and newly selected options change.
fn mark_selected(app: &mut Tern) {
	let Tern { ui, peek, .. } = app;
	let previous = ui
		.children(peek.strip(ui))
		.iter()
		.copied()
		.chain(blocks(ui, peek.grid(ui)))
		.find(|&node| ui.has_class(node, "sel"));
	let selected = peek.options(ui).nth(peek.selected());
	if previous == selected {
		return;
	}
	if let Some(node) = previous {
		ui.remove_class(node, "sel");
		ui.set_attr(node, "aria-selected", "false");
	}
	if let Some(node) = selected {
		ui.add_class(node, "sel");
		ui.set_attr(node, "aria-selected", "true");
	}
}

// ---------------------------------------------------------------- motion

/// Advances the motion; returns whether frames are needed.
pub fn tick(app: &mut Tern) -> bool {
	let _span = tracing::trace_span!("peek_tick").entered();
	// Document time, which every motion here started on: the app clock
	// runs apart from it once the timeline was frozen or slowed.
	let now = app.ui.now;
	let target = app.peek.level.at();
	match app.peek.motion {
		Motion::Still => {
			thumbs::schedule(app);
			return false;
		},
		Motion::Held => return false,
		Motion::Spring { mut spring, last, params } => {
			spring.step(
				f64::from(target),
				params.k,
				params.c,
				((now - last) / 1000.0).clamp(0.0, 0.05),
			);
			#[expect(clippy::cast_possible_truncation, reason = "a position in 0..=2")]
			let x = spring.x as f32;
			// At rest once the stage is within a pixel of its place and all
			// but still (a level is the strip's height up to the peek, the
			// stage's beyond): the spring's last pixel lands in one frame
			// rather than ticking a dozen more for what no eye follows.
			let g = app.peek.geometry;
			let px = f64::from(if spring.x > 1.0 || target > 1.0 {
				g.stage.h
			} else {
				g.push
			})
			.max(1.0);
			let rest = (spring.x - f64::from(target)).abs() * px < 1.0 && spring.v.abs() * px < 30.0;
			app.peek.pos = if rest { target } else { x.clamp(-0.1, 2.1) };
			app.peek.motion = if rest {
				Motion::Still
			} else {
				Motion::Spring { spring, last: now, params }
			};
		},
		Motion::Zoom { start, .. } => {
			if now - start >= ARRIVE_MS {
				closed(app);
				// What follows whether the overview is open (the tab swipe).
				app.edited();
				return false;
			}
		},
	}
	apply(app);
	if matches!(app.peek.motion, Motion::Still) {
		match app.peek.level {
			Level::Closed => {
				closed(app);
				app.edited();
			},
			// Back at the strip: Mission Control's chrome unmounts.
			Level::Peek => render_grid(app, false),
			Level::Mission => {},
		}
		thumbs::schedule(app);
		return false;
	}
	true
}

/// Places the stage, the strip and the grid for the current position (or
/// the zoom).
fn apply(app: &mut Tern) {
	let p = app.peek.pos.max(0.0);
	let g = app.peek.geometry;
	let stage = app.stage.root();
	let Peek { root, level, .. } = app.peek;
	let strip = app.peek.strip(&app.ui);
	let mc = app.peek.grid(&app.ui);
	let ui = &mut app.ui;
	if let Motion::Zoom { from: Rect { x, y, w: sx, h: sy }, start } = app.peek.motion {
		#[expect(clippy::cast_possible_truncation, reason = "a fraction")]
		let t = OUT.evaluate(((ui.now - start) / ARRIVE_MS).clamp(0.0, 1.0) as f32);
		let (tx, ty) = (x * (1.0 - t), y * (1.0 - t));
		let (kx, ky) = (sx + (1.0 - sx) * t, sy + (1.0 - sy) * t);
		ui.style(stage)
			.set(P::Transform, [Transform::translate(tx, ty), Transform::scale3d(kx, ky, 1.0)])
			.set(P::TransformOrigin, Value::Position(Position { x: Length::ZERO, y: Length::ZERO }))
			.set(P::Opacity, 1.0)
			.set(P::ZIndex, 31);
		ui.style(root).set(P::Opacity, 1.0 - t);
		ui.add_class(root, "zoom");
		return;
	}
	ui.remove_class(root, "zoom");
	ui.style(root).clear(P::Opacity);
	ui.style(stage).clear(P::TransformOrigin).clear(P::ZIndex);
	let open = p > 0.001;
	ui.toggle_class(root, "open", open);
	ui.toggle_class(root, "at-mission", level == Level::Mission);
	ui.toggle_class(root, "at-peek", level == Level::Peek);
	if !open {
		ui.style(stage).clear(P::Transform).clear(P::Opacity);
		return;
	}
	let peek = p.min(1.0);
	let deep = (p - 1.0).clamp(0.0, 1.0);
	let h = g.stage.h;
	let y = peek * g.push + deep * (h - g.push + PAD);
	ui.style(stage)
		.set(P::Transform, Transform::translate_y(y))
		.set(P::Opacity, 1.0 - deep * 0.5);
	let strip_y = (peek - 1.0) * g.push - deep * 24.0;
	// The strip comes in a beat after the stage sets off (its first sixth
	// of the way, ~40 ms of an arrival), so the cards resolve over room
	// already made rather than with it.
	let shown = ((peek - 1.0 / 6.0) * 1.2).clamp(0.0, 1.0);
	// Strip and grid hand over rather than share the moment: the strip is
	// gone by a third of the way to Mission Control, the grid comes in from
	// there, rising 12 px into place as it resolves.
	ui.style(strip)
		.set(P::Transform, Transform::translate_y(strip_y))
		.set(P::Opacity, (shown - deep / 0.35).clamp(0.0, 1.0));
	let grid = ((deep - 0.3) / 0.5).clamp(0.0, 1.0);
	let scale = 0.97 + 0.03 * grid;
	ui.style(mc)
		.set(P::Transform, [Transform::translate_y((1.0 - grid) * 12.0), Transform::scale(scale)])
		.set(P::Opacity, grid);
}

/// The overlay's state for `state`.
///
/// Covers the level, position, and selection (into `strip`, or into
/// `blocks` in Mission Control), the strip's tab titles, each session's tab
/// count and named host (`null` while unnamed), and Mission Control's tab
/// titles and blocks.
pub fn state(app: &Tern) -> serde_json::Value {
	let p = &app.peek;
	let s = &app.session;
	let doc = &app.ui;
	let grid = p.grid(doc);
	let groups = doc.children(grid);
	let title = |node| {
		s.tab_by_id(doc.state::<Target>(node)?.tab)
			.map(|t| s.tab_title(t))
	};
	let blocks: Vec<_> = blocks(doc, grid)
		.filter_map(|node| {
			let pane = doc.state::<Target>(node)?.pane?;
			let label = s.pane(pane).map(crate::session::Pane::label);
			Some(serde_json::json!({ "tab": title(node), "title": label }))
		})
		.collect();
	serde_json::json!({
		"level": p.level.name(),
		"pos": (p.pos * 100.0).round() / 100.0,
		"selected": p.selected(),
		"strip": doc.children(p.strip(doc)).iter().copied().filter_map(title).collect::<Vec<_>>(),
		"groups": groups.iter().map(|&g| doc.children(slot(doc, g, "tp-tabs")).len()).collect::<Vec<_>>(),
		"hosts": groups.iter().map(|&g| {
			let space = doc.state::<Space>(g)?.0;
			s.host(host_of(space)).filter(|h| s.named(h)).map(|h| &h.name)
		}).collect::<Vec<_>>(),
		"tabs": clusters(doc, grid).filter_map(title).collect::<Vec<_>>(),
		"blocks": blocks,
		"thumbnails": thumbs::state(app),
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn h_j_k_l_move_like_the_arrows_but_not_with_option_or_shift() {
		let none = stencil_ui::Modifiers::default();
		assert_eq!(arrow_of(Key::Char('h'), none), Some(Arrow::Left));
		assert_eq!(arrow_of(Key::Char('j'), none), Some(Arrow::Down));
		assert_eq!(arrow_of(Key::Char('k'), none), Some(Arrow::Up));
		assert_eq!(arrow_of(Key::Char('l'), none), Some(Arrow::Right));
		assert_eq!(arrow_of(Key::Left, none), Some(Arrow::Left));
		let alt = stencil_ui::Modifiers { alt: true, ..none };
		let shift = stencil_ui::Modifiers { shift: true, ..none };
		assert_eq!(arrow_of(Key::Char('l'), alt), None);
		assert_eq!(arrow_of(Key::Char('L'), shift), None);
		assert_eq!(arrow_of(Key::Char('x'), none), None);
	}

	/// The overview closes some frames after what closed it presented: a tab
	/// swipe is free again once it has, without anything else happening.
	#[test]
	fn a_closed_overview_frees_the_tab_swipe() {
		use stencil_ui::InputEvent;

		use super::super::tabswipe::SwipeGateInput;
		use crate::{session::Session, settings::Settings};

		let settings = Settings { three_finger_swipes: true, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.session.new_tab();
		app.render();
		stencil_window::update(&mut app, 0.0);
		let mut now = 0.0;
		let mut settle = |app: &mut Tern| {
			loop {
				now += 1000.0 / 120.0;
				app.ui.set_time(now);
				if !tick(app) {
					break;
				}
			}
			app.drain_deferred();
		};
		let free = |app: &Tern| {
			app.ui
				.context::<SwipeGateInput>(app.ui.root())
				.expect("a published gate")
				.free
		};
		assert!(free(&app));
		for zoom in [false, true] {
			go(&mut app, Level::Peek, false);
			app.render();
			settle(&mut app);
			assert!(is_open(&app) && !free(&app));
			if zoom {
				let card = app.ui.rect(app.stage.root()).raw();
				zoom_in(&mut app, card, crate::layout::FULL);
				assert!(zooming(&app));
			} else {
				go(&mut app, Level::Closed, false);
				app.render();
				assert!(is_open(&app), "it closes over some frames");
			}
			settle(&mut app);
			assert!(!is_open(&app) && !zooming(&app));
			assert!(free(&app));
			let before = app.session.tab().unwrap().id;
			app.ui.handle_input(InputEvent::Swipe {
				x:         640.0,
				y:         20.0,
				direction: SwipeDirection::Left,
			});
			app.drain_deferred();
			assert_ne!(app.session.tab().unwrap().id, before, "zoom: {zoom}");
		}
	}

	#[test]
	fn a_held_swipe_moves_one_level_per_half_swipe_and_clamps() {
		assert_eq!(position(Level::Closed, Way::Deeper, 0.25), 0.5);
		assert_eq!(position(Level::Closed, Way::Deeper, 1.0), 2.0);
		assert_eq!(position(Level::Peek, Way::Deeper, 1.0), 2.0);
		assert_eq!(position(Level::Mission, Way::Back, 0.25), 1.5);
		assert_eq!(position(Level::Peek, Way::Back, 1.0), 0.0);
	}

	#[test]
	fn releases_take_every_level_traveled_past_the_threshold() {
		let commit = stencil_ui::SwipeTuning::default().commit;
		// Under the threshold: back where it started.
		assert_eq!(settle(Level::Closed, Way::Deeper, 0.15, false, commit), Level::Closed);
		// Past a third of a level: that level.
		assert_eq!(settle(Level::Closed, Way::Deeper, 0.2, false, commit), Level::Peek);
		// A flick (the engine commits) takes at least one level.
		assert_eq!(settle(Level::Closed, Way::Deeper, 0.05, true, commit), Level::Peek);
		// Far enough for two.
		assert_eq!(settle(Level::Closed, Way::Deeper, 0.7, true, commit), Level::Mission);
		assert_eq!(settle(Level::Closed, Way::Deeper, 0.6, true, commit), Level::Peek);
		// Canceled past half the swipe: flicked back.
		assert_eq!(settle(Level::Closed, Way::Deeper, 0.8, false, commit), Level::Closed);
		// Back up.
		assert_eq!(settle(Level::Mission, Way::Back, 0.3, true, commit), Level::Peek);
		assert_eq!(settle(Level::Mission, Way::Back, 1.0, true, commit), Level::Closed);
		assert_eq!(settle(Level::Peek, Way::Back, 0.1, false, commit), Level::Peek);
	}

	#[test]
	fn three_fingers_open_the_peek_unless_turned_off_or_two_fingers_scroll() {
		use ScrollPhase::{Began, Changed, Ended};
		use stencil_ui::{InputEvent, Modifiers};

		let app_with = |three_finger_swipes| {
			let settings = crate::settings::Settings {
				shell: String::from("/bin/sh"),
				three_finger_swipes,
				..Default::default()
			};
			let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
			app.session.set_wake(stencil_thread::Wake::Noop);
			app.ui.set_viewport(1280.0, 800.0, 1.0);
			app.render();
			app.ui.update(1000.0);
			app
		};
		let (x, y) = (640.0, 20.0);
		let fingers = |dy, phase| InputEvent::FingerSwipe { x, y, dx: 0.0, dy, phase };
		let pad = |dy, phase| InputEvent::Wheel {
			x,
			y,
			dx: 0.0,
			dy,
			precise: true,
			phase,
			momentum: ScrollPhase::None,
			mods: Modifiers::default(),
		};
		let play = |app: &mut Tern, events: &[InputEvent]| {
			for ev in events {
				app.ui.handle_input(ev.clone());
				app.drain_deferred();
			}
		};
		let swipe =
			[fingers(0.0, Began), fingers(80.0, Changed), fingers(80.0, Changed), fingers(0.0, Ended)];

		let mut app = app_with(true);
		play(&mut app, &swipe);
		assert_eq!(app.peek.level, Level::Peek, "three fingers down open the peek");

		// A palm beside two fingers scrolling: the touches' centroid travels
		// far, yet nothing opens or moves.
		let mut app = app_with(true);
		play(&mut app, &[
			pad(6.0, Began),
			fingers(0.0, Began),
			pad(30.0, Changed),
			fingers(30.0, Changed),
			pad(60.0, Changed),
			fingers(60.0, Changed),
			pad(0.0, Ended),
			fingers(60.0, Changed),
			fingers(0.0, Ended),
		]);
		assert_eq!(app.peek.level, Level::Closed);
		assert_eq!(app.peek.pos, 0.0, "the stage never followed");

		// Settings › Terminal › Scrolling › Three-finger swipes off: neither
		// following fingers nor a discrete swipe opens it.
		let mut app = app_with(false);
		play(&mut app, &swipe);
		play(&mut app, &[InputEvent::Swipe { x, y, direction: SwipeDirection::Down }]);
		assert_eq!(app.peek.level, Level::Closed);
		assert_eq!(app.peek.pos, 0.0);
	}

	#[test]
	fn arrows_go_to_the_nearest_block_that_way_and_flow_across_rows() {
		// Row one: a tab split left (0) | stacked right (1 over 2), then a
		// lone block (3). Row two: a lone block (4) under the split tab.
		let rects = [
			Rect { x: 0.0, y: 0.0, w: 100.0, h: 146.0 },
			Rect { x: 106.0, y: 0.0, w: 100.0, h: 70.0 },
			Rect { x: 106.0, y: 76.0, w: 100.0, h: 70.0 },
			Rect { x: 230.0, y: 0.0, w: 200.0, h: 120.0 },
			Rect { x: 0.0, y: 200.0, w: 200.0, h: 120.0 },
		];
		assert_eq!(nearest(&rects, 0, Arrow::Right), 1, "level, then the upper one");
		assert_eq!(nearest(&rects, 2, Arrow::Left), 0);
		assert_eq!(nearest(&rects, 1, Arrow::Down), 2, "inside the tab before the next row");
		assert_eq!(nearest(&rects, 2, Arrow::Down), 4);
		assert_eq!(nearest(&rects, 2, Arrow::Right), 3, "across to the next tab");
		assert_eq!(nearest(&rects, 4, Arrow::Up), 0, "the block over its middle");
		// Nothing that way: ← → flow through the order, ↑ ↓ stay.
		assert_eq!(nearest(&rects, 3, Arrow::Right), 4, "the row continues into the next");
		assert_eq!(nearest(&rects, 4, Arrow::Right), 4, "never up into the row above");
		assert_eq!(nearest(&rects, 4, Arrow::Left), 3);
		assert_eq!(nearest(&rects, 4, Arrow::Down), 4);
		assert_eq!(nearest(&rects, 0, Arrow::Left), 0);
		assert_eq!(nearest(&rects, 4, Arrow::Right), 4);
		assert_eq!(nearest(&[], 0, Arrow::Right), 0);
	}

	#[test]
	fn exploded_tabs_keep_one_scale_and_grow_by_title_rows() {
		let r = |x, y, w, h| Rect { x, y, w, h };
		// Left full height | right stacked; 206 px wide: 200 px of stage
		// (100 px high) plus one gap.
		let tiles =
			[(1, r(0.0, 0.0, 0.5, 1.0)), (2, r(0.5, 0.0, 0.5, 0.5)), (3, r(0.5, 0.5, 0.5, 0.5))];
		let pip = [(9, 3, r(0.75, 0.625, 0.125, 0.25))];
		let (height, boxes) = explode(&tiles, &pip, 206.0, 0.5, 20.0, 6.0);
		// Two rows of titles and one gap between them.
		assert_eq!(height, 146.0);
		assert_eq!(boxes, vec![
			// Taller than its content by the right column's extra title row.
			(1, r(0.0, 0.0, 100.0, 146.0)),
			// Content 100 × 50: a title row more than the tile.
			(2, r(106.0, 0.0, 100.0, 70.0)),
			(3, r(106.0, 76.0, 100.0, 70.0)),
			// Over its owner's content (106, 96), at the same offset.
			(9, r(156.0, 108.5, 25.0, 25.0)),
		]);
		// One block: the whole width, a title row over the stage's height.
		let (height, boxes) = explode(&[(1, crate::layout::FULL)], &[], 160.0, 0.625, 22.0, 6.0);
		assert_eq!((height, boxes), (122.0, vec![(1, r(0.0, 0.0, 160.0, 122.0))]));
		// A picture in picture over no tile has no place.
		let (_, boxes) = explode(
			&[(1, crate::layout::FULL)],
			&[(9, 7, r(0.1, 0.1, 0.2, 0.2))],
			160.0,
			0.625,
			22.0,
			6.0,
		);
		assert_eq!(boxes.len(), 1);
	}
}
