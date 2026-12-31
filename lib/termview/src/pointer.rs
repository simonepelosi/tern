//! Pointer handlers on the cells: presses, moves and releases selecting text,
//! opening links, clicking markers and reporting the mouse to programs.

use stencil_ui::PressFocus;

use super::{
	wheel::{scroll_by, scrolls_itself, scrolls_view},
	*,
};

/// A document text drag from a surface block held at the grid's edge.
struct BlockDrag {
	anchor: NodeId,
	pos:    Vec2,
	up:     bool,
	depth:  f32,
	touch:  bool,
}

/// How many viewport px a laid-out px of `node` covers: 1 but under a
/// transform that scales it (a host that zooms its panes), which leaves
/// what was measured in its layout (cells, offsets) as laid out.
pub fn shown_scale(ui: &Document, node: NodeId) -> f32 {
	let shown = ui.rect_now(node).raw().w;
	let laid = ui.box_size(node).w;
	if shown <= 0.0 || laid <= 0.0 {
		return 1.0;
	}
	let scale = shown / laid;
	// The viewport rectangle went through matrices: no transform is not
	// exactly 1.
	if (scale - 1.0).abs() < 1e-3 {
		1.0
	} else {
		scale
	}
}

impl Grid {
	/// How many viewport px a laid-out px of the cells covers
	/// ([`shown_scale`]).
	pub(super) fn zoom(&self, ui: &Document) -> f32 {
		shown_scale(ui, self.drawn.rows_el)
	}

