//! The block handle, the block drag, the block menu and the look of a block
//! selection.
//!
//! **Handle.** `div.mde-handle` floats in the column beside the block under
//! the pointer (on touch, beside the caret's block): the innermost list item
//! there, else the top-level block. The point is clamped into the text
//! column first, so the margin beside a block finds it. `button.mde-plus`
//! adds an empty block below (an empty item below a list item) and opens
//! the slash palette in it; `button.mde-grip` drags the block or, released
//! in place, opens the block menu (a secondary press opens it at once).
//! Typing hides the handle; it shows only while the document is editable.
//!
//! **Drag.** Past [`DRAG_SLOP`] the block lifts (`.mde-lifted`: a shadow,
//! following the pointer with no easing) and its siblings slide out of the
//! way (`translate`, eased by the stylesheet) to open a gap where it would
//! land: before the first sibling whose middle, with the dragged blocks
//! taken out, lies below the lifted block's middle. A selection holding the
//! block drags all its blocks; list items stay in their list. Near the
//! pane's top or bottom edge the pane scrolls. Release commits one
//! transaction (the blocks deleted and the same nodes inserted at the gap,
//! so the view keeps their elements), then the blocks settle from where they
//! were dropped into their place. Esc, the pointer leaving the pane or a
//! cancelled press slide everything back.
//!
//! **Block menu.** Turn into (every kind), Duplicate, Move up, Move down,
//! Copy link to heading (headings), Delete: a kit menu placed beside the
//! grip inside the pane ([`place`]). Each entry acts on the handle's block,
//! or on the selection's blocks when they hold it.
//!
//! **Block selection.** The blocks of a block selection ([`picked`]: a
//! selected block, or a selection running over whole sibling blocks) carry
//! `.mde-picked`; the overlay draws no text highlight or ring for them
//! (the editor's keys act on them: ⇧↑/⇧↓, ⌘D, ⌫).

#[cfg(test)]
mod tests;

use std::sync::Arc;

use stencil_code::Document;
use stencil_icons::Icon;
use stencil_kit::{IconButton, Menu, MenuHandle, MenuItem};
use stencil_markdown::{
	CalloutKind,
	edit::{
		Attrs, Cx, Fragment, MarkSet, Node, NodeType, Selection,
		commands::{
			blocks::{self, BlockRange},
			core, list,
		},
		view::input as view_input,
	},
};
use stencil_math::Vec2;
use stencil_ui::{
	Document as UiDoc, Event, EventKind, Key, KeyPress, NodeId, PointerButton, PointerType,
	css::{Length, Property as P, Transform},
	placement::{Side, place},
	ui,
};

use super::{slash, source};
use crate::markdown::{
	MarkdownEditor, MarkdownHandle, heading_slug, hooks,
	input::{Did, report, with},
	keys::Chord,
};

/// How far a grip press moves before it drags (px).
const DRAG_SLOP: f32 = 4.0;
/// How long the blocks take to settle after a drop or a cancel (ms; the
/// stylesheet's `.mde-landing` and shift transitions).
const SETTLE_MS: f64 = 220.0;
/// The band at the pane's top and bottom edges where a drag scrolls (px).
const EDGE: f32 = 40.0;
/// The most a drag scrolls per frame, at the pane's very edge (px).
const SCROLL_STEP: f32 = 14.0;
/// The handle's height (px): it is centered on the block's first line.
const HANDLE_H: f32 = 24.0;

/// The handle's elements.
#[derive(Clone, Copy, Debug)]
struct Els {
	/// `div.mde-handle`.
	root: NodeId,
	/// `button.mde-grip`.
	grip: NodeId,
}

/// A grip press, until release or the drag it becomes.
#[derive(Clone, Copy, Debug)]
struct Press {
	/// The handle's block (`from..to`).
	unit:   (usize, usize),
	/// Where the press was (viewport px).
	at:     Vec2,
	/// The block menu was open at the press (which closed it): released in
	/// place, it stays closed.
	closes: bool,
}

/// A block drag in progress.
#[derive(Debug)]
struct Drag {
	/// The document it started on (a change under it cancels it).
	doc:     Node,
	/// The dragged blocks.
	range:   BlockRange,
	/// The elements of every sibling (in the parent's order).
	els:     Vec<Option<NodeId>>,
	/// The vertical shift last given to each sibling (column px).
	shifts:  Vec<f32>,
	/// The pointer's y at the press (column px).
	press_y: f32,
	/// How far the dragged blocks follow the pointer (column px).
	dy:      f32,
	/// The insertion rank among the other siblings: how many of them come
	/// before the dragged blocks.
	rank:    usize,
	/// The last pointer point (viewport px).
	last:    Vec2,
}

/// Blocks easing into place after a drop or a cancel.
#[derive(Debug)]
struct Settle {
	/// When the transitions are over.
	until: f64,
	/// Every element that was moved or shifted.
	els:   Vec<NodeId>,
}

/// The handle's state.
#[derive(Default)]
pub(in crate::markdown) struct Handle {
	/// The elements, mounted on the first tick.
	els:    Option<Els>,
	/// The block the handle is beside (`from..to`).
	block:  Option<(usize, usize)>,
	/// The last press was a finger: the handle follows the caret.
	touch:  bool,
	/// A grip press.
	press:  Option<Press>,
	/// A drag.
	drag:   Option<Drag>,
	/// Blocks settling.
	settle: Option<Settle>,
	/// The elements painted `.mde-picked`.
	picked: Vec<NodeId>,
	/// What they were painted for (selection, document).
	of:     Option<(Selection, Node)>,
	/// The block menu.
	menu:   Option<MenuHandle>,
}

impl Handle {
	/// Whether a block drag is on.
	pub(in crate::markdown) const fn dragging(&self) -> bool {
		self.drag.is_some()
	}
}

/// The block selection `sel` is, as the editor shows and acts on it: a
/// selected block, or a selection over whole sibling blocks, more than one
/// (the status summary's "N blocks selected").
pub(in crate::markdown) fn picked(doc: &Node, sel: Selection) -> Option<BlockRange> {
	let range = blocks::block_selection(doc, sel)?;
	(sel.is_node() || range.end_index - range.start_index > 1).then_some(range)
}

