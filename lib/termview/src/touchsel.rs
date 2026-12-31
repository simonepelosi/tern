//! Touch selection ([`crate::TermPolicy::touch_select`]): a finger's long press
//! selects the word under it, iOS's way.
//!
//! The selection is the terminal's own (cells, the selection tint). Over it
//! `.tv-tsel` holds a teardrop handle at each end, whose touch targets are at
//! least [`TARGET`] px, a loupe and `.tv-tsel-anchor`, a band across the
//! pane spanning the selected rows that the host mounts its edit menu in
//! ([`Grid::selection_anchor`]), above the band (`.below`: under it, when
//! there is no room above; `.inside`: at its top, when it fills the view).
//! [`place`] moves them with every draw, so they follow scrolling.
//!
//! Dragging a handle moves that end cell by cell under the finger 1:1 (the
//! grab's offset kept), the other end staying on its text; the loupe shows
//! the cells around the moving end magnified [`LOUPE_SCALE`]×, above the
//! finger. Held within [`TARGET`] px of the rows' top or bottom edge (or
//! past it), a handle scrolls the scrollback that way, faster the nearer the
//! edge, and its end follows into the rows scrolled in ([`autoscroll`]), so
//! a selection reaches output longer than the screen. It starts once the
//! finger has moved the handle half a target, so a nudge by the edge scrolls
//! nothing. A one-finger drag elsewhere still scrolls; a tap off the
//! selection clears it, a tap on it asks the host for its menu again.

use stencil_kit::{scroll::AUTO_MS, scrollbar};
use stencil_math::{Size, Vec2};
use stencil_term::{Prompt, Screen, SelectionMode, Terminal};
use stencil_ui::{Document, Event, InlineStyle, NodeId, PointerButton, css::Property as P, ui};

use super::{Grid, GridMenu, Pressed, TermAction, TouchSelect, lend, policy, px};

/// The smallest side of a handle's touch target (px): Apple's least target.
const TARGET: f32 = 44.0;
/// Room a handle's knob takes past its row (px).
const KNOB: f32 = 28.0;
/// The loupe's size (px), as `termview.css` draws it.
const LOUPE: Size = Size::new(124.0, 48.0);
/// How far above the finger the loupe's bottom floats (px).
const LOUPE_LIFT: f32 = 40.0;
/// The loupe's magnification (`termview.css`' `.tv-loupe .tv-mirror`).
const LOUPE_SCALE: f32 = 1.4;
/// Room the host's menu needs above the selected rows (px); with less, it
/// goes below them.
const MENU_ROOM: f32 = 72.0;

/// A grid's touch selection chrome and gesture state.
#[derive(Debug)]
pub struct TouchSel {
	/// `.tv-tsel`, over the cells.
	layer:   NodeId,
	/// `.tv-tsel-anchor`: the band of the selected rows the host's menu
	/// hangs from.
	anchor:  NodeId,
	/// The start and end handles (`.tv-handle.start`, `.tv-handle.end`).
	handles: [NodeId; 2],
	/// `.tv-loupe`.
	loupe:   NodeId,
	/// The loupe's mirror of the cells while a handle is dragged.
	lens:    Option<NodeId>,
	/// The chrome shows over a selection.
	on:      bool,
	/// The long press that made it is still down: its moves and lift do
	/// nothing more.
	held:    bool,
	/// The handle being dragged.
	drag:    Option<Drag>,
	/// A held handle's autoscroll step is due ([`autoscroll`]).
	auto:    bool,
}

/// A handle's drag.
#[derive(Clone, Copy, Debug)]
struct Drag {
	/// It moves the selection's first cell (else its last).
	start:  bool,
	/// The finger's offset from the middle of the cell it moves (px).
	off:    Vec2,
	/// The visible row (or range row when hidden rows exist) that cell is on.
	row:    i64,
	/// Where the finger is (viewport px).
	finger: Vec2,
	/// Where it grabbed the handle (viewport px).
	from:   Vec2,
	/// It went half a [`TARGET`] from there: by an edge, it autoscrolls.
	armed:  bool,
}

impl Grid {
	/// Whether a touch selection shows its handles.
	pub fn touch_selection(&self) -> bool {
		self.fingers.tsel.as_ref().is_some_and(|t| t.on)
	}

