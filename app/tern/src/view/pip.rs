//! Pictures in picture: blocks floating over their tab, bound to an owner
//! block and snapped to one of its corners (the model is `layout::pip` and
//! `session::pip`).
//!
//! **No remount.** A `PiP` is its block's own `.tn-pane`, kept in `.tn-stage`
//! and restyled by classes: `.pip` with `.pip-glance` (passive: the whole
//! card is a handle, its content ignores the pointer but the wheel,
//! `pointer-events: -stencil-wheel` in pip.css, so it scrolls), `.pip-focus`
//! (the focused block: keys and pointer go to its content, the head strip is
//! the handle) or `.pip-expanded` (focused and filling its frame), plus
//! `.pip-moving` while it travels. Grids keep their scrollback, pages their
//! history, file views their caret.
//!
//! **Placement.** Each `PiP` sits in its owner's *frame* (the owner's content
//! box, or the whole stage when the owner is too small), in a column along
//! the frame's vertical edge per corner, newest in the corner slot; a
//! column that doesn't fit collapses into a deck (front card, up to three
//! peeks, a `+N` chip; a click fans it). Positions are written as
//! `calc(<owner edge>% + <px>)`, so window resizes and divider drags move
//! `PiPs` through CSS alone.
//!
//! **Guests.** An agent's page (a browser `PiP` scripts opened) floating in
//! a tab not shown also shows in the tab shown while the agent is at work
//! on it, stacked behind its own `PiPs` in its corner of the stage: a
//! passive card that never takes focus, input or the page's wheel, whose
//! click goes to the agent ([`guests`](place::guests)).
//!
//! **Motion.** A drag moves the card 1:1 on `transform` alone (one style
//! write per pointer event, no layout, no render); releasing projects the
//! velocity (`UIScrollView`'s deceleration) to the nearest corner, a side
//! stash, a dock or another block, commits that once to the session, and
//! lands on an interruptible spring (response .42 s, ζ .82) sampled into
//! keyframes the engine plays. Neighbors make room on the tab strip's
//! spring. Size changes (focus growth, expand, pop out, dock) reveal the
//! box at its larger size, so a terminal reflows once, and start their
//! motion only once the frame paying for that reflow is drawn
//! ([`stencil_ui::Document::anim_defer_start`]): a long frame delays the
//! motion instead of showing as a jump in it.
//!
//! **Tilt.** A glance `PiP` turns a few degrees to face its owner's center
//! like a wraparound side monitor (perspective `rotateY`/`rotateX` about its
//! outer edges: those stay put and the inner ones recede), read off its
//! position in the frame, so the
//! same spring that carries it carries its tilt and it never snaps. It stays
//! live while dragged, and flattens when focused or expanded (interactive
//! content is crisp) and during pop-out and dock morphs.
//!
//! **Lean.** On top of that tilt, a resting glance card leans toward the
//! pointer over it (the usual hover tilt: the edge under the pointer comes
//! toward the viewer, up to `--pip-lean` at the card's edges), on a spring
//! per axis stepped each frame, and eases back when the pointer leaves or
//! presses. Any motion that carries the card drops its lean first.

use std::{borrow::Cow, num::NonZero, rc::Rc, str::FromStr};

use stencil_hash::HashMap;
use stencil_kit::{
	MenuItem,
	motion::{
		Keyframe, Pin, SAMPLE_HZ as HZ, Spring,
		fling::{self, SpringParams, VelocityTracker},
		inset, reveal_geometry, timing,
	},
};
use stencil_math::{DVec2, Size, Vec2};
use stencil_ui::{
	Document, Event, EventKind, InlineStyle, NodeId, PointerButton, ScrollPhase,
	anim::{AnimId, Fill},
	css::{Calc, CssBox, Length, Position, Property, TimingFunction, Transform, Value},
	gfx, ui,
};
use stencil_window::grammar::{Arg, Grammar};
use tern_icons::Icon;

