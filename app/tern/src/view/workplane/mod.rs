//! The Workplane (`session::workplane`): a plane of agents the user pans
//! and zooms, each on a sheet of its own.
//!
//! The block's pane fills the stage with the plane's surface (`.tn-wp`: a
//! dot grid that follows the camera, the threads to the tiles and a hint
//! while the plane is empty). The blocks lying on the plane are panes of
//! the stage like any other: the stage asks [`plan`] where each shows, and
//! this module writes their boxes ([`sync`], and [`apply`] on every camera
//! move), each laid out at its plane size at the place the camera puts it,
//! the zoom scaling its paint and never its layout. The dispatcher (a glass
//! prompt bar, [`bar`]) shows in `.tn-wp-over`, a layer of the stage above
//! the sheets.
//!
//! The camera ([`stencil_kit::motion::plane`]): drag the plane or turn the
//! wheel over it to pan; pinch, or turn the wheel holding ⌘ or Ctrl,
//! anywhere on the stage to zoom about the pointer; a two-finger double tap
//! toggles 100% and everything. With the plane holding the keys, `0` frames
//! everything, `1` goes to 100%, `=` and `-` zoom, the arrows pan and `N`
//! opens the dispatcher, as a double-click on the plane does there. A
//! sheet moves by its header. Where the view looks is the session's once
//! the user moved it ([`crate::session::Session::set_workplane_camera`]);
//! until then the view frames the sheets itself.
//!
//! A sheet wears the card of an agent's run ([`chrome`]): its kind, what it
//! was asked and how long it runs on top, its activity at the foot, and
//! nothing of its program's own chrome (omp's welcome and composer) until
//! the user goes into it ([`xp`]): a liquid-glass surface stretches out of
//! the sheet to the surface's height while the plane dims and recedes, the
//! block inside with its composer. Each sheet turns on a ring of its
//! agent's subagents ([`ring`]), a card each, above and below it in depth;
//! one clicked turns to the front. Tiles hang as previews on the sheet's
//! wings, turned toward it.
//!
//! A pane or a new block dragged over the stage lands on the plane as a
//! sheet, or on a sheet as a tile ([`drop`]).
//!
//! World commands (`workplane …`, [`Script`]) open one and drive it in
//! scenarios and over a control socket.

#[cfg(desktop)]
mod artifacts;
mod bar;
mod chrome;
pub mod drop;
mod input;
pub(in crate::view) mod ring;
mod threads;
pub mod xp;

pub use input::{grab, size_move, size_press, size_release};
use serde_json::{Value, json};
#[cfg(native)]
use stencil_harness::{CommandError, Settle};
use stencil_i18n::tr;
use stencil_kit::{
	Kbd,
	motion::plane::{self, Cam, Flight, Plan as Flown, Viewport, WorldBox},
};
use stencil_math::{Rect, Size, Vec2, Vec4};
use stencil_ui::{
	Document, InlineStyle, NodeId, ScrollPhase, Tag, TimerId,
	css::{
		BgSize, FilterFn, InsetRect, Length, LengthContext, Position, Property, Transform,
		Value as Css, transform_matrix,
	},
	ui,
};
#[cfg(native)]
use stencil_window::grammar::Grammar;

use super::{Tern, stage::Stage};
use crate::{
	layout::{Node, Sheet, sheet::TILE_SCALE},
	session::{Pane, Session, Tab, WorkplaneBlock},
};

pub(in crate::view) const WORKPLANE: stencil_ui::Sheet =
	stencil_ui::sheet!("../../../styles/workplane.css", effects);
const RING: stencil_ui::Sheet = stencil_ui::sheet!("../../../styles/workplane-ring.css");
const XP: stencil_ui::Sheet = stencil_ui::sheet!("../../../styles/workplane-xp.css");

#[cfg(desktop)]
pub(in crate::view) fn install(app: &mut Tern) {
	use super::services::Capability;

	app.subscribe(app.stage.root(), &[Capability::Workplane], artifacts::poll);
}

/// How long the camera flies to a sheet that came or took the focus (ms).
const FLY_MS: f64 = 900.0;
/// How long the camera flies to frame everything (ms).
const FIT_MS: f64 = 860.0;
/// How long a pinch let go past the zoom limits takes to settle back (ms).
const SETTLE_MS: f64 = 320.0;
/// How long a zoom by a key or a double tap flies (ms).
const ZOOM_MS: f64 = 480.0;
/// One key's zoom step.
const ZOOM_STEP: f32 = 1.25;
/// How long an empty plane waits before it says how to start (ms).
const HINT_MS: f64 = 1400.0;
/// How long the camera rests before the session remembers it (ms).
const CAMERA_MS: f64 = 600.0;
/// How long a sheet's arrival shows (ms; `tn-wp-arrive`, workplane.css).
const ARRIVE_MS: f64 = 460.0;
/// The margin a framed sheet keeps to the surface's edges (px).
const PAD: f32 = 36.0;
/// The most framing zooms in: a sheet shows at its own size at most.
const FIT_K: f32 = 1.0;
/// The dot grid's pitch at 100% (plane px).
const GRID: f32 = 22.0;
/// How far out of the surface's sight a pane on the plane stops painting
/// (px): its shadow's reach.
const SIGHT: f32 = 72.0;
/// The margin a block that took the focus keeps to the surface's edges
/// when the camera moves to show it (px).
const REVEAL: f32 = 16.0;
/// How many stacking bands the sheets share, each with what turns and hangs
/// around it ([`Order`]), under the dispatcher's layer (`.tn-wp-over`,
/// workplane.css: z 21): the sheet used last in the front band.
const BANDS: usize = 5;
/// The perspective a sheet's ring and wings are seen in (px): the eye's
/// distance from the plane.
pub(super) const PERSPECTIVE: f32 = stencil_kit::motion::ring::PERSPECTIVE as f32;
/// How far a tile on a wing stands back from its sheet (plane px).
const WING_DEPTH: f32 = -40.0;
/// How far a tile on a wing turns toward its sheet (degrees).
const WING_TURN: f32 = 14.0;
/// How far a box's shadow reaches past it (stage px): a box that near the
/// surface's edge stops there ([`Placed::clip`]).
const SHADOW: f32 = 48.0;
/// How long a world command's effect gets to show beyond its motion (ms).
#[cfg(native)]
const SCRIPT_MS: f64 = 350.0;

/// Where a pane on a Workplane's plane shows on the stage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placed {
	/// Its box's left edge on the stage (px), the corner the zoom scales it
	/// about.
	pub x:     f32,
	/// Its box's top edge on the stage (px).
	pub y:     f32,
	/// Its layout width (plane px).
	pub w:     f32,
	/// Its layout height (plane px).
	pub h:     f32,
	/// The zoom its paint is scaled by.
	pub k:     f32,
	/// Its stacking level among the stage's panes.
	pub z:     i32,
	/// It hangs off a sheet (a tile).
	pub tile:  bool,
	/// It lies out of the surface's sight.
	pub away:  bool,
	/// Its pose in depth about its box's center, after the zoom: turned on
	/// its sheet's ring, or a tile on a wing. `None`: flat.
	pub depth: Option<Depth>,
	/// The surface's edge, where its paint stops ([`Self::clip`]).
	pub edge:  Edge,
}

/// Where a plane's boxes stop: the surface on the stage, with its corners.
///
/// Its corners round where the layout draws the Workplane as a card. Each
/// box stops itself ([`Placed::clip`]): the stage clips nothing, since what
/// hangs beside it, such as the Files pane, lies outside its box.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Edge {
	/// The surface on the stage (px).
	pub rect: Rect,
	/// Its corners' radius (px).
	pub r:    f32,
}

impl Placed {
	/// The transform its box is written with ([`write`]): the zoom about its
	/// corner, then its pose about its center.
	fn transform(&self) -> Transform {
		let zoom = ((self.k - 1.0).abs() > 1e-4).then(|| Transform::scale(self.k));
		let Some(d) = self.depth else {
			return zoom.unwrap_or_default();
		};
		let (hw, hh) = (self.w / 2.0, self.h / 2.0);
		let rx = (d.rx != 0.0).then(|| Transform::rotate_x(d.rx));
		let ry = (d.ry != 0.0).then(|| Transform::rotate_y(d.ry));
		Transform::from_iter(
			zoom
				.into_iter()
				.chain([
					Transform::translate(hw, hh),
					Transform::perspective(PERSPECTIVE),
					Transform::translate3d(d.x, d.y, d.z),
				])
				.chain(rx)
				.chain(ry)
				.chain([Transform::scale(d.s), Transform::translate(-hw, -hh)]),
		)
	}

