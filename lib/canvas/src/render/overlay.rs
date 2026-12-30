//! The editor's chrome over the shapes, drawn in view space every frame
//! (never cached): selection and handles, outlines, guides, marquee and
//! lasso, the pointer's tool tip, the hold arc and the readout pill, then
//! the laser pointer over everything ([`super::laser`]). Widths and sizes
//! are CSS px whatever the zoom.

use std::f64::consts::{FRAC_PI_2, TAU};

use stencil_color::Rgba;
use stencil_gfx as gfx;
use stencil_math::{DAffine2, DSize, DVec2, Vec2};
use stencil_text::{FontSmoothing, FontSystem, GlyphMask};

use super::entry::to_gfx;
use crate::{
	doc::Doc,
	geom::{self, DRect},
	model::{Id, Look, Styled, TextStyle},
	overlay::{CropBox, Guide, Overlay, Pill, Selection, Shadow, Tip, TipKind, wrap_bar},
	text::{self, TextLayout},
	theme::Theme,
};

/// Resize handles' diameter (CSS px).
pub const HANDLE: f64 = 9.0;
/// Round resize handles' diameter (CSS px), drawn for touch
/// ([`super::Frame::dots`]); a finger reaches them from [`DOT_HIT`].
pub const TOUCH_DOT: f64 = 12.0;
/// The side of the square a finger reaches a round handle within (CSS px).
pub const DOT_HIT: f64 = 44.0;
/// The rotate handle's distance above the selection's top edge (CSS px).
pub const ROTATE_OFFSET: f64 = 24.0;
/// The rotate handle's radius (CSS px).
pub const ROTATE_RADIUS: f64 = 5.0;
/// Arrow and line end handles' radius (CSS px).
pub const END_RADIUS: f64 = 6.0;
/// The bend handle's radius (CSS px).
pub const BEND_RADIUS: f64 = 5.0;
/// A line's "add a point" handles' radius (CSS px): smaller than its
/// points', which they sit between.
pub const ADD_RADIUS: f64 = 4.0;
/// A note's clone handles: their centers' distance out from its edges'
/// middles and their radius (CSS px).
pub const CLONE_OFFSET: f64 = 20.0;
/// See [`CLONE_OFFSET`].
pub const CLONE_RADIUS: f64 = 8.0;
/// Half the clone handles' `+`, CSS px.
const CLONE_PLUS: f64 = 3.5;
/// Selection box stroke (CSS px).
const BOX_WIDTH: f32 = 1.5;
/// A text box's side bars' width (CSS px).
const WRAP_BAR_WIDTH: f32 = 4.0;
/// Marquee and lasso dash (CSS px on, off).
const DASH: f32 = 4.0;
/// A lasso's line (CSS px) and the tint of the area it closes.
const LASSO_WIDTH: f32 = 1.5;
const LASSO_TINT: f32 = 0.07;
/// Gap guide ticks' full length (CSS px).
const TICK: f64 = 8.0;
/// The smallest tip preview drawn (CSS px radius), so a hairline nib still
/// shows where it lands.
const TIP_MIN_RADIUS: f64 = 1.5;
/// Opacity of a nib preview's fill and rim.
const TIP_FILL: f32 = 0.28;
const TIP_RIM: f32 = 0.5;
/// Nib previews smaller than this (CSS px radius) have no rim: the
/// landing dot is all they need.
const TIP_RIM_MIN: f64 = 4.0;
/// The landing dot's radius and its halo's width (CSS px): exactly where
/// the hovering pointer would land.
const DOT: f64 = 1.75;
const DOT_HALO: f64 = 1.25;
/// Over ink the dot is the paper's color in a rim of the tool's this wide
/// (CSS px).
const DOT_RIM: f64 = 1.0;
/// The eraser ring's halo width (CSS px).
const ERASER_HALO: f64 = 1.0;
/// The least lean that turns the highlighter's chisel to the pen's
/// azimuth (an upright pen's has none to speak of).
const CHISEL_LEAN: f64 = 0.05;
/// The landing dot of tools without ink (eraser, lasso) on the light and
/// the dark paper.
const DOT_LIGHT: Rgba = Rgba::new(0.17, 0.19, 0.22, 1.0);
const DOT_DARK: Rgba = Rgba::new(0.86, 0.87, 0.89, 1.0);
/// Hold-to-snap arc radius and width (CSS px).
const ARC_RADIUS: f64 = 14.0;
const ARC_WIDTH: f32 = 2.0;
/// Readout pill: height, side padding and font size (CSS px).
const PILL_H: f64 = 20.0;
const PILL_PAD: f64 = 8.0;
const PILL_SIZE: f32 = 12.0;
/// Crop handles: the corners' legs and their width (CSS px), for a mouse
/// and touch-sized; the edge bars are [`CROP_BAR`] legs long.
const CROP_LEG: f64 = 12.0;
const CROP_LEG_TOUCH: f64 = 20.0;
const CROP_WIDTH: f32 = 3.0;
const CROP_WIDTH_TOUCH: f32 = 5.0;
const CROP_BAR: f64 = 1.5;