	/// `.tv-tsel-anchor` while a touch selection shows: a band across the
	/// pane over the selected rows (the shown part), following them as they
	/// scroll; hosts mount their edit menu in it (above it, or under it with
	/// `.below`, or at its top with `.inside`).
	pub fn selection_anchor(&self) -> Option<NodeId> {
		self
			.fingers
			.tsel
			.as_ref()
			.filter(|t| t.on)
			.map(|t| t.anchor)
	}

	/// Widens the touch selection to the whole logical lines it touches.
	/// False without one.
	pub fn touch_select_line(&mut self, ui: &mut Document, term: &mut Terminal) -> bool {
		let Some(((r0, _), (r1, _))) = term.screen().selection_ends() else {
			return false;
		};
		if self.view.layout.has_hidden() {
			let offset = i64::try_from(term.screen().display_offset()).unwrap_or(0);
			let screen = term.screen_mut();
			screen.select_line_range(r0 - offset);
			screen.extend_selection_range((r1 - offset, 0), SelectionMode::Line);
		} else {
			let last = i64::from(term.screen().rows()) - 1;
			let screen = term.screen_mut();
			screen.select_line(visible(r0, last));
			screen.extend_selection((visible(r1, last), 0), SelectionMode::Line);
		}
		self.mouse.mode = SelectionMode::Line;
		self.draw(ui, term);
		true
	}

	/// Selects the output of the command block the touch selection starts
	/// in (shell integration's `OSC 133` marks). False without one.
	pub fn touch_select_block(&mut self, ui: &mut Document, term: &mut Terminal) -> bool {
		let Some(((r0, _), _)) = term.screen().selection_ends() else {
			return false;
		};
		if self.view.layout.has_hidden() {
			let offset = i64::try_from(term.screen().display_offset()).unwrap_or(0);
			if !term.screen_mut().select_command_output_range(r0 - offset) {
				return false;
			}
		} else {
			let last = i64::from(term.screen().rows()) - 1;
			if !term.screen_mut().select_command_output(visible(r0, last)) {
				return false;
			}
		}
		self.mouse.mode = SelectionMode::Line;
		self.draw(ui, term);
		true
	}

	/// Selects the output of the latest finished command block showing
	/// (the one before the lowest prompt mark in the view) and shows the
	/// touch selection's handles. False when no block's marks show.
	pub fn touch_select_output(&mut self, ui: &mut Document, term: &mut Terminal) -> bool {
		let screen = term.screen_mut();
		let found = (1..screen.rows()).rev().any(|row| {
			screen.prompt_mark(row) == Prompt::Start
				&& screen.select_command_output(row - 1)
				&& screen
					.selection_text()
					.is_some_and(|t| !t.trim().is_empty())
		});
		if !found {
			screen.clear_selection();
			return false;
		}
		self.mouse.mode = SelectionMode::Line;
		show(ui, self);
		self.draw(ui, term);
		true
	}

	/// Drops the touch selection: the cells' selection and its chrome.
	pub fn end_touch_select(&mut self, ui: &mut Document, term: Option<&mut Terminal>) {
		hide(ui, self);
		if let Some(term) = term {
			term.screen_mut().clear_selection();
			self.draw(ui, term);
		}
	}
}

/// Visible row `row` clamped into the view (`0..=last`).
fn visible(row: i64, last: i64) -> u16 {
	u16::try_from(row.clamp(0, last.max(0))).unwrap_or(0)
}

/// Shows the chrome over the selection, made on first use.
fn show(ui: &mut Document, grid: &mut Grid) {
	let body = grid.body;
	let ts = grid.fingers.tsel.get_or_insert_with(|| {
		let (mut anchor, mut start, mut end, mut loupe) =
			(NodeId::default(), NodeId::default(), NodeId::default(), NodeId::default());
		let layer = ui!(retain ui, body =>
			<div class="tv-tsel">
				<div ref={&mut anchor} class="tv-tsel-anchor"/>
				<div ref={&mut start} class="tv-handle start" aria-hidden="true">
					<span class="knob"/><span class="stem"/>
				</div>
				<div ref={&mut end} class="tv-handle end" aria-hidden="true">
					<span class="stem"/><span class="knob"/>
				</div>
				<div ref={&mut loupe} class="tv-loupe" aria-hidden="true"/>
			</div>
		);
		TouchSel {
			layer,
			anchor,
			handles: [start, end],
			loupe,
			lens: None,
			on: false,
			held: false,
			drag: None,
			auto: false,
		}
	});
	ts.on = true;
	ui.toggle_class(ts.layer, "on", true);
}

