//! The pile's cards' faces: each parked pane as it last looked.
//!
//! A face is a recording of its pane's fragment (its `.tn-pane` paints into
//! one, `stage`), kept as a still copy ([`thumbs::keep`]) that the card's
//! painter draws at the card's scale: the renderer rasterizes it there, so
//! a face costs no offscreen render.
//!
//! A pane parked from the stage is captured as it leaves: it paints once
//! more out of sight (`.pk-capture`, as tab stills do in `thumbs`) and the next
//! paint records it. Later captures lay a parked pane out out of sight at
//! the size of its last capture, draw its grid there without resizing its
//! program ([`surface::refresh_hidden`]) and capture that. Views that never
//! painted (a pane this window never showed, such as one parked before a
//! restart) learn what their windows show only from a painted frame, so a
//! capture counts once its views are settled both going into its frame and
//! by what that frame painted ([`whole`]); until then the frame lets them
//! settle and it is taken again, up to [`SETTLE_TRIES`] times. What a still
//! mounts shows as arrived (`stage.css`).
//!
//! Captures run one at a time from a queue ([`want`]) in the post-layout
//! pass ([`fit`]), never while the hand moves, and only for a card that
//! shows (in the pile's front): a big deck takes the faces of the few
//! cards in sight, not of every parked pane. The hand's cards show no
//! faces: its hover preview does ([`Face::content`]). Output schedules a
//! new frame only for the preview ([`refresh_preview`]). The first face
//! and choosing a different preview are immediate; later output coalesces
//! until that pane's next quiet capture ([`RECAPTURE_MS`]).
//! Put away, the hand has the ones that went stale meanwhile taken again
//! ([`want_changed`]). A failed one keeps the
//! old face, and like a taken one it marks the screen version it tried
//! ([`stale`]): looking for changed faces never takes an unchanged pane
//! again, so nothing asks for frames while no pane changes. Browser pages
//! are native views no capture sees: their cards show their tile and are
//! never queued.
//!
//! A pane is taken only once it can show itself ([`sitting`]). A window
//! opened over the panes its daemon kept draws its first frames before
//! their screens come, and a recording of a pane still empty is a face like
//! any other: nothing later could tell that it shows nothing. Such a pane
//! stays queued instead, its card showing its tile, and is taken on the
//! first frame it can be.
//!
//! A face shows its pane from where its content starts ([`content_left`]):
//! a terminal's rows at its left edge, omp's chat on the measure it
//! centers in a wide pane.

use std::sync::Arc;

use stencil_math::{Size, Vec2};
use stencil_ui::{
	Document, InlineStyle, NodeId, PaintCx, Painted, css::Property as P, gfx,
	snapshot::SnapshotError,
};

use super::{Tern, hand, pile};
use crate::view::{stage, surface, thumbs};

/// A pane's last captured recording.
pub(super) struct Face {
	/// The pane.
	pub pane:     u64,
	/// Its box when captured (px).
	size:         Size,
	/// How far into the box its content started (px, [`content_left`]):
	/// the face shows it from there.
	left:         f32,
	/// How far down the box its latest rows ended (px, [`latest_end`]): the
	/// face shows the rows up to there.
	latest:       Option<f32>,
	/// The recording, once one succeeded.
	pub fragment: Option<Arc<gfx::Fragment>>,
	/// The screen version it shows, or a failed capture last tried (none:
	/// no grid).
	version:      Option<u64>,
	/// Earliest document time for a background recapture (ms).
	next_at:      f64,
}

impl Face {
	/// The face's painter: the pane scaled to cover the card's face from
	/// where its content starts, down to its latest rows (else from its
	/// top).
	pub fn painter(&self) -> Option<Cover> {
		let fragment = self.fragment.clone()?;
		Some(Cover { fragment, left: self.left, latest: self.latest, scale: None })
	}