	/// The inset of its layout box (`clip-path: inset()`, layout px) that
	/// stops its paint at the surface's [`Edge`], `None` while it and its
	/// shadow lie inside. On a side where the box lies inside the inset
	/// reaches past it to the edge, so a flat box's clip rounds where the
	/// surface does. A posed box's edges map to slanted lines: its inset is
	/// the widest rect inside them, which stops at the edge or just short.
	fn clip(&self, transform: &Transform) -> Option<InsetRect> {
		/// Bounds no edge sets.
		const OPEN: f32 = f32::MAX;
		let m = transform_matrix(transform, &LengthContext::default(), self.w, self.h);
		// What its corner and its unit steps right and down map to before the
		// perspective divide: each edge's test is affine in the box's point.
		let o = m * Vec4::new(0.0, 0.0, 0.0, 1.0);
		let (du, dv) = (m * Vec4::new(1.0, 0.0, 0.0, 1.0) - o, m * Vec4::new(0.0, 1.0, 0.0, 1.0) - o);
		let e = self.edge.rect;
		let (left, top) = (e.x - self.x, e.y - self.y);
		// The box's points in sight of the edge at `at` on screen axis `axis`
		// (0: x, 1: y), from `side` (1: past it, -1: before it), satisfy
		// `g0 + gu·u + gv·v > 0`. Where they bound the box's own axis, the
		// bound it gives over the box's whole extent on the other: its lower
		// bound (`Ok`) or its upper (`Err`); `None` for a box turned edge-on.
		let bound = |axis: usize, at: f32, side: f32| -> Option<Result<f32, f32>> {
			let g = |p: Vec4| side * (if axis == 0 { p.x } else { p.y } - at * p.w);
			let (g0, gu, gv) = (g(o), g(du), g(dv));
			let (own, other, span) = if axis == 0 {
				(gu, gv, self.h)
			} else {
				(gv, gu, self.w)
			};
			if own.abs() < 1e-6 {
				return None;
			}
			let (a, b) = (-g0 / own, -(g0 + other * span) / own);
			Some(if own > 0.0 {
				Ok(a.max(b))
			} else {
				Err(a.min(b))
			})
		};
		let lower = |b: Option<Result<f32, f32>>| b.and_then(Result::ok).unwrap_or(-OPEN);
		let upper = |b: Option<Result<f32, f32>>| b.and_then(Result::err).unwrap_or(OPEN);
		let l = lower(bound(0, left, 1.0));
		let t = lower(bound(1, top, 1.0));
		let r = self.w - upper(bound(0, left + e.w, -1.0));
		let b = self.h - upper(bound(1, top + e.h, -1.0));
		let scale = self.k * self.depth.map_or(1.0, |d| d.s);
		if l.max(t).max(r).max(b) <= -SHADOW / scale {
			return None;
		}
		let radius = if self.depth.is_none() {
			self.edge.r / self.k
		} else {
			0.0
		};
		let px = |v: f32| Length::Px(v.max(-OPEN / 2.0));
		Some(InsetRect {
			top:    px(t),
			right:  px(r),
			bottom: px(b),
			left:   px(l),
			radii:  std::array::from_fn(|_| (Length::Px(radius), Length::Px(radius))),
		})
	}
}

/// A box's pose in depth ([`Placed::depth`]), seen in [`PERSPECTIVE`]: its
/// box lies centered on its sheet's center, and the pose moves it from
/// there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Depth {
	/// Its offset from its sheet's center (plane px): right, down, and
	/// toward the viewer (`z` < 0 is away).
	pub x:       f32,
	/// See [`Self::x`].
	pub y:       f32,
	/// See [`Self::x`].
	pub z:       f32,
	/// Its turn about the horizontal axis (degrees): a ring's tilt.
	pub rx:      f32,
	/// Its turn about the vertical axis (degrees): a wing's.
	pub ry:      f32,
	/// Its scale.
	pub s:       f32,
	/// Its opacity.
	pub opacity: f32,
	/// Depth-of-field blur (px).
	pub blur:    f32,
	/// The fog over it (0 to 1), which its card washes with (`--wp-fog`).
	pub fog:     f32,
}

impl Depth {
	/// No pose: where its box lies, as it is.
	pub const FLAT: Self = Self {
		x:       0.0,
		y:       0.0,
		z:       0.0,
		rx:      0.0,
		ry:      0.0,
		s:       1.0,
		opacity: 1.0,
		blur:    0.0,
		fog:     0.0,
	};
}

/// Where a box stacks among what turns and hangs around its sheet, in its
/// sheet's band ([`BANDS`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Order {
	/// On the ring, farther than one step from the front.
	Back,
	/// On the ring, within a step of the front.
	Near,
	/// At the ring's front.
	Front,
	/// On a wing.
	Wing,
}

/// The stacking level of `order` in band `band`.
const fn level(band: usize, order: Order) -> i32 {
	1 + (band * 4) as i32 + order as i32
}

/// Where the panes on the shown tab's plane show ([`plan`]).
#[derive(Debug, Default)]
pub struct Plan(Vec<(u64, Placed)>);

impl Plan {
	/// Where pane `pane` shows; `None` when it lies on no shown plane.
	pub fn of(&self, pane: u64) -> Option<&Placed> {
		self.0.iter().find(|(id, _)| *id == pane).map(|(_, p)| p)
	}

	/// [`Self::of`], to change.
	fn of_mut(&mut self, pane: u64) -> Option<&mut Placed> {
		self
			.0
			.iter_mut()
			.find(|(id, _)| *id == pane)
			.map(|(_, p)| p)
	}
}

/// A card of a plane (a sheet or a tile) as its tab's thumbnail draws it
/// ([`cards`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Card {
	/// The pane.
	pub pane: u64,
	/// Its box on the stage, as fractions of the stage.
	pub rect: Rect,
	/// How many times its layout size it shows.
	pub zoom: f32,
	/// Its layout size (px).
	pub size: Size,
}

/// What places a plane's boxes on the stage: the surface, where it sits
/// and the camera over it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Lens {
	/// The surface.
	v:      Viewport,
	/// The surface's corner on the stage (px).
	origin: Vec2,
	/// Where the view looks.
	cam:    Cam,
	/// The camera rests: a box at 100% sits on whole pixels.
	rests:  bool,
	/// The plane receding behind a surface opening over it ([`xp`]): the
	/// stage point it shrinks toward and its scale.
	recede: Option<(Vec2, f32)>,
	/// The surface's corners' radius (px).
	corner: f32,
}

impl Lens {
	/// Where its boxes stop.
	const fn edge(self) -> Edge {
		Edge { rect: Rect::new(self.origin.x, self.origin.y, self.v.w, self.v.h), r: self.corner }
	}

	/// The stage point (px) plane point `at` shows at.
	pub(super) fn to_stage(self, at: Vec2) -> Vec2 {
		let p = plane::w2s(&self.v, &self.cam, at.x, at.y);
		let at = self.origin + Vec2::new(p.x as f32, p.y as f32);
		match self.recede {
			Some((to, s)) => to + (at - to) * s,
			None => at,
		}
	}

	/// The zoom a box shows at: the camera's, times the recede's.
	pub(super) fn zoom(self) -> f32 {
		let k = self.cam.k * self.recede.map_or(1.0, |(_, s)| s);
		(k * 10_000.0).round() / 10_000.0
	}

	/// Whether a box whose paint covers `left`, `top` (surface px) and
	/// `w`×`h` lies out of the surface's sight.
	fn away(self, left: f32, top: f32, w: f32, h: f32) -> bool {
		left + w < -SIGHT || top + h < -SIGHT || left > self.v.w + SIGHT || top > self.v.h + SIGHT
	}

	/// Where the box `frame` (plane px) shows flat, at level `z`.
	fn placed(&self, frame: Rect, z: i32, tile: bool) -> Placed {
		let k = self.zoom();
		let at = self.to_stage(Vec2::new(frame.x, frame.y));
		// At rest at 100% a box sits on whole pixels: its text stays crisp.
		let crisp = (k - 1.0).abs() < 1e-4 && self.rests && self.recede.is_none();
		let snap = |v: f32| {
			if crisp {
				v.round()
			} else {
				(v * 100.0).round() / 100.0
			}
		};
		let (x, y) = (snap(at.x), snap(at.y));
		let away = self.away(x - self.origin.x, y - self.origin.y, frame.w * k, frame.h * k);
		let edge = self.edge();
		Placed { x, y, w: frame.w, h: frame.h, k, z, tile, away, depth: None, edge }
	}

	/// Where a box laid out at `size` shows posed by `depth` about a sheet
	/// centered on `center` (plane px), at level `z`: its box lies centered
	/// there, so the ring's and wings' perspective centers on the sheet.
	pub(super) fn posed(
		&self,
		center: Vec2,
		size: Size,
		depth: Depth,
		z: i32,
		tile: bool,
	) -> Placed {
		let k = self.zoom();
		let at = self.to_stage(center);
		let round = |v: f32| (v * 100.0).round() / 100.0;
		let (x, y) = (round(at.x - size.w * k / 2.0), round(at.y - size.h * k / 2.0));
		// What it covers, near enough to tell whether it shows.
		let (w, h) = (size.w * k * depth.s, size.h * k * depth.s);
		let (cx, cy) = (at.x + depth.x * k - self.origin.x, at.y + depth.y * k - self.origin.y);
		let away = self.away(cx - w / 2.0, cy - h / 2.0, w, h);
		let (edge, depth) = (self.edge(), Some(depth));
		Placed { x, y, w: size.w, h: size.h, k, z, tile, away, depth, edge }
	}

