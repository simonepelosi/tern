//! ⌘-click on file paths in terminal output (Ctrl elsewhere), as iTerm and
//! VS Code's terminal do.
//!
//! `path`, `path:line`, `path:line:col`, `path:10-20`, `path#L10` and the
//! other forms [`stencil_termview::pathlink`] reads link (a range opens with
//! its lines selected).
//!
//! While the link modifier is held over a pane's cells, the path under the
//! pointer is underlined in the accent color with the native arrow once
//! the path is known to exist, and resting on it shows the resolved path
//! (with its line and column) as the body's tooltip; the underline follows
//! modifier presses and releases without the pointer moving (the document's key
//! listeners report them), follows the link when the pane's layout or
//! output changes under the pointer (a file opening beside it, a reflow;
//! [`fit`]), and goes when the pointer leaves the pane.
//! ⌘-click opens a file in a file block at the line and column (⌘⌥: in a
//! split beside), a directory in the Files pane. URLs are the grid's own.
//! The id of a pane or tab this window holds on the pane's host links the
//! same way, titled with its name; a click goes there ([`super::jump`]).
//!
//! Under [`LinkClick::Click`] the pointer alone does the same, as it does
//! for the grid's URLs: a drag selects instead, ⇧ and programs tracking the
//! mouse keep their clicks. It differs from a URL where paths stand in
//! ordinary text: only an [`explicit`] or quoted path links (a word can name
//! a file by chance; an id can't), none does in the command being typed (a
//! click places the caret there), and the click opens once a double click's
//! time has passed since its release, so that a double click still selects
//! the path.
//!
//! Paths resolve against the pane's directory (OSC 7) and `~` on the
//! pane's host: a remote host's pane links that host's files, asking its
//! file hub whether they exist and opening them there. A pane whose shell
//! reports a directory on yet another machine (ssh from the pane) links
//! nothing, since nothing here can reach its files. Existence is asked of
//! [`crate::pathlink::Exists`] (this machine's worker, else the host's
//! hub): until it answers there is no underline, and a click made
//! meanwhile opens when the answer comes (within [`ARM_MS`]), unless a newer
//! press or key came first.
//!
//! A pointer move with the modifier held reuses the row it read (the row's
//! characters and columns, read again only when the row, the scroll or the
//! screen changed). Rows the terminal autowrapped are read
//! as one line (at most [`MAX_ROWS`] of them), so a path wrapped across
//! rows links whole and is underlined on each row it covers.
//!
//! The phone has no ⌘: there every path that exists, every pane or tab id
//! and every URL in the visible rows of a pane's grid is marked with a
//! dotted accent underline
//! ([`fit`], after each frame's layout; a pane's rows are read again only
//! when its screen, scroll or directory changed, and its paths are asked
//! about once, through the same [`crate::pathlink::Exists`]). A finger on a
//! mark brightens its underline; a tap opens it as ⌘-click does, a URL as
//! the grid opens it. Holding one previews it ([`held`],
//! [`super::path_preview`]). Full-screen programs and programs that take
//! the mouse get no marks, nor do rows a surface stands over (a chat).

use std::{
	fmt::Write as _,
	path::{Path, PathBuf},
};

use serde_json::{Value, json};
use stencil_code::LineRange;
use stencil_math::Vec2;
use stencil_platform::{Event, Host};
use stencil_term::{Screen, SurfaceMode, SurfaceState};
use stencil_termview::{
	Grid,
	mini::{OutputPath, OutputPaths},
	pathlink::{Found, MAX_ROWS, Row, at, breaks, expanded, explicit},
};
use stencil_ui::{
	Document, EventKind, Modifiers, NodeId, PointerButton, ScrollPhase, SwipeKind, Tag,
	css::Property as P, gfx::Rect, ui,
};
use stencil_window::{Extension, Lent};

use super::{
	Tern,
	file::{self, FileRef, Open, Where},
	jump::{self, Place},
	phone,
	services::Capability,
};
use crate::{
	files::wire::EntryKind,
	pathlink::{self, Kind},
	session::hosts::{self, HostId},
	settings::LinkClick,
};

pub(in crate::view) fn install(app: &mut Tern) {
	// Remote paths are asked of the Files service: its answers wake it.
	app.subscribe(app.stage.root(), &[Capability::Termlinks, Capability::Files], poll);
	// Whatever takes the event: typing goes where it was going, not into the
	// file a click before it would open, and a second press makes a click a
	// double click. Text can come without a key (dictation, an emoji picker),
	// to a field (a terminal's) as `Input`, to an editor as `BeforeInput`.
	let body = app.ui.body();
	for kind in
		[EventKind::KeyDown, EventKind::Input, EventKind::BeforeInput, EventKind::PointerDown]
	{
		app.ui.on_capture(body, kind, |doc, _| {
			super::defer_tracked(doc, |app| {
				app.links.armed.take_if(|open| open.plain);
			});
		});
	}
	// Only the document tells a swipe from a palm beside two scrolling fingers
	// or swipes turned off, so [`Interrupts`] leaves it to this. A swipe holds
	// the click until its end tells which it was. `Began` holds nothing: one
	// nobody claims has no end, and a claimed one reports `Changed` with it.
	// A discrete swipe is only an `Ended`, claimed or not: whoever acts on it
	// claims it, except the tab peek, which interrupts by itself.
	app.ui.on_capture(body, EventKind::Swipe, |doc, ev| {
		if ev.swipe_kind != SwipeKind::Fingers {
			return;
		}
		match ev.phase {
			ScrollPhase::Changed => super::defer_tracked(doc, |app| {
				if let Some(open) = &mut app.links.armed {
					open.swiping = true;
				}
			}),
			ScrollPhase::Ended => super::defer_tracked(doc, |app| {
				if app.ui.input().swipe_claimed() {
					interrupt(app);
				}
			}),
			// After what the swipe moved settled: the tab peek may stay open.
			ScrollPhase::Canceled => super::defer_tracked(doc, |app| {
				super::defer_tracked(&mut app.ui, |app| {
					if let Some(open) = &mut app.links.armed {
						open.swiping = false;
						answered(app);
					}
				});
			}),
			ScrollPhase::Began | ScrollPhase::None => {},
		}
	});
}

/// How long a click on a path whose existence is still being checked waits
/// to open it (ms).
const ARM_MS: f64 = 800.0;
/// The underline's distance above the cell's bottom edge, in cell heights
/// (just under the baseline at any font size).
const UNDERLINE_LIFT: f32 = 0.18;
/// The most links one pane's visible rows are marked with on the phone
/// (each path among them is asked about once).
const MAX_MARKS: usize = 96;
/// How far around a mark's cells a finger still lands on it (px).
const SLOP: f32 = 6.0;

/// The terminal links' state.
#[derive(Default)]
pub struct TermLinks {
	/// The link modifier is held, as last reported.
	held:               bool,
	/// The pane body under the pointer.
	over:               Option<Over>,
	/// The path under the pointer, if any.
	target:             Target,
	/// A click owns its destination until the stat request completes.
	armed:              Option<PendingOpen>,
	/// A second press must reach the same link before the click may open.
	confirming:         bool,
	/// Existence answers and the worker.
	exists:             pathlink::Exists,
	/// This machine's home directory (`~`), once needed.
	home:               Option<PathBuf>,
	/// Scratch: the path as written.
	written:            String,
	/// Scratch: a line the marks read.
	line:               Row,
	/// Reusable tooltip text.
	title:              String,
	/// Whether any pane currently has a phone `.tn-marks` overlay mounted.
	has_marks:          bool,
	/// The phone's link preview ([`super::path_preview`]).
	pub(super) preview: super::path_preview::Preview,
}

struct PendingOpen {
	/// Clicked without the link modifier: a key, typed text or another press
	/// takes it back ([`install`]), as does its pane losing the focus.
	plain:   bool,
	/// When it may open: at once with the link modifier, else once no second
	/// press can make the click a double click (infinite until the release).
	from:    f64,
	until:   f64,
	/// Three fingers are swiping: it opens only if that is `Canceled` in time.
	swiping: bool,
	pane:    u64,
	goal:    Goal,
	beside:  bool,
}

/// What a click waits to open.
enum Goal {
	/// A pane or tab, whose id was clicked.
	Place(Place),
	/// A path, once it is known to exist.
	Path(Candidates),
}

/// The path a click was on and, while that one may be missing, the shorter
/// one inside it.
struct Candidates {
	path:     Destination,
	fallback: Option<Destination>,
}