/// The length of a crop corner handle's legs (CSS px): finger-sized when
/// `coarse`.
#[must_use]
pub const fn crop_leg(coarse: bool) -> f64 {
	if coarse { CROP_LEG_TOUCH } else { CROP_LEG }
}

/// The resize handles' centers of a selection box (corners, then edge
/// midpoints), in the space its corners are in.
#[must_use]
pub fn resize_handles(corners: &[DVec2; 4]) -> [DVec2; 8] {
	let mid = |a: DVec2, b: DVec2| (a + b) * 0.5;
	let [a, b, c, d] = *corners;
	[a, b, c, d, mid(a, b), mid(b, c), mid(c, d), mid(d, a)]
}

/// The rotate handle's center for a selection box with view-space
/// `corners`: [`ROTATE_OFFSET`] CSS px out from the top edge's middle.
#[must_use]
pub fn rotate_handle(corners: &[DVec2; 4]) -> DVec2 {
	let [a, b, c, d] = *corners;
	let top = (a + b) * 0.5;
	let center = (a + b + c + d) * 0.25;
	let edge = b - a;
	let mut out = (-edge).perp().normalize_or_zero();
	if out.dot(top - center) < 0.0 {
		out = -out;
	}
	if out == DVec2::ZERO {
		out = DVec2::NEG_Y;
	}
	top + out * ROTATE_OFFSET
}

/// A note's clone handles' centers for its selection box's `corners` (view
/// space), top, right, bottom, left: [`CLONE_OFFSET`] CSS px out from each
/// edge's middle.
#[must_use]
pub fn clone_handles(corners: &[DVec2; 4]) -> [DVec2; 4] {
	let center = corners.iter().sum::<DVec2>() * 0.25;
	let mids = [0, 1, 2, 3].map(|i| (corners[i] + corners[(i + 1) % 4]) * 0.5);
	let fallback = [DVec2::NEG_Y, DVec2::X, DVec2::Y, DVec2::NEG_X];
	[0, 1, 2, 3].map(|i| {
		let out = (mids[i] - center).try_normalize().unwrap_or(fallback[i]);
		mids[i] + out * CLONE_OFFSET
	})
}

/// The pill's text, laid out once per string.
#[derive(Debug, Default)]
pub(super) struct PillCache {
	laid: Option<(String, TextLayout)>,
}

/// What the chrome is drawn with.
pub(super) struct Chromes<'a> {
	pub scene:     &'a mut gfx::Scene,
	pub fonts:     &'a mut FontSystem,
	pub theme:     &'a Theme,
	/// Page → scene coordinates.
	pub view:      DAffine2,
	/// View → scene coordinates (the canvas surface's corner).
	pub offset:    DVec2,
	/// Device px per CSS px.
	pub scale:     f32,
	pub smoothing: FontSmoothing,
	/// Resize handles as round dots ([`TOUCH_DOT`]).
	pub dots:      bool,
}