	/// The range (row, column) under viewport point (`x`, `y`), clamped to
	/// kept columns and never truncated to `0..screen.rows()`, plus how far
	/// into that cell the point is, as a share of its size (`0.0..=1.0`).
	pub(super) fn range_at(
		&self,
		ui: &Document,
		term: &Terminal,
		x: f32,
		y: f32,
	) -> Option<((i64, u16), Vec2)> {
		let m = self.sizing.metrics?;
		let origin = ui.rect_now(self.drawn.rows_el).raw();
		let zoom = self.zoom(ui);
		let screen = term.screen();
		#[expect(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "clamped to the grid before the cast"
		)]
		let split = |v: f32, cell: f32, n: u16| {
			let at = v / cell;
			let whole = at.floor().clamp(0.0, f32::from(n.saturating_sub(1)));
			(whole as u16, (at - whole).clamp(0.0, 1.0))
		};
		let (dx, dy) = ((x - origin.x) / zoom, (y - origin.y) / zoom);
		let (col, into_x) = split(dx, m.w, screen.cols());
		if !self.view.layout.segmented() && !self.view.pixels {
			let (vis, into_y) = split(dy, m.h, screen.rows());
			let range = i64::from(vis) - i64::try_from(screen.display_offset()).unwrap_or(0);
			return Some(((range, self.logical_col(ui, range, col)), Vec2::new(into_x, into_y)));
		}
		// Through the layout: a point on a block selects up to its anchor
		// row's start or end, one in the gap above a row (a prompt bar) from
		// the row's start.
		let y = f64::from(dy).clamp(0.0, (self.view.view_h - 0.001).max(0.0));
		let (row, into) = self.view.layout.at(y + self.view.scroll);
		let col = match self.view.layout.block(row) {
			_ if into < 0.0 => 0,
			Some(b) if into < b.h * 0.5 => 0,
			Some(_) => screen.cols().saturating_sub(1),
			None => self.logical_col(ui, row, col),
		};
		let into_y = (super::px(into) / m.h).clamp(0.0, 1.0);
		Some(((row, col), Vec2::new(into_x, into_y)))
	}

	/// The visible cell under viewport point (`x`, `y`), rejecting points
	/// outside the grid's cells (bars, blocks and gaps between them).
	pub fn cell_hit(&self, ui: &Document, term: &Terminal, x: f32, y: f32) -> Option<(u16, u16)> {
		let m = self.sizing.metrics?;
		let screen = term.screen();
		let (cols, rows) = (screen.cols(), screen.rows());
		if cols == 0 || rows == 0 {
			return None;
		}
		let origin = ui.rect_now(self.drawn.rows_el).raw();
		let zoom = self.zoom(ui);
		let (dx, dy) = ((x - origin.x) / zoom, (y - origin.y) / zoom);
		if !(0.0..f32::from(cols) * m.w).contains(&dx) || !(0.0..f32::from(rows) * m.h).contains(&dy)
		{
			return None;
		}
		let ((range, col), _) = self.range_at(ui, term, x, y)?;
		let visible = range + i64::try_from(screen.display_offset()).unwrap_or(0);
		if !(0..i64::from(rows)).contains(&visible) {
			return None;
		}
		let row = u16::try_from(visible).ok()?;
		let rect = self.cell_rect(ui, row, 0, 1)?;
		(rect.y <= y && y < rect.y + rect.h).then_some((row, col))
	}

	/// The visible (row, column) under viewport point (`x`, `y`), clamped
	/// to the grid, and the point's pixel offset from the grid's origin,
	/// counted in the cells programs are told
	/// ([`stencil_term::Screen::cell_size`]): the drawn cell need not be whole
	/// device pixels, and dividing the offset by the told size must give the
	/// same cell.
	pub(super) fn cell_at(
		&self,
		ui: &Document,
		term: &Terminal,
		x: f32,
		y: f32,
	) -> Option<((u16, u16), (u32, u32))> {
		let ((row, col), into) = self.range_at(ui, term, x, y)?;
		let screen = term.screen();
		let visible = row + i64::try_from(screen.display_offset()).unwrap_or(0);
		let last = i64::from(screen.rows().saturating_sub(1))
			+ i64::from(self.view.pixels && screen.display_offset() > 0);
		let visible = u16::try_from(visible.clamp(0, last)).unwrap_or(0);
		#[expect(
			clippy::cast_possible_truncation,
			clippy::cast_precision_loss,
			clippy::cast_sign_loss,
			reason = "a share of a cell's small pixel count"
		)]
		let offset = |cell: u16, into: f32, size: u32| {
			u32::from(cell) * size + ((into * size as f32) as u32).min(size - 1)
		};
		let cell = screen.cell_size();
		let px = (offset(col, into.x, cell.width), offset(visible, into.y, cell.height));
		Some(((visible, col), px))
	}

	/// Starts the host's middle-button scroll where the wheel scrolls the
	/// view and there is something to scroll; whether it did. It scrolls the
	/// grid, not the pressed block, which unmounts once it is far out of view.
	fn middle_scroll(&self, ui: &mut Document, term: &Terminal) -> bool {
		scrolls_view(term.screen(), false)
			&& self.tail() > 0.0
			&& ui.start_middle_scroll(self.root, [false, true])
	}

	/// Whether `target` is surface content (a block, the dock, an overlay
	/// or a covering surface) rather than the cells.
	fn on_surface(ui: &Document, target: NodeId) -> bool {
		ui.closest(target, ".tv-block,.tv-dock,.tv-layer,.tv-cover")
			.is_some()
	}

	/// How far viewport y `y` is past the rows' top (`true`) or bottom
	/// edge, in px; 0 inside.
	fn beyond(&self, ui: &Document, y: f32) -> (bool, f32) {
		if self.sizing.metrics.is_none() {
			return (false, 0.0);
		}
		let zoom = self.zoom(ui);
		let (top, bottom) = self.edges(ui);
		if y < top {
			(true, (top - y) / zoom)
		} else {
			(false, ((y - bottom) / zoom).max(0.0))
		}
	}

	/// The viewport y of the rows' top and bottom edges.
	fn edges(&self, ui: &Document) -> (f32, f32) {
		let top = ui.rect_now(self.drawn.rows_el).raw().y;
		(top, top + px(self.view.view_h) * self.zoom(ui))
	}

	/// The document text drag held at an edge of the grid that scrolls
	/// the surface block the drag started in.
	fn block_drag(&self, ui: &Document) -> Option<BlockDrag> {
		let (pointer, pos) = ui.text_autoscroll_pointer()?;
		let touch = ui.direct(pointer);
		let (up, depth) = if touch {
			self.touch_edge(ui, pos.y)
		} else {
			self.beyond(ui, pos.y)
		};
		if depth <= 0.0 {
			return None;
		}
		let anchor = ui.input().selection()?.anchor.node;
		ui.ancestors(anchor)
			.any(|n| n == self.surfaces.blocks_el)
			.then_some(BlockDrag { anchor, pos, up, depth, touch })
	}

	/// Whether a scroll box inside the block can still scroll in the same
	/// direction under this drag, so it goes before the grid.
	fn box_scrolls(&self, ui: &Document, drag: &BlockDrag) -> bool {
		ui.ancestors(drag.anchor)
			.take_while(|&n| n != self.surfaces.blocks_el)
			.any(|n| {
				if drag.touch {
					let depth = ui.touch_autoscroll_y(n, drag.pos);
					return if drag.up { depth < 0.0 } else { depth > 0.0 };
				}
				if !ui.user_scrollable(n)[1] {
					return false;
				}
				let (at, rect) = (ui.node(n).scroll[1], ui.rect_now(n).raw());
				if drag.up {
					drag.pos.y < rect.y && at > 0.0
				} else {
					drag.pos.y > rect.bottom() && at < ui.max_scroll(n)[1]
				}
			})
	}

	/// Extends a [`Grid::block_drag`] held past an edge at `p` to the text at
	/// that edge.
	fn extend_block_drag(&mut self, ui: &mut Document, term: &mut Terminal, p: Vec2) {
		let Some((at, _)) = self.range_at(ui, term, p.x, p.y) else {
			return;
		};
		if self.leave_lens(term, at) {
			self.extend_cells(ui, term, at, p);
			return;
		}
		let (top, bottom) = self.edges(ui);
		let y = p.y.min(bottom - 1.0).max(top);
		ui.drag_selection_in(self.surfaces.blocks_el, Vec2::new(p.x, y));
	}

	/// Inside a lens the document selects individual text. Once a drag from
	/// one leaves its block for range `at`, starts the grid's contiguous
	/// selection there instead, just as a drag from the command into its
	/// output does; whether it did.
	fn leave_lens(&mut self, term: &mut Terminal, at: (i64, u16)) -> bool {
		let Some(key) = self.mouse.lens_press else {
			return false;
		};
		let Some(&(row, _)) = self.surfaces.anchors.iter().find(|&&(_, k)| k == key) else {
			return false;
		};
		if row == at.0 {
			return false;
		}
		self.mouse.lens_press = None;
		self.mouse.surface_press = false;
		self.mouse.mode = SelectionMode::Char;
		term.screen_mut().begin_selection_range((row, 0));
		true
	}

	/// Extends the cells' selection to range `at` under the drag's pointer
	/// `p`, in place of a document one.
	fn extend_cells(&mut self, ui: &mut Document, term: &mut Terminal, at: (i64, u16), p: Vec2) {
		if ui.input().selecting_text() {
			ui.clear_selection();
		}
		self.mouse.pointer = Some(p);
		term
			.screen_mut()
			.extend_selection_range(at, self.mouse.mode);
		self.draw(ui, term);
	}

	/// Schedules the next scroll step after a selection drag reaches an edge.
	fn auto_scroll(&mut self, ui: &mut Document) {
		if !self.mouse.auto {
			self.mouse.auto = true;
			let root = self.root;
			ui.after_for(root, AUTO_MS, move |doc| autoscroll(doc, root));
		}
	}
}

