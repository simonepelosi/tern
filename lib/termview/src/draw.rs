//! Drawing a frame from the terminal ([`Grid::draw`]): the rows, the cursor and
//! the back pill; and a frame's writes ([`Grid::tick`]).

use super::{paint::RowMode, wheel::coast, *};

impl Grid {
	/// The top of visible row `row` (px below the cells' origin) as last
	/// drawn into `doc`.
	pub(super) fn row_top(&self, doc: &Document, row: u16) -> f32 {
		if self.drawn.ranges.is_empty() {
			self.slot_top(doc, row)
		} else {
			self.range_top(doc, i64::from(row) - self.drawn.offset)
		}
	}

	/// The top of range row `range` (px below the cells' origin) from the
	/// last draw, falling back to the layout position when not in the drawn
	/// slots.
	pub(super) fn range_top(&self, doc: &Document, range: i64) -> f32 {
		if let Some(slot) = self.slot_of(range) {
			return self.slot_top(doc, slot);
		}
		px(self.view.layout.y(range) - self.view.scroll)
	}

	/// The top of drawn `frame.rows` slot `slot` (px below the cells' origin).
	pub(super) fn slot_top(&self, doc: &Document, slot: u16) -> f32 {
		let cells = doc.painted::<Cells>(self.drawn.rows_el);
		let frame = cells.as_ref().map(|cells| &cells.frame);
		let h = frame.and_then(|f| f.metrics).map_or_default(|m| m.h);
		frame
			.and_then(|f| f.tops.get(usize::from(slot)).copied())
			.unwrap_or_else(|| f32::from(slot) * h)
	}

	/// The columns (first, count) the `cols` from logical column `col` on of
	/// drawn slot `slot` show between, whatever else lies there: what is
	/// placed beside them.
	fn shown_cols(&self, doc: &Document, slot: u16, col: u16, cols: u16) -> (u16, u16) {
		let cells = doc.painted::<Cells>(self.drawn.rows_el);
		let row = cells
			.as_ref()
			.and_then(|cells| cells.frame.rows.get(usize::from(slot)));
		let spans = row.map_or_default(|row| row.spans(col, cols));
		match (spans.first(), spans.last()) {
			(Some(&(from, _)), Some(&(last, n))) => (from, last + n - from),
			_ => (col, cols),
		}
	}

	/// The column logical cell (`row`, `col`) is drawn at, and whether its
	/// text reads right to left; `row` is a visible row, or a range row when
	/// hidden rows exist.
	pub(super) fn shown_cell(&self, doc: &Document, row: i64, col: u16) -> (u16, bool) {
		let slot = if self.drawn.ranges.is_empty() {
			u16::try_from(row).ok()
		} else {
			self.slot_of(row)
		};
		let cells = doc.painted::<Cells>(self.drawn.rows_el);
		slot
			.zip(cells.as_ref())
			.and_then(|(slot, cells)| cells.frame.rows.get(usize::from(slot)))
			.map_or((col, false), |row| {
				let shown = row.shown(col);
				(shown, row.reads_rtl(shown))
			})
	}

	/// The logical column drawn at column `col` of range row `range`.
	pub(super) fn logical_col(&self, doc: &Document, range: i64, col: u16) -> u16 {
		let slot = if self.drawn.ranges.is_empty() {
			u16::try_from(range + self.drawn.offset).ok()
		} else {
			self.slot_of(range)
		};
		let cells = doc.painted::<Cells>(self.drawn.rows_el);
		slot
			.zip(cells.as_ref())
			.and_then(|(slot, cells)| cells.frame.rows.get(usize::from(slot)))
			.map_or(col, |row| row.logical(col))
	}

	/// Maps range row `range` to its index in `frame.rows` when drawn under
	/// a layout with hidden covered rows.
	pub(super) fn slot_of(&self, range: i64) -> Option<u16> {
		self
			.drawn
			.ranges
			.binary_search(&range)
			.ok()
			.and_then(|i| u16::try_from(i).ok())
	}

	/// Marks the cells and every mirror for repaint, and the cursor where it
	/// paints what they do.
	pub(super) fn repaint(&self, ui: &mut Document) {
		ui.mark_paint(self.drawn.rows_el);
		if matches!(self.cursor.covered, paint::Covered::Word { .. }) {
			ui.mark_paint(self.cursor.el);
		}
		for &mirror in &self.drawn.mirrors {
			if ui.contains(mirror) {
				ui.mark_paint(mirror);
			}
		}
	}