use super::{Tern, commands::Command, menus};
use crate::{
	layout::{Corner, Dir, FOCUS_GROWTH, MIN_SIZE, Rect, Side},
	settings::Layout,
};

mod actions;
mod animate;
mod drag;
mod geometry;
mod paint;
mod place;
mod resize;
mod script;
mod stash;

pub use actions::{
	dock_focused, fit, focused, key_resize, new_browser, pip_menu, rect_of, stash_all, thumbs, tick,
	to_corner, toggle, toggle_expand,
};
#[cfg(native)]
pub use actions::{requested_size, state};
use animate::*;
use drag::*;
pub use drag::{option, press, typed};
pub(super) use geometry::laid_rects;
use geometry::*;
pub(super) use paint::expanded_page;
use paint::*;
pub use paint::{attach, docked, mount, note_popped, sync, unfloat};
pub use place::plan;
use resize::*;
pub use script::{Nth, Script};
pub use stash::unstash;
use stash::*;

/// Pointer travel (px) before a press lifts the card (as `panedrag`).
const THRESHOLD: f32 = 4.0;
/// Space between cards of a column (px).
const GAP: f32 = 10.0;
/// How far each deck peek shows past the card before it (px).
const PEEK: f32 = 8.0;
/// Deck peeks' scales, nearest first.
const PEEK_SCALES: [f32; 3] = [0.96, 0.92, 0.88];
/// A stash tab's size (px).
const TAB: Size = Size::new(14.0, 56.0);
/// Space between stash tabs on one edge (px).
const TAB_GAP: f32 = 6.0;
/// A fanned deck folds back this long after the pointer leaves it (ms).
const FAN_LINGER_MS: f64 = 600.0;
/// How long the pointer rests in a dock band to arm it (ms).
const DWELL_MS: f64 = 180.0;
/// Slower than this (px/s) counts as resting in a dock band.
const DWELL_SPEED: f64 = 200.0;
/// Faster than this at release (px/s) is a throw, even when armed.
const THROW_SPEED: f64 = 800.0;
/// Depth of a dock band along an edge (px).
const BAND: f32 = 40.0;
/// The largest share of the frame a focused `PiP` takes on each axis.
const MAX_SHARE: f32 = 0.7;
/// The largest share a glancing one takes: focusing it still grows it by
/// [`FOCUS_GROWTH`] within [`MAX_SHARE`].
const GLANCE_SHARE: f32 = MAX_SHARE / FOCUS_GROWTH;
/// Smallest card that keeps its content's aspect (px): half the minimum,
/// still wide enough for the strip's icon, a few letters and a button.
const MIN_ASPECT: Size = Size::new(MIN_SIZE.w / 2.0, MIN_SIZE.h / 2.0);
/// A corner guide's side (px, `.tn-pip-g` in pip.css).
const BRACKET: f32 = 14.0;
/// Keyboard resize step (px).
const KEY_STEP: f32 = 32.0;
/// How long a see-through or dodged card waits after the last keystroke
/// (ms).
const DODGE_MS: f64 = 1500.0;
/// `will-change` lingers this long after a landing (ms).
const LIFT_LINGER_MS: f64 = 150.0;
/// A card appearing or hiding fades this long (ms).
const FADE_MS: f64 = 120.0;
/// Glance tilt at the frame's side (deg, `rotateY`) when the layout sets no
/// `--pip-tilt-y`.
pub const TILT_Y: f32 = 9.0;

