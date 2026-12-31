//! Selection drag handles ([`crate::HostCaps::selection_handles`]): after
//! a finger (or a pen touching as one) pressed, a selection shows a handle
//! at each end in the platform's look — iOS's lollipop, Android's teardrop
//! — which the document paints over everything ([`paint`], called last in
//! the scene build) and whose touch targets take presses before hit
//! testing does ([`grab`]).
//!
//! The selection is the first of: the focused input's host text
//! ([`super::HostText`]), the focused text field's value, the document
//! text selection. Fields and host text show handles only on hosts
//! without text interaction ([`crate::HostCaps::text_interaction`],
//! whose host draws its own); an end in text an element paints itself
//! ([`super::PaintedText`]) shows none. A field's selection shows them
//! only when a touch or the host's text system made it
//! ([`HandleState::field`]); one the app makes (focus, then
//! `select_input_range`) shows none.
//!
//! Dragging a handle moves that end of the selection to the text under
//! the finger, offset by where the finger grabbed the handle so it never
//! covers the text, and keeps the other end: document text through the
//! selection, a field through its caret and anchor, host text as a
//! [`BeforeInput::Select`] to its input. Meanwhile the host's loupe
//! magnifies the moving end ([`crate::HostRequest::Loupe`]); the lift puts
//! it away and offers the edit menu at the selection. A document text
//! handle held near a scroll container's edge scrolls it, the dragged end
//! following into the text scrolled in ([`super::autoscroll`],
//! [`dragging_text`], [`follow`]), so a selection reaches past the screen.

use stencil_color::Rgba;

use super::{
	BeforeInput, EditMenu, Selection, TouchText, assist,
	autoscroll::ARM,
	edit, field,
	host_text::{self, FieldLine},
	select,
};
use crate::{Document, NodeId, SelectionHandles, css::Property, gfx, paint};

/// The smallest side of a handle's touch target, CSS px (Apple's and
/// Material's minimum).
const TARGET: f32 = 44.0;
/// Radius of Android's teardrop, CSS px.
const DROP: f32 = 11.0;
/// Radius of the dot on iOS's lollipop, CSS px.
const DOT: f32 = 5.0;
/// Width of the lollipop's bar, CSS px.
const BAR: f32 = 2.0;

/// Whose selection the handles stand at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owner {
	/// The document text selection.
	Text,
	/// Focused text field `node`'s selection in its value.
	Field(NodeId),
	/// The selection in the text the app keeps for focused input `node`
	/// ([`super::HostText`]).
	Host(NodeId),
}

/// One end of a selection: the caret there, viewport CSS px.
#[derive(Clone, Copy, Debug, PartialEq)]
struct End {
	/// The caret's x.
	x:        f32,
	/// Its line's top.
	top:      f32,
	/// Its line's height in line-relative axes.
	h:        f32,
	/// Whether those axes need transposing to get to the viewport.
	vertical: bool,
}

impl End {
	/// A physical caret segment (zero along its inline axis).
	const fn from_rect(r: gfx::Rect) -> Self {
		let vertical = r.h == 0.0 && r.w > 0.0;
		if vertical {
			Self { x: r.y, top: r.x, h: r.w, vertical }
		} else {
			Self { x: r.x, top: r.y, h: r.h, vertical }
		}
	}

	const fn physical(self, rect: gfx::Rect) -> gfx::Rect {
		if self.vertical {
			gfx::Rect::new(rect.y, rect.x, rect.h, rect.w)
		} else {
			rect
		}
	}

	/// The middle of its line at the caret: where a dragged handle aims.
	fn aim(self) -> gfx::Vec2 {
		self
			.physical(gfx::Rect::new(self.x, self.top, 0.0, self.h))
			.center()
	}
}

/// The end of the selection a dragged handle leaves where it is.
#[derive(Clone, Copy, Debug)]
enum Fixed {
	/// The document selection's anchor: selected again after its text was
	/// redrawn ([`Document::select_text`]), the drag goes on from there.
	Text,
	/// A position in one revision of a native field's value.
	Field(field::FieldSpan),
	/// A byte offset in a host's published text revision.
	Host { byte: usize, revision: u64 },
}