	/// Forgets everything drawn (a restarted program, another terminal).
	pub fn reset(&mut self, ui: &mut Document) {
		ui.update_painted::<Cells, _>(self.drawn.rows_el, |cells| {
			cells.frame.rows.clear();
			cells.frame.tops.clear();
		});
		self.drawn.ranges.clear();
		self.drawn.offset = 0;
		self.repaint(ui);
		self.cursor.caret = None;
		self.cursor.seen = None;
		self.cursor.travel = caret::Motion::default();
		self.editor.composer_fx = caret::Motion::default();
		self.editor.caret_read = None;
		self.editor.placement.fx = None;
		for fx in [self.cursor.fx, self.editor.fx_top] {
			ui.update_painted::<Effects, _>(fx, |fx| fx.0.clear());
		}
		self.mouse.pointer = None;
		self.mouse.held.clear();
		self.scrolling.wheel = 0.0;
		self.scrolling.motion.clear();
		self.scrolling.glide = None;
		self.view.scrolled = None;
		self.pill.up = 0;
		overview::release(ui, self.track.bar);
		self.view.pos = Pos::default();
		self.view.spot = None;
		self.view.clamped = false;
		self.drawn.bars.hide(ui);
		if let Some(inline) = &mut self.fingers.inline {
			inline.hide(ui);
		}
		if self
			.commands
			.as_mut()
			.is_some_and(|commands| commands.hide(ui))
		{
			self.focus(ui);
		}
		ui.add_class(self.cursor.el, "gone");
		self.set_scrolled(ui, false);
		ui.remove_class(self.track.bar, "has");
	}

	/// Sets the `scrolled` class on the root, where hosts and scripts read it,
	/// and on the controls whose rules it styles (the back pill, the prompt
	/// stepper). The rules read it off the control: a rule reading it off the
	/// root has every element of the view checked against it when it flips, 10
	/// to 16 ms of a frame in a long chat on a phone, as a flick reaches the
	/// end.
	fn set_scrolled(&self, ui: &mut Document, on: bool) {
		ui.toggle_class(self.root, "scrolled", on);
		ui.toggle_class(self.pill.el, "scrolled", on);
		if let Some(inline) = &self.fingers.inline {
			ui.toggle_class(inline.step, "scrolled", on);
		}
	}