struct Destination {
	file: FileRef,
	line: Option<LineRange>,
	col:  Option<u32>,
}

/// A link the phone marks: a path that exists, a URL ([`held`]) or a pane's
/// or tab's id.
#[derive(Clone, Debug)]
pub enum Link {
	/// A path, resolved for its pane.
	Path {
		/// Where it points.
		file:    FileRef,
		/// The path as the output wrote it.
		written: String,
		/// Line or lines (1-based).
		line:    Option<LineRange>,
		/// Column (1-based).
		col:     Option<u32>,
	},
	/// A URL.
	Url {
		/// The URL.
		url:       String,
		/// An OSC 8 hyperlink, whose text need not show where it goes.
		hyperlink: bool,
	},
	/// What may be a pane's or tab's id on the pane's host ([`jump::ids`]);
	/// shown while this window holds it.
	Id(u64),
}

/// A link in a pane's visible rows.
#[derive(Debug)]
struct Mark {
	/// First visible row of its line.
	row:   u16,
	/// The screen's width in columns.
	width: u16,
	/// First cell relative to the beginning of the wrapped line.
	start: u32,
	/// Cell after the last.
	end:   u32,
	/// Only show an inner token if its wider path is missing.
	wider: Option<usize>,
	/// What it is.
	link:  Link,
}

/// Parsed links and hit targets live on the pane's underline layer.
#[derive(Default)]
struct PaneMarks {
	/// The base used to resolve the parsed paths.
	cwd:     PathBuf,
	/// The links found, shown or not.
	marks:   Vec<Mark>,
	/// The underline segments shown: the mark each is under, and its cells'
	/// viewport rect.
	segs:    Vec<(usize, Rect)>,
	/// Some path is still being checked.
	waiting: bool,
	/// The mark a finger is on.
	pressed: Option<usize>,
}

/// The pointer over a pane's body.
#[derive(Clone, Copy, Debug)]
struct Over {
	/// The pane.
	pane:  u64,
	/// Its `.tn-body`.
	body:  NodeId,
	/// Viewport point.
	x:     f32,
	/// Viewport point.
	y:     f32,
	/// Over the grid's cells (not a surface block, the scrollbar, the pill).
	cells: bool,
	/// A click here needs no link modifier where [`LinkClick::Click`] says
	/// so: a mouse with ⇧ up that isn't dragging.
	plain: bool,
}

/// The link under the pointer.
#[derive(Default)]
struct Target {
	/// The pane containing the active path.
	pane:  Option<u64>,
	/// Origin and stride of the wrapped line containing the path.
	row:   u16,
	width: u16,
	/// First cell relative to the beginning of the wrapped line.
	start: u32,
	/// Cell after the last.
	end:   u32,
	/// Pointer index for a pending wider candidate. Only a press needs
	/// to resolve the original token before the pointer moves.
	token: Option<usize>,
	/// Looked for without the link modifier: only [`explicit`] tokens count.
	plain: bool,
	/// The pane or tab whose id it is; `None`: a path, which the fields
	/// below describe.
	place: Option<Place>,
	/// The machine it is on (its pane's host).
	host:  HostId,
	/// Where it points.
	path:  PathBuf,
	/// Line or lines (1-based).
	line:  Option<LineRange>,
	/// Column (1-based).
	col:   Option<u32>,
}

#[derive(Clone, Copy)]
enum Input {
	Move(Over, Modifiers),
	Leave,
	Wheel,
	Down(Over, PointerButton, Modifiers, u32, bool),
	Lift(bool),
	Tap(f32, f32),
}

/// Whether `mods` hold the link modifier (the grid's own for URLs): the
/// platform's shortcut key, ⌘ on Apple systems, else Ctrl (which PC hosts
/// report as `primary`).
const fn link_mod(mods: Modifiers) -> bool {
	mods.primary
}

/// Mounts pane `pane`'s underline into its body and listens there (the
/// phone's marks mount theirs once [`fit`] places some).
pub fn attach(ui: &mut Document, body: NodeId, pane: u64) {
	underline(ui, body, false);
	ui.on_action(body, move |doc, &input: &Input| {
		super::defer_tracked(doc, move |app| match input {
			Input::Move(over, mods) => {
				let was = app.links.target.span();
				aim(app, over, link_mod(mods));
				left(app, was);
			},
			Input::Leave if app.links.over.is_some_and(|o| o.body == body) => {
				let was = app.links.target.span();
				hover(app, None);
				left(app, was);
			},
			Input::Leave => {},
			Input::Wheel => update(app),
			Input::Down(over, button, mods, clicks, direct) => {
				if button == PointerButton::Primary && direct {
					touch_down(app, pane, over.x, over.y);
				}
				press(app, over, button, mods, clicks);
			},
			Input::Lift(kept) => {
				lift(app, pane, kept);
				release(app, body, kept);
			},
			Input::Tap(x, y) => tap(app, pane, x, y),
		});
		true
	});
	let over = move |doc: &Document, ev: &stencil_ui::Event, free: bool| Over {
		pane,
		body,
		x: ev.x,
		y: ev.y,
		cells: on_cells(doc, ev.target),
		plain: free && !ev.mods.shift && !doc.direct(ev.pointer),
	};
	ui.on_event(body, EventKind::PointerMove, move |doc, ev| {
		let free = doc.input().pressed().is_none();
		doc.emit(body, Input::Move(over(doc, ev, free), ev.mods));
	});
	ui.on_event(body, EventKind::PointerLeave, move |doc, _| {
		doc.emit(body, Input::Leave);
	});
	ui.on_event(body, EventKind::Wheel, move |doc, _| {
		doc.emit(body, Input::Wheel);
	});
	ui.on_event(body, EventKind::PointerDown, move |doc, ev| {
		// The click that brings the window forward (macOS) only focuses.
		let over = over(doc, ev, !ev.pointer.activating);
		doc.emit(body, Input::Down(over, ev.button, ev.mods, ev.clicks, doc.direct(ev.pointer)));
	});
	ui.on_event(body, EventKind::PointerUp, move |doc, _| {
		doc.emit(body, Input::Lift(true));
	});
	ui.on_event(body, EventKind::PointerCancel, move |doc, _| {
		doc.emit(body, Input::Lift(false));
	});
	ui.on_event(body, EventKind::Click, move |doc, ev| {
		doc.emit(body, Input::Tap(ev.x, ev.y));
	});
}

/// Whether `target` is the grid's cells rather than surface content, the
/// scrollbar, the back-to-live pill or a touch control over the cells.
fn on_cells(ui: &Document, target: NodeId) -> bool {
	for node in ui.inclusive_ancestors(target) {
		if ["tv-block", "tv-dock", "tv-layer", "tv-cover", "tv-bar", "tv-back", "tv-chip", "tv-step"]
			.iter()
			.any(|c| ui.has_class(node, c))
		{
			return false;
		}
		if ui.has_class(node, "tv") {
			return true;
		}
	}
	false
}

/// The modifiers changed (a key press or release, the window losing
/// focus): the underline follows without the pointer moving.
pub fn modifiers(app: &mut Tern, mods: Modifiers) {
	let held = link_mod(mods);
	if held != app.links.held {
		set_held(app, held);
	}
}

/// The link modifier went down (a new hover: existence is asked afresh) or
/// up.
fn set_held(app: &mut Tern, held: bool) {
	if held {
		app.links.exists.forget();
	}
	app.links.held = held;
	update(app);
}

/// The pointer is at `over`, the link modifier `held` or not.
fn aim(app: &mut Tern, over: Over, held: bool) {
	hover(app, Some(over));
	if held == app.links.held {
		update(app);
	} else {
		set_held(app, held);
	}
}

/// The pointer moved; `was`: the span it was on. Without the
/// modifier no press of it asks afresh ([`set_held`]), so leaving a path
/// asks again about what was missing: a file written since is found when the
/// pointer returns.
fn left(app: &mut Tern, was: Option<(u64, u16, u32, u32)>) {
	let links = &mut app.links;
	if was.is_some() && was != links.target.span() && !links.held && links.armed.is_none() {
		links.exists.forget_missing();
	}
}

/// Stage changes can retire a grid or turn the phone shell off.
pub fn sync(app: &mut Tern) {
	if !phone::on(app) && app.links.has_marks {
		for (_, root, _) in app.stage.grid_handles() {
			if let Some(layer) = marks_layer(&app.ui, root) {
				app.ui.remove(layer);
			}
		}
		app.links.has_marks = false;
	}
	update(app);
}