/// A handle being dragged.
#[derive(Clone, Copy, Debug)]
struct Grab {
	/// The pointer dragging it.
	pointer: u32,
	/// Whose selection it moves.
	owner:   Owner,
	/// The other end.
	fixed:   Fixed,
	/// From the finger to the point it aims at (the line's middle at the
	/// caret when it grabbed the handle).
	offset:  gfx::Vec2,
	/// Where the finger is, viewport CSS px.
	finger:  gfx::Vec2,
	/// Where it grabbed the handle.
	from:    gfx::Vec2,
	/// It went [`ARM`] px from there: by an edge, it autoscrolls.
	armed:   bool,
}

/// Whether handles show and the one being dragged.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct HandleState {
	/// The last press was a finger's (or a pen's touching as one): a
	/// selection may show handles (a field's only while [`Self::field`]
	/// matches it).
	touch: bool,
	/// Native text field whose current selection revision was made by touch
	/// (`(node, FieldState::selection_generation)`). Programmatic selections
	/// leave this unmatched so handles stay hidden.
	field: Option<(NodeId, u64)>,
	/// The handle being dragged.
	grab:  Option<Grab>,
}

impl HandleState {
	/// Whether a handle is being dragged.
	pub(super) const fn dragging(&self) -> bool {
		self.grab.is_some()
	}
}

/// Whether viewport point `p` lies in `r` (edges included).
pub(super) fn inside(r: gfx::Rect, p: gfx::Vec2) -> bool {
	r.contains_inclusive(p)
}

/// The non-empty selection handles would stand at, whether or not they
/// show (see the module docs for the order).
pub(super) fn selected(doc: &Document) -> Option<Owner> {
	if !doc.host.caps.text_interaction
		&& let Some(node) = doc.input.focused
	{
		if let Some(text) = doc.host_text(node) {
			if text.selection.0 != text.selection.1 {
				return Some(Owner::Host(node));
			}
		} else if field::is_field(doc, node) {
			let input = doc.node(node).input.field();
			if input.anchor != input.caret && input.preedit.is_none() {
				return Some(Owner::Field(node));
			}
		}
	}
	doc.input
		.ordered
		.is_some_and(|(a, b)| a != b)
		.then_some(Owner::Text)
}

/// The selection showing handles now: the dragged one's, else one made
/// after a touch, on hosts that draw handles. Native text fields show handles
/// only when their current selection revision was made by touch
/// ([`arm_field`]), not on programmatic focus/select.
fn shown(doc: &Document) -> Option<Owner> {
	let state = doc.input.handles;
	if doc.host.caps.selection_handles == SelectionHandles::None || !state.touch {
		return None;
	}
	if let Some(grab) = state.grab {
		return Some(grab.owner);
	}
	match selected(doc)? {
		Owner::Field(node) => {
			let generation = doc.node(node).input.field().selection_generation;
			(state.field == Some((node, generation))).then_some(Owner::Field(node))
		},
		other => Some(other),
	}
}

/// The selection `owner`'s start and end: each `None` while it does not
/// show (out of the viewport, the field or the host text's frame).
fn ends(doc: &Document, owner: Owner) -> [Option<End>; 2] {
	match owner {
		Owner::Text => {
			let Some((a, b)) = doc.input.ordered else {
				return [None; 2];
			};
			let view = gfx::Rect::from_origin_size(gfx::Vec2::ZERO, doc.viewport);
			[a, b].map(|at| {
				doc.caret_rect(at)
					.map(End::from_rect)
					.filter(|end| inside(view, end.aim()) && in_sight(doc, at.node, end.aim()))
			})
		},
		Owner::Field(node) => {
			if !doc.contains(node) {
				return [None; 2];
			}
			let input = doc.node(node).input.field();
			let range = (input.anchor.min(input.caret), input.anchor.max(input.caret));
			on_lines(&doc.field_lines(node), range, doc.rect_now(node).raw())
		},
		Owner::Host(node) => {
			let Some(text) = doc.host_text(node) else {
				return [None; 2];
			};
			let (a, b) = text.selection;
			on_lines(&text.lines, (a.min(b), a.max(b)), text.frame)
		},
	}
}