/// The PiP cards' stylesheet: their stage cards and guides, the deck's badge
/// (deck SKINS) and the tab peek's thumbnail (peek SKINS).
pub(in crate::view) const PIP: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/pip.css");
/// Glance tilt at the frame's top or bottom (deg, `rotateX`) when the
/// layout sets no `--pip-tilt-x`.
pub const TILT_X: f32 = 3.5;
/// How far a glance card leans toward the pointer at its edges (deg, per
/// axis) when the layout sets no `--pip-lean`.
const LEAN: f32 = 6.0;
/// The tilt's perspective depth (px).
const PERSPECTIVE: f32 = 1800.0;
/// The head strip's height (the sheet's px: times the font size's zoom in
/// window px, `super::zoom`).
const STRIP: f32 = 24.0;
/// The tab strip's spring (critically damped): neighbors making room.
const STACK: SpringParams = SpringParams { k: 529.0, c: 46.0 };
/// A browser `PiP`'s page size when it was born floating (CSS px).
const NATURAL: Size = Size::new(1280.0, 800.0);
/// The kit browser toolbar's height (`.kit-web-bar`, kit `browser.css`; the
/// sheet's px, zoomed as [`STRIP`]), shown above the page while a `PiP` is
/// focused.
const KIT_BAR: f32 = 40.0;
/// The hairline (px) a browser `PiP`'s page keeps from the card's sides and
/// bottom, so the card's rim frames the page (`.kit-web-page` margin).
const EDGE: f32 = 1.0;

/// The landing spring: response .42 s, ζ .82 (iOS `PiP`).
fn landing() -> SpringParams {
	SpringParams::from_response(0.42, 0.82)
}

/// The lean's spring: response .3 s, ζ .72 (a whisper of overshoot).
fn lean_spring() -> SpringParams {
	SpringParams::from_response(0.3, 0.72)
}

/// How a `PiP` is used in this window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
	/// Passive: the card is a handle.
	Glance,
	/// The focused block: interactive, grown to its focus size.
	Focus,
	/// Focused and filling its frame.
	Expanded,
}

impl Mode {
	/// Its name in `state`.
	#[cfg(native)]
	const fn name(self) -> &'static str {
		match self {
			Self::Glance => "glance",
			Self::Focus => "focus",
			Self::Expanded => "expanded",
		}
	}
}

/// Where a `PiP` of a column shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Deck {
	/// Whole, in its column (or a deck's front card).
	Whole,
	/// Behind a deck's front, `n` (1–3) deep.
	Peek(u8),
	/// Behind a deck, not drawn.
	Hidden,
}

/// A `PiP`'s frame: its owner's content box (stage px), or the stage.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Framing {
	/// The box (stage px).
	px:    gfx::Rect,
	/// Its left and right edges as fractions of the stage (CSS anchors).
	fx:    (f32, f32),
	/// Its top and bottom edges as fractions of the stage.
	fy:    (f32, f32),
	/// The stage stands in for a too-small owner.
	stage: bool,
	/// The glance tilt at its sides and top/bottom (deg, the layout's
	/// `--pip-tilt-*`).
	tilt:  (f32, f32),
	/// The pointer lean at a card's edges (deg, `--pip-lean`).
	lean:  f32,
	/// The card's corner radius (px, `--pip-r`).
	r:     f32,
}

/// Where one `PiP` is laid out.
#[derive(Clone, Debug, PartialEq)]
struct Placed {
	/// The `PiP`'s pane.
	pane:   u64,
	/// Its owner (for a guest, the leaf it shows over in this tab).
	owner:  u64,
	/// A guest's own owner: the block it floats over in a tab not shown
	/// ([`guests`](place::guests)); `None` for the tab's own `PiPs`.
	guest:  Option<u64>,
	/// Its corner.
	corner: Corner,
	/// How it is used.
	mode:   Mode,
	/// Its frame.
	frame:  Framing,
	/// Its box at rest (stage px).
	bx:     gfx::Rect,
	/// Its place in its column (0: the corner slot).
	slot:   usize,
	/// Whole, peeking or hidden behind a deck.
	deck:   Deck,
	/// `z-index`.
	z:      i32,
}