	/// Where `sheets` and their tiles show, back to front: the sheet used
	/// last in the front band, each sheet flat at its ring's front and its
	/// tiles as previews turned toward it on its wings.
	fn plan(&self, sheets: &[Sheet]) -> Plan {
		let mut order: Vec<&Sheet> = sheets.iter().collect();
		order.sort_by_key(|s| s.raised);
		let n = order.len().max(1);
		let mut placed = Vec::new();
		for (rank, sheet) in order.into_iter().enumerate() {
			let band = rank * BANDS / n;
			placed.push((sheet.pane, self.placed(sheet.frame(), level(band, Order::Front), false)));
			for slot in sheet.slots() {
				let Some(tile) = sheet.tiles.iter().find(|t| t.pane == slot.pane) else {
					continue;
				};
				let off = slot.frame.center() - sheet.at;
				let depth = Depth {
					x: off.x,
					y: off.y,
					z: WING_DEPTH,
					ry: -slot.side * WING_TURN,
					s: TILE_SCALE,
					..Depth::FLAT
				};
				let wing = level(band, Order::Wing);
				placed.push((tile.pane, self.posed(sheet.at, tile.size, depth, wing, true)));
			}
		}
		Plan(placed)
	}
}

/// One Workplane's view.
pub struct WorkplaneView {
	/// Its pane.
	id:       u64,
	/// `.tn-wp`: the plane's surface, which takes its keys and pointer.
	root:     NodeId,
	/// `.tn-wp-world`: the layer in plane px the camera transforms.
	world:    NodeId,
	/// The threads from the sheets to their tiles, in [`Self::world`].
	threads:  threads::Threads,
	/// `.tn-wp-over`, a layer of the stage above the sheets.
	over:     NodeId,
	/// The surface's size (its place in the window is read when needed).
	v:        Viewport,
	/// The surface's corner on the stage (px).
	origin:   Vec2,
	/// The surface's corners' radius (px), where the layout draws it as a
	/// card.
	corner:   f32,
	/// The surface was laid out since it mounted.
	measured: bool,
	/// Where the view looks.
	cam:      Cam,
	/// A camera flight under way.
	flight:   Option<Flight>,
	/// The view frames the sheets itself: the user has not said where it
	/// looks, here or in the session.
	framing:  bool,
	/// A press on the plane that pans it.
	pan:      Option<input::Pan>,
	/// The zoom a pinch under way asked for, before its rubber band.
	pinch:    Option<f32>,
	/// A press on a sheet's header that moves it.
	drag:     Option<input::Drag>,
	/// A press on a card's resize grip that sizes it.
	sizing:   Option<input::Sizing>,
	/// The dispatcher, while it shows.
	bar:      Option<bar::Open>,
	/// Whether the empty-plane hint is waiting to appear or visible.
	hint:     Hint,
	/// The plane was used: it needs no hint again.
	used:     bool,
	/// The sheets seen at the last sync (`None`: none yet).
	known:    Option<Vec<u64>>,
	/// The block on the plane that had the focus at the last sync.
	focus:    Option<u64>,
	/// A save of the camera is armed.
	saving:   bool,
	/// The sheet the camera last flew to frame and where that took it
	/// ([`frame`]): while it still looks from there, what comes to hang off
	/// the sheet is framed too ([`reframe`]).
	framed:   Option<(u64, Cam)>,
	/// What its sheets' agents write, hung off them.
	#[cfg(desktop)]
	files:    artifacts::Artifacts,
	/// How many tiles a `workplane tiles` command waits for.
	#[cfg(native)]
	awaited:  usize,
	/// The cards its sheets wear.
	chrome:   chrome::Chrome,
	/// Each sheet's ring of subagents.
	rings:    ring::Rings,
	/// The surface a sheet, card or tile opened into.
	xp:       xp::Xp,
}

impl WorkplaneView {
	/// Whether the keyboard focus is on the plane or in its dispatcher.
	pub fn holds_focus(&self, ui: &Document) -> bool {
		ui.focused().is_some_and(|f| {
			ui.inclusive_ancestors(f)
				.any(|n| n == self.root || n == self.over)
		})
	}

	/// Gives the plane the keys.
	pub fn focus(&self, ui: &mut Document) {
		ui.focus(self.root);
	}

	/// Takes what it mounted outside its pane away, as its pane closes: its
	/// layer above the cards, its ring's cards and what it put on its
	/// sheets' panes.
	fn release(&self, ui: &mut Document, stage: &Stage) {
		self.xp.release(ui, stage, self.id);
		self.rings.release(ui);
		self.chrome.release(ui, stage, self.id);
		if ui.contains(self.over) {
			ui.remove(self.over);
		}
	}

	/// `tab`'s sheets as the view shows them: a sheet being moved lies
	/// where the pointer has it, and a card being sized measures what the
	/// pointer asks.
	fn sheets(&self, tab: &Tab) -> Vec<Sheet> {
		let mut sheets = tab.sheets.clone();
		if let Some(drag) = &self.drag
			&& let Some(sheet) = sheets.iter_mut().find(|s| s.pane == drag.pane)
		{
			sheet.at = drag.at;
		}
		if let Some(sizing) = &self.sizing
			&& let Some(sheet) = sheets.iter_mut().find(|s| s.holds(sizing.pane))
		{
			if !sizing.tile {
				sheet.resize(sizing.now);
			} else if let Some(tile) = sheet.tiles.iter_mut().find(|t| t.pane == sizing.pane) {
				tile.size = sizing.now;
			}
		}
		sheets
	}

	/// What places its boxes now.
	fn lens(&self) -> Lens {
		Lens {
			v:      self.v,
			origin: self.origin,
			cam:    self.cam,
			rests:  self.flight.is_none(),
			recede: self.xp.recede(),
			corner: self.corner,
		}
	}

	/// The stage point (px) plane point `at` shows at under camera `cam`,
	/// the plane at rest.
	fn stage_point(&self, cam: &Cam, at: Vec2) -> Vec2 {
		Lens { cam: *cam, recede: None, ..self.lens() }.to_stage(at)
	}

	/// The plane point under surface point `at` (px from its corner).
	fn to_plane(&self, at: Vec2) -> Vec2 {
		let p = plane::s2w(&self.v, &self.cam, at.x, at.y);
		Vec2::new(p.x as f32, p.y as f32)
	}

	/// Where `tab`'s sheets and tiles show ([`Lens::plan`]): a sheet whose
	/// ring turned it from the front in depth ([`ring::Rings::pose`]), the
	/// block a surface opened into where the surface is ([`xp::Xp::place`]).
	fn plan(&self, tab: &Tab) -> Plan {
		let sheets = self.sheets(tab);
		let lens = self.lens();
		let mut plan = lens.plan(&sheets);
		self.rings.pose(&lens, &sheets, &mut plan);
		self.xp.place(&mut plan);
		plan
	}

	/// Writes the camera to the threads' layer and the grid, when it
	/// changed: the plane in sight, receding behind a surface opening over
	/// it ([`xp`]).
	fn write_camera(&self, ui: &mut Document) {
		let t = plane::translation(&self.v, &self.cam);
		let (t, k) = match self.xp.recede() {
			// The surface's point `p` recedes to `(to - origin)(1 - s) + p·s`.
			Some((to, s)) => {
				let c = (to - self.origin) * (1.0 - s);
				(Vec2::new(c.x + t.x as f32 * s, c.y + t.y as f32 * s), self.cam.k * s)
			},
			None => (Vec2::new(t.x as f32, t.y as f32), self.cam.k),
		};
		let round = |v: f32, to: f32| (v * to).round() / to;
		let (tx, ty) = (round(t.x, 100.0), round(t.y, 100.0));
		let k = round(k, 10_000.0);
		struct Camera;
		ui.memo::<Camera, _>(self.root, (tx, ty, k), |doc, root| {
			doc.style(self.world)
				.set(Property::Transform, [Transform::translate(tx, ty), Transform::scale(k)]);
			let pitch = || Some(Length::Px(round(GRID * k, 100.0)));
			let grid = grid(doc, root);
			doc.style(grid)
				.set(Property::BackgroundSize, Css::Sizes([BgSize::Explicit(pitch(), pitch())].into()))
				.set(
					Property::BackgroundPosition,
					Css::Positions(
						[Position { x: Length::Px(round(tx, 10.0)), y: Length::Px(round(ty, 10.0)) }]
							.into(),
					),
				);
		});
	}

	/// Starts the camera toward `to` over `ms` at time `now`: a flight, or
	/// a jump when it is too short to see. The user's own moves stop
	/// counting as framing only through their callers.
	fn fly(&mut self, to: Cam, ms: f64, now: f64) {
		self.flight = match plane::plan(&self.v, self.cam, to, ms, now) {
			Flown::Jump => {
				self.cam = to;
				None
			},
			Flown::Fly(flight) => Some(flight),
		};
	}

	/// Where the camera is heading: a flight's end, else where it is.
	fn heading(&self) -> Cam {
		self.flight.map_or(self.cam, |f| f.to)
	}

	/// The camera framing `boxes` (everything when there is none: the
	/// plane's origin at 100%).
	fn framing(&self, boxes: &[WorldBox]) -> Cam {
		if boxes.is_empty() {
			return Cam { x: 0.0, y: 0.0, k: 1.0 };
		}
		plane::fit_box(&self.v, &plane::union_box(boxes), PAD, FIT_K)
	}
}

/// `frame` as the camera math takes boxes.
const fn world_box(frame: Rect) -> WorldBox {
	WorldBox { x: frame.x, y: frame.y, w: frame.w, h: frame.h }
}