/// Which ends of the document selection show a handle.
#[cfg(test)]
pub(super) fn ends_shown(doc: &Document) -> [bool; 2] {
	ends(doc, Owner::Text).map(|end| end.is_some())
}

/// Whether text `node` shows at viewport point `aim`: inside what every box
/// it paints in clips it to (a scroll container it scrolled out of; a top
/// layer leaves the boxes it was opened from), and not under chrome
/// over the nearest one it stands in (a bar, a docked composer). An accessory
/// of the selection (`data-preserve-focus`) hides nothing, nor does chrome at
/// opacity 0 (a toolbar only hover shows) or a gesture edge painting nothing
/// (`data-gesture-edge`).
fn in_sight(doc: &Document, node: NodeId, aim: gfx::Vec2) -> bool {
	let mut nearest = None;
	let mut inner = node;
	for clip in doc.paint_ancestors(node).skip(1) {
		let layers = doc.layer_root(inner);
		inner = clip;
		let Some(shows) = paint::overflow_clip(doc, clip, layers) else {
			continue;
		};
		// The clip is snapped to device pixels, the caret is not.
		if !paint::to_local(doc, clip, aim.x, aim.y).is_some_and(|p| inside(shows.outset(0.5), p)) {
			return false;
		}
		if nearest.is_none() {
			let r = doc.rect_now(clip).raw();
			nearest = inside(r, aim).then_some((clip, r));
		}
	}
	let Some((clip, r)) = nearest else {
		return true;
	};
	// A caret on the box's own edge is over what is beside it.
	let x = aim.x.min(r.right() - 1.0).max(r.x);
	let y = aim.y.min(r.bottom() - 1.0).max(r.y);
	paint::hit_painted(doc, x, y).is_none_or(|hit| {
		doc.inclusive_ancestors(hit)
			.any(|n| n == clip || doc.attr(n, "data-preserve-focus").is_some())
	})
}

/// The ends of byte range `start..end` laid out on `lines`, those whose
/// line middle is inside `clip`.
fn on_lines(
	lines: &[FieldLine],
	(start, end): (usize, usize),
	clip: gfx::Rect,
) -> [Option<End>; 2] {
	[line_caret(lines, start, false), line_caret(lines, end, true)]
		.map(|caret| caret.filter(|caret| inside(clip, caret.aim())))
}

/// The caret at byte `at` of the text `lines` lay out. At a soft line
/// break, an `end` stays at the end of the line before, a start goes to
/// the start of the line after.
fn line_caret(lines: &[FieldLine], at: usize, end: bool) -> Option<End> {
	let covers = |line: &&FieldLine| {
		line.stops.first().is_some_and(|s| s.0 <= at) && line.stops.last().is_some_and(|s| at <= s.0)
	};
	let line = if end {
		lines.iter().find(covers)
	} else {
		lines.iter().rev().find(covers)
	}
	.or_else(|| {
		lines
			.iter()
			.rev()
			.find(|line| line.stops.first().is_some_and(|s| s.0 <= at))
	})?;
	let &(_, x) = line
		.stops
		.iter()
		.rev()
		.find(|s| s.0 <= at)
		.or_else(|| line.stops.first())?;
	Some(End::from_rect(line.span(x, x)))
}

/// The box around byte range `start..end` laid out on `lines` (the caret
/// for an empty range).
fn range_rect(lines: &[FieldLine], start: usize, end: usize) -> Option<gfx::Rect> {
	if start == end {
		return line_caret(lines, start, false)
			.map(|c| c.physical(gfx::Rect::new(c.x, c.top, 0.0, c.h)));
	}
	lines
		.iter()
		.filter_map(|line| {
			let (lo, hi) = line
				.stops
				.iter()
				.filter(|s| (start..=end).contains(&s.0))
				.fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), s| (lo.min(s.1), hi.max(s.1)));
			(lo < hi).then(|| line.span(lo, hi))
		})
		.reduce(|a, b| a.union(&b))
}