	/// The hand's preview's painter: the pane at `scale` (window px per pane
	/// px) from where its content starts, down to its latest rows, else its
	/// foot.
	pub fn glimpse(&self, scale: f32) -> Option<Cover> {
		let fragment = self.fragment.clone()?;
		Some(Cover { fragment, left: self.left, latest: self.latest, scale: Some(scale) })
	}

	/// The part of the pane's box its content takes (px): a box of these
	/// proportions shows the pane whole under [`Self::painter`], less the
	/// empty room beside a measure centered in a wide pane (as much on its
	/// right as [`content_left`] found on its left).
	pub fn content(&self) -> Size {
		let (w, h) = (self.size.w, self.size.h);
		Size::new((w - 2.0 * self.left).max(w * CONTENT), h)
	}
}

/// A face's recording covering a card's face ([`Face::painter`]), or drawn
/// at a set scale in the hand's preview ([`Face::glimpse`]).
pub(super) struct Cover {
	fragment: Arc<gfx::Fragment>,
	left:     f32,
	latest:   Option<f32>,
	/// The preview's window px per pane px; none covers the box
	/// ([`covering`]).
	scale:    Option<f32>,
}

impl Cover {
	/// Displays this recording, replacing the live preview's painter in place.
	pub(super) fn install(self, ui: &mut Document, node: NodeId) {
		if let Some(mut current) = ui.painted_mut::<Self>(node) {
			if Arc::ptr_eq(&current.fragment, &self.fragment) && current.scale == self.scale {
				return;
			}
			*current = self;
		} else {
			ui.set_painted(node, self);
			return;
		}
		ui.mark_paint(node);
	}
}

impl Painted for Cover {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		cover(self, cx.scene, cx.content.raw());
	}
}

/// How many captures a hidden pane's face takes at most to settle
/// ([`take`]): one for a pane whose views painted before, a few for one
/// this window never showed (a long omp transcript's window takes three),
/// each frame painting what the last one found missing. Past them the last
/// recording is kept: views that never settle show what they have.
const SETTLE_TRIES: u8 = 16;
/// Minimum interval between automatic recaptures of the same pane (ms).
const RECAPTURE_MS: f64 = 1500.0;
/// Room left under the latest rows in a face (px of the pane).
const BELOW_LATEST: f32 = 10.0;
/// The smallest a face draws its pane, so its text stays legible: a face
/// then shows the start of the rows by its latest, not the whole pane.
const MIN_SCALE: f32 = 0.42;
/// The least share of a pane's width its content counts as taking
/// ([`Face::content`]).
const CONTENT: f32 = 0.4;

/// The scale a face of `rect` draws a `size` px pane at: covering it, and
/// no smaller than [`MIN_SCALE`].
fn covering(size: Size, rect: Size) -> f32 {
	(rect.w / size.w).max(rect.h / size.h).max(MIN_SCALE)
}

/// Where the rows a face shows end (px of the pane): its latest rows (and a
/// little room), else `otherwise`.
fn rows_end(latest: Option<f32>, otherwise: f32) -> f32 {
	latest.map_or(otherwise, |end| end + BELOW_LATEST)
}

/// The top of the part of a `size` px pane a face `shown` px of the pane
/// tall shows, ending at `end` ([`rows_end`]) as far as the pane allows.
fn top_shown(size: Size, end: f32, shown: f32) -> f32 {
	(end - shown).clamp(0.0, (size.h - shown).max(0.0))
}

/// The left of the part of a `size` px pane a face `shown` px of the pane
/// wide shows: from `left` ([`content_left`]), or, wider than the measure
/// centered in the pane from there (as [`Face::content`] widens a narrow
/// one), centered on it; as far as the pane's edges allow.
fn left_shown(size: Size, left: f32, shown: f32) -> f32 {
	let measure = size.w - 2.0 * left;
	let spare = if measure > 0.0 {
		(shown - measure).max(0.0)
	} else {
		0.0
	};
	(left - spare / 2.0).clamp(0.0, (size.w - shown).max(0.0))
}