/// The terminal button for a pointer button.
const fn mouse_button(button: PointerButton) -> MouseButton {
	match button {
		PointerButton::Primary => MouseButton::Left,
		PointerButton::Secondary => MouseButton::Right,
		PointerButton::Auxiliary => MouseButton::Middle,
		PointerButton::Back => MouseButton::Button8,
		PointerButton::Forward => MouseButton::Button9,
	}
}

/// Whether `ev` is a plain right-click that copies a selection or pastes
/// ([`RightClick::CopyOrPaste`]).
fn copies_or_pastes(grid: &Grid, ev: &Event) -> bool {
	grid.options.keyboard == Keyboard::Windows
		&& grid.options.right_click == RightClick::CopyOrPaste
		&& ev.button == PointerButton::Secondary
		&& ev.mods == Modifiers::default()
}

/// Press on the grid: focuses it; reports the press to a program tracking
/// the mouse (unless shift is held), opens a URL on ⌘-click, else the
/// primary button selects (double-click: word, triple: line, shift:
/// extend), the secondary opens the context menu (on Windows, pastes when
/// there is no selection or link, copies a selection or else pastes, or opens
/// the context menu per [`Options::right_click`]; Shift always opens the
/// menu), the middle button
/// pastes the primary selection and the Back side button goes back
/// ([`TermAction::Back`]). On surface content the secondary opens the context
/// menu, the middle button pastes and Back goes back too (a node with its own
/// `menu` actions stopped the press before it got here). Where the host has
/// middle-button scrolling ([`stencil_ui::HostCaps::middle_scroll`]), the
/// middle button starts that instead of pasting, unless the program takes
/// the press or the wheel.
pub fn pointerdown(doc: &mut Document, root: NodeId, ev: &mut Event) {
	// A native field embedded in a surface owns its text and gestures.
	let focus = doc.input().press_focus();
	if ev.button == PointerButton::Primary && matches!(focus, PressFocus::Field(_)) {
		return;
	}
	let (plain, touch_select) = {
		let p = policy(doc, root);
		(p.plain_links, p.touch_select)
	};
	let (x, y) = (ev.x, ev.y);
	let mut pressed = Pressed::Done;
	let ran = lend(doc, root, |grid, ui, mut term| {
		grid.scrolling.motion.clear();
		grid.scrolling.glide = None;
		grid.fingers.coast = None;
		grid.typing.selection = None;
		grid.mouse.lens_press = None;
		// The touch selection's handles and the host's menu over them.
		if let Some(p) = touchsel::press(ui, grid, term.as_deref(), ev) {
			pressed = p;
		} else
		// Surface content keeps the press (its actions, text selection);
		// keys still go to the program, so the press's default action must
		// not move focus off the grid.
		if Grid::on_surface(ui, ev.target) {
			// A press can still pan or activate an action while another
			// field holds the keys through the release.
			if focus != PressFocus::Preserve {
				grid.focus(ui);
			}
			ev.keep_focus();
			// The middle button scrolls where the host has that gesture, else
			// pastes into the program (a chat's composer), the selections
			// staying.
			if ev.button == PointerButton::Auxiliary {
				if ui.host_config().caps.middle_scroll && scrolls_itself(ui, ev.target) {
					return;
				}
				ev.prevent();
				if !term
					.as_deref()
					.is_some_and(|term| grid.middle_scroll(ui, term))
				{
					ui.paste_primary();
				}
				return;
			}
			if let Some(term) = term.as_deref_mut() {
				term.screen_mut().clear_selection();
				grid.draw(ui, term);
			}
			pressed = if ev.button == PointerButton::Back {
				ev.prevent();
				Pressed::Back
			} else if !secondary(ev) {
				grid.mouse.surface_press = ev.button == PointerButton::Primary;
				if grid.mouse.surface_press
					&& !ui.direct(ev.pointer)
					&& let Some(el) = ui.closest(ev.target, ".tv-block")
					&& let Some(block) = grid.surfaces.blocks.iter().find(|b| b.el == el)
					&& let Some(surface) = term
						.as_deref()
						.and_then(|t| t.screen().surfaces().get(block.key))
					&& surface.block_raw().is_some()
				{
					grid.mouse.lens_press = Some(block.key);
				}
				// A finger (or a pen that touches as one) on a chat's
				// transcript pans it like the cells ([`pointermove`]); a tap
				// still clicks what it landed on.
				if ui.direct(ev.pointer) && grid.mouse.surface_press {
					grid.fingers.touch = Some(Touch::new(ev));
				}
				return;
			} else {
				// Keeps the document selection a ⌃-click would clear.
				ev.prevent();
				let text = stencil_ui::input::selection_text(ui);
				Pressed::Menu {
					selected:      !text.is_empty(),
					link:          link_at(ui, ev.target).map(|url| CellUrl { url, hyperlink: false }),
					selection_url: term.as_deref().and_then(|term| term.screen().url_of(&text)),
				}
			};
		} else if ui.direct(ev.pointer) && ev.button == PointerButton::Primary {
			// Not prevented: a long press opens the menu, a pan past the
			// slop comes back as moves that scroll ([`pointermove`]). The
			// document's selection and the keys stay where a capture handler
			// decides about them on the lift.
			if focus != PressFocus::Preserve {
				ui.clear_selection();
				grid.focus(ui);
			}
			// The default would take the keys to the cells, which have no use
			// for them.
			ev.keep_focus();
			grid.fingers.touch = Some(Touch::new(ev));
			// A touch selection stays while the finger pans; its lift
			// decides ([`touchsel::lift`]).
			if let Some(term) = term
				&& !grid.touch_selection()
			{
				term.screen_mut().clear_selection();
				grid.draw(ui, term);
			}
			pressed = Pressed::Done;
		} else if touch_select && ui.direct(ev.pointer) && secondary(ev) {
			// A finger's long press: a URL keeps the menu with it, anything
			// else is the host's or selects (in mouse-tracking programs too).
			ev.prevent();
			grid.fingers.touch = None;
			let url = term.as_deref().and_then(|term| {
				let (at, _) = grid.range_at(ui, term, ev.x, ev.y)?;
				term.screen().url_at_range(at.0, at.1)
			});
			pressed = match url {
				Some(link) => Pressed::Menu {
					selected:      false,
					link:          Some(link),
					selection_url: None,
				},
				None => Pressed::Hold,
			};
		} else if ev.pointer.activating && ev.button == PointerButton::Primary && !secondary(ev) {
			// The click that brought the window forward (macOS) only focuses
			// the grid: the selections stay and the program sees no press.
			ev.prevent();
			grid.focus(ui);
			pressed = Pressed::Done;
		} else {
			ev.prevent();
			// Text selected inside a surface block is the document's selection,
			// which this press would drop: a copying click takes it first. One
			// whose copy waits for unloaded text stays until that finishes. A
			// selection outside this grid is not this click's to copy.
			let copied = if copies_or_pastes(grid, ev)
				&& !term.as_deref().is_some_and(|t| t.screen().has_selection())
				&& ui.input().selection().is_some_and(|s| {
					ui.contains(s.anchor.node) && ui.ancestors(s.anchor.node).any(|a| a == grid.root)
				}) {
				grid.copy_outcome(ui, None, true)
			} else {
				CopyOutcome::None
			};
			if copied != CopyOutcome::Deferred {
				ui.clear_selection();
			}
			grid.focus(ui);
			pressed = match (copied, term) {
				(CopyOutcome::None, Some(term)) => grid_press(ui, grid, term, ev, plain),
				// No program runs: the host's menu still opens, as from a
				// finger's long press.
				(CopyOutcome::None, None) if secondary(ev) => {
					Pressed::Menu { selected: false, link: None, selection_url: None }
				},
				_ => Pressed::Done,
			};
		}
	});
	if !ran {
		return;
	}
	match pressed {
		Pressed::Done => {},
		Pressed::Paste => {
			ev.stop();
			doc.emit(root, TermAction::RequestPaste);
		},
		// The press opened the menu: a document-level "press outside closes
		// the menu" listener must not see it.
		Pressed::Menu { selected, link, selection_url } => {
			ev.stop();
			// A Control-click is still a primary press. Its release must
			// not activate the surface item under the menu.
			doc.deny_click();
			let hyperlink = link.as_ref().is_some_and(|l| l.hyperlink);
			let link = link.map(|l| l.url);
			doc.emit(
				root,
				TermAction::Menu(GridMenu {
					x,
					y,
					selected,
					link,
					hyperlink,
					selection_url,
					command: None,
				}),
			);
		},
		Pressed::Url(link) => open_link(doc, root, &link, ev.mods),
		Pressed::Back => {
			doc.emit(root, TermAction::Back);
		},
		Pressed::Hold => {
			ev.stop();
			touchsel::hold(doc, root, x, y);
		},
		Pressed::Grabbed => {
			doc.emit(root, TermAction::TouchSelect(TouchSelect::Grabbed));
		},
	}
}