/// What a handle at `end` (the selection's start or not) draws and where
/// it takes presses.
struct Shape {
	/// The lollipop's bar along the line.
	bar:    Option<gfx::Rect>,
	/// The dot or the teardrop.
	body:   gfx::Rect,
	/// The body's corners.
	radii:  gfx::Radii,
	/// Its touch target.
	target: gfx::Rect,
}

/// The handle of look `look` at selection end `end`.
fn shape(look: SelectionHandles, end: End, start: bool) -> Option<Shape> {
	let bottom = end.top + end.h;
	let mut shape = match look {
		SelectionHandles::None => None,
		SelectionHandles::Lollipop => {
			// The dot above the start, below the end; the target covers the
			// bar and the dot.
			let cy = if start { end.top - DOT } else { bottom + DOT };
			let (y0, y1) = if start {
				let y0 = end.top - TARGET * 0.5;
				(y0, bottom.max(y0 + TARGET))
			} else {
				let y1 = bottom + TARGET * 0.5;
				(end.top.min(y1 - TARGET), y1)
			};
			Some(Shape {
				bar:    Some(gfx::Rect::new(end.x - BAR * 0.5, end.top, BAR, end.h)),
				body:   gfx::Rect::new(end.x - DOT, cy - DOT, DOT * 2.0, DOT * 2.0),
				radii:  gfx::Radii::all(DOT),
				target: gfx::Rect::new(end.x - TARGET * 0.5, y0, TARGET, y1 - y0),
			})
		},
		SelectionHandles::Teardrop => {
			// A drop hanging below the caret's foot, away from the
			// selection; its square corner points at the caret.
			let left = if start { end.x - DROP * 2.0 } else { end.x };
			let round = gfx::Vec2::splat(DROP);
			let (tl, tr) = if start {
				(round, gfx::Vec2::ZERO)
			} else {
				(gfx::Vec2::ZERO, round)
			};
			let (cx, cy) = (left + DROP, bottom + DROP);
			Some(Shape {
				bar:    None,
				body:   gfx::Rect::new(left, bottom, DROP * 2.0, DROP * 2.0),
				radii:  gfx::Radii { tl, tr, br: round, bl: round, exponent: 2.0 },
				target: gfx::Rect::new(cx - TARGET * 0.5, cy - TARGET * 0.5, TARGET, TARGET),
			})
		},
	}?;
	if end.vertical {
		shape.bar = shape.bar.map(|bar| end.physical(bar));
		shape.body = end.physical(shape.body);
		shape.target = end.physical(shape.target);
		std::mem::swap(&mut shape.radii.tr, &mut shape.radii.bl);
	}
	Some(shape)
}

/// The shown handle whose touch target holds viewport point `pos` (the
/// nearest one where they overlap): its selection, which end (0 the
/// start) and the caret there.
fn at(doc: &Document, pos: gfx::Vec2) -> Option<(Owner, usize, End)> {
	let owner = shown(doc)?;
	let look = doc.host.caps.selection_handles;
	ends(doc, owner)
		.into_iter()
		.enumerate()
		.filter_map(|(i, end)| {
			let end = end?;
			let shape = shape(look, end, i == 0)?;
			let body = shape.body;
			let center = body.center();
			inside(shape.target, pos).then_some((i, end, (center - pos).length()))
		})
		.min_by(|a, b| a.2.total_cmp(&b.2))
		.map(|(i, end, _)| (owner, i, end))
}

/// A press (primary, by a finger or a pen touching as one, `touch`) or
/// another pointer's (not) that grabbed no handle: a selection made from
/// here on shows handles after a touch only.
pub(super) fn pressed(doc: &mut Document, touch: bool) {
	let mut changed = doc.input.handles.touch != touch;
	doc.input.handles.touch = touch;
	if !touch && doc.input.handles.field.take().is_some() {
		changed = true;
	}
	if changed && doc.host.caps.selection_handles != SelectionHandles::None {
		doc.request_scene();
	}
}