/// Mounts the handle into the column and wires it (first tick).
fn mount(ed: &mut MarkdownEditor, ui: &mut UiDoc) -> Els {
	if let Some(els) = ed.chrome.handle.els {
		return els;
	}
	let root = ed.root;
	let handle = ui!(retain ui, ed.col => <div class="mde-handle"/>);
	let add = IconButton::default()
		.icon(Icon::Plus)
		.label(stencil_i18n::tr!("markdown_handle.add_block_below"))
		.title(stencil_i18n::tr!("markdown_handle.add_a_block_below"))
		.mount_in(ui, handle);
	let grip = IconButton::default()
		.icon(Icon::Grip)
		.label(stencil_i18n::tr!("markdown_handle.block_menu"))
		.title(stencil_i18n::tr!("markdown_handle.drag_to_move_click_for_the_block_menu"))
		.mount_in(ui, handle);
	ui.add_class(add, "mde-plus");
	ui.add_class(grip, "mde-grip");
	ui.set_attr(add, "tabindex", "-1");
	ui.set_attr(grip, "tabindex", "-1");
	ui.set_attr(grip, "aria-haspopup", "menu");
	ui.on_event(grip, EventKind::PointerDown, move |ui, ev| grip_down(ui, root, ev));
	ui.on_event(grip, EventKind::PointerMove, move |ui, ev| {
		let (x, y) = (ev.x, ev.y);
		let _ = with(ui, root, |ed, ui, _| grip_move(ed, ui, x, y));
	});
	ui.on_event(grip, EventKind::PointerUp, move |ui, ev| grip_up(ui, root, ev));
	ui.on_event(grip, EventKind::PointerCancel, move |ui, _| {
		let _ = with(ui, root, |ed, ui, _| cancel(ed, ui));
	});
	ui.on_event(add, EventKind::PointerDown, move |_, ev| {
		// The editor keeps focus and its selection.
		ev.prevent();
		ev.stop();
	});
	ui.on_event(add, EventKind::Click, move |ui, ev| {
		ev.prevent();
		ev.stop();
		plus(ui, root);
	});
	// A finger shows the handle beside the caret's block (no hover).
	ui.on_capture_event(root, EventKind::PointerDown, move |ui, ev| {
		let touch = ev.pointer.kind == PointerType::Touch;
		let _ = with(ui, root, |ed, ui, _| {
			if ed.chrome.handle.touch != touch {
				ed.chrome.handle.touch = touch;
				ui.toggle_class(ed.root, "touch", touch);
				if !touch {
					hide(ed, ui);
				}
			}
		});
	});
	let els = Els { root: handle, grip };
	ed.chrome.handle.els = Some(els);
	els
}

/// The block around position `pos`: the list item it is in or before,
/// else its top-level block (between top-level blocks, the one after, or
/// before at the end).
fn unit_around(doc: &Node, pos: usize) -> Option<(usize, usize)> {
	let rp = doc.resolve(pos.min(doc.content().size()));
	if let Some(n) = rp.node_after().filter(|n| n.kind() == NodeType::ListItem) {
		return Some((pos, pos + n.node_size()));
	}
	if let Some(d) = (1..=rp.depth())
		.rev()
		.find(|&d| d == 1 || rp.node(d).kind() == NodeType::ListItem)
	{
		return Some((rp.before(d), rp.after(d)));
	}
	if let Some(n) = rp.node_after() {
		return Some((pos, pos + n.node_size()));
	}
	rp.node_before().map(|n| (pos - n.node_size(), pos))
}

/// The block at viewport (`x`, `y`), the point clamped into the text
/// column.
fn block_at(ed: &MarkdownEditor, ui: &mut UiDoc, x: f32, y: f32) -> Option<(usize, usize)> {
	let col = ui.rect_now(ed.editor.root()).raw();
	if col.w < 2.0 || y < col.y || y > col.bottom() {
		return None;
	}
	let x = x.clamp(col.x + 1.0, col.right() - 1.0);
	let at = ed.editor.view().pos_at_coords(ui, x, y)?;
	unit_around(&ed.editor.state().doc, at.inside.unwrap_or(at.pos))
}

/// Shows the handle beside block `unit`.
fn show(ed: &mut MarkdownEditor, ui: &mut UiDoc, unit: (usize, usize)) {
	let els = mount(ed, ui);
	let Some(el) = ed.editor.view().node_dom(unit.0) else {
		return hide(ed, ui);
	};
	ed.chrome.handle.block = Some(unit);
	if !ed.chrome.handle.touch {
		return position(ed, ui, els, unit, el);
	}
	let handle = MarkdownHandle::from_root(ed.root);
	ui.after_layout(els.root, move |ui| {
		let _ = handle.with_view(ui, |ui, ed| {
			if ed.chrome.handle.block == Some(unit) && ed.editor.view().node_dom(unit.0) == Some(el) {
				position(ed, ui, els, unit, el);
			}
		});
	});
}

/// Center the grip on the first laid-out line, including on touch edits.
fn position(ed: &MarkdownEditor, ui: &mut UiDoc, els: Els, unit: (usize, usize), el: NodeId) {
	let rect = ui.rect_now(el).raw();
	let doc = &ed.editor.state().doc;
	let item = doc
		.resolve(unit.0)
		.node_after()
		.is_some_and(|n| n.kind() == NodeType::ListItem);
	// A list item's handle sits left of its marker (drawn inside the list's
	// box), never over it.
	let left = match ui.parent(el) {
		Some(list) if item => ui.rect_now(list).raw().x,
		_ => rect.x,
	};
	let line = Selection::find_from(&doc.resolve(unit.0 + 1), 1, true)
		.map(|s| s.head())
		.filter(|&h| h < unit.1)
		.and_then(|h| ed.editor.coords_at_pos(ui, h, 1))
		.filter(|l| l.y >= rect.y - 1.0 && l.bottom() <= rect.bottom() + 1.0);
	let col = ui.rect_now(ed.col).raw();
	let zoom = ui.zoom_of(ed.col).at_least(0.01);
	let mid =
		line.map_or_else(|| rect.y + rect.h.min(zoom.window(HANDLE_H)) / 2.0, |l| l.y + l.h / 2.0);
	ui.style(els.root)
		.set(P::Top, (zoom.local(mid - col.y) - HANDLE_H / 2.0).round())
		.set(P::Left, zoom.local(left - col.x).round());
	ui.add_class(els.root, "on");
}