	/// Lays the content out (rows and surface blocks), keeps the scroll
	/// position (tail-locked at the end, else anchored to what the viewport
	/// shows) and redraws the rows whose runs changed, the blocks, the
	/// cursor and the back-to-live pill from `term`. It moves `term`'s
	/// display offset to the rows the viewport needs.
	pub fn draw(&mut self, ui: &mut Document, term: &mut Terminal) {
		let _span = tracing::trace_span!("grid_update", root = ?self.root).entered();
		let Some(m) = self.sizing.metrics else {
			return;
		};
		// The cells under the pointer may hold another link now.
		self.mouse.tip_at = None;
		let docked = self.dock.docked;
		self.lay_out(ui, term, m);
		if ui.node(self.root).layout().has_box || self.dock.seat.is_none() {
			self.place_seat(ui);
		}
		let preedit = ui.node(self.typing.input).input().preedit().cloned();
		let recomposed = preedit != self.typing.preedit;
		self.typing.preedit = preedit;
		let screen = term.screen();
		self.typing.predict.cull(screen, ui.now);
		// A held synchronized update draws the frame it began on.
		let drawn = screen.shown();
		let offset = i64::try_from(screen.display_offset()).unwrap_or(0);
		let reorder = self.options.bidi.reorders(screen);
		let input = screen
			.input_start()
			.map(|(row, col)| (i64::from(row) - offset, col));
		self.drawn.offset = offset;
		let has_hidden = self.view.layout.has_hidden();
		self.drawn.ranges.clear();
		let n = if has_hidden {
			let (mut r, _) = self.view.layout.at(self.view.scroll);
			let limit = self.view.scroll + self.view.view_h + f64::from(m.h);
			while r < self.view.layout.end {
				if self.view.layout.hidden(r) {
					let next = self.view.layout.next_visible(r);
					if next <= r {
						break;
					}
					r = next;
					continue;
				}
				if self.view.layout.top(r) >= limit {
					break;
				}
				self.drawn.ranges.push(r);
				r = match self.view.layout.block(r) {
					Some(b) => r + b.rows,
					None => r + 1,
				};
			}
			self.drawn.ranges.len()
		} else {
			// A fractional first row exposes part of one more row at the bottom.
			let extra = self.view.pixels
				&& offset > 0
				&& self.view.layout.top(i64::from(screen.rows()) - offset)
					< self.view.scroll + self.view.view_h;
			usize::from(screen.rows()) + usize::from(extra)
		};
		let top_abs = drawn.abs_row(0);
		// Rows read from an unchanged screen at the range rows they show
		// are kept (moved along as the view scrolls), not read again; echo
		// guesses drawn over the live screen are no part of its state.
		let stamped = offset != 0 || !self.typing.predict.pending();
		let mut tops = Vec::with_capacity(n);
		let mut bars = Vec::new();
		// Styled and shaped bars: (top, runs, a shaped bar's plates).
		let mut styled = Vec::new();
		let mut carry = Vec::new();
		let mut carried: Vec<(i64, u16)> = Vec::new();
		let mut changed = {
			let Some(mut cells) = ui.painted_mut::<Cells>(self.drawn.rows_el) else {
				return;
			};
			let frame = &mut cells.frame;
			let mut changed = frame.rows.len() != n || frame.clip_h != Some(px(self.view.view_h));
			if !has_hidden && stamped {
				changed |= frame.align(top_abs, |v| drawn.row_stamp(v));
			}
			frame.clip_h = Some(px(self.view.view_h));
			frame.rows.resize_with(n, Row::default);
			let push_bar =
				|range: i64,
				 bar: Option<stencil_term::RowBar>,
				 styled: &mut Vec<(f32, Vec<stencil_term::Run>, Option<crate::shape::Plates>)>,
				 bars: &mut Vec<(f32, stencil_term::RowBar)>| {
					// A bar takes the gap's last row (a spaced one has a blank row
					// above it); a collapsed one has no gap and shows only its
					// prefix.
					let gap = px(self.view.layout.y(range) - f64::from(m.h) - self.view.scroll);
					if range < self.view.layout.end
						&& if self.view.pixels {
							gap + m.h > 0.0 && gap < px(self.view.view_h)
						} else {
							gap >= -0.5 && gap + m.h <= px(self.view.view_h) + 0.5
						}
						&& let Some(bar) = bar.filter(|bar| bar.state != BarState::Collapsed)
					{
						match &bar.bar.look {
							BarLook::Styled(look) => {
								styled.push((gap, prompt::styled_runs(look, screen.cols()), None));
							},
							BarLook::Shaped(look) => {
								let past = bar.state == BarState::Past;
								let (runs, plates) = prompt::shaped_runs(look, screen.cols(), past);
								styled.push((gap, runs, Some(plates)));
							},
							BarLook::Native { .. } => bars.push((gap, bar)),
						}
					}
				};
			// Multicell origins above the viewport whose lower rows reach into it.
			let mut push_carry = |range: i64, top: f32| {
				if self.view.layout.hidden(range)
					|| self.view.layout.block(range).is_some()
					|| range >= self.view.layout.end
					|| top + m.h > 0.0
					|| top + 7.0 * m.h <= 0.0
					|| !drawn.has_tall_multicell_at_range(range)
				{
					return;
				}
				let mut runs = drawn.runs_at_range(range);
				runs.retain(|r| {
					r.multicell.is_some_and(|b| {
						b.cells_high() > 1 && top + f32::from(b.cells_high()) * m.h > 0.0
					})
				});
				if !runs.is_empty() {
					carry.push((range, top, runs));
				}
			};
			let first = if has_hidden {
				self.drawn.ranges.first().copied()
			} else {
				(n > 0).then_some(-offset)
			};
			if let Some(first) = first {
				for range in (first - 6).max(self.view.layout.first)..first {
					push_carry(range, px(self.view.layout.y(range) - self.view.scroll));
				}
			}
			if has_hidden {
				for (&range, row) in self.drawn.ranges.iter().zip(&mut frame.rows) {
					let top = px(self.view.layout.y(range) - self.view.scroll);
					tops.push(top);
					let shown = self.shows(range, top, m.h);
					let bar = screen.prompt_bar_at_range(range);
					let runs = || {
						let mut runs = drawn.runs_at_range(range);
						if offset == 0
							&& let Ok(v) = u16::try_from(range)
							&& v < screen.rows()
						{
							runs = self.typing.predict.overlay(v, runs);
						}
						match &bar {
							Some(bar) => prompt::with_prompt(bar, runs, screen.cols()),
							None => runs,
						}
					};
					let fixed = drawn.fixed_columns_at_range(range);
					let mode = RowMode {
						reorder,
						input_start: input.filter(|&(at, _)| at == range).map(|(_, col)| col),
					};
					changed |= if !shown {
						push_carry(range, top);
						row.clear()
					} else if stamped {
						row.set_from_with(
							Source {
								stamp: drawn.row_stamp_at_range(range),
								abs:   drawn.abs_row_at_range(range),
							},
							mode,
							&fixed,
							runs,
						)
					} else {
						row.set_with(runs(), mode, &fixed)
					};
					push_bar(range, bar, &mut styled, &mut bars);
				}
			} else {
				for (i, row) in frame.rows.iter_mut().enumerate() {
					#[expect(clippy::cast_possible_truncation, reason = "i <= screen.rows(), a u16")]
					let v = i as u16;
					let range = i64::from(v) - offset;
					let top = px(self.view.layout.y(range) - self.view.scroll);
					tops.push(top);
					let shown = self.shows(range, top, m.h);
					let bar = screen.prompt_bar(v);
					let runs = || {
						let runs = if offset == 0 {
							self.typing.predict.overlay(v, drawn.runs(v))
						} else {
							drawn.runs(v)
						};
						match &bar {
							Some(bar) => prompt::with_prompt(bar, runs, screen.cols()),
							None => runs,
						}
					};
					let fixed = drawn.fixed_columns_at_range(range);
					let mode = RowMode {
						reorder,
						input_start: input.filter(|&(at, _)| at == range).map(|(_, col)| col),
					};
					changed |= if !shown {
						push_carry(range, top);
						row.clear()
					} else if stamped {
						row.set_from_with(
							Source { stamp: drawn.row_stamp(v), abs: drawn.abs_row(v) },
							mode,
							&fixed,
							runs,
						)
					} else {
						row.set_with(runs(), mode, &fixed)
					};
					push_bar(range, bar, &mut styled, &mut bars);
				}
			}
			for (range, top, runs) in carry {
				if let Ok(slot) = u16::try_from(n + styled.len()) {
					carried.push((range, slot));
				}
				styled.push((top, runs, None));
			}
			// Styled and shaped bars paint as rows of their own after the grid's.
			frame.rows.resize_with(n + styled.len(), Row::default);
			for ((top, runs, plates), row) in styled.into_iter().zip(&mut frame.rows[n..]) {
				changed |= match plates {
					Some(plates) => row.set_shaped(runs, plates),
					None => row.set_with(runs, RowMode { reorder, input_start: None }, &[]),
				};
				tops.push(top);
			}
			changed
		};
		let Some(mut cells) = ui.painted_mut::<Cells>(self.drawn.rows_el) else {
			return;
		};
		let frame = &mut cells.frame;
		// Rows the cursor shows on: whole, in the viewport.
		let slot_range = |r: u16| -> Option<i64> {
			if has_hidden {
				self.drawn.ranges.get(usize::from(r)).copied()
			} else {
				Some(i64::from(r) - offset)
			}
		};
		let on_view = |tops: &[f32], r: u16| {
			let top = tops.get(usize::from(r)).copied().unwrap_or(f32::MAX);
			slot_range(r).is_some_and(|range| {
				self.shows(range, top, m.h) && top >= 0.0 && top + m.h <= px(self.view.view_h) + 0.5
			})
		};
		// Held typing and an IME composition at the terminal cursor paint
		// over its row's cells as a row of their own, last: (row, end
		// column, caret column).
		let guessed = self.typing.predict.cursor().filter(|_| offset == 0);
		let held = self.held_line();
		let cursor_cell_slot = if has_hidden {
			guessed
				.map(|(r, c)| (i64::from(r), c))
				.or_else(|| drawn.cursor_cell_range())
				.and_then(|(r, c)| Some((self.slot_of(r)?, c)))
		} else {
			guessed.or_else(|| drawn.cursor_cell())
		};
		let cursor_slot = if has_hidden {
			guessed
				.map(|(r, c)| (i64::from(r), c))
				.or_else(|| drawn.cursor_range())
				.and_then(|(r, c)| Some((self.slot_of(r)?, c)))
		} else {
			guessed.or_else(|| drawn.cursor())
		};
		let composition = compose::marked(&held, self.typing.preedit.as_ref())
			.filter(|_| self.editor.placement.at.is_none())
			.and_then(|p| {
				let (r, c) = cursor_cell_slot?;
				// Placed by the columns the row is drawn at.
				let row = frame.rows.get(usize::from(r));
				let c = row.map_or(c, |row| row.shown(c));
				Composition::lay_out(&p, (r, c), screen.cols())
			})
			.filter(|c| on_view(&tops, c.row));
		let cursor = cursor_slot.filter(|&(r, _)| on_view(&tops, r));
		frame.composed = None;
		let composed = composition.map(|c| {
			frame.composed = Some(frame.rows.len());
			let mut row = Row::default();
			row.set_with(c.runs, RowMode { reorder, input_start: None }, &[]);
			frame.rows.push(row);
			tops.push(tops[usize::from(c.row)]);
			changed = true;
			(c.row, c.start, c.end, c.caret)
		});
		changed |= frame.tops != tops;
		drop(cells);
		let cell = term.screen().cell_size();
		let layers = term.screen_mut().layers();
		let pictures = self
			.drawn
			.uploads
			.pictures(ui, self.root, &layers, cell, m, &tops);
		let screen = term.screen();
		let drawn = screen.shown();
		let Some(mut cells) = ui.painted_mut::<Cells>(self.drawn.rows_el) else {
			return;
		};
		let Cells { frame, text, .. } = &mut *cells;
		frame.tops = tops;
		if frame.pictures != pictures {
			frame.pictures = pictures;
			changed = true;
		}
		text.note(n, cursor, changed);
		// What the program asks for (shells' integration: a bar at every
		// prompt) against the host's pick.
		let program = drawn
			.cursor_shape_set()
			.then(|| match drawn.cursor_shape() {
				CursorShape::Block => CaretShape::Block,
				CursorShape::Beam => CaretShape::Bar,
				CursorShape::Underline => CaretShape::Underline,
			});
		let own = self.options.cursor.shape_for(program, CaretShape::Block);
		// The multiple-cursors protocol's extra cursors (an editor's
		// multicursor) on the viewport rows they fall on, each in its own
		// shape or, for shape 29, the cursor's.
		let extras = screen
			.extra_cursors()
			.into_iter()
			.filter_map(|c| {
				let row = if has_hidden {
					self.slot_of(i64::from(c.row))?
				} else {
					let row = u16::try_from(i64::from(c.row) + offset).ok()?;
					(usize::from(row) < n).then_some(row)?
				};
				let shape = match c.shape {
					1 => self.options.cursor.shape_for(Some(CaretShape::Block), own),
					2 => self.options.cursor.shape_for(Some(CaretShape::Bar), own),
					3 => self
						.options
						.cursor
						.shape_for(Some(CaretShape::Underline), own),
					_ => own,
				};
				Some((row, c.col, shape))
			})
			.collect::<Vec<_>>();
		let colors = screen.extra_cursor_colors();
		let cursor_colors = drawn.cursor_colors();
		if frame.extra_cursors != extras
			|| frame.extra_colors != colors
			|| frame.cursor_colors != cursor_colors
		{
			frame.extra_cursors = extras;
			frame.extra_colors = colors;
			frame.cursor_colors = cursor_colors;
			changed = true;
		}
		self.drawn.blinking = frame
			.rows
			.iter()
			.filter_map(|row| row.runs.as_deref())
			.flatten()
			.any(|run| run.pen.attrs.contains(stencil_term::Attrs::BLINK));
		self.cursor.blinks = drawn.cursor_blink() && self.options.cursor.blink;
		// While composing the cursor sits at the IME's caret in the
		// composition (after it, as typing would leave it).
		let cursor_shown = if has_hidden {
			drawn.cursor_range().is_some()
		} else {
			drawn.cursor().is_some()
		};
		let at = match composed {
			Some((r, _, _, caret)) => cursor_shown.then_some((r, caret)),
			None => cursor,
		};
		// The row that holds cursor cell (`r`, `c`), its logical column there
		// and the one it is drawn at. A composition has a row of its own and
		// lies where the cells around it are drawn, so does the caret after it,
		// which covers the character underneath.
		let cell = |(r, c): (u16, u16)| {
			let under = usize::from(r);
			let shown = |row: usize| frame.rows.get(row).map_or(c, |row| row.shown(c));
			match (composed, frame.composed) {
				(Some((_, start, end, _)), Some(own))
					if c >= start && (c < end || frame.rows[own].caret(start, c) != c) =>
				{
					(own, c, frame.rows[own].caret(start, c))
				},
				(Some(_), _) => {
					let logical = frame.rows.get(under).map_or(c, |row| row.logical(c));
					(under, logical, c)
				},
				_ => (under, c, shown(under)),
			}
		};
		let under = at.map(cell);
		let tones = look::cursor_tones(cursor_colors, || {
			let (runs, c) = under
				.and_then(|(row, c, _)| Some((frame.rows.get(row)?.logical_runs()?, c)))
				.unwrap_or_default();
			look::cell_tones(runs, c, &frame.palette, frame.bold_bright)
		});
		let (ch, cols, word) = under
			.and_then(|(row, c, shown)| {
				let runs = frame.rows.get(row)?.logical_runs()?;
				// A sized glyph can reach outside the cursor. Replay its actual
				// ink clipped to this cell, not a second, normal-sized character.
				if look::run_at(runs, c).is_some_and(paint::sized_ink) {
					return Some((String::new(), 1, Some(row)));
				}
				let (ch, cols) = cell_text(runs, c);
				// One being composed that ends here lies in a row of its own.
				let composed = frame.composed.filter(|_| ch.trim().is_empty());
				let word = std::iter::once(row)
					.chain(composed)
					.find(|&row| frame.rows.get(row).is_some_and(|row| row.in_word(shown)));
				Some((ch.to_owned(), cols, word))
			})
			.unwrap_or_default();
		let drawn_at = |at: (u16, u16)| (at.0, cell(at).2);
		let field = composed
			.map(|(r, _, _, caret)| (r, caret))
			.or(cursor_cell_slot)
			.map(drawn_at);
		let at = at.map(drawn_at);
		let y = at
			.and_then(|(r, _)| frame.tops.get(usize::from(r)).copied())
			.unwrap_or(0.0);
		drop(cells);
		if changed {
			self.repaint(ui);
		}
		// The touch selection's handles and menu anchor follow the rows.
		touchsel::place(self, ui, screen);
		self.drawn.bars.clip(ui, px(self.view.view_h));
		self
			.drawn
			.bars
			.sync(ui, &bars, f32::from(screen.cols()) * m.w, m.w);
		// A lock fills the cursor's cell, whatever its shape.
		let lock = self.cursor.password;
		let (shape, cols) = if lock {
			(CaretShape::Block, 1)
		} else {
			(own, cols.max(1))
		};
		let caret = Caret { at, ch, word, cols, shape, y: y.to_bits(), field, lock };
		let moved = self.cursor.caret.as_ref() != Some(&caret);
		if std::mem::replace(&mut self.cursor.tones, tones) != tones {
			let mut fx = ui.style(self.cursor.fx);
			match tones[0] {
				Some(fill) => fx.var(look::CURSOR_VARS[0], &fill.css()),
				None => fx.clear_var(look::CURSOR_VARS[0]),
			};
			if !moved {
				self.place_cursor(ui);
			}
		}
		if moved {
			self.cursor.epoch = ui.now;
			if let Some((_, c)) = caret.at {
				let cell = gfx::Rect::new(f32::from(c) * m.w, y, f32::from(caret.cols) * m.w, m.h);
				let to = caret.shape.of(cell, THIN);
				match &self.cursor.seen {
					// The same cell (or the character under it changed): the
					// content scrolled under the cursor, or it showed again where
					// it was before being scrolled away.
					Some(seen)
						if seen.at == caret.at
							&& seen.shape == caret.shape
							&& seen.cols == caret.cols =>
					{
						self.cursor.travel.shift(y - f32::from_bits(seen.y));
					},
					Some(_) => {
						let now = ui.now;
						self.cursor.travel.moved(to, now);
						// The glide and effects step on the frames that follow.
						ui.wake_at(now);
					},
					None => self.cursor.travel.jump(to),
				}
				self.cursor.seen = Some(caret.clone());
				ui.remove_class(self.cursor.el, "gone");
				ui.toggle_class(self.cursor.el, "thin", !caret.shape.covers());
				ui.toggle_class(self.cursor.el, "soft", caret.shape == CaretShape::Soft);
				ui.toggle_class(self.cursor.el, "lock", caret.lock);
				// A covering cursor shows the character under it in its ink; a
				// powerline separator, a branch drawing glyph or a word whose
				// letters join as the cells draw it, not as text. A lock shows
				// none.
				let shows = caret.shape.covers() && !caret.lock;
				let covered = match caret.word {
					Some(row) if shows => {
						paint::Covered::Word { cells: self.drawn.rows_el, row, col: c }
					},
					_ if shows => paint::Sprite::covered(&caret.ch)
						.map_or(paint::Covered::Text, paint::Covered::Sprite),
					_ => paint::Covered::Text,
				};
				let ch = (shows && covered == paint::Covered::Text).then_some(caret.ch.as_str());
				if std::mem::replace(&mut self.cursor.covered, covered) != covered {
					ui.update_painted::<paint::Covered, _>(self.cursor.el, |c| *c = covered);
				}
				// Its text shrinks into the cell as the cells' glyphs do.
				let (font, pixel) = (f32::from(m.font), 1.0 / ui.scale);
				self.cursor.font = ch.and_then(|ch| {
					let style = text::TextStyle {
						size: font,
						..text_style(&ui.node(self.root).style().computed)
					};
					let pitch = f32::from(caret.cols) * m.room();
					paint::cell_fit(&mut ui.fonts, style, ch, pitch, pixel).map(|f| font * f)
				});
				self.place_cursor(ui);
				if caret.lock {
					self.show_lock(ui, m);
				} else {
					// The text replaces the lock icon.
					self.cursor.lock = None;
					ui.set_text(self.cursor.el, ch.unwrap_or(""));
				}
			} else {
				self.cursor.travel.hide();
				ui.add_class(self.cursor.el, "gone");
			}
			self.cursor.caret = Some(caret);
		}
		if moved || recomposed {
			self.place_input(ui);
		}
		let up = if self.view.layout.segmented() {
			let back = self.tail() - self.view.scroll;
			if self.view.pos.follow || back < 0.5 {
				0
			} else {
				whole_rows(back / f64::from(m.h))
			}
		} else {
			screen.display_offset()
		};
		if up != self.pill.up {
			self.set_scrolled(ui, up > 0);
			if up > 0 {
				ui.set_text(self.pill.back, &stencil_i18n::tr!("grid.lines_below", count = up));
			}
			self.pill.up = up;
		}
		self.sync_edge(ui);
		self.sync_bar(ui, term.screen(), docked);
		let rows = i64::from(term.screen().rows());
		let shown = self.drawn.hit.and_then(|(r, c, cols)| {
			let slot = carried
				.iter()
				.find_map(|&(range, slot)| (range == r).then_some(slot))
				.or_else(|| {
					if self.drawn.ranges.is_empty() {
						let row = r.checked_add(offset)?;
						(0..rows)
							.contains(&row)
							.then(|| u16::try_from(row).ok())
							.flatten()
					} else {
						self.slot_of(r)
					}
				})?;
			Some((slot, c, cols))
		});
		let rehit = ui
			.painted_mut::<Cells>(self.drawn.rows_el)
			.is_some_and(|mut cells| std::mem::replace(&mut cells.frame.hit, shown) != shown);
		if rehit {
			self.repaint(ui);
		}
		self.sync_pulse(ui, shown, rehit, m);
		if self.fingers.inline.is_some() {
			inline::sync(self, ui, term.screen(), m);
		}
		commands::sync(self, ui, term.screen());
	}