/// Opens `link`, pressed in grid `root`: a hyperlink through
/// [`TermAction::OpenHyperlink`], a detected URL through
/// [`TermAction::OpenUrl`].
fn open_link(doc: &mut Document, root: NodeId, link: &CellUrl, mods: Modifiers) {
	let url = link.url.clone();
	let action = if link.hyperlink {
		TermAction::OpenHyperlink { url, mods }
	} else {
		TermAction::OpenUrl { url, mods }
	};
	doc.emit(root, action);
}

/// Whether `ev` asks for the context menu: the secondary button, or ⌃-click
/// on Apple systems.
pub fn secondary(ev: &Event) -> bool {
	ev.button == PointerButton::Secondary
		|| (Keymap::HOST.ctrl_click_is_secondary()
			&& ev.button == PointerButton::Primary
			&& ev.mods.secondary)
}

/// Context menu payload for a secondary press at grid range `at`.
fn grid_menu(screen: &stencil_term::Screen, at: (i64, u16)) -> Pressed {
	let selected = screen.selection_text().is_some_and(|t| !t.is_empty());
	Pressed::Menu {
		selected,
		link: screen.url_at_range(at.0, at.1),
		selection_url: screen.selection_url(),
	}
}

/// [`pointerdown`] on a borrowed grid; `plain`: [`TermPolicy::plain_links`].
fn grid_press(
	ui: &mut Document,
	grid: &mut Grid,
	term: &mut Terminal,
	ev: &Event,
	plain: bool,
) -> Pressed {
	grid.mouse.link = None;
	grid.mouse.marker = None;
	let Some((at, _)) = grid.range_at(ui, term, ev.x, ev.y) else {
		return Pressed::Done;
	};
	let primary = ev.button == PointerButton::Primary;
	// The platform's shortcut key: ⌘, or Ctrl on PCs (reported as `meta`).
	if ev.mods.primary
		&& primary
		&& let Some(url) = term.screen().url_at_range(at.0, at.1)
	{
		return Pressed::Url(url);
	}
	// Ahead of mouse reporting: a `ConPTY` turns it on under a chat, whose
	// view the wheel scrolls all the same ([`scrolls_view`]).
	if ev.button == PointerButton::Auxiliary && grid.middle_scroll(ui, term) {
		return Pressed::Done;
	}
	let reporting = term.screen().mouse_reporting();
	// A plain click opens on release: a drag from the URL still selects.
	if plain && primary && !ev.mods.shift && !reporting && ev.clicks == 1 {
		grid.mouse.link = term.screen().url_at_range(at.0, at.1);
	}
	// A marker of long output clicks on release, without ⌘, the same way.
	if primary
		&& !ev.mods.shift
		&& !reporting
		&& ev.clicks == 1
		&& term.screen().marker_at_range(at.0)
	{
		grid.mouse.marker = Some(at.0);
	}
	// On Windows, a plain right-click over cells pastes from the clipboard
	// (unless there's a selection or link) or opens the context menu, ahead of
	// terminal mouse reporting. When asked to copy or paste (as Windows
	// Terminal does), a selection is copied first and a program tracking the
	// mouse gets every other click. Shift+right-click always opens the context
	// menu.
	if grid.options.keyboard == Keyboard::Windows
		&& ev.button == PointerButton::Secondary
		&& ev.mods == Modifiers::default()
	{
		match grid.options.right_click {
			RightClick::CopyOrPaste if term.screen().has_selection() => {
				grid.copy(ui, Some(term));
				term.screen_mut().clear_selection();
				grid.draw(ui, term);
				return Pressed::Done;
			},
			// The program takes the click: a selection it drew itself is not
			// Tern's to see, and pasting would type over it.
			RightClick::CopyOrPaste if reporting => {},
			RightClick::Paste | RightClick::CopyOrPaste => {
				if !term.screen().has_selection() && term.screen().url_at_range(at.0, at.1).is_none() {
					return Pressed::Paste;
				}
			},
			RightClick::Menu => return grid_menu(term.screen(), at),
		}
	}
	if reporting
		&& !ev.mods.shift
		&& let Some((cell, px)) = grid.cell_at(ui, term, ev.x, ev.y)
	{
		let button = mouse_button(ev.button);
		let event = MouseEvent {
			action: MouseAction::Press,
			button: Some(button),
			mods:   term_mods(grid.options.keyboard, ev.mods),
			col:    cell.1,
			row:    cell.0,
			x:      px.0,
			y:      px.1,
		};
		if term.mouse(&event) {
			if !grid.mouse.held.contains(&button) {
				grid.mouse.held.push(button);
			}
			return Pressed::Done;
		}
	}
	if secondary(ev) {
		return grid_menu(term.screen(), at);
	}
	match ev.button {
		PointerButton::Primary => {},
		PointerButton::Back => return Pressed::Back,
		// The middle button: the host pastes the primary selection at the
		// program's cursor, as Edit › Paste pastes the clipboard.
		PointerButton::Auxiliary => {
			ui.paste_primary();
			return Pressed::Done;
		},
		_ => return Pressed::Done,
	}
	let screen = term.screen_mut();
	match ev.clicks {
		2 => {
			screen.select_word_range(at);
			grid.mouse.mode = SelectionMode::Word;
		},
		n if n >= 3 => {
			screen.select_line_range(at.0);
			grid.mouse.mode = SelectionMode::Line;
		},
		// Shift extends the selection from its anchor, by what made it.
		_ if ev.mods.shift && screen.has_selection() => {
			screen.extend_selection_range(at, grid.mouse.mode);
		},
		_ => {
			screen.begin_selection_range(at);
			grid.mouse.mode = SelectionMode::Char;
		},
	}
	grid.mouse.pointer = Some(Vec2::new(ev.x, ev.y));
	grid.draw(ui, term);
	Pressed::Done
}