/// Hides the handle (not while a drag or its menu holds it).
fn hide(ed: &mut MarkdownEditor, ui: &mut UiDoc) {
	let h = &mut ed.chrome.handle;
	if h.press.is_some() || h.drag.is_some() || h.menu.is_some_and(|m| m.is_open(ui)) {
		return;
	}
	if let Some(els) = h.els {
		ui.remove_class(els.root, "on");
	}
	h.block = None;
}

/// A live preference change can arrive mid-hover or mid-drag.
pub(in crate::markdown) fn disable(ed: &mut MarkdownEditor, ui: &mut UiDoc) {
	if let Some(menu) = ed.chrome.handle.menu.take() {
		menu.close(ui);
	}
	cancel(ed, ui);
	hide(ed, ui);
}

/// Shows the handle beside the caret's block (touch).
fn show_at_caret(ed: &mut MarkdownEditor, ui: &mut UiDoc) {
	let state = ed.editor.state();
	let unit = unit_around(&state.doc, state.selection.head());
	match unit {
		Some(unit) if ed.editor.editable() => show(ed, ui, unit),
		_ => hide(ed, ui),
	}
}

/// The pointer rests at (`x`, `y`) over `target`: the handle goes beside
/// the block there.
pub(super) fn hover(ed: &mut MarkdownEditor, ui: &mut UiDoc, x: f32, y: f32, target: NodeId) {
	let h = &ed.chrome.handle;
	if h.touch || h.press.is_some() || h.drag.is_some() || h.menu.is_some_and(|m| m.is_open(ui)) {
		return;
	}
	if h
		.els
		.is_some_and(|e| target == e.root || ui.ancestors(target).any(|a| a == e.root))
	{
		return;
	}
	if !ed.editor.editable() {
		return hide(ed, ui);
	}
	match block_at(ed, ui, x, y) {
		Some(unit) => show(ed, ui, unit),
		None => hide(ed, ui),
	}
}

/// The pointer left the pane.
pub(super) fn leave(ed: &mut MarkdownEditor, ui: &mut UiDoc) {
	if ed.chrome.handle.dragging() {
		cancel(ed, ui);
	} else if !ed.chrome.handle.touch {
		hide(ed, ui);
	}
}

/// The pane scrolled: a drag measures again; the handle hides (on touch it
/// follows the caret's block).
pub(super) fn scrolled(ed: &mut MarkdownEditor, ui: &mut UiDoc) {
	if let Some(last) = ed.chrome.handle.drag.as_ref().map(|d| d.last) {
		update(ed, ui, last.x, last.y);
	} else if ed.chrome.handle.touch {
		show_at_caret(ed, ui);
	} else {
		hide(ed, ui);
	}
}

/// An editor event: the selection's look follows it.
pub(super) fn event(ed: &mut MarkdownEditor, ui: &mut UiDoc) {
	paint_picked(ed, ui);
	if ed.chrome.handle.touch && !ed.chrome.handle.dragging() {
		show_at_caret(ed, ui);
	}
}

/// A key press: Esc cancels a drag (keys wait while one is on); otherwise
/// the handle hides.
pub(super) fn key(ed: &mut MarkdownEditor, ui: &mut UiDoc, press: &KeyPress) -> bool {
	let h = &ed.chrome.handle;
	if h.drag.is_some() || h.press.is_some() {
		if press.key == Key::Escape {
			cancel(ed, ui);
		}
		// Keys wait for the drag to end.
		return true;
	}
	if !h.touch {
		hide(ed, ui);
	}
	false
}

/// Per frame: mounts the handle, paints the block selection, scrolls a
/// drag at the pane's edges and ends a settle. Whether more frames are
/// needed.
pub(super) fn tick(ed: &mut MarkdownEditor, ui: &mut UiDoc, now: f64) -> bool {
	if ed.editor.editable() {
		mount(ed, ui);
	}
	paint_picked(ed, ui);
	if let Some(d) = &ed.chrome.handle.drag {
		if !d.doc.ptr_eq(&ed.editor.state().doc) {
			// The document changed under the drag (another window, a
			// reload): the gap no longer means anything.
			cancel(ed, ui);
			return true;
		}
		let last = d.last;
		let view = ed.viewport(ui);
		let depth = if last.y < view.y + EDGE {
			-(view.y + EDGE - last.y).min(EDGE)
		} else if last.y > view.bottom() - EDGE {
			(last.y - (view.bottom() - EDGE)).min(EDGE)
		} else {
			0.0
		};
		if depth != 0.0 {
			view_input::scroll_by(ui, ed.root, depth / EDGE * SCROLL_STEP);
			update(ed, ui, last.x, last.y);
		}
		return true;
	}
	if let Some(s) = &ed.chrome.handle.settle {
		if now < s.until {
			return true;
		}
		finish(ed, ui);
	}
	false
}

/// Paints `.mde-picked` on the blocks of the block selection.
fn paint_picked(ed: &mut MarkdownEditor, ui: &mut UiDoc) {
	let state = ed.editor.state();
	let (sel, doc) = (state.selection, &state.doc);
	if ed
		.chrome
		.handle
		.of
		.as_ref()
		.is_some_and(|(s, d)| *s == sel && d.ptr_eq(doc))
	{
		return;
	}
	let mut els = Vec::new();
	if let Some(range) = picked(doc, sel) {
		let parent = doc.resolve(range.from).node(range.depth).clone();
		let mut pos = range.from;
		for i in range.start_index..range.end_index {
			if let Some(el) = ed.editor.view().node_dom(pos) {
				els.push(el);
			}
			pos += parent.child(i).node_size();
		}
	}
	let h = &mut ed.chrome.handle;
	for &el in &h.picked {
		if ui.contains(el) && !els.contains(&el) {
			ui.remove_class(el, "mde-picked");
		}
	}
	for &el in &els {
		ui.add_class(el, "mde-picked");
	}
	h.picked = els;
	h.of = Some((sel, doc.clone()));
}