/// Hides the chrome and ends a handle's drag.
fn hide(ui: &mut Document, grid: &mut Grid) {
	let lens = grid.fingers.tsel.as_mut().and_then(|ts| {
		ts.on = false;
		ts.held = false;
		ts.drag = None;
		ui.toggle_class(ts.layer, "on", false);
		ui.toggle_class(ts.layer, "dragging", false);
		ts.lens.take()
	});
	if let Some(lens) = lens {
		grid.unmirror(ui, lens);
	}
}

/// Places the handles and the menu's band over the selection as drawn;
/// hides them once nothing is selected (output overwrote it).
pub fn place(grid: &mut Grid, ui: &mut Document, screen: &Screen) {
	if !grid.touch_selection() {
		return;
	}
	let Some(m) = grid.sizing.metrics else {
		return;
	};
	let Some(((r0, c0), (r1, c1))) = screen.selection_ends() else {
		hide(ui, grid);
		return;
	};
	let Some(ts) = grid.fingers.tsel.as_ref() else {
		return;
	};
	// Where the end cells are drawn: a selection starts at the right edge of
	// right-to-left text and ends at its left one.
	let x0 = |row, col| {
		let (shown, rtl) = grid.shown_cell(ui, row, col);
		f32::from(shown + u16::from(rtl)) * m.w
	};
	let x1 = |row, col| {
		let (shown, rtl) = grid.shown_cell(ui, row, col);
		f32::from(shown + u16::from(!rtl)) * m.w
	};
	let (top0, top1, y0, y1, first_le_last, show0, show1, x0, x1) = if grid.drawn.ranges.is_empty() {
		let rows = i64::from(screen.rows());
		let shown = |r: i64| (0..rows).contains(&r);
		let (first, last) = (r0.max(0), r1.min(rows - 1));
		let top = |r: i64| grid.row_top(ui, u16::try_from(r.max(0)).unwrap_or(0));
		(
			top(r0),
			top(r1),
			top(first),
			top(last) + m.h,
			first <= last,
			shown(r0),
			shown(r1),
			x0(r0, c0),
			x1(r1, c1),
		)
	} else {
		let offset = i64::try_from(screen.display_offset()).unwrap_or(0);
		let (rg0, rg1) = (r0 - offset, r1 - offset);
		let first_slot = *grid.drawn.ranges.first().unwrap_or(&rg0);
		let last_slot = *grid.drawn.ranges.last().unwrap_or(&rg1);
		let (first, last) = (rg0.max(first_slot), rg1.min(last_slot));
		let top = |rg: i64| grid.range_top(ui, rg);
		(
			top(rg0),
			top(rg1),
			top(first),
			top(last) + m.h,
			first <= last,
			grid.slot_of(rg0).is_some(),
			grid.slot_of(rg1).is_some(),
			x0(rg0, c0),
			x1(rg1, c1),
		)
	};
	let view_h = super::px(grid.view.view_h);
	let tall = (m.h + KNOB).max(TARGET);
	let handle = |ui: &mut Document, node: NodeId, at: Option<Vec2>| {
		ui.toggle_class(node, "gone", at.is_none());
		if let Some(at) = at {
			ui.set_style(
				node,
				InlineStyle::new()
					.with(P::Left, at.x - TARGET / 2.0)
					.with(P::Top, at.y)
					.with(P::Height, tall),
			);
		}
	};
	let start = show0.then(|| Vec2::new(x0, top0 + m.h - tall));
	let end = show1.then(|| Vec2::new(x1, top1));
	let ([a, b], anchor) = (ts.handles, ts.anchor);
	handle(ui, a, start);
	handle(ui, b, end);
	ui.toggle_class(anchor, "gone", !first_le_last);
	if !first_le_last {
		return;
	}
	let below = y0 < MENU_ROOM;
	let inside = below && y1 > view_h - MENU_ROOM;
	ui.toggle_class(anchor, "below", below && !inside);
	ui.toggle_class(anchor, "inside", inside);
	ui.set_style(anchor, InlineStyle::new().with(P::Top, y0).with(P::Height, y1 - y0));
}