/// The worker answered: the underline shows (or not), a click that waited
/// opens and the phone's marks follow; the link preview takes the lines it
/// read.
pub fn poll(app: &mut Tern) {
	if app.links.exists.poll() {
		answered(app);
	}
	super::path_preview::poll(app);
}

/// Another machine's file hub answered stat request `ticket` (`kind`:
/// what the path is, `None` when there is nothing readable): as
/// [`poll`]. False when the request was not a link's.
pub fn answer(app: &mut Tern, ticket: u64, kind: Option<EntryKind>) -> bool {
	let kind = match kind {
		Some(EntryKind::Dir) => Kind::Dir,
		Some(EntryKind::File | EntryKind::Other) => Kind::File,
		None => Kind::Missing,
	};
	if !app.links.exists.answer(ticket, kind) {
		return false;
	}
	answered(app);
	true
}

impl Goal {
	/// Whether it is what `target` shows.
	fn is(&self, target: &Target) -> bool {
		match self {
			Self::Place(place) => target.place == Some(*place),
			Self::Path(Candidates { path, .. }) => {
				target.place.is_none()
					&& target.host == path.file.host
					&& target.path == path.file.path
					&& (target.line, target.col) == (path.line, path.col)
			},
		}
	}
}

impl Candidates {
	/// The pointer may have moved since the click. Only use the token
	/// captured at press time, and only after a negative answer.
	fn resolve(&mut self, exists: &pathlink::Exists) -> Option<Kind> {
		let file = &self.path.file;
		let kind = exists.get(file.host, &file.path)?;
		if kind == Kind::Missing
			&& let Some(token) = self.fallback.take()
		{
			self.path = token;
			let file = &self.path.file;
			return exists.get(file.host, &file.path);
		}
		Some(kind)
	}
}

/// The user went on to something else: a link clicked before it no longer
/// opens over it.
pub(super) fn interrupt(app: &mut Tern) {
	app.links.armed = None;
	app.links.confirming = false;
}

/// Ends a clicked link's wait at the next press or key ([`interrupt`]). It
/// hears the window's events before anything handles them, so also a press
/// no element gets (on a scrollbar, a window drag).
#[derive(Default)]
pub struct Interrupts;

impl<D: 'static> Extension<D> for Interrupts {
	fn host_event(
		&mut self,
		_host: Option<&mut Host>,
		mut doc: Lent<'_>,
		event: Event,
	) -> Result<bool, Event> {
		// An input method may send only text, the Edit menu only a command.
		let went_on = match &event {
			Event::Key { key, down: true, .. } => key.modifier().is_none(),
			Event::PointerDown { .. }
			| Event::Text(_)
			| Event::ReplaceText { .. }
			| Event::Command(_) => true,
			Event::Preedit { text, .. } => !text.is_empty(),
			// These show or change something else without a press or key here. So
			// does a clicked notification, which `Tern::system_event` hears.
			Event::Menu(_) | Event::Drop { .. } => true,
			_ => false,
		};
		if went_on && let Some(app) = doc.any().downcast_mut::<Tern>() {
			// The host counts by time and distance, not by target. Only `press`
			// can confirm a double click; a scrollbar may keep it altogether.
			if let Event::PointerDown { button: PointerButton::Primary, clicks: 2, mods, .. } = &event
				&& link_mod(*mods)
			{
				// A plain click waits to see whether it becomes a double click,
				// which selects a word instead.
				app.links.armed.take_if(|open| open.plain);
				app.links.confirming = app.links.armed.is_some();
			} else {
				interrupt(app);
			}
		}
		Err(event)
	}
}

/// An existence answer arrived: a click that waited opens, and the
/// underline follows.
fn answered(app: &mut Tern) {
	let now = app.ui.now;
	if let Some(open) = app.links.armed.take()
		&& !app.links.confirming
		&& now <= open.until
		&& app.session.pane(open.pane).is_some()
		&& !(open.plain && now >= open.from && app.session.focus_id() != Some(open.pane))
	{
		if now < open.from || open.swiping {
			app.links.armed = Some(open);
		} else {
			match open.goal {
				Goal::Place(place) => place.go(app),
				Goal::Path(mut paths) => {
					if let Some(kind) = paths.resolve(&app.links.exists) {
						let Destination { file, line, col } = paths.path;
						open_path(app, open.pane, file, (line, col), kind, open.beside);
					} else {
						app.links.armed = Some(PendingOpen { goal: Goal::Path(paths), ..open });
					}
				},
			}
		}
	}
	if phone::on(app) {
		fit(app);
	} else if !app.links.held && app.links.target.pane.is_none() && app.links.armed.is_none() {
		// A negative answer may have arrived after the pointer left.
		app.links.exists.forget_missing();
	}
	update(app);
}

/// A press on pane `over.pane`'s body, on a path that exists or an id: opens
/// it with the link modifier, else leaves that to its [`release`].
fn press(app: &mut Tern, over: Over, button: PointerButton, mods: Modifiers, clicks: u32) {
	let held = link_mod(mods);
	let confirming = std::mem::take(&mut app.links.confirming);
	if button != PointerButton::Primary || !(held || over.plain) || (clicks > 1 && !confirming) {
		return;
	}
	aim(app, over, held);
	if confirming {
		let t = &app.links.target;
		app.links
			.armed
			.take_if(|open| t.pane != Some(open.pane) || !open.goal.is(t) || mods.alt != open.beside);
		return;
	}
	let links = &app.links;
	let t = &links.target;
	if t.pane != Some(over.pane) {
		return;
	}
	let goal = if let Some(place) = t.place {
		app.links.armed = None;
		if held {
			place.go(app);
			return;
		}
		Goal::Place(place)
	} else {
		let file = FileRef { host: t.host, path: t.path.clone() };
		let (line, col) = (t.line, t.col);
		app.links.armed = None;
		if held && let Some(kind) = app.links.exists.get(file.host, &file.path) {
			open_path(app, over.pane, file, (line, col), kind, mods.alt);
			return;
		}
		let fallback = ask_token(app, over, file.host, held);
		Goal::Path(Candidates { path: Destination { file, line, col }, fallback })
	};
	let from = if held { app.ui.now } else { f64::INFINITY };
	app.links.armed = Some(PendingOpen {
		plain: !held,
		from,
		until: from + ARM_MS,
		swiping: false,
		pane: over.pane,
		goal,
		beside: mods.alt,
	});
}

/// The shorter path under the pointer while a wider one is being checked,
/// asked about too.
fn ask_token(app: &mut Tern, over: Over, host: HostId, held: bool) -> Option<Destination> {
	// Both requests share the click deadline. Ask in parallel, but
	// never let a faster token answer override the wider path.
	let i = app.links.target.token?;
	let row = app.ui.state::<Row>(over.body)?;
	let cwd = &app.session.pane(over.pane)?.dir.path;
	let home = host_home(host, &mut app.links.home);
	let token = token_destination(row, i, !held, host, cwd, home, &mut app.links.written)?;
	let file = &token.file;
	app.links
		.exists
		.ask(file.host, &file.path, |_| app.files.stat(file));
	Some(token)
}

/// The press ended (`kept`: as a click may): one on a path without the link
/// modifier opens it once the time for a double click's second press is over,
/// unless the press dragged a selection.
fn release(app: &mut Tern, body: NodeId, kept: bool) {
	let Some(open) = app.links.armed.take_if(|open| open.from.is_infinite()) else {
		return;
	};
	let clicked = kept
		&& app
			.session
			.pane(open.pane)
			.and_then(|pane| pane.term.as_ref().or(pane.ended.as_ref()))
			.is_some_and(|term| !term.screen().has_selection());
	if !clicked {
		return;
	}
	// Counted from the release, not the press: a second press at the last
	// moment still arrives first.
	arm_after_click(app, body, open);
}

fn arm_after_click(app: &mut Tern, owner: NodeId, mut open: PendingOpen) {
	let wait = stencil_platform::double_click_time().as_secs_f64() * 1000.0;
	open.from = app.ui.now + wait;
	open.until = open.from + ARM_MS;
	app.links.armed = Some(open);
	app.ui
		.after_for(owner, wait, |doc| super::defer_tracked(doc, answered));
}