/// The cards of `tab`'s plane in sight on a stage of `size` px, back to
/// front.
///
/// The tab's thumbnail draws them ([`super::thumbs`]): as its view shows
/// them, or, the view never laid out, as it will (where the session says
/// it looks, else framing them all). None when `tab` holds no Workplane.
pub fn cards(stage: &Stage, session: &Session, tab: &Tab, size: Size) -> Vec<Card> {
	let Node::Leaf(id) = tab.root else {
		return Vec::new();
	};
	if tab.sheets.is_empty() || size.w <= 0.0 || size.h <= 0.0 {
		return Vec::new();
	}
	let coming = || {
		let v = Viewport { ox: 0.0, oy: 0.0, w: size.w, h: size.h };
		let boxes: Vec<WorldBox> = tab
			.sheets
			.iter()
			.map(|s| world_box(s.footprint()))
			.collect();
		let cam = session
			.pane(id)
			.and_then(Pane::workplane)
			.and_then(|block| block.camera)
			.unwrap_or_else(|| plane::fit_box(&v, &plane::union_box(&boxes), PAD, FIT_K));
		Lens { v, origin: Vec2::ZERO, cam, rests: true, recede: None, corner: 0.0 }
	};
	let lens = stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.filter(|view| view.measured)
		.map_or_else(coming, WorkplaneView::lens);
	lens
		.plan(&tab.sheets)
		.0
		.into_iter()
		.filter(|(_, p)| !p.away)
		.map(|(pane, p)| Card {
			pane,
			rect: Rect::new(p.x / size.w, p.y / size.h, p.w * p.k / size.w, p.h * p.k / size.h),
			zoom: p.k,
			size: Size::new(p.w, p.h),
		})
		.collect()
}

/// Actions emitted by a Workplane's retained subtree and scoped timers.
#[derive(Clone, Copy)]
pub(super) enum WorkplaneAction {
	Measure,
	ShowHint,
	SaveCamera,
	TickChrome,
}

fn grid(doc: &mut Document, root: NodeId) -> NodeId {
	ui!(retain doc, root => <div class="tn-wp-grid" aria-hidden="true"/>)
}

enum Hint {
	Hidden,
	Waiting(TimerId),
	Visible,
}

fn render_hint(doc: &mut Document, root: NodeId, visible: bool) {
	ui!(retain doc, root =>
		<div class="tn-wp-hint" class:on={visible} aria-hidden="true" memo={visible}>
			<div class="tn-wp-ring"><i></i></div>
			<div class="tn-wp-h1">{tr!("stage.workplane.hint_start")}</div>
			<div class="tn-wp-h2"><Kbd key="N"/><span>{tr!("stage.workplane.hint_key")}</span></div>
		</div>
	);
}

/// Mounts Workplane `id`'s view: its surface into pane body `body`, its
/// dispatcher's layer into `stage` above the panes. Where the session says
/// the view looks comes back.
fn mount(
	ui: &mut Document,
	stage: NodeId,
	body: NodeId,
	id: u64,
	block: &WorkplaneBlock,
) -> WorkplaneView {
	let root = ui!(retain ui, body =>
		<div class="tn-wp" tabindex="0" role="group" aria-label={tr!("stage.workplane.plane")}/>
	);
	grid(ui, root);
	let world = ui!(retain ui, root => <div class="tn-wp-world" aria-hidden="true"/>);
	render_hint(ui, root, false);
	// The stage is shared by all planes. Give each plane its own layer,
	// rather than sharing a single retained site under the stage.
	let over = ui.create(Tag::Div);
	ui.append(stage, over);
	ui!(patch ui, over => <div class="tn-wp-over off"/>);
	let threads = threads::Threads::mount(ui, world);
	input::install(ui, root, id);
	ui.on_action::<WorkplaneAction>(root, move |doc, action| {
		match *action {
			WorkplaneAction::TickChrome => {
				// Periodic clock tick patches only card components; avoid
				// marking the entire window stale via untracked `defer`.
				super::defer_tracked(doc, move |app| {
					if let Some(view) = app.stage.registered_mut::<WorkplaneView>(id) {
						view.chrome.timer = None;
					}
					if shown(app) == Some(id) {
						chrome::sync(app, id);
					}
				});
			},
			WorkplaneAction::Measure => super::defer(doc, move |app| measure(app, id)),
			WorkplaneAction::ShowHint => super::defer(doc, move |app| show_hint(app, id)),
			WorkplaneAction::SaveCamera => super::defer(doc, move |app| save_camera(app, id)),
		}
		true
	});
	ui.after_layout(root, move |doc| {
		doc.emit(root, WorkplaneAction::Measure);
	});
	WorkplaneView {
		id,
		root,
		world,
		threads,
		over,
		v: Viewport::default(),
		origin: Vec2::ZERO,
		corner: 0.0,
		measured: false,
		cam: block.camera.unwrap_or(Cam { x: 0.0, y: 0.0, k: 1.0 }),
		flight: None,
		framing: block.camera.is_none(),
		pan: None,
		pinch: None,
		drag: None,
		sizing: None,
		bar: None,
		hint: Hint::Hidden,
		used: false,
		known: None,
		focus: None,
		saving: false,
		framed: None,
		#[cfg(desktop)]
		files: artifacts::Artifacts::default(),
		#[cfg(native)]
		awaited: 0,
		chrome: chrome::Chrome::default(),
		rings: ring::Rings::default(),
		xp: xp::Xp::default(),
	}
}

/// Wires what the stage hears for whichever Workplane it shows: zoom
/// gestures anywhere over its tab ([`input::attach`]).
pub fn attach(ui: &mut Document, stage: NodeId) {
	// The plane, its cards, the ring and the expanded surface are siblings
	// on the stage, not descendants of the Workplane's pane.
	ui.attach_component_sheets(stage, super::stage::STAGE_HOST, &[WORKPLANE, RING, XP]);
	input::attach(ui, stage);
	xp::attach(ui, stage);
}

/// The Workplane the session's tab holds, once its view is mounted.
pub fn shown(app: &Tern) -> Option<u64> {
	let Node::Leaf(id) = app.session.tab()?.root else {
		return None;
	};
	app.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.map(|_| id)
}

/// Follows what the shown Workplane's blocks drew.
///
/// Their sheets' cards say what they do now ([`chrome`]), and what their
/// agents wrote hangs off them ([`artifacts`]). The window's poll calls it
/// after the session's, when a block drew.
pub fn heard(app: &mut Tern) {
	let Some(id) = shown(app) else {
		return;
	};
	chrome::sync(app, id);
	#[cfg(desktop)]
	artifacts::heard(app, id);
}

/// The focused pane, when it is a Workplane.
pub fn focused(app: &Tern) -> Option<u64> {
	app.session
		.focused()
		.filter(|p| p.is_workplane())
		.map(|p| p.id)
}

/// The tab whose plane is Workplane `id`'s.
fn tab_of(app: &Tern, id: u64) -> Option<&Tab> {
	app.session.tabs.iter().find(|t| t.root == Node::Leaf(id))
}

/// Where the panes on `tab`'s plane show, for the stage laying `tab` out;
/// nothing for a tab without a Workplane, or one not measured yet.
pub fn plan(app: &Tern, tab: Option<&Tab>) -> Plan {
	let Some(tab) = tab.filter(|t| !t.sheets.is_empty()) else {
		return Plan::default();
	};
	let Node::Leaf(id) = tab.root else {
		return Plan::default();
	};
	app.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.map_or_default(|view| view.plan(tab))
}

/// Writes the box `p` to element `root` (a pane on the plane, or a card
/// the ring draws): laid out at its plane size where the camera puts it,
/// its paint scaled about its corner, then posed in depth about its center
/// ([`Depth`]): its opacity, blur and the fog its card washes with
/// (`--wp-fog`) with it.
pub(super) fn write(ui: &mut Document, root: NodeId, p: &Placed) {
	let mut style = InlineStyle::new()
		.with(Property::Left, Length::Px(p.x))
		.with(Property::Top, Length::Px(p.y))
		.with(Property::Width, Length::Px(p.w))
		.with(Property::Height, Length::Px(p.h))
		.with(Property::ZIndex, p.z);
	let tf = p.transform();
	if let Some(d) = p.depth {
		if d.opacity < 1.0 {
			style = style.with(Property::Opacity, d.opacity.max(0.0));
		}
		if d.blur > 0.12 {
			style = style.with(Property::Filter, vec![FilterFn::Blur(Length::Px(d.blur))]);
		}
	}
	if !p.away
		&& let Some(inset) = p.clip(&tf)
	{
		style = style.with(Property::ClipPath, Css::from(inset));
	}
	if !tf.is_empty() {
		style = style.with(Property::Transform, tf);
	}
	let fog = p.depth.map_or(0.0, |d| d.fog.clamp(0.0, 1.0));
	ui.set_style(root, style.with_var("--wp-fog", fog));
	ui.toggle_class(root, "away", p.away);
}