impl Chromes<'_> {
	/// Page point `p` in scene coordinates.
	pub(super) fn at(&self, p: DVec2) -> DVec2 {
		self.view.transform_point2(p)
	}

	const fn solid(c: Rgba) -> gfx::Paint {
		gfx::Paint::Solid(c)
	}

	/// A closed polygon outline (view points).
	fn polygon(&mut self, points: &[DVec2], width: f32, color: Rgba) {
		let Some(path) = to_gfx(&geom::Path::polyline(points, true)) else {
			return;
		};
		let stroke =
			gfx::StrokeStyle { width, join: gfx::LineJoin::Miter, ..gfx::StrokeStyle::default() };
		self
			.scene
			.stroke_path(&path, &stroke, stencil_math::Affine2::IDENTITY, &Self::solid(color));
	}

	/// A polyline (view points), dashed when asked, closed when asked.
	fn line(&mut self, points: &[DVec2], width: f32, color: Rgba, dash: bool, closed: bool) {
		let mut pts: Vec<Vec2> = points.iter().map(|p| p.as_vec2()).collect();
		if closed && let Some(&first) = pts.first() {
			pts.push(first);
		}
		if pts.len() < 2 {
			return;
		}
		let dash = dash.then(|| gfx::Dash { pattern: vec![DASH, DASH], offset: 0.0 });
		self
			.scene
			.stroke(&pts, width, &Self::solid(color), dash, true);
	}

	/// A filled disc.
	fn disc(&mut self, c: DVec2, r: f64, color: Rgba) {
		let rect = gfx::Rect::from_origin_size(
			(c - DVec2::splat(r)).as_vec2(),
			gfx::Size::new((2.0 * r) as f32, (2.0 * r) as f32),
		);
		self
			.scene
			.fill(rect, gfx::Radii::all(r as f32), &Self::solid(color));
	}

	/// A circle outline of radius `r` (to the stroke's middle).
	fn ring(&mut self, c: DVec2, r: f64, width: f32, color: Rgba) {
		let o = r + f64::from(width) * 0.5;
		let rect = gfx::Rect::from_origin_size(
			(c - DVec2::splat(o)).as_vec2(),
			gfx::Size::new((2.0 * o) as f32, (2.0 * o) as f32),
		);
		self
			.scene
			.ring(rect, gfx::Radii::all(o as f32), width, &Self::solid(color));
	}

	/// What outlines shape `id` when hovered or selected, in view space:
	/// lines and arrows trace their route (their frame is a sliver along
	/// it), brackets and braces themselves (their frame would close their
	/// open side), everything else its frame. `None` when it is gone.
	fn outline(&self, doc: &Doc, id: Id) -> Option<(Vec<DVec2>, bool)> {
		let shape = doc.shape(id)?;
		let m = self.view * doc.transform(id);
		let route: Vec<DVec2> = match &shape.kind {
			crate::model::Kind::Line(line) => geom::flatten::flatten(&geom::line_path(line), 0.25)
				.into_iter()
				.flat_map(|contour| contour.points)
				.collect(),
			crate::model::Kind::Arrow(arrow) => geom::flatten::flatten(&geom::route(arrow), 0.25)
				.into_iter()
				.flat_map(|contour| contour.points)
				.collect(),
			crate::model::Kind::Geo(g) if g.form.is_open() => geom::form_contours(g.form, g.w, g.h)
				.into_iter()
				.flat_map(|contour| contour.points)
				.collect(),
			_ => return self.frame(doc, id).map(|f| (f.to_vec(), true)),
		};
		Some((route.into_iter().map(|p| m.transform_point2(p)).collect(), false))
	}

	/// A shape's frame corners in view space; `None` when it is gone.
	fn frame(&self, doc: &Doc, id: Id) -> Option<[DVec2; 4]> {
		let shape = doc.shape(id)?;
		if matches!(shape.kind, crate::model::Kind::Group) {
			return Some(doc.bounds(id).corners().map(|c| self.at(c)));
		}
		let m = self.view * doc.transform(id);
		Some(geom::frame(shape).corners().map(|c| m.transform_point2(c)))
	}
}