/// A stashed (or crowded-out) `PiP`'s edge tab.
#[derive(Clone, Debug, PartialEq)]
struct Stashed {
	/// The `PiP`.
	pane:  u64,
	/// The edge.
	side:  Side,
	/// The tab's box (stage px).
	bx:    gfx::Rect,
	/// Anchors of its frame.
	frame: Framing,
}

/// A card traveling on a spring (or an eased curve), interruptible.
#[derive(Clone, Copy, Debug)]
struct Flight {
	/// The `PiP`.
	pane:   u64,
	/// The animation.
	anim:   AnimId,
	/// When it started (document ms).
	t0:     f64,
	/// Start offset from the box (px).
	x0:     DVec2,
	/// Start velocity (px/s).
	v0:     DVec2,
	/// The spring (`None`: an eased stage motion of `ms`).
	spring: Option<SpringParams>,
	/// Its length (ms).
	ms:     f64,
	/// Where it ends relative to the box (px; nonzero only for exits).
	end:    DVec2,
}

/// A card lifted by the pointer.
#[derive(Clone, Debug)]
struct Drag {
	/// The `PiP`.
	pane:      u64,
	/// Its `.tn-pane`.
	root:      NodeId,
	/// Where the press started (viewport px).
	start:     Vec2,
	/// The stage's viewport origin.
	origin:    Vec2,
	/// The card's box at rest (stage px).
	base:      gfx::Rect,
	/// The offset it was grabbed at (a flight caught mid-air).
	grabbed:   DVec2,
	/// Its offset now (after the rubber band).
	offset:    DVec2,
	/// Past the threshold.
	lifted:    bool,
	/// Pointer samples.
	tracker:   VelocityTracker,
	/// The frame the guides show and the owner it belongs to.
	under:     Option<(u64, Framing)>,
	/// A dock band the pointer rests in: pane, side, since (ms).
	band:      Option<(u64, Dir, f64)>,
	/// The armed dock: target, side, share.
	armed:     Option<(u64, Dir, f32)>,
	/// Its mode at press.
	mode:      Mode,
	/// Its tilt from its place now (deg), under the lean.
	tilt:      (f32, f32),
	/// The transform it shows now.
	transform: Transform,
}

/// A glance card leaning toward the pointer over it, one spring per axis
/// in -1..1 (the pointer's place over the card from its center).
#[derive(Clone, Copy, Debug)]
struct Lean {
	/// The `PiP`.
	pane: u64,
	/// Where it leans to (0, 0 once the pointer left or pressed).
	to:   Vec2,
	/// Where it leans now, across.
	x:    Spring,
	/// Where it leans now, down.
	y:    Spring,
	/// Its degrees at the card's edges (the frame's `lean`).
	deg:  f32,
	/// Document time of the last step (ms).
	last: f64,
}

/// A size change being shown: the box held at `hold` until it lands.
#[derive(Clone, Copy, Debug)]
struct Morph {
	/// The `PiP`.
	pane: u64,
	/// Where the box stays laid out meanwhile (stage px; `None`: its new
	/// place).
	hold: Option<gfx::Rect>,
	/// Its animation (its finish ends the morph).
	anim: AnimId,
}

/// A card on its way out of sight (stashing, its owner hiding): shown at
/// its last box until its motion ends.
#[derive(Clone, Copy, Debug)]
struct Exit {
	/// The `PiP`.
	pane: u64,
	/// Its motion.
	anim: AnimId,
}

/// A resize from a grip or a pinch.
#[derive(Clone, Copy, Debug)]
struct Sizing {
	/// The `PiP`.
	pane:  u64,
	/// Size at the start.
	from:  Size,
	/// Where the grip press started (viewport px).
	start: Vec2,
	/// Which axes the grip moves (x, y).
	axes:  (bool, bool),
	/// The size now.
	now:   Size,
}

/// A release's decision.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
	/// Land in `corner` of `owner`'s frame.
	Corner(u64, Corner),
	/// Stash against `side`.
	Stash(Side),
	/// Dock beside `pane` on side `dir`, taking `share` of it.
	Dock(u64, Dir, f32),
}