/// Resolves a Raw output hit on the command's host and waits for the file
/// checks through the same gate as grid clicks.
pub(super) fn open_output_path(
	app: &mut Tern,
	pane: u64,
	cwd: Option<&Path>,
	paths: OutputPaths,
	mods: Modifiers,
	owner: NodeId,
) {
	// Both clicks can reach the surface before its output queue is drained.
	if !mods.primary && tern_surface::view::click_selected(&app.ui) {
		return;
	}
	let Some(origin) = app.session.pane(pane).filter(|p| p.dir.host.is_none()) else {
		return;
	};
	let host = hosts::host_of(pane);
	let cwd = cwd.unwrap_or(&origin.dir.path);
	let home = host_home(host, &mut app.links.home);
	let resolve = |candidate: OutputPath| {
		let mut path = PathBuf::new();
		pathlink::resolve_in(&mut path, host, &candidate.written, cwd, home);
		let (line, col) = candidate.position;
		let line = line.map(|first| LineRange::new(first, candidate.end.unwrap_or(first)));
		Destination { file: FileRef { host, path }, line, col }
	};
	let from = app.ui.now;
	let path = resolve(paths.first);
	let fallback = paths.fallback.map(resolve);
	#[cfg(native)]
	if !app.links.exists.started() {
		app.links
			.exists
			.start(app.session.waker_for(Capability::Termlinks));
	}
	app.links.exists.forget_missing();
	for destination in std::iter::once(&path).chain(fallback.as_ref()) {
		let file = &destination.file;
		app.links
			.exists
			.ask(host, &file.path, |_| app.files.stat(file));
	}
	let open = PendingOpen {
		plain: !mods.primary,
		from,
		until: from + ARM_MS,
		swiping: false,
		pane,
		goal: Goal::Path(Candidates { path, fallback }),
		beside: mods.alt,
	};
	if open.plain {
		arm_after_click(app, owner, open);
	} else {
		app.links.armed = Some(open);
		answered(app);
	}
}

/// Opens `file`, linked in pane `pane`, as ⌘-click does: a file in a file
/// block at the lines and column given (`beside`: a split beside the pane),
/// a directory in the Files pane.
pub(super) fn open_path(
	app: &mut Tern,
	pane: u64,
	file: FileRef,
	(line, col): (Option<LineRange>, Option<u32>),
	kind: Kind,
	beside: bool,
) {
	match kind {
		Kind::File => file::look_up(app, file, move |app, file, _| {
			app.session.focus(pane);
			// A plugin may handle the open without rendering the focus change.
			app.edited();
			let how = if beside {
				Where::Beside
			} else {
				Where::Default
			};
			file::open_found(app, Open { file, line, col, how }, |_, _| {});
		}),
		Kind::Dir => super::files::open_dir(app, &file),
		Kind::Missing => {},
	}
}

fn underline(ui: &mut Document, body: NodeId, active: bool) {
	ui!(retain ui, body => <div class="tn-link" class:on={active} aria-hidden="true"/>);
	ui.toggle_class(body, "link", active);
	if !active {
		ui.remove_attr(body, "title");
	}
}

fn hover(app: &mut Tern, next: Option<Over>) {
	if let Some(old) = app.links.over
		&& next.is_none_or(|o| o.body != old.body)
	{
		clear(app, old);
	}
	app.links.over = next;
}

fn clear(app: &mut Tern, over: Over) {
	app.links.target.pane = None;
	if app.ui.contains(over.body) && app.ui.has_class(over.body, "link") {
		underline(&mut app.ui, over.body, false);
		if let Some(handle) = app.stage.grid_handle(over.pane) {
			handle.with_grid(&mut app.ui, |grid, ui| grid.set_links(ui, &[]));
		}
	}
}

/// The grid owns the painted cells. A fresh hit test also tracks layout-only
/// changes such as a split moving underneath a stationary pointer.
fn update(app: &mut Tern) {
	let Some(over) = app.links.over else { return };
	if !app.ui.contains(over.body) {
		hover(app, None);
		return;
	}
	let plain = over.plain && app.session.settings.link_click == LinkClick::Click && !phone::on(app);
	if !(app.links.held || plain) || !over.cells || find(app, over).is_none() {
		clear(app, over);
		return;
	}
	let Tern { stage, links, ui, session, files, .. } = app;
	let t = &links.target;
	match (t.place, links.exists.get(t.host, &t.path)) {
		(Some(_), _) | (None, Some(Kind::File | Kind::Dir)) => {
			let Some(handle) = stage.grid_handle(over.pane) else {
				return;
			};
			let mut cells = [(0, 0, 0); MAX_ROWS as usize];
			let mut count = 0;
			let width = u32::from(t.width);
			let mut at = t.start;
			while at < t.end {
				let (row, col) = (at / width, at % width);
				let stop = t.end.min((row + 1) * width);
				cells[count] = (t.row + row as u16, col as u16, (stop - at) as u16);
				count += 1;
				at = stop;
			}
			handle.with_grid(ui, |grid, ui| grid.set_links(ui, &cells[..count]));
			underline(ui, over.body, true);
			let title = &mut links.title;
			title.clear();
			if let Some(place) = t.place {
				title.push_str(&place.title(session));
			} else {
				let _ = write!(title, "{}", t.path.display());
			}
			if let Some(line) = t.line {
				let _ = write!(title, ":{line}");
				if let Some(col) = t.col {
					let _ = write!(title, ":{col}");
				}
			}
			ui.patch_attr(over.body, "title", title.as_str());
		},
		(None, kind) => {
			if kind.is_none() {
				#[cfg(native)]
				if !links.exists.started() {
					links.exists.start(session.waker_for(Capability::Termlinks));
				}
				let host = t.host;
				links
					.exists
					.ask(host, &t.path, |path| files.stat(&FileRef { host, path: path.to_path_buf() }));
			}
			if ui.has_class(over.body, "link") {
				underline(ui, over.body, false);
				if let Some(handle) = stage.grid_handle(over.pane) {
					handle.with_grid(ui, |grid, ui| grid.set_links(ui, &[]));
				}
			}
		},
	}
}

/// The path or id under the pointer, into the target. The parser's scratch
/// is cached on this body, not the last visual location.
fn find(app: &mut Tern, over: Over) -> Option<()> {
	let Tern { ui, stage, session, links, .. } = app;
	let handle = stage.grid_handle(over.pane)?;
	let pane = session.pane(over.pane)?;
	// A directory on yet another machine (ssh from the pane): nothing
	// here can reach its files.
	if pane.dir.host.is_some() {
		return None;
	}
	let host = hosts::host_of(pane.id);
	let term = pane.term.as_ref().or(pane.ended.as_ref())?;
	let screen = term.screen();
	let (row, col) = handle
		.with_grid(ui, |grid, ui| grid.cell_hit(ui, term, over.x, over.y))
		.flatten()?;
	// A URL (plain or OSC 8) is the grid's to open.
	if screen.url_at(row, col).is_some() {
		return None;
	}
	// A plain click is the program's, or moves the caret in the command.
	let plain = !links.held;
	if plain && (screen.mouse_reporting() || screen.input_distance((row, col)).is_some()) {
		return None;
	}
	let (first, rows) = wrapped_span(screen, row);
	let width = screen.cols();
	ui.memo::<Row, _>(over.body, (screen.version(), screen.display_offset(), first), |ui, body| {
		if ui.state::<Row>(body).is_none() {
			ui.set_state(body, Row::default());
		}
		ui.state_mut::<Row>(body).unwrap().read(screen, first, rows);
	});
	let text = ui.state::<Row>(over.body)?;
	let i = text.index(u32::from(row - first) * u32::from(width) + u32::from(col))?;
	let t = &mut links.target;
	t.plain = plain;
	let id = jump::id_at(&text.chars, i)
		.and_then(|(span, id)| Some((span, Place::live(session, host, id)?)));
	let span = if let Some((span, place)) = id {
		t.place = Some(place);
		(t.line, t.col, t.token) = (None, None, None);
		span
	} else {
		let home = host_home(host, &mut links.home);
		t.place = None;
		let link =
			t.locate(text, i, host, &pane.dir.path, home, &mut links.written, &links.exists)?;
		(t.line, t.col) = (lines(&link), link.col);
		link.span
	};
	t.pane = Some(over.pane);
	t.row = first;
	t.width = width;
	t.start = text.cells[span.start];
	t.end = text.cells[span.end];
	t.host = host;
	Some(())
}

/// The lines the position written with `found` names.
fn lines(found: &Found) -> Option<LineRange> {
	let first = found.line?;
	Some(LineRange::new(first, found.end.unwrap_or(first)))
}

/// Another machine's `~` stays as written: its hub expands it.
fn host_home(host: HostId, home: &mut Option<PathBuf>) -> &Path {
	if hosts::on_this_machine(host) {
		home.get_or_insert_with(crate::session::home_dir).as_path()
	} else {
		Path::new("~")
	}
}