/// Draws `face`'s recording of a pane over `rect` from where its content
/// starts ([`left_shown`]): a card's face covered by it down to its latest
/// rows, else from its top; the preview at its scale, down to its latest
/// rows, else to its foot ([`top_shown`]).
fn cover(face: &Cover, scene: &mut gfx::Scene, rect: gfx::Rect) {
	let size = face.fragment.size;
	if size.w <= 0.0 || size.h <= 0.0 {
		return;
	}
	let (k, end) = if let Some(k) = face.scale {
		(k, rows_end(face.latest, size.h))
	} else {
		let k = covering(size, rect.size());
		(k, rows_end(face.latest, rect.h / k))
	};
	let x = rect.x - left_shown(size, face.left, rect.w / k) * k;
	let y = rect.y - top_shown(size, end, rect.h / k) * k;
	scene.push_clip(rect, gfx::Radii::ZERO);
	let at = Vec2::new(x, y) + face.fragment.origin * k;
	scene.fragment(gfx::Rect::from_origin_size(at, size * k), &face.fragment);
	scene.pop_clip();
}

/// How far down pane view `root` its latest rows end (px): where what its
/// surfaces show ends ([`surface::bottom`]), an omp chat's transcript above
/// its dock however short; else its caret's row, where a terminal's latest
/// output is.
fn latest_end(app: &mut Tern, pane: u64, root: NodeId) -> Option<f32> {
	let views_end = {
		let Tern { ui, stage, .. } = &mut *app;
		stage
			.surfaces(pane)
			.and_then(|views| surface::bottom(ui, views))
			.map(|y| y - ui.rect(root).raw().y)
	};
	views_end.or_else(|| caret_end(app, pane, root))
}

/// How far down pane view `root` its caret's row ends (px), when its grid
/// shows a caret.
fn caret_end(app: &mut Tern, pane: u64, root: NodeId) -> Option<f32> {
	let Tern { ui, session, stage, .. } = app;
	let (row, _) = session.pane(pane)?.term.as_ref()?.screen().cursor()?;
	let cell = stage.grid(ui, pane)?.cell_rect(ui, row, 0, 1)?;
	Some(cell.y + cell.h - ui.rect(root).raw().y)
}

/// How far into pane view `root` its content starts (px), less the room a
/// terminal's rows have from its edge (the grid's padding): where its
/// surfaces lay out what they show across it ([`surface::left`]), as omp's
/// chat reads on a measure centered in a wide pane; else its left edge.
fn content_left(app: &mut Tern, pane: u64, root: NodeId) -> f32 {
	let Tern { ui, session, stage, .. } = app;
	let Some(views) = stage.surfaces(pane) else {
		return 0.0;
	};
	let room = session.settings.padding().w;
	let r = ui.rect(root).raw();
	surface::left(ui, views, [r.y, r.y + r.h]).map_or_default(|x| (x - r.x - room).max(0.0))
}

/// A queued capture. Selecting a preview promotes an already queued
/// background request instead of waiting for its cooldown.
#[derive(Clone, Copy)]
pub(super) struct Request {
	/// The pane to record.
	pub pane: u64,
	explicit: bool,
	tries:    u8,
}

impl Request {
	const fn new(pane: u64, explicit: bool) -> Self {
		Self { pane, explicit, tries: 1 }
	}
}

/// The geometry a hidden capture displaced. An unstyled pane has no
/// inline style to put back; a capture of a visible pane displaced nothing.
struct Hidden {
	inline: Option<Box<InlineStyle>>,
}

/// A capture under way.
pub(super) struct Taking {
	/// The request this frame answers.
	request: Request,
	/// Its completion's token.
	token:   u64,
	/// Its `.tn-pane`.
	root:    NodeId,
	/// Its box (px).
	size:    Size,
	/// Where its content starts ([`Face::left`]).
	left:    f32,
	/// Where its latest rows end ([`latest_end`]).
	latest:  Option<f32>,
	/// The screen version it captures.
	version: Option<u64>,
	/// The pane was laid out out of sight for it: its previous inline style.
	hidden:  Option<Hidden>,
	/// Its views had settled when it was asked for.
	settled: bool,
}