	/// Whether range row `range`, drawn `top` px down, shows as cells:
	/// inside the viewport and not replaced by a surface block or hidden
	/// behind one.
	pub(super) fn shows(&self, range: i64, top: f32, row_h: f32) -> bool {
		!self.view.layout.hidden(range)
			&& self.view.layout.block(range).is_none()
			&& range < self.view.layout.end
			&& if self.view.pixels {
				top < px(self.view.view_h)
			} else {
				top + row_h <= px(self.view.view_h) + 0.5
			}
			&& top + row_h > 0.0
	}

	/// Emphasizes the search hit at (range row, column, columns) — the
	/// find's current match, in [`stencil_term::Screen::marker_hits`]'s
	/// terms — or none; it follows the view as it scrolls.
	pub fn set_hit(&mut self, ui: &mut Document, term: &mut Terminal, hit: Option<(i64, u16, u16)>) {
		self.drawn.hit = hit;
		self.draw(ui, term);
	}

	/// Keeps `.tv-hitpulse` over the find's current match (visible `hit`):
	/// a new match pops in (`.on`, restarted by alternating `.a`/`.b`, as the
	/// copy feedback does), a scrolled one only follows.
	fn sync_pulse(
		&mut self,
		ui: &mut Document,
		hit: Option<(u16, u16, u16)>,
		moved: bool,
		m: Metrics,
	) {
		let pulse = self.flash.pulse;
		let Some((row, col, cols)) = hit else {
			if self.flash.pulse_rect.take().is_some() {
				ui.remove_class(pulse, "on");
			}
			return;
		};
		let top = self.slot_top(ui, row);
		if top + m.h <= 0.0 {
			if self.flash.pulse_rect.take().is_some() {
				ui.remove_class(pulse, "on");
			}
			return;
		}
		// Over the stretch the match starts in, never text between its parts.
		let (col, cols) = {
			let cells = ui.painted::<Cells>(self.drawn.rows_el);
			let row = cells
				.as_ref()
				.and_then(|cells| cells.frame.rows.get(usize::from(row)));
			row.and_then(|row| {
				let first = row.shown(col);
				let mut spans = row.spans(col, cols).into_iter();
				spans.find(|&(from, n)| (from..from + n).contains(&first))
			})
			.unwrap_or((col, cols))
		};
		let rect = gfx::Rect::new(f32::from(col) * m.w, top, f32::from(cols) * m.w, m.h);
		let old = self.flash.pulse_rect.replace(rect);
		if old != Some(rect) {
			ui.set_style(
				pulse,
				InlineStyle::new()
					.with(P::Left, rect.x)
					.with(P::Top, rect.y)
					.with(P::Width, rect.w)
					.with(P::Height, rect.h),
			);
		}
		if moved && self.drawn.hit != self.drawn.pulsed {
			self.drawn.pulsed = self.drawn.hit;
			self.flash.copy_odd = !self.flash.copy_odd;
			ui.toggle_class(pulse, "a", self.flash.copy_odd);
			ui.toggle_class(pulse, "b", !self.flash.copy_odd);
		}
		if old.is_none() {
			ui.add_class(pulse, "on");
		}
	}