/// One auto-scroll tick of a selection drag held at an edge: scrolls
/// toward the pointer (faster the further out it is), extends the selection
/// to the edge row (a surface block's text once it is laid out there, on the
/// next frame) and schedules the next tick while the drag lasts.
fn autoscroll(doc: &mut Document, root: NodeId) {
	lend(doc, root, |grid, ui, term| {
		let Some(term) = term else {
			return;
		};
		grid.mouse.auto = false;
		let Some(m) = grid.sizing.metrics else {
			return;
		};
		let (p, up, depth, block) = if let Some(p) = grid.mouse.pointer {
			let (up, depth) = grid.beyond(ui, p.y);
			(p, up, depth, None)
		} else if let Some(drag) = grid.block_drag(ui) {
			(drag.pos, drag.up, drag.depth, Some(drag))
		} else {
			return;
		};
		let lines = i32::try_from(scrollbar::auto_lines(depth, m.h)).unwrap_or(0);
		if lines == 0 {
			return;
		}
		let back = if up { lines } else { -lines };
		if let Some(drag) = block {
			if !grid.box_scrolls(ui, &drag) {
				grid.scroll_by(ui, term, back);
				ui.after_for(root, 0.0, move |doc| follow_block_drag(doc, root));
			}
		} else {
			grid.scroll_by(ui, term, back);
			if let Some((at, _)) = grid.range_at(ui, term, p.x, p.y) {
				grid.extend_cells(ui, term, at, p);
			}
		}
		grid.auto_scroll(ui);
	});
}