/// Draws the overlay's chrome (everything but previews and the wet stroke).
pub(super) fn draw(
	cx: &mut Chromes<'_>,
	doc: &Doc,
	overlay: &Overlay,
	zoom: f64,
	pills: &mut PillCache,
) {
	let c = cx.theme.chrome;
	// Under a tip preview the shadow goes over its halo rings, which would
	// otherwise cut a pale arc through it ([`tip_draw`]).
	if let Some(shadow) = &overlay.shadow
		&& overlay.tip.is_none()
	{
		super::shadow::draw(cx, shadow);
	}
	if let Some(hover) = overlay.hover
		&& !overlay.selected.contains(&hover)
		&& let Some((points, closed)) = cx.outline(doc, hover)
	{
		cx.line(&points, 1.5, c.accent.fade(0.55), false, closed);
	}
	for &id in &overlay.selected {
		if let Some((points, closed)) = cx.outline(doc, id) {
			cx.line(&points, 1.0, c.accent.fade(0.7), false, closed);
		}
	}
	let frames: Vec<_> = overlay
		.targets
		.iter()
		.filter_map(|&id| cx.frame(doc, id))
		.collect();
	for frame in frames {
		if let Some(path) = to_gfx(&geom::Path::polyline(&frame, true)) {
			cx.scene.fill_path(
				&path,
				gfx::FillRule::NonZero,
				stencil_math::Affine2::IDENTITY,
				&gfx::Paint::Solid(c.accent.fade(0.08)),
			);
		}
		cx.polygon(&frame, 2.0, c.accent);
	}
	// While a lasso is drawn the captured shapes' own outlines say what it
	// holds; a box around them would cut through shapes it does not.
	if let Some(selection) = overlay
		.selection
		.as_ref()
		.filter(|_| overlay.lasso.is_empty())
	{
		selection_draw(cx, selection);
	}
	if let Some(crop) = &overlay.crop {
		crop_draw(cx, crop);
	}
	for guide in &overlay.guides {
		let (Guide::Line(a, b) | Guide::Gap(a, b)) = *guide;
		let (a, b) = (cx.at(a), cx.at(b));
		cx.line(&[a, b], 3.0, c.halo, false, false);
		cx.line(&[a, b], 1.0, c.guide, false, false);
		if matches!(guide, Guide::Gap(..)) {
			let n = (b - a).normalize_or_zero().perp() * (TICK * 0.5);
			if n != DVec2::ZERO {
				for p in [a, (a + b) * 0.5, b] {
					cx.line(&[p - n, p + n], 1.5, c.guide, false, false);
				}
			}
		}
	}
	if let Some(marquee) = overlay.marquee {
		let corners = marquee.corners().map(|p| cx.at(p));
		cx.line(&corners, 1.0, c.accent, true, true);
	}
	if overlay.lasso.len() > 1 {
		lasso_draw(cx, &overlay.lasso);
	}
	if let Some(tip) = &overlay.tip {
		tip_draw(cx, tip, zoom, overlay.shadow.as_ref(), overlay.inked);
	} else if let Some(shadow) = &overlay.shadow
		&& overlay.laser.dot.is_none()
	{
		// A hovering pen with no preview of its own (the lasso) still
		// shows where it would land.
		let (at, color) = (cx.at(shadow.at), neutral(cx.theme));
		landing(cx, at, color, overlay.inked, true);
	}
	if let Some((center, progress)) = overlay.progress {
		let at = cx.at(center);
		cx.ring(at, ARC_RADIUS, ARC_WIDTH, c.accent.fade(0.18));
		let sweep = f64::from(progress.clamp(0.0, 1.0)) * TAU;
		if sweep > 0.0 {
			let steps = ((sweep / TAU) * 48.0).ceil().max(2.0) as usize;
			let points: Vec<DVec2> = (0..=steps)
				.map(|i| {
					let a = -FRAC_PI_2 + sweep * i as f64 / steps as f64;
					at + DVec2::from_angle(a) * ARC_RADIUS
				})
				.collect();
			cx.line(&points, ARC_WIDTH, c.accent, false, false);
		}
	}
	if let Some(pill) = &overlay.pill {
		pill_draw(cx, pill, pills);
	}
	super::laser::draw(cx, &overlay.laser);
}