	/// Underlines the host's link over visible `cells` (row, column,
	/// columns: one per row the link covers) in `--tv-link`, the line
	/// breaking around descenders as the DOM's `text-decoration-skip-ink:
	/// auto` does; empty takes it away. The host places it again when the
	/// view scrolls or the screen changes under it.
	pub fn set_links(&mut self, ui: &mut Document, cells: &[(u16, u16, u16)]) {
		let mapped = if self.drawn.ranges.is_empty() {
			Vec::new()
		} else {
			cells
				.iter()
				.filter_map(|&(row, col, cols)| {
					let slot = self.slot_of(i64::from(row) - self.drawn.offset)?;
					Some((slot, col, cols))
				})
				.collect()
		};
		let cells = if self.drawn.ranges.is_empty() {
			cells
		} else {
			&mapped
		};
		let changed = ui
			.painted_mut::<Cells>(self.drawn.rows_el)
			.is_some_and(|mut painted| {
				let links = &mut painted.frame.links;
				if links.as_slice() == cells {
					return false;
				}
				links.clear();
				links.extend_from_slice(cells);
				true
			});
		if changed {
			self.repaint(ui);
		}
	}

	/// The viewport rectangle of the emphasized search hit while it is on
	/// screen.
	pub fn hit_rect(&self, ui: &Document) -> Option<gfx::Rect> {
		let cells = ui.painted::<Cells>(self.drawn.rows_el)?;
		let (slot, col, cols) = cells.frame.hit?;
		// The find bar must clear the full plate, including any visible
		// part of a block whose origin has already scrolled off the top.
		let rows = cells
			.frame
			.rows
			.get(usize::from(slot))?
			.logical_runs()?
			.iter()
			.filter(|run| run.col < col + cols && col < run.col + run.cols)
			.filter_map(|run| run.multicell.map(|b| b.cells_high()))
			.max()
			.unwrap_or(1);
		let m = self.sizing.metrics?;
		let (col, cols) = self.shown_cols(ui, slot, col, cols);
		let rect = stencil_ui::PxRect::new(gfx::Rect::new(
			f32::from(col) * m.w,
			self.slot_top(ui, slot),
			f32::from(cols) * m.w,
			f32::from(rows) * m.h,
		));
		Some(ui.map_box_rect(self.drawn.rows_el, rect).raw())
	}