/// What the handle's block `unit` stands for: the selection's blocks when
/// the selection holds it (and more), else the block alone.
fn unit_range(doc: &Node, sel: Selection, unit: (usize, usize)) -> BlockRange {
	let rp = doc.resolve(unit.0);
	let depth = rp.depth();
	let index = rp.index(depth);
	let one =
		BlockRange { depth, start_index: index, end_index: index + 1, from: unit.0, to: unit.1 };
	if sel.empty() || sel.is_all() {
		return one;
	}
	match blocks::selection_blocks(doc, sel) {
		Some(r) if r.depth == depth && r.from <= unit.0 && r.to >= unit.1 => r,
		_ => one,
	}
}

/// A press on the grip: the drag or, released in place, the block menu
/// (closing it when it was open); the secondary button opens the menu at
/// once.
fn grip_down(ui: &mut UiDoc, root: NodeId, ev: &mut Event) {
	let (x, y, button) = (ev.x, ev.y, ev.button);
	ev.prevent();
	ev.stop();
	if !matches!(button, PointerButton::Primary | PointerButton::Secondary) {
		return;
	}
	let _ = with(ui, root, |ed, ui, _| {
		let Some(unit) = ed.chrome.handle.block else {
			return;
		};
		if button == PointerButton::Secondary {
			open_menu(ed, ui, unit);
			return;
		}
		let h = &mut ed.chrome.handle;
		let closes = h.menu.take().is_some_and(|m| {
			let open = m.is_open(ui);
			m.close(ui);
			open
		});
		if let Some(els) = h.els {
			ui.set_pointer_capture(els.grip);
		}
		h.press = Some(Press { unit, at: Vec2::new(x, y), closes });
	});
}

/// The pointer moved with the grip pressed: past the slop the drag starts,
/// then follows.
fn grip_move(ed: &mut MarkdownEditor, ui: &mut UiDoc, x: f32, y: f32) {
	if ed.chrome.handle.drag.is_some() {
		let view = ed.viewport(ui);
		if x < view.x || x > view.right() || y < view.y || y > view.bottom() {
			return cancel(ed, ui);
		}
		return update(ed, ui, x, y);
	}
	let Some(press) = ed.chrome.handle.press else {
		return;
	};
	if Vec2::new(x, y).distance(press.at) < DRAG_SLOP {
		return;
	}
	if start(ed, ui, press) {
		update(ed, ui, x, y);
	} else {
		ed.chrome.handle.press = None;
	}
}

/// Release on the grip: drops the dragged blocks, or opens the block menu.
fn grip_up(ui: &mut UiDoc, root: NodeId, ev: &mut Event) {
	ev.prevent();
	ev.stop();
	let out = with(ui, root, |ed, ui, doc| {
		let mut out = Vec::new();
		ui.release_pointer_capture();
		if ed.chrome.handle.drag.is_some() {
			drop_blocks(ed, ui, doc, &mut out);
		} else if let Some(press) = ed.chrome.handle.press.take()
			&& !press.closes
		{
			open_menu(ed, ui, press.unit);
		}
		out
	});
	report(ui, root, out.unwrap_or_default());
}

/// Lifts the blocks of `press`: measures their siblings and marks what
/// moves. False when there is nothing to drag.
fn start(ed: &mut MarkdownEditor, ui: &mut UiDoc, press: Press) -> bool {
	if !ed.editor.editable() {
		return false;
	}
	let state = ed.editor.state();
	let doc = state.doc.clone();
	let range = unit_range(&doc, state.selection, press.unit);
	let rp = doc.resolve(range.from);
	let parent = rp.node(range.depth).clone();
	let mut pos = rp.start(range.depth);
	let mut els = Vec::with_capacity(parent.child_count());
	for i in 0..parent.child_count() {
		els.push(ed.editor.view().node_dom(pos));
		pos += parent.child(i).node_size();
	}
	if els[range.start_index..range.end_index]
		.iter()
		.any(Option::is_none)
	{
		return false;
	}
	let py = col_point(ed, ui, press.at.x, press.at.y).y;
	tracing::debug!(blocks = range.end_index - range.start_index, "md block drag");
	// A settle still running ends now: its blocks stand where they land.
	finish(ed, ui);
	ui.add_class(ed.root, "mde-dragging");
	ui.add_class(ed.root, "mde-shifting");
	for el in els[range.start_index..range.end_index].iter().flatten() {
		ui.add_class(*el, "mde-lifted");
	}
	ed.focus(ui);
	let n = els.len();
	ed.chrome.handle.press = None;
	ed.chrome.handle.drag = Some(Drag {
		doc,
		range,
		els,
		shifts: vec![0.0; n],
		press_y: py,
		dy: 0.0,
		rank: range.start_index,
		last: press.at,
	});
	true
}

/// Viewport (`x`, `y`) in the column's px.
fn col_point(ed: &MarkdownEditor, ui: &mut UiDoc, x: f32, y: f32) -> Vec2 {
	let col = ui.rect_now(ed.col).raw();
	let z = ui.current_zoom(ed.col).max(0.01);
	(Vec2::new(x, y) - col.origin()) / z
}

/// A sibling's top and height in the column (px, before any transform);
/// `None` while it is not laid out (a section away from the viewport).
fn geometry(ui: &UiDoc, el: Option<NodeId>, col: NodeId) -> Option<(f32, f32)> {
	let el = el.filter(|&e| ui.contains(e))?;
	if !ui.node(el).layout().has_box || ui.ancestors(el).any(|a| ui.skips_contents(a)) {
		return None;
	}
	Some((ui.offset_in(el, col)[1], ui.box_size(el).h))
}

/// Sets `el`'s vertical translation (column px).
fn translate(ui: &mut UiDoc, el: NodeId, dy: f32) {
	ui.style(el)
		.set(P::Translate, Transform::translate(Length::ZERO, dy));
}