/// A lasso being drawn (already smoothed): a dashed line over a faint tint
/// of the area it closes, with a fainter chord back to where it began.
fn lasso_draw(cx: &mut Chromes<'_>, lasso: &[DVec2]) {
	let c = cx.theme.chrome;
	let points: Vec<DVec2> = lasso.iter().map(|&p| cx.at(p)).collect();
	if points.len() > 2
		&& let Some(path) = to_gfx(&geom::Path::polyline(&points, true))
	{
		cx.scene.fill_path(
			&path,
			gfx::FillRule::EvenOdd,
			stencil_math::Affine2::IDENTITY,
			&gfx::Paint::Solid(c.accent.fade(LASSO_TINT)),
		);
	}
	cx.line(&points, LASSO_WIDTH, c.accent, true, false);
	if let (Some(&first), Some(&last)) = (points.first(), points.last())
		&& points.len() > 2
	{
		cx.line(&[last, first], 1.0, c.accent.fade(0.4), true, false);
	}
}

/// The landing dot of tools without ink.
const fn neutral(theme: &Theme) -> Rgba {
	if theme.dark { DOT_DARK } else { DOT_LIGHT }
}

/// The landing dot at view point `at`: on the paper a solid [`DOT`] in
/// `color`, on a halo of the paper's color when `bare` (no footprint
/// around it, where the halo would punch a pale washer); over ink
/// (`inked`), where a dot of the ink's own color would vanish, a dot of
/// the paper's color in a thin rim of `color`.
fn landing(cx: &mut Chromes<'_>, at: DVec2, color: Rgba, inked: bool, bare: bool) {
	let c = cx.theme.chrome;
	if inked {
		cx.disc(at, DOT + DOT_RIM, color);
		cx.disc(at, DOT, c.page);
	} else {
		if bare {
			cx.disc(at, DOT + DOT_HALO, c.halo);
		}
		cx.disc(at, DOT, color);
	}
}

/// The highlighter chisel's outline in view space: a square of half-side
/// `o` with corners rounded by `corner`, centered on `at` and turned to
/// unit vector `turn`.
fn chisel(at: DVec2, o: f64, corner: f64, turn: DVec2) -> Vec<DVec2> {
	geom::rounded_contours(2.0 * o, 2.0 * o, corner)
		.into_iter()
		.next()
		.map_or_default(|contour| {
			contour
				.points
				.iter()
				.map(|&p| at + turn.rotate(p - DVec2::splat(o)))
				.collect()
		})
}