fn token_destination(
	row: &Row,
	i: usize,
	plain: bool,
	host: HostId,
	cwd: &Path,
	home: &Path,
	written: &mut String,
) -> Option<Destination> {
	let token = row.token(i, plain)?;
	let line = lines(&token);
	let mut path = PathBuf::new();
	written.clear();
	written.extend(&row.chars[token.path]);
	pathlink::resolve_in(&mut path, host, written, cwd, home);
	Some(Destination { file: FileRef { host, path }, line, col: token.col })
}

impl Target {
	/// Moving straight from one path to another also ends a hover.
	fn span(&self) -> Option<(u64, u16, u32, u32)> {
		self.pane.map(|pane| (pane, self.row, self.start, self.end))
	}

	/// Pending is not missing: a click must wait for the wider path even if
	/// the pointer leaves the row before the answer arrives.
	fn locate(
		&mut self,
		text: &Row,
		i: usize,
		host: HostId,
		cwd: &Path,
		home: &Path,
		written: &mut String,
		exists: &pathlink::Exists,
	) -> Option<Found> {
		let mut resolve = |path: &mut PathBuf, link: &Found| {
			written.clear();
			written.extend(&text.chars[link.path.clone()]);
			pathlink::resolve_in(path, host, written, cwd, home);
		};
		self.token = None;
		let mut missing = None;
		if let Some(wider) = expanded(&text.chars).find(|f| f.span.contains(&i)) {
			resolve(&mut self.path, &wider);
			match exists.get(host, &self.path) {
				Some(Kind::Missing) => missing = Some(wider),
				Some(_) => return Some(wider),
				None => {
					self.token = Some(i);
					return Some(wider);
				},
			}
		}
		let Some(token) = text.token(i, self.plain) else {
			// Keep the missing span until `left`, even without a narrower token.
			return missing;
		};
		resolve(&mut self.path, &token);
		Some(token)
	}
}

/// The visible rows of the line visible row `row` is on, joining rows the
/// terminal autowrapped: the first and how many (at most [`MAX_ROWS`]).
fn wrapped_span(screen: &Screen, row: u16) -> (u16, u16) {
	let mut first = row;
	while first > 0 && row - first + 1 < MAX_ROWS && screen.wrapped(first - 1) {
		first -= 1;
	}
	let mut last = row;
	while last + 1 < screen.rows() && last - first + 1 < MAX_ROWS && screen.wrapped(last) {
		last += 1;
	}
	(first, last - first + 1)
}

/// Whether a check is under way for the link under the pointer, or for a
/// path the phone would mark (scenarios wait for the answers).
pub fn pending(app: &Tern) -> bool {
	let links = &app.links;
	let t = &links.target;
	(t.pane.is_some() && t.place.is_none() && links.exists.get(t.host, &t.path).is_none())
		|| links
			.armed
			.as_ref()
			.is_some_and(|open| !open.swiping && (open.from..=open.until).contains(&app.ui.now))
		|| app.stage.grid_handles().any(|(_, root, _)| {
			marks_layer(&app.ui, root)
				.and_then(|layer| app.ui.state::<PaneMarks>(layer))
				.is_some_and(|m| m.waiting)
		})
}

/// The link under the pointer for the `state` JSON: its pane, path (or the
/// session id of the pane or tab it names), position, what it names and
/// whether it is underlined.
pub fn state(app: &Tern) -> Value {
	let links = &app.links;
	let t = &links.target;
	let Some(pane) = t.pane else {
		return Value::Null;
	};
	let width = u32::from(t.width).max(1);
	let (path, id, kind) = match t.place {
		Some(Place::Pane(id)) => (None, Some(id), Some(String::from("pane"))),
		Some(Place::Tab(id)) => (None, Some(id), Some(String::from("tab"))),
		None => {
			let kind = links.exists.get(t.host, &t.path);
			(Some(t.path.to_string_lossy()), None, kind.map(|k| format!("{k:?}").to_lowercase()))
		},
	};
	json!({
		"pane": pane,
		"row": u32::from(t.row) + t.start / width,
		"from": t.start % width,
		"cols": t.end - t.start,
		"rows": (t.end.max(t.start + 1) - 1) / width - t.start / width + 1,
		"path": path,
		"id": id,
		"line": t.line.map(|lines| lines.first),
		"col": t.col,
		"host": t.host,
		"kind": kind,
		"underlined": links.over.is_some_and(|o| app.ui.contains(o.body) && app.ui.has_class(o.body, "link")),
	})
}

impl PaneMarks {
	/// The mark under viewport point (`x`, `y`), give or take [`SLOP`].
	fn at(&self, x: f32, y: f32) -> Option<usize> {
		self
			.segs
			.iter()
			.find(|(_, r)| {
				r.x - SLOP <= x && x < r.x + r.w + SLOP && r.y - SLOP <= y && y < r.y + r.h + SLOP
			})
			.map(|&(k, _)| k)
	}

	/// The viewport rect around mark `k`'s cells, all rows of it.
	fn rect(&self, k: usize) -> Option<Rect> {
		self
			.segs
			.iter()
			.filter(|(m, _)| *m == k)
			.map(|&(_, r)| r)
			.reduce(|a, b| a.union(&b))
	}

	/// Marks mark `k` (or none) as the one a finger is on: its underline
	/// brightens.
	fn press(&mut self, ui: &mut Document, layer: NodeId, k: Option<usize>) {
		self.pressed = k;
		for (i, &(m, _)) in self.segs.iter().enumerate() {
			if let Some(seg) = ui.children(layer).get(i).copied() {
				ui.toggle_class(seg, "down", k == Some(m));
			}
		}
	}

	/// Places an underline under every mark whose path exists, every id that
	/// is `live` and every URL, a segment per row it covers; notes whether a
	/// path is still being checked.
	fn place(
		&mut self,
		ui: &mut Document,
		grid: &Grid,
		exists: &pathlink::Exists,
		live: impl Fn(u64) -> bool,
		offset: usize,
	) {
		self.segs.clear();
		self.waiting = false;
		for (k, mark) in self.marks.iter().enumerate() {
			if !mark.eligible(&self.marks, exists) {
				continue;
			}
			match &mark.link {
				Link::Path { file, .. } => match exists.get(file.host, &file.path) {
					Some(Kind::File | Kind::Dir) => {},
					Some(Kind::Missing) => continue,
					None => {
						self.waiting = true;
						continue;
					},
				},
				Link::Id(id) if !live(*id) => continue,
				Link::Id(_) | Link::Url { .. } => {},
			}
			let width = u32::from(mark.width.max(1));
			let mut at = mark.start;
			while at < mark.end {
				let (row, col) = (at / width, at % width);
				let stop = mark.end.min((row + 1) * width);
				let Some(row) = u16::try_from(row)
					.ok()
					.and_then(|r| mark.row.checked_add(r))
				else {
					break;
				};
				// A row a chat, a block or the dock stands over gets no mark:
				// its text doesn't show.
				if grid.row_shows(ui, row, offset)
					&& let Some(r) = cells(ui, grid, row, col, stop - at)
				{
					self.segs.push((k, r));
				}
				at = stop;
			}
		}
		if self.pressed.is_some_and(|k| k >= self.marks.len()) {
			self.pressed = None;
		}
	}
}

/// The viewport rect of `cols` cells from column `col` of visible row `row`.
fn cells(ui: &mut Document, grid: &Grid, row: u16, col: u32, cols: u32) -> Option<Rect> {
	grid.cell_rect(ui, row, u16::try_from(col).ok()?, u16::try_from(cols).ok()?)
}

/// Marks in this pane are released with their grid. A stage can also move
/// a pane without replacing it, so no window-side registry is needed.
fn body_of(ui: &Document, root: NodeId) -> Option<NodeId> {
	ui.children(root)
		.iter()
		.copied()
		.find(|&n| ui.has_class(n, "tn-body"))
}

fn marks_layer(ui: &Document, root: NodeId) -> Option<NodeId> {
	let body = body_of(ui, root)?;
	ui.children(body)
		.iter()
		.copied()
		.find(|&n| ui.has_class(n, "tn-marks"))
}

fn layer_of(app: &Tern, pane: u64) -> Option<NodeId> {
	marks_layer(&app.ui, app.stage.pane_root(pane)?)
}