/// Writes Workplane `id`'s camera: the grid, the threads' layer and the
/// boxes of the panes on its plane. The stage also writes these boxes
/// when panes leave the plane, so derive them from the current plan.
fn apply(app: &mut Tern, id: u64) {
	let Tern { ui, stage, session, .. } = app;
	let Some(view) = stage
		.registered::<WorkplaneView>(id)
		.filter(|v| v.measured && !ui.has_class(v.over, "off"))
	else {
		return;
	};
	let tab = session.tabs.iter().find(|t| t.root == Node::Leaf(id));
	view.write_camera(ui);
	let Some(tab) = tab else {
		return;
	};
	for (pane, p) in view.plan(tab).0 {
		if let Some(root) = stage.pane_root(pane) {
			write(ui, root, &p);
		}
	}
}

/// Reads Workplane `id`'s surface once it is laid out or its size changed,
/// and writes the camera for it; the first time, a view that frames the
/// sheets itself frames them.
fn measure(app: &mut Tern, id: u64) {
	let stage = app.ui.rect_now(app.stage.root()).raw();
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
	else {
		return;
	};
	let r = app.ui.rect_now(view.root).raw();
	if r.w <= 0.0 || r.h <= 0.0 {
		return;
	}
	let v = Viewport { ox: 0.0, oy: 0.0, w: r.w, h: r.h };
	let origin = Vec2::new(r.x - stage.x, r.y - stage.y);
	let corner = {
		let style = &app.ui.node(view.root).style().computed;
		match style.get(Property::BorderTopLeftRadius) {
			Css::Radius(rx, _) | Css::Length(rx) => rx.resolve(&style.length_context(r.w)),
			_ => 0.0,
		}
	};
	if view.measured && v == view.v && origin == view.origin && corner == view.corner {
		return;
	}
	let first = !std::mem::replace(&mut view.measured, true);
	(view.v, view.origin, view.corner) = (v, origin, corner);
	let framing = first && view.framing;
	if framing {
		let boxes = occupied(app, id);
		if let Some(view) = app
			.stage
			.registered_mut::<crate::view::workplane::WorkplaneView>(id)
		{
			view.cam = view.framing(&boxes);
		}
	}
	apply(app, id);
}

/// The boxes of everything on Workplane `id`'s plane: each sheet with what
/// hangs off it.
fn occupied(app: &Tern, id: u64) -> Vec<WorldBox> {
	tab_of(app, id).map_or_default(|tab| {
		tab.sheets
			.iter()
			.map(|s| world_box(s.footprint()))
			.collect()
	})
}

/// The surface point (px from its corner) under window point (`x`, `y`).
fn local(app: &Tern, id: u64, x: f32, y: f32) -> Option<Vec2> {
	let view = app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)?;
	let r = app.ui.rect_now(view.root).raw();
	Some(Vec2::new(x - r.x, y - r.y))
}

/// Flies Workplane `id`'s camera to `to` over `ms`.
fn fly_to(app: &mut Tern, id: u64, to: Cam, ms: f64) {
	let now = app.ui.now;
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
	{
		view.fly(to, ms, now);
	}
	apply(app, id);
}

/// Moves Workplane `id`'s camera at once, as the user's hand does: no
/// flight goes on, and the view stops framing the sheets itself.
fn steer(app: &mut Tern, id: u64, to: impl FnOnce(&WorkplaneView) -> Cam) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
	{
		view.cam = to(view);
		view.flight = None;
		view.framing = false;
	}
	apply(app, id);
}

/// Zooms by `f` about surface point `at`, within the zoom limits.
fn zoom_by(app: &mut Tern, id: u64, f: f32, at: Vec2) {
	steer(app, id, |view| plane::zoom_about(&view.v, &view.cam, f, at.x, at.y));
}

/// One pinch step by `scale` about surface point `at`: a phased gesture
/// follows the fingers past the zoom limits on a rubber band and settles
/// back inside when they lift; phaseless steps (Ctrl-wheel pinches) clamp.
fn magnify(app: &mut Tern, id: u64, scale: f32, phase: ScrollPhase, at: Vec2) {
	if phase == ScrollPhase::None {
		zoom_by(app, id, scale, at);
		return;
	}
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
	else {
		return;
	};
	if phase == ScrollPhase::Began {
		view.pinch = None;
	}
	let raw = view.pinch.unwrap_or(view.cam.k) * scale;
	view.pinch = Some(raw);
	let lifted = matches!(phase, ScrollPhase::Ended | ScrollPhase::Canceled);
	if lifted {
		view.pinch = None;
	}
	steer(app, id, |view| plane::zoom_to(&view.v, &view.cam, plane::rubber(raw), at.x, at.y));
	if lifted
		&& let Some(view) = app
			.stage
			.registered::<crate::view::workplane::WorkplaneView>(id)
	{
		let inside = view.cam.k.clamp(plane::K_MIN, plane::K_MAX);
		if inside != view.cam.k {
			let to = plane::zoom_to(&view.v, &view.cam, inside, at.x, at.y);
			fly_to(app, id, to, SETTLE_MS);
		}
	}
}

/// A two-finger double tap at surface point `at`: from everything framed,
/// or any zoom below 100%, to 100% centered there; from 100% or closer,
/// back to everything. Judged by where a flight is heading, so a second
/// tap during it turns it around.
fn smart_magnify(app: &mut Tern, id: u64, at: Vec2) {
	let boxes = occupied(app, id);
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
	else {
		return;
	};
	let (all, cam) = (view.framing(&boxes), view.heading());
	let framed = (cam.k - all.k).abs() < 0.01 && (cam.x - all.x).hypot(cam.y - all.y) * cam.k < 8.0;
	let to = if framed || cam.k < 0.995 {
		let p = view.to_plane(at);
		Cam { x: p.x, y: p.y, k: 1.0 }
	} else {
		all
	};
	view.framing = false;
	fly_to(app, id, to, ZOOM_MS);
}

/// Zooms about the surface's center by a key: `step` steps in (or out,
/// negative), `None` to 100%. From where a flight is heading, so repeated
/// keys add up.
fn zoom_key(app: &mut Tern, id: u64, step: Option<i32>) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
	else {
		return;
	};
	let cam = view.heading();
	let k = step.map_or(1.0, |n| (cam.k * ZOOM_STEP.powi(n)).clamp(plane::K_MIN, plane::K_MAX));
	view.framing = false;
	fly_to(app, id, Cam { k, ..cam }, ZOOM_MS);
}

/// Flies to everything on the plane; the view frames the sheets itself
/// again.
fn frame_all(app: &mut Tern, id: u64) {
	let boxes = occupied(app, id);
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
	else {
		return;
	};
	let to = view.framing(&boxes);
	view.framing = true;
	fly_to(app, id, to, FIT_MS);
}

/// Flies to the sheet pane `pane` is or hangs off, with what hangs off it.
pub fn frame(app: &mut Tern, id: u64, pane: u64) {
	let sheet = tab_of(app, id).and_then(|tab| tab.sheet_of(pane));
	let Some((sheet, all)) = sheet.map(|s| (s.pane, world_box(s.footprint()))) else {
		return;
	};
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
	else {
		return;
	};
	let to = view.framing(&[all]);
	view.framed = Some((sheet, to));
	fly_to(app, id, to, FLY_MS);
}

/// Frames sheet `sheet` anew when the camera still looks from where
/// framing it last took it: what came to hang off the sheet shows, and a
/// view the user chose since stays theirs.
#[cfg(desktop)]
fn reframe(app: &mut Tern, id: u64, sheet: u64) {
	let near = |a: Cam, b: Cam| {
		(a.x - b.x).abs() < 0.5 && (a.y - b.y).abs() < 0.5 && (a.k - b.k).abs() < 1e-3
	};
	let still = app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.is_some_and(|view| {
			view.pan.is_none()
				&& view.pinch.is_none()
				&& view.drag.is_none()
				&& view.sizing.is_none()
				&& view
					.framed
					.is_some_and(|(pane, at)| pane == sheet && near(view.heading(), at))
		});
	if still {
		frame(app, id, sheet);
	}
}

/// Moves the camera just enough to show block `pane` of the plane whole,
/// when part of it lies out of sight; one larger than the surface shows
/// from its top left.
fn reveal(app: &mut Tern, id: u64, pane: u64) {
	let frame = tab_of(app, id).and_then(|tab| {
		let sheet = tab.sheet_of(pane)?;
		if sheet.pane == pane {
			return Some(sheet.frame());
		}
		let tiles = sheet.tile_frames();
		tiles
			.into_iter()
			.find(|(tile, _)| *tile == pane)
			.map(|(_, f)| f)
	});
	let (Some(frame), Some(view)) = (
		frame,
		app.stage
			.registered::<crate::view::workplane::WorkplaneView>(id),
	) else {
		return;
	};
	let cam = view.heading();
	let at = plane::w2s(&view.v, &cam, frame.x, frame.y);
	let (x, y) = (at.x as f32, at.y as f32);
	let (w, h) = (frame.w * cam.k, frame.h * cam.k);
	// How far the box sticks out on one axis: past the far edge unless that
	// would hide its near one.
	let out = |at: f32, len: f32, room: f32| {
		if at < REVEAL || len > room - 2.0 * REVEAL {
			at - REVEAL
		} else {
			(at + len - (room - REVEAL)).max(0.0)
		}
	};
	let (dx, dy) = (out(x, w, view.v.w), out(y, h, view.v.h));
	if dx.abs() < 0.5 && dy.abs() < 0.5 {
		return;
	}
	let to = Cam { x: cam.x + dx / cam.k, y: cam.y + dy / cam.k, k: cam.k };
	fly_to(app, id, to, ZOOM_MS);
}