/// The pointer's tool preview: the eraser's circle, or a faint footprint of
/// the nib in its ink (round for the pen, a chisel turned to the pen's
/// `lean` for the highlighter) over a hairline halo that keeps it visible
/// on any ink; the landing dot marks its center (`inked`: over ink). The
/// hovering pen's `shadow` goes over the halo rings and under the rest.
fn tip_draw(cx: &mut Chromes<'_>, tip: &Tip, zoom: f64, shadow: Option<&Shadow>, inked: bool) {
	let c = cx.theme.chrome;
	let at = cx.at(tip.at);
	let r = tip.radius * zoom;
	let shade = |cx: &mut Chromes<'_>| {
		if let Some(shadow) = shadow {
			super::shadow::draw(cx, shadow);
		}
	};
	match tip.kind {
		TipKind::Eraser => {
			cx.ring(at, r + 0.75 + ERASER_HALO * 0.5, ERASER_HALO as f32, c.halo);
			shade(cx);
			cx.disc(at, r, c.accent.fade(0.08));
			cx.ring(at, r, 1.5, c.accent);
			let dot = neutral(cx.theme);
			landing(cx, at, dot, inked, false);
		},
		TipKind::Nib(color) => {
			let ink = cx.theme.ink(color);
			let r = r.max(TIP_MIN_RADIUS);
			// A footprint no wider than the dot's halo is the dot.
			let footprint = r > DOT + DOT_HALO;
			if footprint {
				cx.ring(at, r + 0.5, 1.0, c.halo);
			}
			shade(cx);
			if footprint {
				cx.disc(at, r, ink.fade(TIP_FILL));
				if r >= TIP_RIM_MIN {
					cx.ring(at, r - 0.5, 1.0, ink.fade(TIP_RIM));
				}
			}
			landing(cx, at, ink, inked, !footprint);
		},
		TipKind::Marker(color) => {
			let ink = cx.theme.ink(color);
			let r = r.max(TIP_MIN_RADIUS);
			let corner = r * 0.35;
			// The chisel turns with the pen, as its shadow does.
			let turn = shadow
				.map(|s| s.lean)
				.filter(|l| l.length() >= CHISEL_LEAN)
				.map_or(DVec2::X, DVec2::normalize);
			cx.polygon(&chisel(at, r + 0.5, corner + 0.5, turn), 1.0, c.halo);
			shade(cx);
			if let Some(path) = to_gfx(&geom::Path::polyline(&chisel(at, r, corner, turn), true)) {
				cx.scene.fill_path(
					&path,
					gfx::FillRule::NonZero,
					stencil_math::Affine2::IDENTITY,
					&gfx::Paint::Solid(ink.fade(geom::HIGHLIGHTER_ALPHA)),
				);
			}
			if r >= TIP_RIM_MIN {
				cx.polygon(&chisel(at, r - 0.5, (corner - 0.5).max(0.0), turn), 1.0, ink.fade(TIP_RIM));
			}
			landing(cx, at, ink, inked, false);
		},
	}
}