/// Lay out the visible links after the grid follows its viewport. Parsing
/// depends only on terminal text and scrolling, not on this frame's geometry.
pub fn fit(app: &mut Tern) {
	if !phone::on(app) {
		update(app);
		return;
	}
	let Tern { stage, ui, session, links, files, .. } = app;
	let mut any_marks = false;
	for (id, root, handle) in stage.grid_handles() {
		let Some(body) = body_of(ui, root) else {
			continue;
		};
		let b = ui.rect_now(body).raw();
		let vp = ui.viewport;
		let visible =
			b.w > 0.0 && b.h > 0.0 && b.x < vp.w && b.y < vp.h && b.x + b.w > 0.0 && b.y + b.h > 0.0;
		let target = session.pane(id).filter(|_| visible).and_then(|pane| {
			let screen = pane.term.as_ref().or(pane.ended.as_ref())?.screen();
			marked(screen).then_some((pane, screen))
		});
		let Some((pane, screen)) = target else {
			if let Some(layer) = marks_layer(ui, root) {
				ui.remove(layer);
			}
			continue;
		};
		any_marks = true;
		let layer = ui!(retain ui, body => <div class="tn-marks" aria-hidden="true"/>);
		if ui.state::<PaneMarks>(layer).is_none() {
			super::path_preview::attach(ui, layer);
			ui.set_state(layer, PaneMarks::default());
		}
		let mut m = std::mem::take(ui.state_mut::<PaneMarks>(layer).unwrap());
		let host = hosts::host_of(id);
		let home = host_home(host, &mut links.home);
		let cwd = pane.dir.host.is_none().then_some(pane.dir.path.as_path());
		let offset = screen.display_offset();
		let parsed =
			ui.memo::<PaneMarks, _>(layer, (screen.version(), offset, cwd.is_some()), |_, _| {
				scan(&mut m.marks, &mut links.line, &mut links.written, screen, host, cwd, home);
			});
		// An OSC 7 change can leave every run unchanged. Re-resolve the
		// parsed paths without scanning any rows or re-reading URLs.
		if let Some(cwd) = cwd
			&& m.cwd != cwd
		{
			if !parsed {
				for mark in &mut m.marks {
					if let Link::Path { file, written, .. } = &mut mark.link {
						pathlink::resolve_in(&mut file.path, host, written, cwd, home);
					}
				}
			}
			m.cwd.clone_from(&pane.dir.path);
		}
		for mark in &m.marks {
			if mark.eligible(&m.marks, &links.exists)
				&& let Link::Path { file, .. } = &mark.link
				&& links.exists.get(host, &file.path).is_none()
			{
				#[cfg(native)]
				if !links.exists.started() {
					links.exists.start(session.waker_for(Capability::Termlinks));
				}
				links.exists.ask(host, &file.path, |path| {
					files.stat(&FileRef { host, path: path.to_path_buf() })
				});
			}
		}
		if !m.marks.is_empty() || parsed {
			let live = |id| Place::live(session, host, id).is_some();
			handle.with_grid(ui, |grid, ui| m.place(ui, grid, &links.exists, live, offset));
			segments(ui, layer, b, &m);
		}
		ui.set_state(layer, m);
	}
	links.has_marks = any_marks;
}

/// One retained segment per occupied row of a mark. Geometry is expressed
/// relative to the body; hit testing stays in viewport coordinates.
fn segments(ui: &mut Document, layer: NodeId, body: Rect, marks: &PaneMarks) {
	let patch = |ui: &mut Document, node, _: &(u16, u32, usize), &(k, r): &(usize, Rect)| {
		ui!(patch ui, node =>
			<span class:url={matches!(marks.marks[k].link, Link::Url { .. })}
				class:down={marks.pressed == Some(k)}/>
		);
		ui.style(node)
			.set(P::Left, r.x - body.x)
			.set(P::Top, r.y - body.y + r.h * (1.0 - UNDERLINE_LIFT))
			.set(P::Width, r.w);
	};
	let mut previous = None;
	let mut line = 0;
	ui.reconcile_children(
		layer,
		marks.segs.iter().map(|&(k, r)| {
			line = if previous == Some(k) { line + 1 } else { 0 };
			previous = Some(k);
			let mark = &marks.marks[k];
			(layer, (mark.row, mark.start, line), (k, r))
		}),
		|ui, parent, key, r| {
			let node = ui.create(Tag::Span);
			ui.append(parent, node);
			patch(ui, node, key, r);
			node
		},
		patch,
	);
}

/// Whether the phone marks the links in `screen`'s rows: not for a
/// full-screen program or one that takes the mouse, nor while a surface
/// stands over the grid (a screen surface covering the pane, a live inline
/// one owning it: a chat's transcript and composer show where the rows'
/// text would).
fn marked(screen: &Screen) -> bool {
	!screen.alt_screen()
		&& !screen.mouse_reporting()
		&& screen.surfaces().live().is_none_or(|s| {
			s.mode() != SurfaceMode::Screen
				&& !(s.mode() == SurfaceMode::Inline && s.state() == SurfaceState::Live)
		})
}

impl Mark {
	fn eligible(&self, marks: &[Self], exists: &pathlink::Exists) -> bool {
		let Some(k) = self.wider else { return true };
		let Link::Path { file, .. } = &marks[k].link else {
			return false;
		};
		exists.get(file.host, &file.path) == Some(Kind::Missing)
	}
}

/// Reads `screen`'s visible rows into `out`: each URL, and each
/// path (resolved against `cwd` and `home` on `host`) that is [`explicit`]
/// or quoted and each number that may be an id (neither without `cwd`). At
/// most [`MAX_MARKS`].
fn scan(
	out: &mut Vec<Mark>,
	line: &mut Row,
	written: &mut String,
	screen: &Screen,
	host: HostId,
	cwd: Option<&Path>,
	home: &Path,
) {
	out.clear();
	let rows = screen.rows();
	let width = u32::from(screen.cols().max(1));
	let mut r = 0;
	// A wider path and the tokens it replaces share capacity. Paths with
	// no original token use only the slots left after scanning.
	let mut limit = MAX_MARKS;
	let mut extra = Vec::new();
	// Most long numbers are timestamps and the like: what may be ids gets
	// only the slots every path left.
	let mut ids = Vec::new();
	while r < rows && out.len() < limit {
		let mut last = r;
		while last + 1 < rows && last - r + 1 < MAX_ROWS && screen.wrapped(last) {
			last += 1;
		}
		line.read(screen, r, last - r + 1);
		let chars = &line.chars;
		let cells = &line.cells;
		let mark = |start: usize, end: usize, link: Link| Mark {
			row: r,
			width: screen.cols(),
			start: cells[start],
			end: cells[end],
			wider: None,
			link,
		};
		let url_at = |at: usize| {
			let cell = cells[at];
			let row = r.checked_add(u16::try_from(cell / width).ok()?)?;
			screen.url_at(row, u16::try_from(cell % width).ok()?)
		};
		// URLs first: what they hold is no path.
		let urls = out.len();
		let mut j = 0;
		while j < chars.len() && out.len() < limit {
			if !chars[j..].starts_with(&[':', '/', '/']) {
				// A URL written without a scheme starts a word; the screen
				// tells which are (and opens them with the `http://` it adds).
				if (j == 0 || !chars[j - 1].is_alphanumeric())
					&& chars[j].is_ascii_alphanumeric()
					&& let Some(url) = url_at(j).filter(|u| !u.hyperlink)
					&& let Some(text) = url.url.strip_prefix("http://")
				{
					// Its cells are the text matched, not the URL's length; a
					// URL the screen continued past this line ends with it.
					let n = chars[j..]
						.iter()
						.zip(text.chars())
						.take_while(|&(&a, b)| a == b)
						.count();
					if n > 0 && (n == text.chars().count() || j + n == chars.len()) {
						out.push(mark(j, j + n, Link::Url { url: url.url, hyperlink: false }));
						j += n;
						continue;
					}
				}
				j += 1;
				continue;
			}
			let mut s = j;
			while s > 0
				&& (chars[s - 1].is_ascii_alphanumeric() || matches!(chars[s - 1], '+' | '-' | '.'))
			{
				s -= 1;
			}
			let url = (s < j).then(|| url_at(s)).flatten();
			let Some(url) = url else {
				j += 3;
				continue;
			};
			let end = (s + url.url.chars().count()).clamp(j + 3, chars.len());
			out.push(mark(s, end, Link::Url { url: url.url, hyperlink: url.hyperlink }));
			j = end;
		}
		let Some(cwd) = cwd else {
			r = last + 1;
			continue;
		};
		let mut path_mark = |found: Found| {
			let line = lines(&found);
			written.clear();
			written.extend(&chars[found.path]);
			let mut path = PathBuf::new();
			pathlink::resolve_in(&mut path, host, written, cwd, home);
			let link = Link::Path {
				file: FileRef { host, path },
				written: written.clone(),
				line,
				col: found.col,
			};
			mark(found.span.start, found.span.end, link)
		};
		let paths = out.len();
		ids.extend(
			jump::ids(chars)
				.map(|(span, id)| mark(span.start, span.end, Link::Id(id)))
				.filter(|id| {
					out[urls..]
						.iter()
						.all(|url| url.end <= id.start || id.end <= url.start)
				})
				.take(MAX_MARKS - ids.len()),
		);
		let mut i = 0;
		while i < chars.len() && out.len() < limit {
			if breaks(chars[i]) {
				i += 1;
				continue;
			}
			if let Some(url) = out[urls..paths].iter().find(|u| {
				let at = cells[i];
				u.start <= at && at < u.end
			}) {
				let end = url.end;
				while i < chars.len() && cells[i] < end {
					i += 1;
				}
				continue;
			}
			let Some(found) = at(chars, i) else {
				while i < chars.len() && !breaks(chars[i]) {
					i += 1;
				}
				continue;
			};
			i = found.span.end;
			if explicit(chars, &found) {
				out.push(path_mark(found));
			}
		}
		let end = out.len();
		let mut token = paths;
		for found in expanded(chars) {
			let start = cells[found.span.start];
			let stop = cells[found.span.end];
			if out[urls..paths]
				.iter()
				.any(|url| url.start < stop && start < url.end)
			{
				continue;
			}
			while token < end && out[token].start < start {
				token += 1;
			}
			if token < end && out[token].start < stop {
				let parent = out.len();
				while token < end && out[token].start < stop {
					out[token].wider = Some(parent);
					token += 1;
				}
				out.push(path_mark(found));
				limit += 1;
			} else if extra.len() < limit - out.len() {
				extra.push(path_mark(found));
			}
		}
		r = last + 1;
	}
	out.extend(extra.into_iter().take(limit - out.len()));
	out.extend(ids.into_iter().take(limit - out.len()));
}