/// The drag follows the pointer at viewport (`x`, `y`): the lifted blocks
/// move with it, the gap goes where they would land, the siblings shift.
fn update(ed: &mut MarkdownEditor, ui: &mut UiDoc, x: f32, y: f32) {
	let py = col_point(ed, ui, x, y).y;
	let col = ed.col;
	let Some(drag) = ed.chrome.handle.drag.as_mut() else {
		return;
	};
	drag.last = Vec2::new(x, y);
	let (s, e) = (drag.range.start_index, drag.range.end_index);
	let geo: Vec<Option<(f32, f32)>> = drag.els.iter().map(|&el| geometry(ui, el, col)).collect();
	let (Some(first), Some(last)) = (geo[s], geo[e - 1]) else {
		return;
	};
	let height = last.0 + last.1 - first.0;
	// The room the dragged blocks take: up to the next sibling's top, or
	// their height and the gap above them at the end.
	let gap = geo.get(e).copied().flatten().map_or_else(
		|| {
			let above = s
				.checked_sub(1)
				.and_then(|i| geo[i])
				.map_or_default(|p| first.0 - (p.0 + p.1));
			height + above.max(0.0)
		},
		|next| next.0 - first.0,
	);
	let lo = geo
		.first()
		.copied()
		.flatten()
		.map_or(f32::NEG_INFINITY, |g| g.0 - first.0);
	let hi = geo
		.last()
		.copied()
		.flatten()
		.map_or(f32::INFINITY, |g| g.0 + g.1 - height - first.0);
	drag.dy = (py - drag.press_y).clamp(lo.min(0.0), hi.max(0.0));
	let middle = first.0 + drag.dy + height / 2.0;
	let mut rank = 0;
	for (r, j) in (0..s).chain(e..geo.len()).enumerate() {
		let Some((top, h)) = geo[j] else {
			continue;
		};
		let top = if j >= e { top - gap } else { top };
		if top + h / 2.0 < middle {
			rank = r + 1;
		} else {
			break;
		}
	}
	drag.rank = rank;
	for (r, j) in (0..s).chain(e..geo.len()).enumerate() {
		let shift = if j < s && r >= rank {
			gap
		} else if j >= e && r < rank {
			-gap
		} else {
			0.0
		};
		if shift != drag.shifts[j]
			&& let Some(el) = drag.els[j]
		{
			drag.shifts[j] = shift;
			translate(ui, el, shift);
		}
	}
	for el in drag.els[s..e].iter().flatten() {
		translate(ui, *el, drag.dy);
	}
}

/// The child index the dragged blocks go before for insertion `rank`.
const fn target(range: &BlockRange, rank: usize) -> usize {
	if rank <= range.start_index {
		rank
	} else {
		range.end_index + rank - range.start_index
	}
}

/// `sel` moved by `by` positions.
fn shifted(sel: Selection, by: isize) -> Selection {
	let m = |p: usize| p.saturating_add_signed(by);
	match sel {
		Selection::Text { anchor, head } => Selection::text(m(anchor), m(head)),
		Selection::Node { from, to } => Selection::Node { from: m(from), to: m(to) },
		Selection::Gap { pos } => Selection::gap(m(pos)),
		Selection::All { .. } => sel,
	}
}

/// Moves the blocks of `range` of `doc` before child `before` of their
/// parent in one transaction (the same nodes, so their elements stay); a
/// selection inside them moves with them.
pub(in crate::markdown) fn move_blocks(
	doc: Node,
	range: BlockRange,
	before: usize,
) -> impl Fn(&mut Cx<'_>) -> bool {
	move |cx| {
		let now = cx.doc();
		if !now.ptr_eq(&doc) || (range.start_index..=range.end_index).contains(&before) {
			return false;
		}
		let rp = now.resolve(range.from);
		let parent = rp.node(range.depth).clone();
		if before > parent.child_count() {
			return false;
		}
		let at = rp.start(range.depth)
			+ (0..before)
				.map(|i| parent.child(i).node_size())
				.sum::<usize>();
		let size = range.to - range.from;
		let ins = if before < range.start_index {
			at
		} else {
			at - size
		};
		let by = ins as isize - range.from as isize;
		let sel = cx.selection();
		let content = parent
			.content()
			.cut_by_index(range.start_index, range.end_index);
		cx.apply(|tr| {
			tr.delete(range.from, range.to)?;
			tr.insert(ins, content)?;
			if sel.from() >= range.from && sel.to() <= range.to {
				tr.set_selection(shifted(sel, by));
			}
			Ok(())
		})
	}
}

/// Release: commits the move at the gap and lets the blocks settle from
/// where they were dropped; in place, they slide back.
fn drop_blocks(ed: &mut MarkdownEditor, ui: &mut UiDoc, doc: &mut Document, out: &mut Vec<Did>) {
	let Some(drag) = ed.chrome.handle.drag.take() else {
		return;
	};
	let before = target(&drag.range, drag.rank);
	if drag.rank == drag.range.start_index {
		ed.chrome.handle.drag = Some(drag);
		return cancel(ed, ui);
	}
	let col = ed.col;
	let (s, e) = (drag.range.start_index, drag.range.end_index);
	let lifted: Vec<NodeId> = drag.els[s..e].iter().flatten().copied().collect();
	let old: Vec<Option<(f32, f32)>> = lifted
		.iter()
		.map(|&el| geometry(ui, Some(el), col))
		.collect();
	tracing::debug!(from = s, before, "md block drop");
	let moved = source::run(ed, ui, doc, out, move_blocks(drag.doc.clone(), drag.range, before));
	if !moved {
		ed.chrome.handle.drag = Some(drag);
		return cancel(ed, ui);
	}
	// The siblings already stand where the move put them, the lifted
	// blocks where they were dropped: no easing for either, then the lifted
	// blocks ease into place.
	ui.add_class(ed.root, "mde-snap");
	let mut els: Vec<NodeId> = drag.els.iter().flatten().copied().collect();
	for (j, el) in drag.els.iter().enumerate() {
		if let Some(el) = *el
			&& !(s..e).contains(&j)
			&& drag.shifts[j] != 0.0
			&& ui.contains(el)
		{
			translate(ui, el, 0.0);
		}
	}
	// Invert the move using the new layout, then let the transition run
	// only once the lifted blocks are back at the drop point.
	let root = ed.root;
	let dy = drag.dy;
	ui.after_layout(root, move |ui| {
		if !ui.has_class(root, "mde-snap") {
			return;
		}
		for (&el, was) in lifted.iter().zip(old) {
			if let (Some(was), Some(now)) = (was, geometry(ui, Some(el), col)) {
				translate(ui, el, was.0 + dy - now.0);
			}
		}
		ui.after_layout(root, move |ui| {
			if !ui.has_class(root, "mde-snap") {
				return;
			}
			ui.remove_class(root, "mde-snap");
			ui.remove_class(root, "mde-dragging");
			for el in lifted {
				if ui.contains(el) {
					ui.remove_class(el, "mde-lifted");
					ui.add_class(el, "mde-landing");
					translate(ui, el, 0.0);
				}
			}
		});
	});
	els.retain(|&el| ui.contains(el));
	settle(ed, ui, els);
	hide(ed, ui);
}