/// The selection box, its handles, ends and bend handle.
fn selection_draw(cx: &mut Chromes<'_>, selection: &Selection) {
	let c = cx.theme.chrome;
	let corners = selection.corners.map(|p| cx.at(p));
	let degenerate = (corners[2] - corners[0]).length() < 1e-6;
	if !degenerate {
		cx.polygon(&corners, BOX_WIDTH, c.accent);
	}
	let shown = selection.handles(&corners);
	if !degenerate {
		let side = (corners[3] - corners[0]).normalize_or_zero();
		for (i, p) in resize_handles(&corners).into_iter().enumerate() {
			if !shown.resize[i] {
				continue;
			}
			// A text box's sides rewrap it: slim bars along the edge, not the
			// squares that stretch.
			if selection.wrap
				&& matches!(i, 5 | 7)
				&& let Some(len) = wrap_bar(corners[0].distance(corners[3]))
			{
				let (a, b) = (p - side * (len * 0.5), p + side * (len * 0.5));
				let pts = [a.as_vec2(), b.as_vec2()];
				let halo = WRAP_BAR_WIDTH + 2.0 * BOX_WIDTH;
				cx.scene
					.stroke(&pts, halo, &gfx::Paint::Solid(c.handle), None, true);
				cx.scene
					.stroke(&pts, WRAP_BAR_WIDTH, &gfx::Paint::Solid(c.accent), None, true);
				continue;
			}
			// Round white knobs (Freeform, Keynote): a soft contact shadow,
			// the face, and a hairline edge.
			let edge = if cx.dots { TOUCH_DOT } else { HANDLE };
			let r = edge * 0.5;
			cx.disc(p + DVec2::new(0.0, 0.5), r + 1.0, Rgba::new(0.0, 0.0, 0.0, 0.14));
			cx.disc(p, r, c.handle);
			cx.ring(p, r - 0.25, 0.5, Rgba::new(0.0, 0.0, 0.0, 0.28));
		}
	}
	if shown.rotate && !degenerate {
		let at = rotate_handle(&corners);
		cx.disc(at, ROTATE_RADIUS + 1.5, c.handle);
		cx.disc(at, ROTATE_RADIUS, c.accent);
	}
	// A note's neighbours: a `+` in a ring beside each edge.
	if shown.clones && !degenerate {
		let along = (corners[1] - corners[0]).normalize_or_zero();
		let across = along.perp();
		for at in clone_handles(&corners) {
			cx.disc(at, CLONE_RADIUS, c.handle);
			cx.ring(at, CLONE_RADIUS - 0.75, BOX_WIDTH, c.accent);
			for d in [along, across] {
				let (a, b) = (at - d * CLONE_PLUS, at + d * CLONE_PLUS);
				let pts = [a.as_vec2(), b.as_vec2()];
				cx.scene
					.stroke(&pts, BOX_WIDTH, &gfx::Paint::Solid(c.accent), None, true);
			}
		}
	}
	if let Some(ends) = selection.ends {
		for end in ends {
			let at = cx.at(end);
			cx.disc(at, END_RADIUS, c.handle);
			cx.disc(at, END_RADIUS - 1.5, c.accent);
		}
	}
	if let Some(bend) = selection.bend {
		let at = cx.at(bend);
		cx.disc(at, BEND_RADIUS, c.handle);
		cx.ring(at, BEND_RADIUS - 0.75, BOX_WIDTH, c.accent);
	}
	// A line's add handles (faint hollow rings between its points), then
	// its points, drawn like its ends.
	for &add in selection.adds.iter().flatten() {
		let at = cx.at(add);
		cx.disc(at, ADD_RADIUS, c.handle);
		cx.ring(at, ADD_RADIUS - 0.75, BOX_WIDTH, c.accent.fade(0.6));
	}
	for &vertex in &selection.vertices {
		let at = cx.at(vertex);
		cx.disc(at, END_RADIUS, c.handle);
		cx.disc(at, END_RADIUS - 1.5, c.accent);
	}
}

/// Crop mode's box: a thin outline with L-shaped corner handles just
/// outside it and bars on the edges long enough to hold them, each on a
/// halo so it reads over any picture.
fn crop_draw(cx: &mut Chromes<'_>, crop: &CropBox) {
	let c = cx.theme.chrome;
	let corners = crop.corners.map(|p| cx.at(p));
	if (corners[2] - corners[0]).length() < 1e-6 {
		return;
	}
	cx.polygon(&corners, 1.0, c.accent);
	let leg = crop_leg(crop.coarse);
	let width = if crop.coarse {
		CROP_WIDTH_TOUCH
	} else {
		CROP_WIDTH
	};
	let half = f64::from(width) * 0.5;
	let mut marks: Vec<Vec<DVec2>> = Vec::with_capacity(8);
	for (i, &p) in corners.iter().enumerate() {
		let along = |q: DVec2| (q - p).normalize_or_zero();
		let (u, v) = (along(corners[(i + 1) % 4]), along(corners[(i + 3) % 4]));
		// The legs' inner edges run along the box's.
		let at = p - (u + v) * half;
		// Short sides keep their legs apart.
		let reach = |q: DVec2| leg.min(p.distance(q) * 0.5) + half;
		marks.push(vec![
			at + u * reach(corners[(i + 1) % 4]),
			at,
			at + v * reach(corners[(i + 3) % 4]),
		]);
	}
	let bar = leg * CROP_BAR;
	for (i, &a) in corners.iter().enumerate() {
		let b = corners[(i + 1) % 4];
		if a.distance(b) < 2.0 * leg + bar + 8.0 {
			continue;
		}
		let d = (b - a).normalize_or_zero();
		// Outward: away from the box's center.
		let center = (corners[0] + corners[2]) * 0.5;
		let mut out = d.perp();
		if out.dot((a + b) * 0.5 - center) < 0.0 {
			out = -out;
		}
		let mid = (a + b) * 0.5 + out * half;
		marks.push(vec![mid - d * (bar * 0.5), mid + d * (bar * 0.5)]);
	}
	let pts = |m: &[DVec2]| m.iter().map(|p| p.as_vec2()).collect::<Vec<_>>();
	for m in &marks {
		cx.scene
			.stroke(&pts(m), width + 2.0, &gfx::Paint::Solid(c.handle), None, false);
	}
	for m in &marks {
		cx.scene
			.stroke(&pts(m), width, &gfx::Paint::Solid(c.accent), None, false);
	}
}