/// Authorizes selection handles for native field `node`'s current non-empty
/// selection revision after a touch selection action (long press, double tap,
/// edit-menu Select All, or dragging a handle).
pub(super) fn arm_field(doc: &mut Document, node: NodeId) {
	if !doc.input.handles.touch || !doc.contains(node) || !field::is_field(doc, node) {
		return;
	}
	let input = doc.node(node).input.field();
	if input.anchor == input.caret {
		return;
	}
	let armed = Some((node, input.selection_generation));
	if doc.input.handles.field != armed {
		doc.input.handles.field = armed;
		if doc.host.caps.selection_handles != SelectionHandles::None {
			doc.request_scene();
		}
	}
}

/// Whether `hit` is in an accessory (`data-preserve-focus`) over the
/// selection showing handles, which leave its presses alone. One around the
/// selected field or text (an address capsule) covers nothing.
pub(super) fn covered(doc: &Document, hit: Option<NodeId>) -> bool {
	let (Some(hit), Some(owner)) = (hit, shown(doc)) else {
		return false;
	};
	let (a, b) = match owner {
		Owner::Text => {
			let Some((a, b)) = doc.input.ordered else {
				return false;
			};
			(a.node, b.node)
		},
		Owner::Field(node) | Owner::Host(node) => (node, node),
	};
	let around = |el: NodeId| {
		[a, b]
			.into_iter()
			.any(|n| doc.inclusive_ancestors(n).any(|up| up == el))
	};
	doc.inclusive_ancestors(hit)
		.any(|n| doc.attr(n, "data-preserve-focus").is_some() && !around(n))
}

/// A finger (or a pen touching as one) pressed at `pos`: on a shown
/// handle it grabs it and the host's loupe comes up. Returns whether the
/// press is the handles' (it grabbed one, or another is being dragged):
/// then it reaches no element.
pub(super) fn grab(doc: &mut Document, pointer: u32, pos: gfx::Vec2) -> bool {
	if doc.input.handles.grab.is_some() {
		return true;
	}
	let Some((owner, which, end)) = at(doc, pos) else {
		return false;
	};
	let fixed = match owner {
		Owner::Text => {
			let Some((a, b)) = doc.input.ordered else {
				return false;
			};
			let (anchor, focus) = if which == 0 { (b, a) } else { (a, b) };
			select::set_selection(doc, Some(Selection { anchor, focus }));
			Fixed::Text
		},
		Owner::Field(node) => {
			let input = doc.node(node).input.field();
			let (a, b) = (input.anchor.min(input.caret), input.anchor.max(input.caret));
			let at = if which == 0 { b } else { a };
			let Some(span) = doc.field_span(node, at..at) else {
				return false;
			};
			Fixed::Field(span)
		},
		Owner::Host(node) => {
			let Some(text) = doc.host_text(node) else {
				return false;
			};
			let (a, b) = text.selection;
			Fixed::Host {
				byte:     if which == 0 { a.max(b) } else { a.min(b) },
				revision: doc.node(node).input.host_value_revision,
			}
		},
	};
	let aim = end.aim();
	doc.input.handles.grab =
		Some(Grab { pointer, owner, fixed, offset: aim - pos, finger: pos, from: pos, armed: false });
	doc.input.loupe = super::Loupe::Show(aim);
	if owner == Owner::Text {
		tell(doc, TouchText::Grabbed);
	}
	true
}

/// Tells the views around the document selection's start that a finger did
/// `what` to it. Returns whether one took it.
fn tell(doc: &mut Document, what: TouchText) -> bool {
	doc.input
		.ordered
		.is_some_and(|(start, _)| doc.emit(start.node, what))
}

/// Whether a view shows its own menu over selection `owner`, which a finger
/// just let go of ([`TouchText::Offered`]).
pub(super) fn offered(doc: &mut Document, owner: Owner) -> bool {
	owner == Owner::Text && tell(doc, TouchText::Offered)
}