/// Cancels a drag or a press: everything slides back.
fn cancel(ed: &mut MarkdownEditor, ui: &mut UiDoc) {
	ed.chrome.handle.press = None;
	let Some(drag) = ed.chrome.handle.drag.take() else {
		return;
	};
	ui.release_pointer_capture();
	ui.remove_class(ed.root, "mde-dragging");
	let (s, e) = (drag.range.start_index, drag.range.end_index);
	let mut els = Vec::new();
	for (j, el) in drag.els.iter().enumerate() {
		let Some(el) = *el else {
			continue;
		};
		if !ui.contains(el) {
			continue;
		}
		if (s..e).contains(&j) {
			ui.remove_class(el, "mde-lifted");
			ui.add_class(el, "mde-landing");
		} else if drag.shifts[j] == 0.0 {
			continue;
		}
		translate(ui, el, 0.0);
		els.push(el);
	}
	settle(ed, ui, els);
	hide(ed, ui);
}

/// The blocks `els` ease into place.
fn settle(ed: &mut MarkdownEditor, ui: &mut UiDoc, els: Vec<NodeId>) {
	let until = ui.now + SETTLE_MS;
	ed.chrome.handle.settle = Some(Settle { until, els });
	ui.wake_at(until);
}

/// A settle is over: the blocks lose their transforms and classes.
fn finish(ed: &mut MarkdownEditor, ui: &mut UiDoc) {
	let Some(settle) = ed.chrome.handle.settle.take() else {
		return;
	};
	ui.remove_class(ed.root, "mde-snap");
	ui.remove_class(ed.root, "mde-dragging");
	ui.remove_class(ed.root, "mde-shifting");
	for el in settle.els {
		if ui.contains(el) {
			ui.style(el).clear(P::Translate);
			ui.remove_class(el, "mde-landing");
			ui.remove_class(el, "mde-lifted");
		}
	}
}

/// A kind of block the block menu turns a block into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::markdown) enum Turn {
	/// A paragraph.
	Text,
	/// A heading of a level.
	Heading(u8),
	/// A bulleted list.
	Bullet,
	/// A numbered list.
	Numbered,
	/// A to-do list.
	Todo,
	/// A quote.
	Quote,
	/// A callout.
	Callout(CalloutKind),
	/// A code block.
	Code,
	/// A math block (its text as TeX).
	Math,
}

/// The Turn into entries, in order.
pub(in crate::markdown) const TURNS: [(&str, Turn); 15] = [
	("markdown_block.text", Turn::Text),
	("markdown_block.heading_1", Turn::Heading(1)),
	("markdown_block.heading_2", Turn::Heading(2)),
	("markdown_block.heading_3", Turn::Heading(3)),
	("markdown_block.bulleted_list", Turn::Bullet),
	("markdown_block.numbered_list", Turn::Numbered),
	("markdown_block.to_do_list", Turn::Todo),
	("markdown_block.quote", Turn::Quote),
	("markdown_block.code", Turn::Code),
	("markdown_block.math_block", Turn::Math),
	("markdown_block.note", Turn::Callout(CalloutKind::Note)),
	("markdown_block.tip", Turn::Callout(CalloutKind::Tip)),
	("markdown_block.important", Turn::Callout(CalloutKind::Important)),
	("markdown_block.warning", Turn::Callout(CalloutKind::Warning)),
	("markdown_block.caution", Turn::Callout(CalloutKind::Caution)),
];

/// What the block before `from` is, as a Turn into entry; `None` for blocks
/// that do not turn (tables, dividers, atoms).
fn current_turn(doc: &Node, from: usize) -> Option<Turn> {
	let rp = doc.resolve(from);
	let node = rp.node_after()?;
	Some(match (node.kind(), node.attrs()) {
		(NodeType::Paragraph, _) => Turn::Text,
		(NodeType::Heading, Attrs::Heading { level, .. }) => Turn::Heading(*level),
		(NodeType::CodeBlock, _) => Turn::Code,
		(NodeType::Blockquote, _) => Turn::Quote,
		(NodeType::Callout, Attrs::Callout(kind)) => Turn::Callout(*kind),
		(NodeType::ListItem, Attrs::ListItem { checked: Some(_) }) => Turn::Todo,
		(NodeType::ListItem, _) if rp.parent().kind() == NodeType::OrderedList => Turn::Numbered,
		(NodeType::ListItem, _) => Turn::Bullet,
		_ => return None,
	})
}