/// What a fling landed on, for the next sync's flight.
#[derive(Clone, Copy, Debug)]
struct Landing {
	/// The `PiP`.
	pane: u64,
	/// Where it showed at release (stage px).
	from: gfx::Rect,
	/// Release velocity (px/s).
	v:    DVec2,
}

/// The `PiP` view state of this window (never published).
#[derive(Default)]
pub struct Pips {
	/// `.tn-pip-guides`.
	guides:        NodeId,
	/// The accent bracket over the corner a throw would pick.
	hot:           NodeId,
	/// The corner `hot` marks (its `data-c`).
	hot_corner:    Option<Corner>,
	/// `.tn-pip-tabs`, the stash tabs' host.
	tabs:          NodeId,
	/// The placement being applied this sync.
	next:          Vec<Placed>,
	/// Stash tabs being applied this sync.
	next_tabs:     Vec<Stashed>,
	/// The placement applied last.
	laid:          Vec<Placed>,
	/// The stash tabs shown last.
	tabs_laid:     Vec<Stashed>,
	/// The stage size being laid out against.
	stage:         stencil_math::Size,
	/// The stage size the last applied layout was written against.
	stage_seen:    stencil_math::Size,
	/// What each `PiP`'s style says (the key it was written from) and the
	/// resting transform it shows (`None`: unknown, the next one is written).
	styles:        Vec<(u64, InlineStyle, Option<Transform>)>,
	/// Cards in flight.
	flights:       Vec<Flight>,
	/// A card being dragged.
	drag:          Option<Drag>,
	/// A fling's landing, for the next sync.
	landing:       Option<Landing>,
	/// A `PiP` coming back from its stash tab.
	unstash:       Option<u64>,
	/// Size changes on show.
	morphs:        Vec<Morph>,
	/// Cards leaving.
	exits:         Vec<Exit>,
	/// The focused `PiP` fills its frame.
	expanded:      Option<u64>,
	/// The fanned deck: owner, corner, and the pointer left it at (ms).
	fan:           Option<(u64, Corner, Option<f64>)>,
	/// `PiPs` out of room this window (shown as tabs, never saved).
	crowded:       Vec<u64>,
	/// The `PiP` under the pointer.
	hover:         Option<u64>,
	/// The pane wearing the owner ring (`.pip-owner`).
	ring:          Option<u64>,
	/// ⌥ held over this glance `PiP`: see-through.
	see:           Option<u64>,
	/// Typing under this glance `PiP`: it fades aside, until (ms).
	dodge:         Option<(u64, f64)>,
	/// A grip or pinch resize.
	sizing:        Option<Sizing>,
	/// Tree panes that just popped out: their old rect (fractions).
	popped:        Vec<(u64, Rect)>,
	/// The layout's float strip is hidden while typing.
	typing:        bool,
	/// Landings committed (one session change and publish per gesture).
	commits:       u64,
	/// Nothing laid out yet (boot): `PiPs` show without arriving.
	booted:        bool,
	/// Cards leaning toward the pointer, or easing back.
	leans:         Vec<Lean>,
	/// ⌃⌥⌘P hid the guests ([`guests`](place::guests)) with the tab's own
	/// `PiPs`.
	guests_hidden: bool,
}

impl Pips {
	/// Whether `PiP` pane `id` shows this sync (placed, leaving or morphing).
	pub fn shows(&self, id: u64) -> bool {
		self
			.next
			.iter()
			.any(|p| p.pane == id && p.deck != Deck::Hidden)
			|| self.exits.iter().any(|e| e.pane == id)
	}

	/// Landings committed so far (one session change per gesture).
	pub const fn commits(&self) -> u64 {
		self.commits
	}

	/// Whether `PiP` `id` fills its frame in this window.
	pub fn expanded_is(&self, id: u64) -> bool {
		self.expanded == Some(id)
	}