/// Extends a [`Grid::block_drag`] still held at an edge to the text an
/// [`autoscroll`] tick brought there.
fn follow_block_drag(doc: &mut Document, root: NodeId) {
	lend(doc, root, |grid, ui, term| {
		if let Some(term) = term
			&& let Some(drag) = grid.block_drag(ui)
		{
			grid.extend_block_drag(ui, term, drag.pos);
		}
	});
}

/// Motion: a finger's travel scrolls like the wheel (the content follows
/// it); reported to a program tracking it; while the primary button is
/// held for a selection, selects from the press anchor to the cell under the
/// pointer.
pub fn pointermove(doc: &mut Document, root: NodeId, ev: &mut Event) {
	if touchsel::moving(doc, root, ev) {
		return;
	}
	let plain = policy(doc, root).plain_links;
	lend(doc, root, |grid, ui, term| {
		// Also once the program exited: its surfaces stay, with no terminal.
		if let Some(touch) = &mut grid.fingers.touch
			&& !ui.input().selecting_text()
		{
			touch.panned |=
				Vec2::new(ev.x, ev.y).distance(touch.start) > ui.host_config().tuning.touch_slop;
		}
		let Some(term) = term else {
			return;
		};
		if let Some(url) = url_hover(ui, grid, term, ev, plain) {
			ui.after_for(root, LINK_REST_MS, move |doc| link_rest(doc, root, &url));
		}
		grab_hover(ui, grid, term, ev);
		// Keep the moving end over the transcript even if the pointer
		// reaches the composer or tab bar.
		if grid.mouse.pointer.is_none()
			&& let Some(drag) = grid.block_drag(ui)
		{
			if !grid.box_scrolls(ui, &drag) {
				ev.prevent();
				grid.extend_block_drag(ui, term, drag.pos);
			}
			grid.auto_scroll(ui);
			return;
		}
		// What the finger landed on drags with it (a sheet by its grabber): it
		// pans nothing and flicks nothing off.
		if ev.is_prevented() && grid.fingers.touch.take().is_some() {
			// Nor does it select: text selected at the lift was before it.
			if !ui.input().selecting_text() {
				grid.mouse.surface_press = false;
			}
			return;
		}
		if let Some(touch) = &mut grid.fingers.touch {
			// A finger that long-pressed surface text extends that selection.
			if ui.input().selecting_text() {
				return;
			}
			let dy = touch.y - ev.y;
			touch.y = ev.y;
			#[expect(clippy::cast_possible_truncation, reason = "a frame's milliseconds")]
			let dt = (ev.time - touch.last) as f32;
			if dt > 0.0 {
				touch.speed = touch.speed.mul_add(0.4, dy / dt * 0.6);
				touch.last = ev.time;
			}
			if touch.panned {
				scroll_by(ui, grid, term, ev, dy, true);
			}
			return;
		}
		if grid.mouse.pointer.is_none()
			&& grid.mouse.lens_press.is_none()
			&& !term.screen().mouse_reporting()
		{
			return;
		}
		let Some((at, _)) = grid.range_at(ui, term, ev.x, ev.y) else {
			return;
		};
		if grid.leave_lens(term, at) || grid.mouse.pointer.is_some() {
			if ui.input().selecting_text() {
				ev.prevent();
			}
			grid.extend_cells(ui, term, at, Vec2::new(ev.x, ev.y));
			if grid.beyond(ui, ev.y).1 > 0.0 {
				grid.auto_scroll(ui);
			}
			return;
		}
		if grid.mouse.lens_press.is_some() {
			return;
		}
		if let Some((cell, px)) = grid.cell_at(ui, term, ev.x, ev.y) {
			let _ = term.mouse(&MouseEvent {
				action: MouseAction::Motion,
				button: grid.mouse.held.first().copied(),
				mods:   term_mods(grid.options.keyboard, ev.mods),
				col:    cell.1,
				row:    cell.0,
				x:      px.0,
				y:      px.1,
			});
		}
	});
}