/// The Workplane's stage registration: its dispatcher's layer goes in the
/// stage, above the panes.
pub(in crate::view) static FACTORY: super::block::Factory = super::block::Factory {
	accepts: |_, pane| pane.workplane().is_some(),
	prepare: None,
	mount:   |mut cx| {
		cx.chrome(tern_icons::Icon::Diagram, "workplane");
		let block = cx.pane.workplane().expect("a Workplane");
		Box::new(mount(cx.ui, cx.stage, cx.slots.body, cx.pane.id, block))
	},
	sync:    Some(sync),
	detach:  Some(|app, id| {
		let Tern { ui, stage, .. } = app;
		if let Some(plane) = stage.registered::<WorkplaneView>(id) {
			plane.release(ui, stage);
		}
	}),
	focus:   Some(|app, id| {
		super::block::take_keys(app, id, WorkplaneView::holds_focus, WorkplaneView::focus);
	}),
	fit:     Some(measure),
	head:    None,
	phone:   None,
};

/// Shows what the session says of Workplane `id`.
///
/// Its dispatcher's layer shows with its tab, and the one shown gets its
/// threads, its hint and the boxes of the panes on its plane. A sheet that
/// came since the last sync arrives and the camera flies to it; a block of
/// the plane that took the focus by the keys is brought into sight.
fn sync(app: &mut Tern, id: u64) {
	let showing = app
		.stage
		.pane_root(id)
		.is_some_and(|root| !app.ui.has_class(root, "off"));
	let Some(view) = app.stage.registered::<WorkplaneView>(id) else {
		return;
	};
	app.ui.toggle_class(view.over, "off", !showing);
	if showing {
		sync_shown(app, id);
		return;
	}
	bar::close(app, id, true);
	let Tern { stage, session, ui, .. } = app;
	if let Some(tab) = session.tabs.iter().find(|t| t.root == Node::Leaf(id))
		&& let Some(view) = stage.registered_mut::<WorkplaneView>(id)
	{
		let mut chrome = std::mem::take(&mut view.chrome);
		chrome.prune(ui, stage, id, tab);
		stage
			.registered_mut::<WorkplaneView>(id)
			.expect("mounted plane")
			.chrome = chrome;
	}
}

/// [`sync`] for the Workplane the stage shows.
fn sync_shown(app: &mut Tern, id: u64) {
	// The surface may have moved without a resize, which its size observer
	// misses: the Files pane hiding moves the stage back.
	measure(app, id);
	let Tern { ui, stage, session, .. } = app;
	let Some(tab) = session.tabs.iter().find(|t| t.root == Node::Leaf(id)) else {
		return;
	};
	let Some(view) = stage.registered_mut::<crate::view::workplane::WorkplaneView>(id) else {
		return;
	};
	let sheets: Vec<u64> = tab.sheets.iter().map(|s| s.pane).collect();
	let focus = Some(tab.focus).filter(|&f| tab.on_plane(f));
	let came = view
		.known
		.as_ref()
		.and_then(|known| sheets.iter().rev().find(|s| !known.contains(s)).copied());
	let refocused = view.focus != focus;
	view.known = Some(sheets);
	view.focus = focus;
	let pressed = ui.input().pressed().is_some();
	hint(app, id);
	if let Some(pane) = came {
		arrive(app, pane);
		frame(app, id, pane);
	} else if let Some(pane) = focus.filter(|_| refocused && !pressed) {
		reveal(app, id, pane);
	}
	chrome::sync(app, id);
	ring::sync(app, id);
	xp::sync(app, id);
	redraw(app, id);
	#[cfg(desktop)]
	artifacts::watch(app, id);
}

/// Draws Workplane `id`'s plane again from the session and what the view
/// holds of its own (a sheet under the pointer): the threads, then the
/// boxes.
fn redraw(app: &mut Tern, id: u64) {
	let Tern { ui, stage, session, .. } = app;
	let tab = session.tabs.iter().find(|t| t.root == Node::Leaf(id));
	if let (Some(tab), Some(view)) =
		(tab, stage.registered_mut::<crate::view::workplane::WorkplaneView>(id))
	{
		let sheets = view.sheets(tab);
		view.threads.sync(ui, &sheets, view.focus);
	}
	apply(app, id);
}

/// Plays sheet `pane`'s arrival on its pane (`.arrive`, workplane.css).
fn arrive(app: &mut Tern, pane: u64) {
	let Some(root) = app.stage.pane_root(pane) else {
		return;
	};
	app.ui.add_class(root, "arrive");
	app.ui.after_for(root, ARRIVE_MS, move |doc| {
		doc.remove_class(root, "arrive");
	});
}

/// Shows Workplane `id`'s hint once an empty plane has rested unused for
/// [`HINT_MS`], and hides it as soon as the plane holds a sheet, its
/// dispatcher opens or it was used.
fn hint(app: &mut Tern, id: u64) {
	let empty = tab_of(app, id).is_some_and(|t| t.sheets.is_empty());
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
	else {
		return;
	};
	let wanted = empty && !view.used && view.bar.is_none();
	if !wanted {
		match std::mem::replace(&mut view.hint, Hint::Hidden) {
			Hint::Waiting(timer) => {
				app.ui.cancel_timer_for(view.root, timer);
			},
			Hint::Visible => render_hint(&mut app.ui, view.root, false),
			Hint::Hidden => {},
		}
		return;
	}
	if !matches!(view.hint, Hint::Hidden) {
		return;
	}
	let root = view.root;
	view.hint = Hint::Waiting(app.ui.after_for(root, HINT_MS, move |doc| {
		doc.emit(root, WorkplaneAction::ShowHint);
	}));
}

fn show_hint(app: &mut Tern, id: u64) {
	let empty = tab_of(app, id).is_some_and(|t| t.sheets.is_empty());
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
	else {
		return;
	};
	if !matches!(view.hint, Hint::Waiting(_)) {
		return;
	}
	view.hint = if empty && !view.used && view.bar.is_none() {
		render_hint(&mut app.ui, view.root, true);
		Hint::Visible
	} else {
		Hint::Hidden
	};
}

/// Steps every Workplane's motion; whether anything still moves.
///
/// The cameras in flight first ([`step_flight`], which saves one that came
/// to rest), then a surface opening or closing ([`xp::tick`]) and each
/// ring's springs ([`ring::tick`]).
pub fn tick(app: &mut Tern) -> bool {
	let now = app.ui.now;
	let occluded = app.ui.occluded();
	let active = shown(app);
	let mut flying = false;
	for id in app
		.stage
		.registered_ids::<crate::view::workplane::WorkplaneView>()
	{
		if Some(id) == active
			&& let Some(view) = app.stage.registered::<WorkplaneView>(id)
			&& view.chrome.hidden != occluded
		{
			chrome::sync(app, id);
		}
		// The camera first: the surface's recede and the rings' cards
		// follow where it is this frame.
		flying |= step_flight(app, id, now);
		flying |= xp::tick(app, id, now);
		flying |= ring::tick(app, id, now);
	}
	flying
}

/// Steps Workplane `id`'s camera flight to app time `now`; true while it
/// still flies.
///
/// It writes the boxes where the camera got to; once the camera rests
/// where the session does not keep it, it saves it shortly.
fn step_flight(app: &mut Tern, id: u64, now: f64) -> bool {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
	else {
		return false;
	};
	if let Some(flight) = view.flight {
		let p = flight.progress(now);
		let flying = p < 1.0;
		if flying {
			view.cam = flight.at(p);
		} else {
			// It lands where it was sent, not a rounding away.
			view.cam = flight.to;
			view.flight = None;
		}
		apply(app, id);
		return flying;
	}
	let saved = app
		.session
		.pane(id)
		.and_then(Pane::workplane)
		.and_then(|b| b.camera);
	if !view.saving && !view.framing && saved != Some(view.cam) {
		view.saving = true;
		let root = view.root;
		app.ui.after_for(root, CAMERA_MS, move |doc| {
			doc.emit(root, WorkplaneAction::SaveCamera);
		});
	}
	false
}

/// Saves where Workplane `id`'s view looks, unless it still moves.
fn save_camera(app: &mut Tern, id: u64) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::workplane::WorkplaneView>(id)
	else {
		return;
	};
	if view.flight.is_some() || view.pan.is_some() || view.pinch.is_some() {
		let root = view.root;
		app.ui.after_for(root, CAMERA_MS, move |doc| {
			doc.emit(root, WorkplaneAction::SaveCamera);
		});
		return;
	}
	view.saving = false;
	let camera = view.cam;
	// The structure keeps it (an unchanged one publishes nothing).
	app.session.set_workplane_camera(id, camera);
	app.session.publish();
}

/// Opens a Workplane in a tab of its own and shows it: the palette's New
/// Workplane.
pub fn open(app: &mut Tern) {
	super::palette::close(app);
	app.session.new_workplane();
	app.render();
}