/// The readout pill: a rounded chip with its text centered at `pill.at`.
fn pill_draw(cx: &mut Chromes<'_>, pill: &Pill, cache: &mut PillCache) {
	if pill.text.is_empty() {
		return;
	}
	if cache.laid.as_ref().is_none_or(|(t, _)| *t != pill.text) {
		let style = TextStyle { size: PILL_SIZE, ..TextStyle::default() };
		let laid = text::layout(cx.fonts, Styled::plain(&pill.text, &style), Look::Clean, None);
		cache.laid = Some((pill.text.clone(), laid));
	}
	let Some((_, laid)) = &cache.laid else {
		return;
	};
	let c = cx.theme.chrome;
	let w = laid.width + PILL_PAD * 2.0;
	let at = pill.at + cx.offset;
	let rect = DRect::from_center_size(at, DSize::new(w, PILL_H));
	let r = rect.as_rect();
	cx.scene
		.fill(r, gfx::Radii::all((PILL_H * 0.5) as f32), &gfx::Paint::Solid(c.pill));
	let origin = DVec2::new(rect.x + PILL_PAD, at.y - laid.height * 0.5);
	let mask = GlyphMask::new(cx.smoothing, c.pill_text.to_rgba8().rgb());
	let mut glyphs = Vec::new();
	laid.glyphs(cx.fonts, origin, laid.width, 1.0, cx.scale, mask, &mut glyphs);
	cx.scene.glyphs(&glyphs, &gfx::Paint::Solid(c.pill_text));
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn handles_sit_on_corners_and_midpoints() {
		let corners = DRect::new(0.0, 0.0, 100.0, 50.0).corners();
		let h = resize_handles(&corners);
		assert_eq!(h[0], DVec2::ZERO);
		assert_eq!(h[2], DVec2::new(100.0, 50.0));
		assert_eq!(h[4], DVec2::new(50.0, 0.0));
		assert_eq!(h[7], DVec2::new(0.0, 25.0));
	}

	#[test]
	fn the_rotate_handle_points_away_from_the_box() {
		let upright = DRect::new(0.0, 0.0, 100.0, 50.0).corners();
		assert_eq!(rotate_handle(&upright), DVec2::new(50.0, -ROTATE_OFFSET));
		// Rotated a quarter turn clockwise: the top edge faces right.
		let turned = [
			DVec2::new(50.0, 0.0),
			DVec2::new(50.0, 100.0),
			DVec2::new(0.0, 100.0),
			DVec2::new(0.0, 0.0),
		];
		let at = rotate_handle(&turned);
		assert!((at - DVec2::new(50.0 + ROTATE_OFFSET, 50.0)).length() < 1e-9);
	}
}