/// Pointer `pointer` moved to `pos`: when it drags a handle, that end of
/// the selection moves to the text it aims at and the loupe follows.
/// `None` when it drags none.
pub(super) fn moved(doc: &mut Document, pointer: u32, pos: gfx::Vec2) -> Option<bool> {
	let grab = doc
		.input
		.handles
		.grab
		.as_mut()
		.filter(|grab| grab.pointer == pointer)?;
	grab.finger = pos;
	let d = pos - grab.from;
	grab.armed |= d[0].hypot(d[1]) >= ARM;
	let grab = *grab;
	let aim = pos + grab.offset;
	let end = drag_end(doc, grab, aim);
	doc.input.loupe = super::Loupe::Show(end.map_or(aim, End::aim));
	Some(true)
}

/// While a document text handle is dragged (moved [`ARM`] px since it was
/// grabbed): the node holding the selection's end it keeps (whose scroll
/// containers autoscroll) and where the finger is.
pub(super) fn dragging_text(doc: &Document) -> Option<(NodeId, gfx::Vec2)> {
	match doc.input.handles.grab? {
		Grab { owner: Owner::Text, finger, armed: true, .. } => {
			Some((doc.input.selection?.anchor.node, finger))
		},
		_ => None,
	}
}

/// The text under a still dragged handle scrolled: its end moves to the text
/// it aims at now, as a move there would.
pub(super) fn follow(doc: &mut Document) {
	let Some(grab) = doc.input.handles.grab else {
		return;
	};
	let aim = grab.finger + grab.offset;
	let end = drag_end(doc, grab, aim);
	doc.input.loupe = super::Loupe::Show(end.map_or(aim, End::aim));
}

/// Moves the dragged end of `grab`'s selection to the text nearest
/// viewport point `aim`, keeping the other (never onto it). Returns the
/// caret at the dragged end.
fn drag_end(doc: &mut Document, grab: Grab, aim: gfx::Vec2) -> Option<End> {
	match (grab.owner, grab.fixed) {
		(Owner::Text, Fixed::Text) => {
			let fixed = doc.input.selection?.anchor;
			let at = select::position_at_kept(doc, fixed, aim)?;
			if at != fixed {
				select::set_selection(doc, Some(Selection { anchor: fixed, focus: at }));
			}
			doc.caret_rect(at).map(End::from_rect)
		},
		(Owner::Field(node), Fixed::Field(span)) => {
			if doc.input.focused != Some(node) {
				return None;
			}
			let fixed = span.range(doc, node)?.start;
			let at = field::offset_at(doc, node, aim)?;
			if at != fixed {
				field::select(doc, node, at, fixed);
				arm_field(doc, node);
			}
			line_caret(&doc.field_lines(node), at, at > fixed)
		},
		(Owner::Host(node), Fixed::Host { byte: fixed, revision }) => {
			if doc.input.focused != Some(node) || revision != doc.node(node).input.host_value_revision
			{
				return None;
			}
			let text = doc.host_text(node)?;
			let at = host_text::offset_at(&text.lines, aim)?;
			let caret = line_caret(&text.lines, at, at > fixed);
			if at != fixed && text.selection != (fixed, at) {
				edit::deliver(doc, node, BeforeInput::Select { anchor: fixed, focus: at });
			}
			caret
		},
		_ => None,
	}
}

/// Pointer `pointer` lifted: when it dragged a handle, the loupe goes and
/// the edit menu shows at the selection. `None` when it dragged none.
pub(super) fn up(doc: &mut Document, pointer: u32) -> Option<bool> {
	let grab = doc
		.input
		.handles
		.grab
		.filter(|grab| grab.pointer == pointer)?;
	doc.input.handles.grab = None;
	doc.input.loupe = super::Loupe::Hide;
	if live(doc, grab.owner) && !offered(doc, grab.owner) && doc.host.caps.edit_menus {
		show_menu(doc, grab.owner);
	}
	Some(true)
}