/// Turns the block `from..to` into `turn`: its text selected and its
/// wrappers cleared first, then the kind set; the caret ends at the end of
/// its textblock.
pub(in crate::markdown) fn turn_into(
	from: usize,
	to: usize,
	turn: Turn,
) -> impl Fn(&mut Cx<'_>) -> bool {
	move |cx| {
		let doc = cx.doc();
		if to > doc.content().size() || to < from + 2 {
			return false;
		}
		cx.tr
			.set_selection(Selection::between(&doc, from + 1, to - 1, None));
		core::clear_nodes(cx);
		let done = match turn {
			// Clearing already made the block text when it was a heading
			// or wrapped.
			Turn::Text => blocks::set_paragraph(cx) || !cx.doc().ptr_eq(&doc),
			Turn::Heading(level) => blocks::set_heading(level)(cx),
			Turn::Bullet => list::toggle_bullet_list(cx),
			Turn::Numbered => list::toggle_ordered_list(cx),
			Turn::Todo => list::toggle_task_list(cx),
			Turn::Quote => blocks::toggle_blockquote(cx),
			Turn::Callout(kind) => blocks::set_callout(kind)(cx),
			Turn::Code => blocks::set_code_block("")(cx),
			Turn::Math => return to_math(cx),
		};
		if done && !cx.dry {
			let doc = cx.doc();
			let rp = doc.resolve(cx.selection().to());
			if rp.parent().is_textblock() {
				cx.tr
					.set_selection(Selection::cursor_at(rp.end(rp.depth())));
			}
		}
		done
	}
}

/// Replaces the selected textblock with a math block of its text.
fn to_math(cx: &mut Cx<'_>) -> bool {
	let doc = cx.doc();
	let sel = cx.selection();
	let rp = doc.resolve(sel.from());
	if !rp.parent().is_textblock() || !rp.same_parent(&doc.resolve(sel.to())) || rp.depth() == 0 {
		return false;
	}
	let tex: Arc<str> = Arc::from(rp.parent().text_content());
	let node = NodeType::MathBlock.create(Some(Attrs::Tex(tex)), Fragment::empty(), MarkSet::none());
	let (a, b) = (rp.before(rp.depth()), rp.after(rp.depth()));
	cx.apply(|tr| {
		tr.replace_with(a, b, Fragment::from_node(node))?;
		let doc = tr.doc().clone();
		tr.set_selection(Selection::node(&doc, a));
		Ok(())
	})
}

/// What a block menu entry does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::markdown) enum Op {
	/// Turns the block into another kind.
	Turn(Turn),
	/// Duplicates the blocks.
	Duplicate,
	/// Moves the blocks up (`false`) or down.
	Move(bool),
	/// Deletes the blocks.
	Delete,
}

/// The selection a block op runs on: the selection when its blocks hold
/// the handle's block, else that block selected.
fn op_selection(doc: &Node, sel: Selection, unit: (usize, usize)) -> Option<Selection> {
	let range = unit_range(doc, sel, unit);
	if (range.from, range.to) != unit {
		return Some(sel);
	}
	(unit.1 <= doc.content().size()).then(|| Selection::node(doc, unit.0))
}

/// The command of `op` on the handle's block `unit` (not when the document
/// no longer has that block there).
pub(in crate::markdown) fn op_command(
	unit: (usize, usize),
	op: Op,
) -> impl Fn(&mut Cx<'_>) -> bool {
	move |cx| {
		let doc = cx.doc();
		let same = unit.1 <= doc.content().size()
			&& doc
				.resolve(unit.0)
				.node_after()
				.is_some_and(|n| n.node_size() == unit.1 - unit.0);
		if !same {
			return false;
		}
		if let Op::Turn(turn) = op {
			return turn_into(unit.0, unit.1, turn)(cx);
		}
		let Some(sel) = op_selection(&doc, cx.selection(), unit) else {
			return false;
		};
		cx.tr.set_selection(sel);
		match op {
			Op::Duplicate => blocks::duplicate_block(cx),
			Op::Move(down) => blocks::move_block(down)(cx),
			Op::Delete => blocks::delete_blocks(cx),
			Op::Turn(_) => false,
		}
	}
}

/// Runs block menu entry `op` on the handle's block `unit` of `root`.
fn run_op(ui: &mut UiDoc, root: NodeId, unit: (usize, usize), op: Op) {
	let out = with(ui, root, |ed, ui, doc| {
		let mut out = Vec::new();
		if !ed.editor.editable() || doc.read_only() {
			out.push(Did::Refused);
			return out;
		}
		ed.focus(ui);
		source::run(ed, ui, doc, &mut out, op_command(unit, op));
		out
	});
	report(ui, root, out.unwrap_or_default());
}

/// Opens the block menu of the handle's block `unit`, beside the grip.
fn open_menu(ed: &mut MarkdownEditor, ui: &mut UiDoc, unit: (usize, usize)) {
	let Some(els) = ed.chrome.handle.els else {
		return;
	};
	let root = ed.root;
	let state = ed.editor.state();
	let doc = &state.doc;
	let editable = ed.editor.editable();
	let can = |op: Op| editable && ed.editor.can(op_command(unit, op));
	let mut items: Vec<MenuItem> = Vec::new();
	if editable && current_turn(doc, unit.0).is_some() {
		// Its own menu, placed like this one (a nested submenu would sit
		// beside it, wherever there is room in the window).
		items.push(
			MenuItem::new(stencil_i18n::tr!("markdown_format.turn_into"))
				.sub("›")
				.on_click(move |ui| {
					let _ = with(ui, root, |ed, ui, _| open_turn_menu(ed, ui, unit));
				}),
		);
	}
	let keys = ui
		.context::<crate::EditorPolicy>(root)
		.map(|p| p.markdown_keys)
		.unwrap_or(crate::host::default_markdown_keys);
	let op = |label: std::borrow::Cow<'static, str>, keys: &str, op: Op| {
		MenuItem::new(label)
			.keys(keys)
			.disabled(!can(op))
			.on_click(move |ui| run_op(ui, root, unit, op))
	};
	items.push(op(
		stencil_i18n::tr!("markdown_handle.duplicate"),
		&keys(ui, Chord::Duplicate),
		Op::Duplicate,
	));
	items.push(op(
		stencil_i18n::tr!("markdown_handle.move_up"),
		&keys(ui, Chord::MoveBlock(false)),
		Op::Move(false),
	));
	items.push(op(
		stencil_i18n::tr!("markdown_handle.move_down"),
		&keys(ui, Chord::MoveBlock(true)),
		Op::Move(true),
	));
	if let Some(node) = doc
		.resolve(unit.0)
		.node_after()
		.filter(|n| n.kind() == NodeType::Heading)
	{
		let slug = heading_slug(&node);
		items.push(
			MenuItem::new(stencil_i18n::tr!("markdown_handle.copy_link_to_heading")).on_click(
				move |ui| {
					ui.copy(format!("#{slug}"));
					stencil_kit::toast(
						ui,
						&stencil_i18n::tr!("markdown_handle.copied_link_to_heading"),
						"",
					);
				},
			),
		);
	}
	items.push(MenuItem::separator());
	items.push(
		op(
			stencil_i18n::tr!("markdown_handle.delete"),
			&stencil_kit::named_chord(&["backspace"]),
			Op::Delete,
		)
		.danger(),
	);
	show_menu(
		ed,
		ui,
		els,
		Menu::<()>::default()
			.items(items)
			.label(stencil_i18n::tr!("markdown_handle.block")),
	);
	ed.chrome.handle.block = Some(unit);
}