/// Pane `pane`'s screen version (none: no grid).
fn version(app: &Tern, pane: u64) -> Option<u64> {
	app.session
		.pane(pane)
		.and_then(|p| p.term.as_ref().or(p.ended.as_ref()))
		.map(|t| t.screen().version())
}

/// Whether pane `pane` shows by now what a face of it would: a program
/// still running has its terminal. A window opened over the panes its
/// daemon kept gets their screens after its first frames, the parked ones'
/// after those of the tab it shows
/// ([`crate::session::Session::sync_order`]), and a remote host's come as
/// it connects; until then the pane is empty.
fn arrived(app: &Tern, pane: u64) -> bool {
	app.session
		.pane(pane)
		.is_some_and(|p| p.term.is_some() || !p.body.is_program() || !p.alive())
}

/// The box a parked pane without a face is laid out at (a window reopened
/// over panes parked before, whose faces were never taken here): its
/// terminal's columns and rows at its grid's cell, which a grid that never
/// laid out adopts from one that measured its own ([`stage::measured`]),
/// none until one did; a pane that draws no terminal, the stage's box.
fn first_size(app: &mut Tern, pane: u64) -> Option<Size> {
	let measured = stage::measured(app);
	let Tern { ui, session, stage, .. } = app;
	let screen = session
		.pane(pane)
		.and_then(|p| p.term.as_ref().or(p.ended.as_ref()))
		.map(|t| (t.screen().cols(), t.screen().rows()));
	if let (Some(handle), Some((cols, rows))) = (stage.grid_handle(pane), screen)
		&& let Some(cell) = handle.with_grid(ui, |grid, doc| {
			if let Some(cell) = measured {
				grid.adopt_cell(doc, cell);
			}
			grid.cell().map(|c| c.size())
		}) {
		let cell = cell?;
		let pad = session.settings.padding();
		return Some(Size::new(f32::from(cols), f32::from(rows)) * cell + pad * 2.0);
	}
	let room = ui.box_size(stage.root());
	Some(room)
}

/// Where a face of pane `pane` can be taken now: its `.tn-pane` and, while
/// it is out of sight, the box to lay it out at there (the size of its last
/// capture; the first time, [`first_size`]). None while the pane cannot
/// show itself: no view of it is mounted, its screen has not come
/// ([`arrived`]), or nothing gives it a box yet (no grid measured a cell,
/// the stage is not laid out).
fn sitting(app: &mut Tern, pane: u64) -> Option<(NodeId, Option<Size>)> {
	let root = app.stage.pane_root(pane)?;
	if !arrived(app, pane) {
		return None;
	}
	if !app.ui.has_class(root, "off") {
		return Some((root, None));
	}
	let room = app.ui.box_size(app.stage.root());
	if room.w <= 0.0 || room.h <= 0.0 {
		return None;
	}
	let known = app
		.park
		.face(pane)
		.map(|f| f.size)
		.filter(|s| s.w > 0.0 && s.h > 0.0);
	let size = match known {
		Some(size) => size,
		None => first_size(app, pane)?,
	};
	(size.w > 0.0 && size.h > 0.0).then_some((root, Some(size)))
}

/// What asking for a capture of a pane came to ([`shoot`]).
enum Shot {
	/// Under way: [`develop`] gets its recording.
	Taking,
	/// The pane cannot show itself yet ([`sitting`]): it stays in the queue,
	/// and each frame asks again ([`fit`]).
	Waits,
	/// No face comes of it: no capture sees it (a browser page), or it laid
	/// out no box (tried at this screen, as a failed recording is).
	Skipped,
}

/// Captures pane `pane`'s face: from the stage while it shows, else laid
/// out out of sight at the size it was last captured at (the first time,
/// [`first_size`]), again while its views settle ([`SETTLE_TRIES`]). A pane
/// that cannot show itself yet ([`sitting`]) is queued, and taken once it
/// can ([`fit`]).
pub(super) fn take(app: &mut Tern, pane: u64) {
	shoot(app, Request::new(pane, true));
}