/// A press on the touch selection's chrome: a handle starts its drag
/// (`Grabbed`); the host's menu keeps its own press (`Done`). `None` for
/// presses elsewhere.
pub fn press(
	ui: &mut Document,
	grid: &mut Grid,
	term: Option<&Terminal>,
	ev: &mut Event,
) -> Option<Pressed> {
	let ts = grid.fingers.tsel.as_ref().filter(|t| t.on)?;
	let (layer, [a, b], loupe_el) = (ts.layer, ts.handles, ts.loupe);
	let hit = ui
		.inclusive_ancestors(ev.target)
		.find(|&n| n == a || n == b || n == layer)?;
	if hit == layer {
		return Some(Pressed::Done);
	}
	ev.prevent();
	ev.stop();
	let start = hit == a;
	let (Some(term), Some(m)) = (term, grid.sizing.metrics) else {
		return Some(Pressed::Done);
	};
	let Some(((r0, c0), (r1, c1))) = term.screen().selection_ends() else {
		return Some(Pressed::Done);
	};
	let (row, col) = if start { (r0, c0) } else { (r1, c1) };
	let (row, top) = if grid.view.layout.has_hidden() {
		let offset = i64::try_from(term.screen().display_offset()).unwrap_or(0);
		let rg = row - offset;
		(rg, grid.range_top(ui, rg))
	} else {
		let vis = u16::try_from(row).unwrap_or(0);
		(i64::from(vis), grid.row_top(ui, vis))
	};
	let origin = ui.rect(grid.drawn.rows_el).raw();
	let cx = origin.x + (f32::from(grid.shown_cell(ui, row, col).0) + 0.5) * m.w;
	let cy = origin.y + top + m.h / 2.0;
	let lens = grid.mirror(ui, loupe_el);
	if let Some(ts) = grid.fingers.tsel.as_mut() {
		ts.drag = Some(Drag {
			start,
			off: Vec2::new(ev.x - cx, ev.y - cy),
			row,
			finger: Vec2::new(ev.x, ev.y),
			from: Vec2::new(ev.x, ev.y),
			armed: false,
		});
		ts.lens = Some(lens);
		ui.toggle_class(ts.layer, "dragging", true);
	}
	loupe(ui, grid, stencil_math::Vec2::new(ev.x, ev.y), (row, col));
	Some(Pressed::Grabbed)
}

/// Puts the loupe above the finger at viewport `finger`, magnifying the
/// cells around cell `at` (visible row, or range row when hidden rows exist).
fn loupe(ui: &mut Document, grid: &Grid, finger: Vec2, at: (i64, u16)) {
	let Some(ts) = grid.fingers.tsel.as_ref() else {
		return;
	};
	let (Some(m), Some(lens)) = (grid.sizing.metrics, ts.lens) else {
		return;
	};
	let layer = ui.rect(ts.layer).raw();
	let Size { w, h } = LOUPE;
	let x = (finger.x - layer.x - w / 2.0).clamp(4.0, (layer.w - w - 4.0).max(4.0));
	let y = (finger.y - layer.y - LOUPE_LIFT - h).max(0.0);
	ui.set_style(ts.loupe, InlineStyle::new().with(P::Left, x).with(P::Top, y));
	let px = (f32::from(grid.shown_cell(ui, at.0, at.1).0) + 0.5) * m.w;
	let top = if grid.view.layout.has_hidden() {
		grid.range_top(ui, at.0)
	} else {
		grid.row_top(ui, u16::try_from(at.0.max(0)).unwrap_or(0))
	};
	let py = top + m.h / 2.0;
	ui.set_style(
		lens,
		InlineStyle::new()
			.with(P::Left, LOUPE_SCALE.mul_add(-px, w / 2.0))
			.with(P::Top, LOUPE_SCALE.mul_add(-py, h / 2.0)),
	);
}