	/// The last layout's viewport rectangle of `cols` cells from visible
	/// (`row`, `col`), once the cell is measured.
	pub fn cell_rect(&self, ui: &Document, row: u16, col: u16, cols: u16) -> Option<gfx::Rect> {
		let (node, rect) = self.cell_anchor(ui, row, col, cols)?;
		// Hosts still take an untyped window rectangle.
		Some(ui.map_box_rect(node, rect).raw())
	}

	/// Returns a caret anchor without flushing. Cell metrics are laid-out
	/// pixels (already sized by the terminal font); the engine projects them
	/// through the pane's scroll and transforms in its final layout pass.
	pub fn cell_anchor(
		&self,
		doc: &Document,
		row: u16,
		col: u16,
		cols: u16,
	) -> Option<(NodeId, stencil_ui::PxRect<stencil_ui::LocalPx>)> {
		let m = self.sizing.metrics?;
		let slot = if self.drawn.ranges.is_empty() {
			Some(row)
		} else {
			self.slot_of(i64::from(row) - self.drawn.offset)
		};
		let (col, cols) = slot.map_or((col, cols), |slot| self.shown_cols(doc, slot, col, cols));
		Some((
			self.drawn.rows_el,
			stencil_ui::PxRect::new(gfx::Rect::new(
				f32::from(col) * m.w,
				self.row_top(doc, row),
				f32::from(cols) * m.w,
				m.h,
			)),
		))
	}