/// Starts `request`, which leaves the queue unless it [`Shot::Waits`].
fn shoot(app: &mut Tern, request: Request) -> Shot {
	let pane = request.pane;
	if app.park.taking.iter().any(|t| t.request.pane == pane) {
		return Shot::Taking;
	}
	if app
		.stage
		.registered::<stencil_kit::browser::Browser>(pane)
		.is_some()
	{
		app.park.due.retain(|r| r.pane != pane);
		return Shot::Skipped;
	}
	let Some((root, at)) = sitting(app, pane) else {
		if !app.park.due.iter().any(|r| r.pane == pane) {
			app.park.due.push(request);
		}
		return Shot::Waits;
	};
	app.park.due.retain(|r| r.pane != pane);
	let hidden = at.map(|size| {
		let inline = app.ui.node(root).inline.clone();
		app.ui.set_style(
			root,
			InlineStyle::new()
				.with(P::Left, 0.0)
				.with(P::Top, 0.0)
				.with(P::Width, size.w)
				.with(P::Height, size.h),
		);
		Hidden { inline }
	});
	// Only this root's offscreen box changes per capture. The stage owns
	// parked panes' paused surfaces and still timing across captures.
	app.ui.add_class(root, "pk-capture");
	stage::retime_still(&mut app.ui, root);
	app.park.token = app.park.token.wrapping_add(1);
	let token = app.park.token;
	app.park.taking.push(Taking {
		request,
		token,
		root,
		size: Size::ZERO,
		left: 0.0,
		latest: None,
		version: None,
		hidden,
		settled: false,
	});
	app.ui.after_layout(root, move |doc| {
		crate::view::defer(doc, move |app| finish_shoot(app, token));
	});
	Shot::Taking
}

fn finish_shoot(app: &mut Tern, token: u64) {
	let Some(at) = app.park.taking.iter().position(|t| t.token == token) else {
		return;
	};
	let (request, root, is_hidden) = {
		let t = &app.park.taking[at];
		(t.request, t.root, t.hidden.is_some())
	};
	let pane = request.pane;
	if !app.session.parked(pane) || app.stage.pane_root(pane) != Some(root) {
		let t = app.park.taking.swap_remove(at);
		restore(app, root, t.hidden);
		wake_queued(app);
		return;
	}
	let settled = !is_hidden || draw_hidden(app, pane);
	let size = app.ui.box_size(root);
	let version = version(app, pane);
	let left = content_left(app, pane, root);
	let latest = latest_end(app, pane, root);
	if size.w <= 0.0 || size.h <= 0.0 {
		let t = app.park.taking.swap_remove(at);
		restore(app, root, t.hidden);
		let next_at = app.ui.now + RECAPTURE_MS;
		missed(app, Face { pane, size, left, latest, fragment: None, version, next_at });
		return;
	}
	if let Some(t) = app.park.taking.get_mut(at) {
		t.size = size;
		t.left = left;
		t.latest = latest;
		t.version = version;
		t.settled = settled;
	}
	app.ui.record_fragment_then(root, move |doc, recorded| {
		crate::view::defer(doc, move |app| develop(app, token, recorded));
	});
}

/// Marks the capture `tried` stands for, which came to nothing, as tried at
/// its screen: its pane's card keeps the face it has (none: `tried`, which
/// holds no recording) until the pane changes.
fn missed(app: &mut Tern, tried: Face) {
	match app.park.faces.iter_mut().find(|f| f.pane == tried.pane) {
		Some(face) => {
			face.version = tried.version;
			face.next_at = tried.next_at;
		},
		None => app.park.faces.push(tried),
	}
}

/// Whether pane `pane`'s face shows: its card is in the pile's front, or
/// the hand previews it.
pub(super) fn shown(app: &Tern, pane: u64) -> bool {
	pile::visible(app, pane) || app.park.hand.previewed() == Some(pane)
}