	/// Whether pane `id` is laid out as a `PiP` now.
	pub fn floats(&self, id: u64) -> bool {
		self.next.iter().chain(&self.laid).any(|p| p.pane == id)
			|| self.exits.iter().any(|e| e.pane == id)
	}

	/// Whether `PiP` `id` was on screen at the last layout: placed and not
	/// behind a deck (over its owner, or as a guest of the tab shown).
	pub fn on_screen(&self, id: u64) -> bool {
		self
			.laid
			.iter()
			.any(|p| p.pane == id && p.deck != Deck::Hidden)
	}

	/// Whether `PiP` `id` shows as a guest of the tab shown
	/// ([`guests`](place::guests)).
	fn guest(&self, id: u64) -> Option<u64> {
		self
			.laid
			.iter()
			.find(|p| p.pane == id)
			.and_then(|p| p.guest)
	}
}

// ------------------------------------------------------------ geometry

/// CSS lengths the layout sets: inset from the frame edge, and the height
/// of a pane header when the owner shows one.
#[derive(Clone, Copy, Debug)]
struct Looks {
	/// `--pip-inset`.
	inset: f32,
	/// `--pip-head-top` at the font size's zoom, at least `--pip-head-min`
	/// (window px).
	head:  f32,
	/// `--pip-tilt-y`, `--pip-tilt-x`: the glance tilt at the frame's side
	/// and top/bottom (deg).
	tilt:  (f32, f32),
	/// `--pip-lean`: the pointer lean at a card's edges (deg).
	lean:  f32,
	/// `--pip-r`.
	r:     f32,
}

/// A card whose content keeps its aspect: the content's width over its
/// height, and the card's own px around it (width, height) that the
/// aspect leaves out.
#[derive(Clone, Copy, Debug)]
struct Aspect {
	ratio: f32,
	pad:   Size,
}

impl Aspect {
	/// The card height that fits the content to card width `w`.
	fn height(self, w: f32) -> f32 {
		(w - self.pad.w) / self.ratio + self.pad.h
	}

	/// The card width that fits the content to card height `h`.
	fn width(self, h: f32) -> f32 {
		(h - self.pad.h) * self.ratio + self.pad.w
	}

	/// Preserves the content aspect when the user sets the card's height.
	fn by_height(self, h: f32) -> Size {
		Size::new(self.width(h), h)
	}

	/// A card for content taller than card `want` holds at its width: the
	/// same content area at this aspect. Sized by width alone, a tall page
	/// would take a card far bigger than `want`; fit inside it, a sliver
	/// too small to read. `None` when `want`'s width already fits it.
	fn by_area(self, want: Size) -> Option<Size> {
		let (cw, ch) = (want.w - self.pad.w, want.h - self.pad.h);
		if cw <= 0.0 || ch <= 0.0 || self.ratio >= cw / ch {
			return None;
		}
		let cw = (cw * ch * self.ratio).sqrt();
		Some(Size::new((cw + self.pad.w).round(), (cw / self.ratio + self.pad.h).ceil()))
	}
}

#[cfg(all(test, native))]
mod tests {
	use super::{actions::sized, *};
	use crate::plugins::Event;

	#[test]
	fn a_plugin_size_is_a_share_of_the_frame_or_terminal_cells() {
		let (frame, cell) = (Some(Size::new(1000.0, 600.0)), Some(Size::new(8.0, 16.0)));
		assert_eq!(sized(Size::new(0.5, 0.25), frame, cell, 24.0), Ok(Size::new(500.0, 150.0)));
		// Cells are columns wide and rows tall under the strip; axes mix.
		assert_eq!(sized(Size::new(80.0, 0.5), frame, cell, 24.0), Ok(Size::new(640.0, 300.0)));
		assert_eq!(sized(Size::new(0.5, 10.0), frame, cell, 24.0), Ok(Size::new(500.0, 184.0)));
		// 1 is the whole frame, not one cell.
		assert_eq!(sized(Size::new(1.0, 1.0), frame, cell, 24.0), Ok(Size::new(1000.0, 600.0)));
		assert_eq!(
			sized(Size::new(0.5, 0.5), frame, None, 24.0),
			Ok(Size::new(500.0, 300.0)),
			"shares need no cell"
		);
		assert!(sized(Size::new(0.5, 0.5), None, cell, 24.0).is_err(), "no layout yet");
		assert!(sized(Size::new(80.0, 24.0), frame, None, 24.0).is_err(), "no measured cell");
	}