/// Shows the hand over a URL a click would open (`.tv.url`): any URL under
/// `plain` unless the program tracks the mouse, else one under ⌘. Not while
/// a selection drag or a finger is down, nor over surface content.
///
/// The URL under the pointer, with or without ⌘, titles the root: resting
/// on it shows where it leads as a tooltip (an OSC 8 link's text need not
/// say). The link is read again only when the pointer reaches another cell
/// or output was drawn since. Returns the URL when the pointer just came
/// onto it.
fn url_hover(
	ui: &mut Document,
	grid: &mut Grid,
	term: &Terminal,
	ev: &Event,
	plain: bool,
) -> Option<String> {
	let mut came = None;
	let screen = term.screen();
	let opens = ev.mods.primary || (plain && !ev.mods.shift && !screen.mouse_reporting());
	// A marker of long output clicks without ⌘.
	let marks = !ev.mods.shift && !screen.mouse_reporting();
	let at = (grid.mouse.pointer.is_none()
		&& grid.fingers.touch.is_none()
		&& !Grid::on_surface(ui, ev.target))
	.then(|| grid.range_at(ui, term, ev.x, ev.y).map(|(at, _)| at))
	.flatten();
	if at.is_none() || at != grid.mouse.tip_at {
		grid.mouse.tip_at = at;
		let url = at
			.and_then(|at| screen.url_at_range(at.0, at.1))
			.map(|link| link.url);
		if url != grid.mouse.tip {
			match &url {
				Some(url) => {
					ui.set_attr(grid.root, "title", link_title(url, plain && !screen.mouse_reporting()));
				},
				None => ui.remove_attr(grid.root, "title"),
			}
			came.clone_from(&url);
			grid.mouse.tip = url;
		}
	}
	let on = (opens || marks)
		&& at.is_some_and(|at| {
			(opens && grid.mouse.tip.is_some()) || (marks && screen.marker_at_range(at.0))
		});
	if on != grid.mouse.on_url {
		grid.mouse.on_url = on;
		ui.toggle_class(grid.root, "url", on);
	}
	came
}

/// [`LINK_REST_MS`] after the pointer came onto `url` in grid `root`: tells
/// the host it rests there, unless it moved off since.
fn link_rest(doc: &mut Document, root: NodeId, url: &str) {
	let resting = doc
		.state::<GridNode>(root)
		.is_some_and(|node| node.grid.mouse.tip.as_deref() == Some(url));
	if resting {
		doc.emit(root, TermAction::LinkRested(url.to_owned()));
	}
}

/// A link's tooltip: its target and, unless a plain click opens it
/// ([`TermPolicy::plain_links`]), the modifier that does (as chat links say).
fn link_title(url: &str, plain: bool) -> String {
	if plain {
		return url.to_owned();
	}
	match stencil_kit::shortcut_keymap() {
		Keymap::Apple => stencil_i18n::tr!("link.open_command", url = url),
		Keymap::Pc => stencil_i18n::tr!("link.open_control", url = url),
	}
}

/// Shows the arrow while the program tracks the mouse (`.tv.grabbed`), as
/// kitty and iTerm2 do: its clicks go to the program, not to a text
/// selection. ⇧, which selects text past the program, brings the I-beam back.
pub fn grab_hover(ui: &mut Document, grid: &mut Grid, term: &Terminal, ev: &Event) {
	let grabbed = term.screen().mouse_reporting() && !ev.mods.shift;
	if grabbed != grid.mouse.grabbed {
		grid.mouse.grabbed = grabbed;
		ui.toggle_class(grid.root, "grabbed", grabbed);
	}
}