/// Whether pane `pane`'s face shows an older screen than the pane's, or it
/// has none: no capture tried that screen yet.
pub(super) fn stale(app: &Tern, pane: u64) -> bool {
	let now = version(app, pane);
	app.park.face(pane).is_none_or(|f| f.version != now)
}

/// Draws hidden pane `pane`'s grid at the box it was just laid out at,
/// without resizing its program; returns whether its views have settled
/// there.
fn draw_hidden(app: &mut Tern, pane: u64) -> bool {
	let cx = surface::Cx::of(app, false);
	let Tern { ui, stage, session, .. } = app;
	let (Some(handle), Some(views), Some(p)) =
		(stage.grid_handle(pane), stage.surfaces_only_mut(pane), session.pane_mut(pane))
	else {
		return true;
	};
	let caption = p.label();
	let me = surface::PaneCx {
		id:       pane,
		dir:      p.dir.path.clone(),
		focused:  false,
		caption:  surface::caption(p, &caption),
		place:    None,
		run_code: false,
		attach:   false,
		profile:  "",
		pull:     None,
		git:      None,
		checkout: false,
	};
	if let Some(term) = p.term.as_mut().or(p.ended.as_mut()) {
		handle
			.with_grid(ui, |grid, doc| surface::refresh_hidden(doc, grid, views, term, &me, &cx))
			.unwrap_or(true)
	} else {
		true
	}
}

/// Puts pane view `root` back as it was before a capture laid it out.
fn restore(app: &mut Tern, root: NodeId, hidden: Option<Hidden>) {
	if !app.ui.contains(root) {
		return;
	}
	app.ui.remove_class(root, "pk-capture");
	stage::retime_still(&mut app.ui, root);
	let Some(Hidden { inline }) = hidden else {
		return;
	};
	// A pane dealt back in flight has already received its live geometry.
	if app.ui.has_class(root, "off") {
		app.ui
			.set_style(root, inline.map_or_else(InlineStyle::new, |s| *s));
	}
}

/// Whether hidden pane `pane` shows all it would in the box a capture laid
/// it out at, now that the capture's frame is painted
/// ([`surface::settled_hidden`]): views that never painted (a pane this
/// window never showed) find out what their windows show from that frame,
/// whatever [`draw_hidden`] made of them before it.
fn whole(app: &mut Tern, pane: u64) -> bool {
	let Tern { ui, stage, .. } = app;
	stage
		.grid_handle(pane)
		.zip(stage.surfaces(pane))
		.and_then(|(handle, views)| {
			handle.with_grid(ui, |grid, doc| surface::settled_hidden(doc, grid, views))
		})
		.unwrap_or(true)
}

/// Keeps capture `token`'s recording as its pane's face when it succeeded
/// (one whose views had not settled, before its frame or by what that frame
/// painted, is taken again first: [`whole`]), and wakes the next capture
/// waiting.
fn develop(app: &mut Tern, token: u64, recorded: Result<Arc<gfx::Fragment>, SnapshotError>) {
	let Some(at) = app.park.taking.iter().position(|t| t.token == token) else {
		return;
	};
	let t = app.park.taking.swap_remove(at);
	let request = t.request;
	let pane = request.pane;
	let parked = app.session.parked(pane) && app.stage.pane_root(pane) == Some(t.root);
	// Before the pane leaves the box the recording was painted in.
	let settled = !parked || t.settled && (t.hidden.is_none() || whole(app, pane));
	restore(app, t.root, t.hidden);
	let next_at = app.ui.now + RECAPTURE_MS;
	match recorded {
		Ok(_) if parked && !settled && request.tries < SETTLE_TRIES => {
			let retry = Request { tries: request.tries + 1, ..request };
			if !request.explicit
				&& let Some(face) = app.park.faces.iter_mut().find(|f| f.pane == pane)
			{
				face.next_at = next_at;
				app.park.due.push(retry);
			} else {
				shoot(app, retry);
			}
		},
		Ok(fragment) if parked => {
			let face = Face {
				pane,
				size: t.size,
				left: t.left,
				latest: t.latest,
				fragment: Some(thumbs::keep(&fragment)),
				version: t.version,
				next_at,
			};
			match app.park.faces.iter_mut().find(|f| f.pane == pane) {
				Some(f) => *f = face,
				None => app.park.faces.push(face),
			}
			repaint(app, pane);
		},
		Ok(_) => {},
		Err(error) => {
			tracing::debug!(pane, ?error, "parked face not captured");
			if parked {
				let tried = Face {
					pane,
					size: t.size,
					left: t.left,
					latest: t.latest,
					fragment: None,
					version: t.version,
					next_at,
				};
				missed(app, tried);
			}
		},
	}
	if app.park.hand.previewed() == Some(pane) {
		// Output can arrive after the capture started. Publish this frame,
		// then schedule the newest screen even if no more output comes.
		refresh_preview(app);
	}
	wake_queued(app);
}