	/// Whether visible row `row` showed as cells in the last draw, the
	/// terminal scrolled `offset` rows back: in the viewport above the dock,
	/// not replaced by a surface block, inside the content (a live inline
	/// surface owning the pane shows no row around its anchor) and not under
	/// a screen surface's cover. [`Grid::cell_rect`] places hidden rows too;
	/// hosts marking text check this first.
	pub fn row_shows(&self, ui: &Document, row: u16, offset: usize) -> bool {
		let Some(m) = self.sizing.metrics else {
			return false;
		};
		let range = i64::from(row) - i64::try_from(offset).unwrap_or(i64::MAX);
		let top = if self.drawn.ranges.is_empty() {
			self.row_top(ui, row)
		} else {
			let Some(slot) = self.slot_of(range) else {
				return false;
			};
			self.slot_top(ui, slot)
		};
		!ui.has_class(self.root, "covered") && self.shows(range, top, m.h)
	}

	/// A frame's writes: moves a glide on, shows IME composition (inline in
	/// the cells at the terminal cursor, in the IME field at a surface
	/// caret), reports focus changes to the program and blinks the cursor;
	/// following element resizes is [`Grid::fit`]'s, once the frame is laid
	/// out. `window`: the window has key focus.
	/// Returns whether frames are needed (a glide, a flick's coast, the
	/// scroll edge easing, or an echo prediction awaiting judging); the
	/// cursor's next blink and the bar's and the chip's timeouts are
	/// wake-ups instead ([`stencil_ui::Document::wake_at`]).
	pub fn tick(&mut self, ui: &mut Document, term: Option<&mut Terminal>, window: bool) -> bool {
		let _span = tracing::trace_span!("grid_tick", root = ?self.root).entered();
		self.cursor.window = window;
		let recomposed = ui.node(self.typing.input).input().preedit() != self.typing.preedit.as_ref();
		if let Some(term) = term {
			// An overdue echo is judged on a frame, output or not.
			let judged =
				self.typing.predict.pending() && self.typing.predict.cull(term.screen(), ui.now);
			if judged || recomposed || std::mem::take(&mut self.cursor.restyled) {
				self.draw(ui, term);
			}
			self.animate(ui, term);
			self.step_glide(ui, term);
			self.step_wheel(ui, term);
			coast(ui, self, term);
			if !self.typing.keyless {
				self.tell_focus(term, window && self.focused(ui));
			}
		} else {
			self.scrolling.motion.clear();
			self.scrolling.glide = None;
			self.fingers.coast = None;
			if recomposed {
				self.typing.preedit = ui.node(self.typing.input).input().preedit().cloned();
				self.place_input(ui);
			}
		}
		let now = ui.now;
		if self.track.bar_until > 0.0
			&& now >= self.track.bar_until
			&& !overview::held(ui, self.track.bar)
		{
			self.track.bar_until = 0.0;
			ui.remove_class(self.track.bar, "on");
		}
		if self.flash.copied > 0.0 && now >= self.flash.copied {
			self.flash.copied = 0.0;
			ui.remove_class(self.flash.chip, "on");
			ui.remove_class(self.flash.flashes, "on");
			copy::set_flashes(ui, self.flash.flashes, &[]);
		}
		// Past its time the bar waits for the grab's release (an event).
		for due in [self.track.bar_until, self.flash.copied] {
			if due > now {
				ui.wake_at(due);
			}
		}
		// Focus coming back (the window's or the input's) restarts the blink.
		let live = window && self.focused(ui);
		if live && !self.cursor.was_live {
			self.cursor.epoch = ui.now;
		}
		self.cursor.was_live = live;
		self.blink(ui, true);
		let cursor = self.step_cursor(ui);
		let edge = self.step_edge(ui);
		self.typing.predict.pending()
			|| self.scrolling.glide.is_some()
			|| self.scrolling.motion.active()
			|| self.fingers.coast.is_some()
			|| cursor
			|| edge
	}

	/// Moves the shown kitty graphics animations to the current frame on the
	/// document clock, redrawing when one changed, and wakes the document
	/// when the next is due.
	fn animate(&mut self, ui: &mut Document, term: &mut Terminal) {
		if self.drawn.anim_due > ui.now {
			ui.wake_at(self.drawn.anim_due);
			return;
		}
		let next = term.screen_mut().graphics_animate(ui.now);
		let was = self.drawn.anim_due;
		self.drawn.anim_due = next.map_or_default(|at| at.max(ui.now + 1.0));
		if self.drawn.anim_due > 0.0 {
			ui.wake_at(self.drawn.anim_due);
		}
		if was > 0.0 || next.is_some() {
			self.draw(ui, term);
		}
	}
}