/// Release: ends a selection drag (telling the host when it selected
/// text, which becomes the primary selection), opens the URL a plain click
/// pressed
/// ([`TermPolicy::plain_links`]) or clicks the marker it pressed (long
/// output folds or unfolds, or the host gets the whole output,
/// [`TermAction::Output`]), or reports the release of a button the
/// program saw pressed.
pub fn pointerup(doc: &mut Document, root: NodeId, ev: &Event) {
	if touchsel::lift(doc, root, ev) {
		return;
	}
	let mut res = (false, None, None);
	let ran = lend(doc, root, |grid, ui, mut term| {
		let link = grid.mouse.link.take();
		let marker = grid.mouse.marker.take();
		let dragged = grid.mouse.pointer.take().is_some();
		if dragged && let Some(term) = term.as_deref_mut() {
			term.screen_mut().finish_selection();
		}
		grid.mouse.lens_press = None;
		let touch = grid.fingers.touch.take();
		let panned = touch.is_some_and(|t| t.panned);
		// A pan selects nothing: text selected now was before it.
		let surface = std::mem::take(&mut grid.mouse.surface_press) && !panned;
		let surface_deferred = surface && PagedCopy::defer_primary(ui, grid.root);
		// Surface text the press selected (a drag, or a finger's long press:
		// no tap).
		let surface_text = (surface && !surface_deferred)
			.then(|| stencil_ui::input::selection_text(ui))
			.filter(|t| !t.is_empty());
		let surface_selected = surface_deferred || surface_text.is_some();
		let tap = touch.is_some() && !panned && !surface_selected;
		// A pan the finger flicked off coasts on.
		if let Some(t) = touch.filter(|t| t.panned)
			&& ev.time - t.last <= FLICK_REST_MS
			&& t.speed.abs() >= ui.host_config().tuning.fling_min
		{
			// Its steps are momentum: an end bounces it once.
			let mut lift = ev.clone();
			lift.momentum = ScrollPhase::Changed;
			grid.fingers.coast = Some(Coast { speed: t.speed, last: ui.now, lift });
		}
		// A tap clicks where it landed in a program tracking the mouse
		// (the finger's press went unreported: it might have panned).
		if tap
			&& let Some(term) = term.as_deref_mut()
			&& term.screen().mouse_reporting()
			&& let Some((at, px)) = grid.cell_at(ui, term, ev.x, ev.y)
		{
			for action in [MouseAction::Press, MouseAction::Release] {
				let _ = term.mouse(&MouseEvent {
					action,
					button: Some(MouseButton::Left),
					mods: term_mods(grid.options.keyboard, ev.mods),
					col: at.1,
					row: at.0,
					x: px.0,
					y: px.1,
				});
			}
		}
		let drag_text = term
			.as_deref()
			.filter(|_| dragged)
			.and_then(|t| t.screen().selection_text())
			.filter(|t| !t.is_empty());
		let drag_selected = drag_text.is_some();
		let selected = drag_selected || surface_selected;
		// Defer until release: a drag on the input selects like any other
		// grid text and must not also move the shell's cursor.
		if dragged
			&& !drag_selected
			&& link.is_none()
			&& marker.is_none()
			&& ev.button == PointerButton::Primary
			&& ev.mods == Modifiers::default()
			&& let Some(term) = term.as_deref_mut()
			&& let Some((at, _)) = grid.range_at(ui, term, ev.x, ev.y)
			&& let Some(delta) = term.screen().input_distance_range(at)
			&& delta != 0
		{
			keys::move_input(term, delta);
		}
		// What a middle click pastes (Linux; other hosts drop it).
		if let Some(text) = drag_text.or(surface_text) {
			ui.set_primary_selection(text);
		}
		let link = link.filter(|_| !drag_selected && ev.button == PointerButton::Primary);
		// Released on the row it pressed, as a click.
		let marker = marker.filter(|&row| {
			!drag_selected
				&& ev.button == PointerButton::Primary
				&& term
					.as_deref()
					.and_then(|t| grid.range_at(ui, t, ev.x, ev.y))
					.is_some_and(|(at, _)| at.0 == row)
		});
		let mut output = None;
		if let Some(row) = marker
			&& let Some(term) = term.as_deref_mut()
		{
			match term.screen_mut().click_marker_at_range(row) {
				Some(MarkerClick::Output(text)) => output = Some(text),
				Some(_) => grid.draw(ui, term),
				None => {},
			}
		}
		let button = mouse_button(ev.button);
		if let Some(held) = grid.mouse.held.iter().position(|&b| b == button)
			&& let Some(term) = term
			&& let Some((at, px)) = grid.cell_at(ui, term, ev.x, ev.y)
		{
			grid.mouse.held.remove(held);
			let _ = term.mouse(&MouseEvent {
				action: MouseAction::Release,
				button: Some(button),
				mods:   term_mods(grid.options.keyboard, ev.mods),
				col:    at.1,
				row:    at.0,
				x:      px.0,
				y:      px.1,
			});
		}
		res = (selected, link, output);
	});
	if !ran {
		return;
	}
	let (selected, link, output) = res;
	if selected {
		doc.emit(root, TermAction::Selected);
	}
	if let Some(link) = link {
		open_link(doc, root, &link, ev.mods);
	}
	if let Some(text) = output {
		doc.emit(root, TermAction::Output(text));
	}
}