/// What a Workplane shows, without focusing it: its sheets, what hangs off
/// each and where the view looks.
pub fn read(app: &Tern, id: u64) -> Value {
	let sheets: Vec<Value> = tab_of(app, id).map_or_default(|tab| {
		tab.sheets
			.iter()
			.map(|s| {
				let tiles: Vec<u64> = s.tiles.iter().map(|t| t.pane).collect();
				json!({ "pane": s.pane, "x": s.at.x, "y": s.at.y, "tiles": tiles })
			})
			.collect()
	});
	let camera = app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.map(|v| json!({ "x": v.cam.x, "y": v.cam.y, "zoom": v.cam.k }));
	json!({ "title": crate::session::workplane::TITLE, "sheets": sheets, "camera": camera })
}

/// The shown Workplane's view state, for `ctl state` and scenarios: where
/// it looks, whether its dispatcher and hint show, and where each pane on
/// its plane shows on the stage.
pub fn state(app: &Tern) -> Value {
	let Some(view) = shown(app).and_then(|id| {
		app.stage
			.registered::<crate::view::workplane::WorkplaneView>(id)
	}) else {
		return Value::Null;
	};
	let placed: Vec<Value> = plan(app, app.session.tab())
		.0
		.into_iter()
		.filter(|(pane, _)| view.measured && app.stage.pane_root(*pane).is_some())
		.map(|(pane, p)| {
			json!({
				"pane": pane, "x": p.x, "y": p.y, "w": p.w, "h": p.h, "zoom": p.k,
				"tile": p.tile, "away": p.away,
			})
		})
		.collect();
	json!({
		"pane": view.id,
		"camera": { "x": view.cam.x, "y": view.cam.y, "zoom": view.cam.k },
		"flying": view.flight.is_some(),
		"dispatcher": view.bar.is_some(),
		"hint": matches!(view.hint, Hint::Visible),
		"xp": xp::state(view),
		"placed": placed,
		"rings": ring::state(view),
	})
}

/// A `workplane` world command. Every command but `workplane new` acts on
/// the Workplane the window shows.
#[cfg(native)]
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Script {
	/// Opens a Workplane in a tab of its own and shows it.
	#[op("workplane new")]
	New,
	/// Opens the dispatcher at the middle of the plane's surface.
	#[op("workplane bar")]
	Bar,
	/// Opens the dispatcher at a point of the plane's surface (px from its
	/// top left), as a double-click there does.
	#[op("workplane bar {x} {y}")]
	BarAt(i32, i32),
	/// Dispatches an agent on a prompt from the middle of the surface, as
	/// submitting the dispatcher there does.
	#[op("workplane run {prompt...}")]
	Run(String),
	/// Frames everything on the plane.
	#[op("workplane fit")]
	Fit,
	/// Sets the zoom (percent) about the middle of the surface, at once.
	#[op("workplane zoom {percent}")]
	Zoom(u32),
	/// Pans by an offset (px on the stage), at once.
	#[op("workplane pan {dx} {dy}")]
	Pan(i32, i32),
	/// Moves a sheet (1-based, in the order they came) by an offset (plane
	/// px), as dragging its header does.
	#[op("workplane move {nth} {dx} {dy}")]
	Move(u32, i32, i32),
	/// Sizes a sheet (1-based, in the order they came) to a width and
	/// height (plane px), as dragging its corner does.
	#[op("workplane size {nth} {w} {h}")]
	Resize(u32, u32, u32),
	/// Waits (real time) until that many tiles hang off the plane's sheets:
	/// a file an agent writes hangs there once its directory was read.
	#[op("workplane tiles {count}")]
	Tiles(u32),
	/// Goes into a sheet (1-based, in the order they came), as clicking it
	/// does: its block opens over the plane.
	#[op("workplane enter {nth}")]
	Enter(u32),
	/// Goes into subagent `name` of a sheet's agent, as clicking its card at
	/// the ring's front does.
	#[op("workplane enter {nth} agent {name...}")]
	EnterAgent(u32, String),
	/// Goes into a tile (1-based, in the order it came) of a sheet.
	#[op("workplane enter {nth} tile {tile}")]
	EnterTile(u32, u32),
	/// Leaves the surface the plane went into, as Escape does.
	#[op("workplane leave")]
	Leave,
	/// Turns a sheet's ring back to the sheet.
	#[op("workplane turn {nth}")]
	Turn(u32),
	/// Turns a sheet's ring to subagent `name`, as clicking its card does.
	#[op("workplane turn {nth} {name...}")]
	TurnTo(u32, String),
	/// Waits (real time) until the plane's rings show that many subagent
	/// cards.
	#[op("workplane subagents {count}")]
	Subagents(u32),
}

/// Whether the shown Workplane's rings show the cards a `workplane
/// subagents` command waits for (none shown: nothing to wait for).
#[cfg(native)]
fn subagents_shown(app: &Tern) -> bool {
	let Some(id) = shown(app) else {
		return true;
	};
	let awaited = app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.map_or(0, |view| view.awaited);
	ring::cards(app, id) >= awaited
}

/// Whether the shown Workplane holds the tiles a `workplane tiles` command
/// waits for (none shown: nothing to wait for).
#[cfg(native)]
fn tiles_hung(app: &Tern) -> bool {
	let Some(id) = shown(app) else {
		return true;
	};
	let awaited = app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)
		.map_or(0, |view| view.awaited);
	let hung: usize =
		tab_of(app, id).map_or(0, |tab| tab.sheets.iter().map(|s| s.tiles.len()).sum());
	hung >= awaited
}

#[cfg(native)]
impl Script {
	/// Runs it.
	///
	/// # Errors
	/// When the window shows no Workplane, the sheet named is not there or
	/// the agent cannot start.
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		if matches!(self, Self::New) {
			app.session.new_workplane();
			app.render();
			return Ok(Settle::After(SCRIPT_MS));
		}
		let id = shown(app).ok_or_else(|| {
			CommandError::Failed(tr!("blocks.workplane.the_window_shows_no_workplane").into_owned())
		})?;
		let middle = app
			.stage
			.registered::<crate::view::workplane::WorkplaneView>(id)
			.map_or(Vec2::ZERO, |v| Vec2::new(v.v.w, v.v.h) * 0.5);
		let offset = |dx: &i32, dy: &i32| Vec2::new(*dx as f32, *dy as f32);
		let nth_sheet = |app: &Tern, nth: &u32| {
			tab_of(app, id)
				.and_then(|tab| tab.sheets.get((*nth as usize).wrapping_sub(1)))
				.cloned()
				.ok_or_else(|| {
					CommandError::Failed(tr!(
						"blocks.workplane.the_plane_has_no_sheet",
						nth = stencil_i18n::Arg::display(nth),
					))
				})
		};
		match self {
			Self::New => {},
			Self::Bar => bar::open(app, id, middle, ""),
			Self::BarAt(x, y) => bar::open(app, id, offset(x, y), ""),
			Self::Run(prompt) => {
				let at = app
					.stage
					.registered::<crate::view::workplane::WorkplaneView>(id)
					.map_or(Vec2::ZERO, |v| v.to_plane(middle));
				bar::dispatch(app, id, at, prompt).map_err(CommandError::Failed)?;
			},
			Self::Fit => frame_all(app, id),
			Self::Zoom(percent) => {
				let k = (*percent as f32 / 100.0).clamp(plane::K_MIN, plane::K_MAX);
				steer(app, id, |view| plane::zoom_to(&view.v, &view.cam, k, middle.x, middle.y));
			},
			Self::Pan(dx, dy) => {
				let by = offset(dx, dy);
				steer(app, id, |view| {
					let k = view.cam.k;
					Cam { x: view.cam.x + by.x / k, y: view.cam.y + by.y / k, k }
				});
			},
			Self::Move(nth, dx, dy) => {
				let (pane, at) = tab_of(app, id)
					.and_then(|tab| tab.sheets.get((*nth as usize).wrapping_sub(1)))
					.map(|s| (s.pane, s.at))
					.ok_or_else(|| {
						CommandError::Failed(tr!(
							"blocks.workplane.the_plane_has_no_sheet",
							nth = stencil_i18n::Arg::display(nth),
						))
					})?;
				app.session.move_sheet(pane, at + offset(dx, dy));
				app.render();
			},
			Self::Resize(nth, w, h) => {
				let pane = tab_of(app, id)
					.and_then(|tab| tab.sheets.get((*nth as usize).wrapping_sub(1)))
					.map(|s| s.pane)
					.ok_or_else(|| {
						CommandError::Failed(tr!(
							"blocks.workplane.the_plane_has_no_sheet",
							nth = stencil_i18n::Arg::display(nth),
						))
					})?;
				app.session
					.resize_card(pane, Size::new(*w as f32, *h as f32));
				app.render();
			},
			Self::Tiles(count) => {
				if let Some(view) = app
					.stage
					.registered_mut::<crate::view::workplane::WorkplaneView>(id)
				{
					view.awaited = *count as usize;
				}
				return Ok(Settle::Until { done: tiles_hung, then: SCRIPT_MS });
			},
			Self::Enter(nth) => {
				let sheet = nth_sheet(app, nth)?;
				xp::open(app, id, xp::Target::Sheet(sheet.pane));
				return Ok(Settle::After(xp::open_ms() + SCRIPT_MS));
			},
			Self::EnterAgent(nth, name) => {
				let sheet = nth_sheet(app, nth)?;
				xp::open(app, id, xp::Target::Subagent { sheet: sheet.pane, agent: name.clone() });
				return Ok(Settle::After(xp::open_ms() + SCRIPT_MS));
			},
			Self::EnterTile(nth, tile) => {
				let sheet = nth_sheet(app, nth)?;
				let tile = sheet
					.tiles
					.get((*tile as usize).wrapping_sub(1))
					.ok_or_else(|| CommandError::Failed(format!("sheet {nth} has no tile {tile}")))?;
				xp::open(app, id, xp::Target::Tile(tile.pane));
				return Ok(Settle::After(xp::open_ms() + SCRIPT_MS));
			},
			Self::Leave => {
				let closing = xp::close(app, id, false);
				return Ok(Settle::After(if closing { xp::close_ms() } else { 0.0 } + SCRIPT_MS));
			},
			Self::Turn(nth) => {
				let sheet = nth_sheet(app, nth)?;
				ring::turn(app, id, sheet.pane, None).map_err(CommandError::Failed)?;
				return Ok(Settle::Await { on: ring::turned, then: SCRIPT_MS });
			},
			Self::TurnTo(nth, name) => {
				let sheet = nth_sheet(app, nth)?;
				ring::turn(app, id, sheet.pane, Some(name)).map_err(CommandError::Failed)?;
				return Ok(Settle::Await { on: ring::turned, then: SCRIPT_MS });
			},
			Self::Subagents(count) => {
				if let Some(view) = app
					.stage
					.registered_mut::<crate::view::workplane::WorkplaneView>(id)
				{
					view.awaited = *count as usize;
				}
				return Ok(Settle::Await { on: ring::arrived, then: SCRIPT_MS });
			},
		}
		Ok(Settle::After(FLY_MS + SCRIPT_MS))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A lens over a 1000×600 surface at (3, 5) on the stage, its corners
	/// rounded by 12px, looking from (`x`, `y`) at zoom `k`.
	fn lens(x: f32, y: f32, k: f32) -> Lens {
		Lens {
			v:      Viewport { ox: 0.0, oy: 0.0, w: 1000.0, h: 600.0 },
			origin: Vec2::new(3.0, 5.0),
			cam:    Cam { x, y, k },
			rests:  true,
			recede: None,
			corner: 12.0,
		}
	}