/// A finger landed at (`x`, `y`) on pane `pane`'s body: the mark under it
/// brightens.
fn touch_down(app: &mut Tern, pane: u64, x: f32, y: f32) {
	let Some(layer) = layer_of(app, pane) else {
		return;
	};
	if let Some(mut m) = app.ui.take_state::<PaneMarks>(layer) {
		let k = m.at(x, y);
		m.press(&mut app.ui, layer, k);
		app.ui.set_state(layer, m);
	}
}

/// The finger lifted (`kept`: as a tap may, the click to come opens the
/// mark) or panned away: the underline dims back.
fn lift(app: &mut Tern, pane: u64, kept: bool) {
	let Some(layer) = layer_of(app, pane) else {
		return;
	};
	if let Some(mut m) = app.ui.take_state::<PaneMarks>(layer) {
		if let Some(k) = m.pressed {
			m.press(&mut app.ui, layer, None);
			if kept {
				m.pressed = Some(k);
			}
		}
		app.ui.set_state(layer, m);
	}
}

/// A tap on pane `pane`'s body: on the mark the finger went down on, opens
/// it.
fn tap(app: &mut Tern, pane: u64, x: f32, y: f32) {
	let Some(layer) = layer_of(app, pane) else {
		return;
	};
	let Some(m) = app.ui.state_mut::<PaneMarks>(layer) else {
		return;
	};
	let Some(k) = m.pressed.take() else {
		return;
	};
	if m.at(x, y) != Some(k) {
		return;
	}
	let link = m.marks[k].link.clone();
	open_link(app, pane, &link);
}

/// Opens `link`, marked in pane `pane`: a path or an id as ⌘-click does, a
/// URL as the grid does (an OSC 8 one after [`super::ask::hyperlink`]).
pub(super) fn open_link(app: &mut Tern, pane: u64, link: &Link) {
	match link {
		Link::Path { file, line, col, .. } => {
			let kind = kind(app, file).unwrap_or(Kind::File);
			open_path(app, pane, file.clone(), (*line, *col), kind, false);
		},
		Link::Url { url, hyperlink: true } => {
			super::open_hyperlink(app, pane, url, Modifiers::default())
		},
		Link::Url { url, hyperlink: false } => super::open_url(app, pane, url, Modifiers::default()),
		Link::Id(id) => {
			if let Some(place) = Place::live(&app.session, hosts::host_of(pane), *id) {
				place.go(app);
			}
		},
	}
}

/// What `file` names, when known.
pub(super) fn kind(app: &Tern, file: &FileRef) -> Option<Kind> {
	app.links.exists.get(file.host, &file.path)
}

/// The middle of the first underline of the first link the phone marks in
/// pane `id` whose path (as written), URL or id holds `text` (scenarios
/// hold it).
pub fn mark_point(app: &Tern, id: u64, text: &str) -> Option<Vec2> {
	let m = app.ui.state::<PaneMarks>(layer_of(app, id)?)?;
	m.segs.iter().find_map(|&(k, r)| {
		let found = match &m.marks[k].link {
			Link::Path { written, .. } => written.contains(text),
			Link::Url { url, .. } => url.contains(text),
			Link::Id(id) => id.to_string().contains(text),
		};
		found.then_some(r.center())
	})
}

/// Whether the phone marks a link it can preview at viewport point (`x`,
/// `y`) of the grid rooted at `grid`, as [`held`] finds it: read while a
/// long press is dispatched, before the grid selects the word there (as it
/// does an id, to copy it).
pub(super) fn marked_at(doc: &Document, grid: NodeId, x: f32, y: f32) -> bool {
	doc.closest(grid, ".tn-pane")
		.and_then(|pane| marks_layer(doc, pane))
		.and_then(|layer| doc.state::<PaneMarks>(layer))
		.is_some_and(|m| {
			m.at(x, y)
				.is_some_and(|k| !matches!(m.marks[k].link, Link::Id(_)))
		})
}