	#[test]
	fn floating_terminal_has_separate_corner_and_edge_resize_targets() {
		let mut app = Tern::new(crate::session::Session::new(
			crate::settings::Settings { shell: String::from("/bin/sh"), ..Default::default() },
			std::env::temp_dir(),
			true,
		));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		Command::SplitRight.run(&mut app);
		let id = app.session.focus_id().expect("split");
		assert!(app.session.float(id, None, Some(Corner::BottomLeft)));
		app.session.focus(id);
		app.render();
		// As a window's frame does: the stage's first layout gives the
		// cards a size to place against (`pip::fit` renders them in).
		app.ui.update(1000.0);
		stencil_window::Doc::fit(&mut app, 1000.0);
		// The pop out from the split plays (its clock starts a frame late),
		// then the card lays out at its own size.
		for now in [2000.0, 3000.0, 4000.0, 5000.0] {
			app.ui.update(now);
			app.ui.run_callbacks();
			app.drain_deferred();
		}
		app.ui.update(6000.0);
		let pane = app.stage.pane_root(id).expect("floating pane");
		let r = app.ui.rect(pane).raw();
		for (axis, x, y) in [
			("c", r.right() - 7.0, r.y + 7.0),
			("x", r.right() - 3.0, r.center().y),
			("y", r.center().x, r.y + 3.0),
		] {
			let hit = app.ui.hit_test(x, y).expect("inside the card");
			assert!(app.ui.has_class(hit, "tn-pip-grip") && app.ui.has_class(hit, axis), "{axis}");
		}
	}

	/// A dragged float let go tells the plugins where it snapped; a keyboard
	/// move is no drag.
	#[test]
	fn letting_a_dragged_float_go_tells_plugins_its_corner() {
		let settings =
			crate::settings::Settings { shell: String::from("/bin/sh"), ..Default::default() };
		let session = crate::session::Session::new(settings, std::env::temp_dir(), true);
		let mut app = Tern::new(session);
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		Command::SplitRight.run(&mut app);
		app.render();
		let leaves = app.session.tab().expect("a tab").root.leaves();
		let [left, right] = leaves[..] else {
			panic!("two leaves: {leaves:?}");
		};
		assert!(app.session.float(right, None, Some(Corner::BottomLeft)));
		app.render();
		app.ui.update(1000.0);
		let tab = app.session.tab().expect("a tab").id;
		let moved = |app: &mut Tern| -> Vec<Event> {
			app.session
				.plugin
				.events
				.drain(..)
				.filter(|e| matches!(e, Event::FloatMoved { .. }))
				.collect()
		};
		moved(&mut app);

		// Let go at rest: it snaps back into its own corner.
		assert!(Script::Fling(None, 0, 0).run(&mut app).is_ok(), "thrown");
		assert_eq!(moved(&mut app), [Event::FloatMoved {
			pane: right,
			tab,
			over: left,
			corner: Some(Corner::BottomLeft),
			stashed: None,
			docked: None,
		}]);

		assert!(Script::Corner(None, Corner::TopRight).run(&mut app).is_ok(), "moved");
		assert_eq!(app.session.pip(right).map(|p| p.corner), Some(Corner::TopRight));
		assert!(moved(&mut app).is_empty(), "a keyboard move is no drag");
	}
}