/// A finger's long press at viewport (`x`, `y`) on grid `root`: the host's
/// first ([`crate::TermPolicy::hold_gesture`]), else the word there is
/// selected with the handles up; on no word (blank cells) the context menu
/// opens as before.
pub fn hold(doc: &mut Document, root: NodeId, x: f32, y: f32) {
	if policy(doc, root)
		.hold_gesture
		.as_ref()
		.is_some_and(|f| f(doc, root, x, y))
	{
		return;
	}
	let mut res = (false, false);
	let ran = lend(doc, root, |grid, ui, term| {
		let had = grid.touch_selection();
		let word = if let Some(term) = term {
			let ok = if grid.view.layout.has_hidden() {
				grid
					.range_at(ui, term, x, y)
					.map(|(at, _)| {
						let screen = term.screen_mut();
						screen.select_word_range(at);
					})
					.is_some()
			} else {
				grid
					.cell_at(ui, term, x, y)
					.map(|(at, _)| {
						let screen = term.screen_mut();
						screen.select_word(at);
					})
					.is_some()
			};
			if ok {
				let screen = term.screen_mut();
				let word = screen
					.selection_text()
					.is_some_and(|t| !t.trim().is_empty());
				if word {
					grid.mouse.mode = SelectionMode::Word;
					show(ui, grid);
					if let Some(ts) = grid.fingers.tsel.as_mut() {
						ts.held = true;
					}
				} else {
					screen.clear_selection();
					hide(ui, grid);
				}
				grid.draw(ui, term);
				word
			} else {
				false
			}
		} else {
			false
		};
		res = (word, had && !word);
	});
	if !ran {
		return;
	}
	let (word, cleared) = res;
	if word {
		doc.emit(root, TermAction::TouchSelect(TouchSelect::Started));
		return;
	}
	if cleared {
		doc.emit(root, TermAction::TouchSelect(TouchSelect::Cleared));
	}
	doc.emit(root, TermAction::Menu(GridMenu { x, y, ..GridMenu::default() }));
}

/// A move on grid `root` the touch selection takes: a dragged handle moves
/// its end to the cell under the finger (less the grab's offset), and
/// the long press that selected ignores its own moves. False for moves it
/// leaves to the grid.
pub fn moving(doc: &mut Document, root: NodeId, ev: &Event) -> bool {
	let mut handled = false;
	let mut crossed = false;
	lend(doc, root, |grid, ui, term| {
		let Some(ts) = grid.fingers.tsel.as_ref().filter(|t| t.on) else {
			return;
		};
		if ts.held {
			handled = true;
			return;
		}
		let Some(drag) = ts.drag else {
			return;
		};
		handled = true;
		let Some(term) = term else {
			return;
		};
		let finger = Vec2::new(ev.x, ev.y);
		let gone = (finger.x - drag.from.x).hypot(finger.y - drag.from.y);
		let armed = drag.armed || gone >= TARGET / 2.0;
		let drag = Drag { finger, armed, ..drag };
		if let Some(row) = drag_to(grid, ui, term, drag) {
			crossed = row != drag.row;
		}
		if armed
			&& grid.touch_edge(ui, drag.finger.y).1 > 0.0
			&& let Some(ts) = grid.fingers.tsel.as_mut()
			&& !ts.auto
		{
			ts.auto = true;
			ui.after_for(root, AUTO_MS, move |doc| autoscroll(doc, root));
		}
	});
	if crossed {
		doc.emit(root, TermAction::TouchSelect(TouchSelect::Row));
	}
	handled
}

/// Moves `drag`'s end to the cell under its finger (less the grab's
/// offset), redraws and brings the loupe after it; the visible row the end
/// lands on. The drag keeps the finger either way.
fn drag_to(grid: &mut Grid, ui: &mut Document, term: &mut Terminal, drag: Drag) -> Option<i64> {
	if let Some(ts) = grid.fingers.tsel.as_mut() {
		ts.drag = Some(drag);
	}
	let (x, y) = (drag.finger.x - drag.off.x, drag.finger.y - drag.off.y);
	let (row, col, start) = if grid.view.layout.has_hidden() {
		let (at, _) = grid.range_at(ui, term, x, y)?;
		let start = term.screen_mut().move_selection_end_range(drag.start, at);
		(at.0, at.1, start)
	} else {
		let (at, _) = grid.cell_at(ui, term, x, y)?;
		let start = term.screen_mut().move_selection_end(drag.start, at);
		(i64::from(at.0), at.1, start)
	};
	if let Some(ts) = grid.fingers.tsel.as_mut() {
		ts.drag = Some(Drag { start, row, ..drag });
	}
	grid.mouse.mode = SelectionMode::Char;
	grid.draw(ui, term);
	loupe(ui, grid, drag.finger, (row, col));
	Some(row)
}