/// Installs pane `pane`'s face on its card, and in the hand's preview of
/// it.
fn repaint(app: &mut Tern, pane: u64) {
	pile::paint(app, pane);
	hand::pictured(app, pane);
}

/// Queues pane `pane`'s face for a capture, when it shows ([`shown`]) and a
/// capture can see it.
pub(super) fn want(app: &mut Tern, pane: u64) {
	queue(app, pane, false);
}

fn queue(app: &mut Tern, pane: u64, explicit: bool) {
	if !shown(app, pane)
		|| app
			.stage
			.registered::<stencil_kit::browser::Browser>(pane)
			.is_some()
		|| app.park.taking.iter().any(|t| t.request.pane == pane)
	{
		return;
	}
	if let Some(at) = app.park.due.iter().position(|r| r.pane == pane) {
		if !explicit || app.park.due[at].explicit {
			return;
		}
		let mut request = app.park.due.remove(at);
		request.explicit = true;
		app.park.due.insert(0, request);
	} else {
		let request = Request::new(pane, explicit);
		if app.park.hand.previewed() == Some(pane) {
			app.park.due.insert(0, request);
		} else {
			app.park.due.push(request);
		}
	}
	wake_queued(app);
}

/// Queues a new frame for the hovered pane when its screen has changed.
pub(super) fn refresh_preview(app: &mut Tern) {
	if let Some(pane) = app.park.hand.previewed()
		&& stale(app, pane)
	{
		want(app, pane);
	}
}

/// The user chose a different preview: don't make them wait for a queued
/// background refresh of it. Later output goes through the normal throttle.
pub(super) fn selected_preview(app: &mut Tern, pane: u64) {
	if stale(app, pane) {
		queue(app, pane, true);
	}
}

/// Queues every parked pane whose screen changed since its face.
pub(super) fn want_changed(app: &mut Tern) {
	let changed: Vec<u64> = app
		.session
		.park()
		.cards()
		.filter(|&pane| stale(app, pane))
		.collect();
	for pane in changed {
		want(app, pane);
	}
}

/// Whether a queued capture can start now. Scenarios don't wait for
/// missing screens, another input release or a background cooldown.
pub(super) fn pending(app: &Tern) -> bool {
	app.park.due.iter().any(|&r| {
		arrived(app, r.pane) && background_at(app, r).is_none_or(|at| at <= app.ui.now && !busy(app))
	})
}

/// None for first faces and explicit requests; otherwise this pane's
/// cooldown and any outstanding wait for the user to finish interacting.
fn background_at(app: &Tern, r: Request) -> Option<f64> {
	if r.explicit {
		return None;
	}
	app.park
		.face(r.pane)
		.map(|f| f.next_at.max(app.park.quiet_at))
}

fn busy(app: &Tern) -> bool {
	app.ui.occluded()
		|| !stage::resting(app)
		|| app.park.turning
		|| app.pane_drag.dragging().is_some()
		|| app.session.backlogged()
}