/// The host took pointer `id` away: a handle it dragged stays where it is
/// and the loupe goes. Returns whether it dragged one.
pub(super) fn cancel(doc: &mut Document, id: u32) -> bool {
	let Some(grab) = doc.input.handles.grab.filter(|grab| grab.pointer == id) else {
		return false;
	};
	doc.input.handles.grab = None;
	doc.input.loupe = super::Loupe::Hide;
	offered(doc, grab.owner);
	true
}

/// Whether the selection `owner` names is still there to offer a menu
/// for (a field's or host text's may be empty: its menu offers Paste).
pub(super) fn live(doc: &Document, owner: Owner) -> bool {
	match owner {
		Owner::Text => !select::rects(doc).is_empty(),
		Owner::Field(node) => {
			doc.contains(node) && doc.input.focused == Some(node) && field::is_field(doc, node)
		},
		Owner::Host(node) => doc.input.focused == Some(node) && doc.host_text(node).is_some(),
	}
}

/// Asks the host for the edit menu at selection `owner`: Copy over
/// document text; a field's own menu ([`assist::field_menu`]); Copy and
/// Cut over host text's selection, Paste, and Select All while not all of
/// it is selected. Returns whether it asked.
pub(super) fn show_menu(doc: &mut Document, owner: Owner) -> bool {
	match owner {
		Owner::Text => {
			let Some(bounds) = select::rects(doc).into_iter().reduce(|a, b| a.union(&b)) else {
				return false;
			};
			doc.show_edit_menu(EditMenu { rect: bounds, copy: true, ..EditMenu::default() });
		},
		Owner::Field(node) => {
			let input = doc.node(node).input.field();
			let (a, b) = (input.anchor.min(input.caret), input.anchor.max(input.caret));
			let rect = range_rect(&doc.field_lines(node), a, b)
				.or(doc.input.caret)
				.unwrap_or_else(|| doc.rect_now(node).raw());
			assist::field_menu(doc, node, rect);
		},
		Owner::Host(node) => {
			let Some(text) = doc.host_text(node) else {
				return false;
			};
			let (a, b) =
				(text.selection.0.min(text.selection.1), text.selection.0.max(text.selection.1));
			let copy = a != b;
			let menu = EditMenu {
				rect: range_rect(&text.lines, a, b).unwrap_or(text.frame),
				copy,
				cut: copy,
				paste: true,
				select_all: a != 0 || b != text.text.len(),
			};
			doc.show_edit_menu(menu);
		},
	}
	true
}

/// The handles' color: the selection's `::selection` background, opaque,
/// else its `accent-color`.
fn color(doc: &Document, owner: Owner) -> Rgba {
	let el = match owner {
		Owner::Text => doc.input.ordered.and_then(|(a, _)| doc.parent(a.node)),
		Owner::Field(node) | Owner::Host(node) => Some(node),
	}
	.filter(|&n| doc.contains(n))
	.unwrap_or_else(|| doc.root());
	let n = doc.node(el);
	n.style
		.pseudo
		.selection
		.as_ref()
		.map(|s| s.color(Property::BackgroundColor))
		.filter(|c| c.a() > 0.0)
		.map_or_else(|| paint::accent(&n.style.computed, 1.0), |c| c.with_alpha(1.0))
}

/// Paints the shown handles over everything in `scene` (viewport CSS px),
/// where the selection's ends are now.
pub fn paint(doc: &Document, scene: &mut gfx::Scene) {
	let Some(owner) = shown(doc) else {
		return;
	};
	let look = doc.host.caps.selection_handles;
	let fill = gfx::Paint::Solid(color(doc, owner));
	for (i, end) in ends(doc, owner).into_iter().enumerate() {
		let Some(shape) = end.and_then(|end| shape(look, end, i == 0)) else {
			continue;
		};
		if let Some(bar) = shape.bar {
			scene.fill(bar, gfx::Radii::ZERO, &fill);
		}
		scene.fill(shape.body, shape.radii, &fill);
	}
}