	/// The stage point local point (`u`, `v`) of `p`'s box shows at.
	fn shown(p: &Placed, u: f32, v: f32) -> Vec2 {
		let m = transform_matrix(&p.transform(), &LengthContext::default(), p.w, p.h);
		let q = m * Vec4::new(u, v, 0.0, 1.0);
		Vec2::new(p.x + q.x / q.w, p.y + q.y / q.w)
	}

	/// `inset`'s sides in px: top, right, bottom, left.
	fn sides(inset: &InsetRect) -> [f32; 4] {
		[&inset.top, &inset.right, &inset.bottom, &inset.left].map(|l| match l {
			Length::Px(v) => *v,
			other => panic!("{other:?} is not px"),
		})
	}

	#[test]
	fn a_flat_box_crossing_the_edge_stops_at_it_and_rounds_where_the_surface_does() {
		let lens = lens(0.0, 0.0, 0.5);
		// Its corner 100px left of the surface's left edge, 40px below its top.
		let p = lens.placed(Rect::new(0.0, 0.0, 640.0, 580.0), 1, false);
		let p = Placed { x: 3.0 - 100.0, y: 5.0 + 40.0, ..p };
		let inset = p.clip(&p.transform()).expect("it crosses the left edge");
		let [t, r, b, l] = sides(&inset);
		// In its layout px (the zoom halves them): the surface's box exactly.
		assert!((l - 200.0).abs() < 1e-3, "left {l}");
		assert!((t + 80.0).abs() < 1e-3, "top {t}");
		assert!((r - (640.0 - 2000.0 - 200.0)).abs() < 1e-3, "right {r}");
		assert!((b - (580.0 - 1200.0 + 80.0)).abs() < 1e-3, "bottom {b}");
		assert_eq!(inset.radii[0], (Length::Px(24.0), Length::Px(24.0)));
		// Inside with room for its shadow: nothing clips it.
		let inside = Placed { x: 3.0 + SHADOW + 1.0, y: 5.0 + SHADOW + 1.0, ..p };
		assert!(inside.clip(&inside.transform()).is_none());
		// Its shadow reaching past the edge: the edge stops that.
		let near = Placed { x: 3.0 + SHADOW - 1.0, ..inside };
		assert!(near.clip(&near.transform()).is_some());
	}

	#[test]
	fn a_posed_box_stops_where_its_turned_edges_meet_the_surface_or_just_short() {
		let lens = lens(0.0, 0.0, 1.0);
		let depth = Depth { x: 300.0, y: 0.0, z: -40.0, ry: -14.0, s: 0.5, ..Depth::FLAT };
		// A tile on the right wing of a sheet near the surface's bottom right
		// corner, astride its right edge and over its bottom.
		let p = lens.posed(Vec2::new(200.0, 100.0), Size::new(640.0, 860.0), depth, 1, true);
		let inset = p
			.clip(&p.transform())
			.expect("it crosses the right and bottom edges");
		let [t, r, b, l] = sides(&inset);
		let e = p.edge.rect;
		let (right, bottom) = (p.w - r, p.h - b);
		// A turn about the vertical axis keeps the right edge's preimage
		// vertical: every point on the inset's right side shows on the edge.
		for v in [t.max(0.0), p.h / 2.0, bottom] {
			let at = shown(&p, right, v);
			assert!((at.x - (e.x + e.w)).abs() < 0.05, "right side at {v} shows at {at:?}");
		}
		// The bottom side is slanted on screen: across the box it stays
		// inside, touching the edge at one end.
		assert!(l < 0.0, "the left edge is far: {l}");
		let ends = [shown(&p, 0.0, bottom).y, shown(&p, p.w, bottom).y];
		assert!(ends.iter().all(|y| *y <= e.y + e.h + 0.05), "{ends:?}");
		assert!(ends.iter().any(|y| (y - (e.y + e.h)).abs() < 0.05), "{ends:?}");
	}

	#[test]
	fn a_box_is_away_once_it_leaves_the_surface_by_more_than_the_sight_margin() {
		let lens = lens(120.0, -40.0, 0.5);
		let (w, h) = (640.0, 580.0);
		// A box whose corner shows at surface point (`left`, `top`).
		let away = |left: f32, top: f32| {
			let at = plane::s2w(&lens.v, &lens.cam, left, top);
			let placed = lens.placed(Rect::new(at.x as f32, at.y as f32, w, h), 1, false);
			assert!((placed.x - 3.0 - left).abs() < 0.02 && (placed.y - 5.0 - top).abs() < 0.02);
			placed.away
		};
		let (wide, tall) = (w * 0.5, h * 0.5);
		assert!(!away(0.0, 0.0));
		assert!(!away(1.0 - wide - SIGHT, 0.0) && away(-1.0 - wide - SIGHT, 0.0), "the left edge");
		assert!(!away(999.0 + SIGHT, 0.0) && away(1001.0 + SIGHT, 0.0), "the right edge");
		assert!(!away(0.0, 1.0 - tall - SIGHT) && away(0.0, -1.0 - tall - SIGHT), "the top edge");
		assert!(!away(0.0, 599.0 + SIGHT) && away(0.0, 601.0 + SIGHT), "the bottom edge");
	}

	#[test]
	fn idle_visible_workplane_tick_does_not_resync_chrome() {
		let dir = tempfile::tempdir().expect("tempdir");
		let mut app = Tern::new(crate::session::Session::new(
			crate::settings::Settings::default(),
			dir.path().to_path_buf(),
			true,
		));
		let sheet = app.session.focus_id().expect("initial shell pane");
		let plane = app.session.new_workplane();
		assert!(app.session.lay(sheet, plane, None), "lay idle shell sheet on plane");
		app.render();

		let before = app
			.stage
			.registered::<WorkplaneView>(plane)
			.expect("mounted plane")
			.chrome
			.syncs;
		for _ in 0..100 {
			tick(&mut app);
		}
		let after_idle = app
			.stage
			.registered::<WorkplaneView>(plane)
			.expect("mounted plane")
			.chrome
			.syncs;
		assert_eq!(after_idle, before, "idle ticks must not re-sync chrome");

		// Flipping occlusion syncs once on each edge and stays quiet after.
		app.ui.set_occluded(true);
		tick(&mut app);
		let after_hide = app
			.stage
			.registered::<WorkplaneView>(plane)
			.expect("mounted plane")
			.chrome
			.syncs;
		assert_eq!(after_hide, before + 1, "hiding syncs once");
		for _ in 0..10 {
			tick(&mut app);
		}
		assert_eq!(
			app.stage
				.registered::<WorkplaneView>(plane)
				.unwrap()
				.chrome
				.syncs,
			after_hide,
			"repeated occluded ticks stay quiet"
		);

		app.ui.set_occluded(false);
		tick(&mut app);
		assert_eq!(
			app.stage
				.registered::<WorkplaneView>(plane)
				.unwrap()
				.chrome
				.syncs,
			after_hide + 1,
			"returning from occlusion syncs once"
		);
	}
}