/// A screen may arrive without changing the visible DOM. Request one frame
/// at the earliest eligible time; duplicate deadlines coalesce in the UI.
pub(super) fn wake_queued(app: &mut Tern) {
	let now = app.ui.now;
	if let Some(at) = app
		.park
		.due
		.iter()
		.map(|&r| background_at(app, r).unwrap_or(now))
		.reduce(f64::min)
	{
		app.ui.wake_at(at.max(now));
	}
}

/// Release a cancelled recording before another park of the same pane can
/// start. Its late paint callback finds no token.
pub(super) fn cancel_unparked(app: &mut Tern) {
	for at in (0..app.park.taking.len()).rev() {
		let t = &app.park.taking[at];
		if !app.session.parked(t.request.pane) || app.stage.pane_root(t.request.pane) != Some(t.root)
		{
			let t = app.park.taking.swap_remove(at);
			restore(app, t.root, t.hidden);
		}
	}
}

/// Paid post-layout pass: starts the first queued capture whose pane can
/// show itself ([`sitting`]) once none runs and the hand is still, dropping
/// those whose cards no longer show. The others stay queued for the frames
/// to come. Screens and motion bring their own frame; background captures
/// also arm a deadline for their cooldown or the end of an input hold.
pub fn fit(app: &mut Tern) {
	if app.park.due.is_empty() || !app.park.taking.is_empty() || app.park.hand.moving() {
		return;
	}
	let mut next = 0;
	while let Some(&request) = app.park.due.get(next) {
		let pane = request.pane;
		if !app.session.parked(pane) || !shown(app, pane) {
			app.park.due.remove(next);
			continue;
		}
		if let Some(at) = background_at(app, request) {
			let now = app.ui.now;
			if at > now {
				app.ui.wake_at(at);
				next += 1;
				continue;
			}
			if busy(app) {
				// Releases, motion, backlog drain and uncovering all deliver a
				// frame. An input hold can expire in silence; arm one deadline.
				if app.ui.frame_policy().interacting && !app.ui.occluded() {
					app.park.quiet_at = now + stencil_window::INPUT_HOLD_MS;
					app.ui.wake_at(app.park.quiet_at);
				}
				next += 1;
				continue;
			}
		}
		match shoot(app, request) {
			Shot::Taking => return,
			Shot::Waits => next += 1,
			Shot::Skipped => {},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_face_frames_the_rows_down_to_the_caret() {
		let size = Size::new(800.0, 600.0);
		// A full terminal: its caret near the bottom shows the bottom.
		assert_eq!(top_shown(size, rows_end(Some(590.0), 200.0), 200.0), 400.0);
		// A fresh one: the caret near the top keeps the top.
		assert_eq!(top_shown(size, rows_end(Some(60.0), 200.0), 200.0), 0.0);
		// Nothing known (a full-screen program): a card's face
		// shows the top, the preview the foot, where the latest output is.
		assert_eq!(top_shown(size, rows_end(None, 200.0), 200.0), 0.0);
		assert_eq!(top_shown(size, rows_end(None, size.h), 200.0), 400.0);
		// A face taller than the pane shows it whole.
		assert_eq!(top_shown(size, rows_end(Some(590.0), 900.0), 900.0), 0.0);
	}

	#[test]
	fn a_face_starts_where_the_content_does() {
		let size = Size::new(1800.0, 600.0);
		// A terminal's rows start at its left edge.
		assert_eq!(left_shown(size, 0.0, 350.0), 0.0);
		// A chat's measure centered in a wide pane: from where it starts.
		assert_eq!(left_shown(size, 450.0, 350.0), 450.0);
		// A face wider than the measure centers it.
		assert_eq!(left_shown(size, 700.0, 600.0), 600.0);
		// No further than the pane's right edge allows.
		assert_eq!(left_shown(size, 1700.0, 350.0), 1450.0);
		// A face wider than the pane shows it whole.
		assert_eq!(left_shown(size, 460.0, 2000.0), 0.0);
	}
}