/// Opens the Turn into menu of the handle's block `unit` where the block
/// menu was, on its first entry (it is opened by choosing Turn into, from
/// the pointer or the keyboard).
fn open_turn_menu(ed: &mut MarkdownEditor, ui: &mut UiDoc, unit: (usize, usize)) {
	let Some(els) = ed.chrome.handle.els else {
		return;
	};
	let root = ed.root;
	let doc = &ed.editor.state().doc;
	let Some(current) = current_turn(doc, unit.0).filter(|_| ed.editor.editable()) else {
		return;
	};
	let items: Vec<MenuItem> = TURNS
		.iter()
		.map(|&(label_key, turn)| {
			let on = current == turn;
			MenuItem::new(stencil_i18n::tr!(label_key))
				.radio(on)
				.disabled(!on && !ed.editor.can(op_command(unit, Op::Turn(turn))))
				.on_click(move |ui| {
					if !on {
						run_op(ui, root, unit, Op::Turn(turn));
					}
				})
		})
		.collect();
	let at = TURNS.iter().position(|&(_, t)| t == current).unwrap_or(0);
	show_menu(
		ed,
		ui,
		els,
		Menu::<()>::default()
			.items(items)
			.label(stencil_i18n::tr!("markdown_format.turn_into"))
			.select(at),
	);
}

/// Opens `menu` beside the grip inside the pane: below it when it fits,
/// else on the side with more room, its height capped to that room (its
/// rows scroll inside its glass). The grip toggles it (its press closes
/// an open one), so it is the menu's invoker.
fn show_menu(ed: &mut MarkdownEditor, ui: &mut UiDoc, els: Els, menu: Menu) {
	if let Some(open) = ed.chrome.handle.menu.take() {
		open.close(ui);
	}
	let anchor = ui.rect_now(els.grip).raw();
	let menu = menu
		.class("mde-block-menu")
		.invoker(els.grip)
		.open(ui, anchor.x, anchor.bottom());
	ed.chrome.handle.menu = Some(menu);
	let pane = ed.root;
	ui.after_layout(menu.root, move |ui| {
		if menu.is_open(ui) && ui.contains(els.grip) {
			position_menu(ui, menu.root, els.grip, pane);
		}
	});
}

/// Fit the menu after its rows and the grip have their final boxes.
fn position_menu(ui: &mut UiDoc, root: NodeId, grip: NodeId, pane: NodeId) {
	let anchor = ui.rect_now(grip).raw();
	let size = ui.box_size(root);
	let z = ui.node(root).style().computed.zoom();
	let bounds = super::place::pane(ui, pane);
	let (h, margin) = (size.h, 8.0);
	let mut p = place(anchor, size, bounds, 4.0, margin, Side::Below);
	if p.max_h < h && h <= bounds.h - 2.0 * margin {
		// Too tall for either side of the grip but not for the pane: it
		// slides over the grip's line to show whole, as a context menu does.
		p.y = (anchor.bottom() + 4.0).clamp(bounds.y + margin, bounds.bottom() - margin - h);
		p.max_h = h;
	}
	ui.style(root)
		.set(P::Left, p.x / z)
		.set(P::Top, p.y / z)
		.set(P::MaxHeight, p.max_h / z);
}

/// `+`: an empty block below the handle's block (an empty item below a list
/// item), with the slash palette open in it.
fn plus(ui: &mut UiDoc, root: NodeId) {
	let out = with(ui, root, |ed, ui, doc| {
		let mut out = Vec::new();
		let Some(unit) = ed.chrome.handle.block else {
			return out;
		};
		if !ed.editor.editable() || doc.read_only() {
			out.push(Did::Refused);
			return out;
		}
		ed.focus(ui);
		let hooks = hooks(ui, root);
		if ed
			.editor
			.run(ui, add_below(unit), &mut ed.kit.views(&hooks))
			.is_some()
		{
			let at = ed.editor.state().selection.head();
			slash::open_at(ed, ui, at);
		}
		ed.drain(ui, doc, &mut out);
		ed.dirty = true;
		hide(ed, ui);
		out
	});
	report(ui, root, out.unwrap_or_default());
}

/// Inserts an empty paragraph after block `unit` (an empty item after a
/// list item, a to-do after a to-do) and puts the caret in it.
pub(in crate::markdown) fn add_below(unit: (usize, usize)) -> impl Fn(&mut Cx<'_>) -> bool {
	move |cx| {
		let doc = cx.doc();
		if unit.1 > doc.content().size() {
			return false;
		}
		let Some(node) = doc.resolve(unit.0).node_after() else {
			return false;
		};
		let para = NodeType::Paragraph.create(None, Fragment::empty(), MarkSet::none());
		let (block, inside) = if node.kind() == NodeType::ListItem {
			let checked = node.attrs().checked().map(|_| false);
			let item = NodeType::ListItem.create(
				Some(Attrs::ListItem { checked }),
				Fragment::from_node(para),
				MarkSet::none(),
			);
			(item, 2)
		} else {
			(para, 1)
		};
		cx.apply(|tr| {
			tr.insert(unit.1, Fragment::from_node(block))?;
			tr.set_selection(Selection::cursor_at(unit.1 + inside))
				.scroll_into_view();
			Ok(())
		})
	}
}