/// The link the phone marks under viewport point (`x`, `y`) of pane `id`,
/// and the viewport rect around its cells; the finger's press on it ends.
pub fn held(app: &mut Tern, id: u64, x: f32, y: f32) -> Option<(Link, Rect)> {
	let layer = layer_of(app, id)?;
	let mut m = app.ui.take_state::<PaneMarks>(layer)?;
	m.press(&mut app.ui, layer, None);
	let hit = m
		.at(x, y)
		.and_then(|k| Some((m.marks[k].link.clone(), m.rect(k)?)));
	app.ui.set_state(layer, m);
	hit
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The URL marks [`scan`] finds on a 30×3 screen showing `text`: their
	/// first and after-last cells and URLs.
	fn urls(text: &str) -> Vec<(u32, u32, String)> {
		let mut screen = Screen::new(30, 3);
		screen.feed(text.as_bytes());
		scanned(&screen)
			.into_iter()
			.filter_map(|m| match m.link {
				Link::Url { url, .. } => Some((m.start, m.end, url)),
				Link::Path { .. } | Link::Id(_) => None,
			})
			.collect()
	}

	/// The marks the phone draws over `screen`'s rows, as [`fit`]
	/// reads them.
	fn scanned(screen: &Screen) -> Vec<Mark> {
		let mut out = Vec::new();
		if !marked(screen) {
			return out;
		}
		let (mut line, mut written) = (Row::default(), String::new());
		scan(&mut out, &mut line, &mut written, screen, hosts::LOCAL, None, Path::new("/"));
		out
	}

	#[test]
	fn quoted_diagnostic_falls_back_on_desktop_and_phone() {
		let message = r#"error: "cannot open ./src/main.rs""#;
		let mut screen = Screen::new(80, 1);
		screen.feed(message.as_bytes());
		let mut row = Row::default();
		let host = 3;
		let cwd = Path::new("/project");
		let mut written = String::new();
		let mut marks = Vec::new();
		scan(&mut marks, &mut row, &mut written, &screen, host, Some(cwd), cwd);
		let i = message.find("main").unwrap();
		let mut target = Target::default();
		let mut exists = pathlink::Exists::default();
		let locate = |target: &mut Target, exists: &pathlink::Exists| {
			target
				.locate(&row, i, host, cwd, cwd, &mut String::new(), exists)
				.unwrap()
		};
		let wide = locate(&mut target, &exists);
		let mut click = Candidates {
			path:     Destination {
				file: FileRef { host, path: target.path.clone() },
				line: lines(&wide),
				col:  wide.col,
			},
			fallback: token_destination(
				&row,
				target.token.unwrap(),
				false,
				host,
				cwd,
				cwd,
				&mut written,
			),
		};
		let token = cwd.join("src").join("main.rs");
		let visible = |exists: &pathlink::Exists| {
			marks
				.iter()
				.filter(|m| m.eligible(&marks, exists))
				.filter_map(|m| {
					let Link::Path { file, .. } = &m.link else {
						return None;
					};
					(exists.get(host, &file.path) == Some(Kind::File)).then_some((m.start, m.end))
				})
				.collect::<Vec<_>>()
		};
		exists.ask(host, &token, |_| 1);
		assert!(exists.answer(1, Kind::File));
		assert!(visible(&exists).is_empty());
		assert_eq!(click.resolve(&exists), None);
		exists.ask(host, &target.path, |_| 2);
		assert!(exists.answer(2, Kind::Missing));
		assert_eq!(click.resolve(&exists), Some(Kind::File));
		assert_eq!(click.path.file.path, token);
		let narrow = locate(&mut target, &exists);
		assert_eq!(target.path, token);
		assert_eq!(visible(&exists), [(narrow.span.start as u32, narrow.span.end as u32)]);
		exists.forget();
		exists.ask(host, &token, |_| 3);
		assert!(exists.answer(3, Kind::File));
		locate(&mut target, &exists);
		exists.ask(host, &target.path, |_| 4);
		assert!(exists.answer(4, Kind::File));
		assert_eq!(locate(&mut target, &exists), wide);
		assert_eq!(visible(&exists), [(wide.span.start as u32, wide.span.end as u32)]);

		// The wide candidate can also answer before the original token.
		exists.forget();
		locate(&mut target, &exists);
		click.path.file.path.clone_from(&target.path);
		click.fallback = token_destination(&row, i, false, host, cwd, cwd, &mut written);
		exists.ask(host, &target.path, |_| 5);
		exists.ask(host, &token, |_| 6);
		assert!(exists.answer(5, Kind::Missing));
		assert_eq!(click.resolve(&exists), None);
		assert!(exists.answer(6, Kind::Missing));
		assert_eq!(click.resolve(&exists), Some(Kind::Missing));
		assert!(visible(&exists).is_empty());
	}

	#[test]
	fn unquoted_spaced_path_is_one_desktop_target_and_phone_mark() {
		let path = "/project/My Docs/notes.txt";
		let text = format!("See {path}:3:2 for details");
		let mut screen = Screen::new(80, 1);
		screen.feed(text.as_bytes());
		let mut row = Row::default();
		let host = 3;
		let cwd = Path::new("/project");
		let mut written = String::new();
		let mut marks = Vec::new();
		scan(&mut marks, &mut row, &mut written, &screen, host, Some(cwd), cwd);
		let mut exists = pathlink::Exists::default();
		exists.ask(host, Path::new(path), |_| 1);
		assert!(exists.answer(1, Kind::File));

		let mut target = Target::default();
		let span = 4..4 + path.len() + ":3:2".len();
		for i in span.clone() {
			let found = target
				.locate(&row, i, host, cwd, cwd, &mut written, &exists)
				.unwrap();
			assert_eq!(target.path, Path::new(path));
			assert_eq!(found.span, span);
			assert_eq!((found.line, found.col), (Some(3), Some(2)));
		}
		let visible: Vec<_> = marks
			.iter()
			.filter(|m| m.eligible(&marks, &exists))
			.filter_map(|m| {
				let Link::Path { file, line, col, .. } = &m.link else {
					return None;
				};
				(exists.get(file.host, &file.path) == Some(Kind::File))
					.then_some((m.start, m.end, *line, *col))
			})
			.collect();
		assert_eq!(visible, [(span.start as u32, span.end as u32, Some(3.into()), Some(2))]);
	}

	#[test]
	fn a_path_with_a_range_links_all_its_lines() {
		let mut screen = Screen::new(80, 1);
		screen.feed(b"src/a.rs:10-20 src/b.rs#L3-L9 src/c.rs:20-10 src/d.rs:7:2");
		let cwd = Path::new("/project");
		let mut marks = Vec::new();
		scan(&mut marks, &mut Row::default(), &mut String::new(), &screen, 3, Some(cwd), cwd);
		let at: Vec<_> = marks
			.iter()
			.map(|m| match &m.link {
				Link::Path { line, col, .. } => (*line, *col),
				Link::Url { url, .. } => panic!("no URL here: {url}"),
				Link::Id(_) => panic!("no ID here"),
			})
			.collect();
		assert_eq!(at, [
			(Some(LineRange::new(10, 20)), None),
			(Some(LineRange::new(3, 9)), None),
			(Some(20.into()), None),
			(Some(7.into()), Some(2)),
		]);
	}

	/// The phone marks a number that may be an id once, not again inside a
	/// URL, and such numbers never take a path's place.
	#[test]
	fn ids_are_marked_after_every_url_and_path() {
		let marks = |text: &str, rows: u16| {
			let mut screen = Screen::new(80, rows);
			screen.feed(text.as_bytes());
			let cwd = Path::new("/project");
			let mut out = Vec::new();
			scan(&mut out, &mut Row::default(), &mut String::new(), &screen, 3, Some(cwd), cwd);
			out
		};
		let found: Vec<_> = marks("(189682935660565) https://x.dev/?p=189682935660546", 1)
			.into_iter()
			.filter_map(|m| match m.link {
				Link::Id(id) => Some((m.start, m.end, id)),
				_ => None,
			})
			.collect();
		assert_eq!(found, [(1, 16, 189_682_935_660_565)]);

		let line = |i| format!("189682935660565 189682935660546 ./file{i}.txt");
		let text: Vec<String> = (0..MAX_MARKS).map(line).collect();
		let out = marks(&text.join("\r\n"), MAX_MARKS as u16);
		assert_eq!(out.len(), MAX_MARKS);
		assert!(out.iter().all(|m| matches!(m.link, Link::Path { .. })));
	}

	#[test]
	fn quoted_alternatives_do_not_displace_other_mobile_links() {
		let mut screen = Screen::new(80, MAX_MARKS as u16);
		screen.feed(b"\"my notes\" \"cannot open ./first.txt\"\r\n");
		for i in 1..MAX_MARKS {
			if i > 1 {
				screen.feed(b"\r\n");
			}
			screen.feed(format!("./file{i}.txt").as_bytes());
		}
		let cwd = Path::new("/project");
		let mut marks = Vec::new();
		scan(&mut marks, &mut Row::default(), &mut String::new(), &screen, 3, Some(cwd), cwd);
		let last = format!("./file{}.txt", MAX_MARKS - 1);
		let has = |name: &str| {
			marks
				.iter()
				.any(|m| matches!(&m.link, Link::Path { written, .. } if written == name))
		};
		assert!(has("./first.txt"));
		assert!(has("cannot open ./first.txt"));
		assert!(has(&last));
		assert!(!has("my notes"));
	}

	#[test]
	fn rows_a_chat_stands_over_get_no_marks() {
		let config = stencil_term::Config { surfaces: true, ..stencil_term::Config::default() };
		let mut screen = Screen::with_config(40, 6, config);
		let tsp = |verb: &str, body: Value| format!("\x1b_tsp;{verb};{body}\x1b\\");
		screen.feed(b"$ omp\r\n");
		screen.feed(tsp("o", json!({"id": "s1"})).as_bytes());
		// What the shell or the program left on the grid under the chat.
		screen.feed(b"\r\n/tmp/x/ovnfs.sock see https://example.com/a\r\n");
		assert_eq!(scanned(&screen).len(), 0, "the live chat owns the pane");
		screen.feed(tsp("f", json!({"sf": "s1", "s": 1, "ops": [["suspend"]]})).as_bytes());
		assert_eq!(scanned(&screen).len(), 1, "suspended, it hands the rows back");
		screen.feed(tsp("o", json!({"id": "s2", "mode": "screen"})).as_bytes());
		assert_eq!(scanned(&screen).len(), 0, "a screen surface covers them");
		screen.feed(tsp("x", json!({"id": "s2"})).as_bytes());
		assert_eq!(scanned(&screen).len(), 1, "plain terminal output keeps its marks");
	}

	#[test]
	fn a_url_without_a_scheme_marks_its_cells() {
		assert_eq!(urls("see www.example.com now"), [(4, 19, "http://www.example.com".to_owned())]);
		assert_eq!(urls("go https://www.example.com"), [(
			3,
			26,
			"https://www.example.com".to_owned()
		)]);
		assert_eq!(urls("www.conf and a.www.example.com"), []);
	}
}