/// One step of a handle held by the rows' top or bottom edge: the view
/// scrolls that way, a line just inside the edge and more the nearer the
/// finger is to it (at most eight past it), the dragged end follows into
/// the rows scrolled in, and the next step is due while the finger stays.
fn autoscroll(doc: &mut Document, root: NodeId) {
	lend(doc, root, |grid, ui, term| {
		let Some(ts) = grid.fingers.tsel.as_mut() else {
			return;
		};
		ts.auto = false;
		let (Some(drag), Some(term), Some(m)) = (ts.drag, term, grid.sizing.metrics) else {
			return;
		};
		let (up, depth) = grid.touch_edge(ui, drag.finger.y);
		let lines = i32::try_from(scrollbar::auto_lines(depth, m.h)).unwrap_or(0);
		if lines == 0 {
			return;
		}
		grid.scroll_by(ui, term, if up { lines } else { -lines });
		drag_to(grid, ui, term, drag);
		if let Some(ts) = grid.fingers.tsel.as_mut() {
			ts.auto = true;
		}
		ui.after_for(root, AUTO_MS, move |doc| autoscroll(doc, root));
	});
}

impl Grid {
	/// How deep viewport y `y` is in the band [`TARGET`] px inside the
	/// rows' top (`true`) or bottom edge, or past it (px); 0 between the
	/// bands. A finger cannot go past rows that run to the screen's foot, so
	/// a touch selection drag scrolls from inside the edge.
	pub(super) fn touch_edge(&self, ui: &Document, y: f32) -> (bool, f32) {
		if self.sizing.metrics.is_none() {
			return (false, 0.0);
		}
		let zoom = self.zoom(ui);
		let top = ui.rect_now(self.drawn.rows_el).raw().y;
		let h = px(self.view.view_h) * zoom;
		let band = (TARGET * zoom).min(h / 4.0);
		if y < top + band {
			(true, (top + band - y) / zoom)
		} else {
			(false, ((y - (top + h - band)) / zoom).max(0.0))
		}
	}
}

/// A lift on grid `root` the touch selection takes: a handle's drag ends
/// (the loupe goes), the selecting long press ends, and a tap lands on the
/// selection (the host's menu again) or off it (it clears). False for
/// lifts it leaves to the grid (a pan's).
pub fn lift(doc: &mut Document, root: NodeId, ev: &Event) -> bool {
	let mut handled = false;
	let mut what = None;
	lend(doc, root, |grid, ui, term| {
		let Some(ts) = grid.fingers.tsel.as_mut().filter(|t| t.on) else {
			return;
		};
		handled = true;
		if ts.drag.is_some() {
			cancel(ui, grid);
			what = Some(TouchSelect::Released);
		} else if ts.held {
			// The long press's own menu press (secondary) lifts first.
			if ev.button == PointerButton::Primary {
				ts.held = false;
			}
		} else if ev.button == PointerButton::Primary
			&& grid.fingers.touch.as_ref().is_some_and(|t| !t.panned)
		{
			grid.fingers.touch = None;
			let on = term.as_deref().is_some_and(|term| {
				if grid.view.layout.has_hidden() {
					let offset = i64::try_from(term.screen().display_offset()).unwrap_or(0);
					let at = grid.range_at(ui, term, ev.x, ev.y).map(|(at, _)| at);
					at.zip(term.screen().selection_ends())
						.is_some_and(|(at, (from, to))| {
							let (from, to) = ((from.0 - offset, from.1), (to.0 - offset, to.1));
							from <= at && at <= to
						})
				} else {
					let at = grid.cell_at(ui, term, ev.x, ev.y).map(|(at, _)| at);
					at.zip(term.screen().selection_ends())
						.is_some_and(|((r, c), (from, to))| {
							let at = (i64::from(r), c);
							from <= at && at <= to
						})
				}
			});
			what = Some(if on {
				TouchSelect::Tapped
			} else {
				grid.end_touch_select(ui, term);
				TouchSelect::Cleared
			});
		} else {
			handled = false;
		}
	});
	if let Some(what) = what {
		doc.emit(root, TermAction::TouchSelect(what));
	}
	handled
}

/// A contact the system took away ends a handle's drag where it is.
pub fn cancel(ui: &mut Document, grid: &mut Grid) {
	let lens = grid.fingers.tsel.as_mut().and_then(|ts| {
		ts.held = false;
		ts.drag = None;
		ui.toggle_class(ts.layer, "dragging", false);
		ts.lens.take()
	});
	if let Some(lens) = lens {
		grid.unmirror(ui, lens);
	}
}
