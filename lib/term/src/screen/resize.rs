//! Resizing and reflow, and the shell prompt a resize hands back to the shell.

use super::*;

impl Screen {
	/// Resizes the screen to `cols`×`rows`.
	///
	/// The main screen's logical lines — its scrollback and its grid together
	/// — are rewrapped with [`crate::reflow`], the cursor and both savepoints
	/// tracked through it; the alternate screen is only truncated or padded
	/// (never rewrapped), as kitty does. A shell prompt the shell is about to
	/// redraw stays where it is, new space is filled from the scrollback when
	/// `scrollback_fill_enlarged_window` is set, margins are reset, tab stops
	/// survive up to the new width (new columns get their default stops)
	/// and any selection is dropped.
	/// Whether older cold scrollback pages are parked at a prior width
	/// waiting for [`Screen::settle_reflow`].
	#[must_use]
	pub const fn has_deferred_reflow(&self) -> bool {
		self.scroll.deferred_history.is_some()
	}

	/// Rewraps any deferred cold scrollback pages to the current column width
	/// and splices them back onto `self.scroll.history`. If the screen returned
	/// to the pages' original width, splices them in O(1) without decompression.
	pub fn settle_reflow(&mut self) {
		let Some(deferred) = self.scroll.deferred_history.take() else {
			return;
		};
		let old_len = deferred.history.len();
		if old_len == 0 {
			return;
		}
		if deferred.width == self.cols {
			self.scroll.history.prepend_fast(deferred.history);
			self.trim_history();
			self.touch();
			return;
		}
		let _span =
			tracing::trace_span!("reflow_settle", lines = old_len, cols = self.cols).entered();
		let mut rewrap = reflow::Reflow::new(Rewrapped::new(0), self.cols, &mut [], old_len);
		for line in deferred.history.into_lines() {
			rewrap.push(line);
		}
		let Rewrapped { history: rewrapped, .. } = rewrap.finish();
		let new_len = rewrapped.len();
		// Only surviving anchors in the hot tail move with the cold prefix.
		let held_in_tail = self.held_row().is_some();
		self.scroll.history.prepend_fast(rewrapped);
		let delta = new_len as i64 - old_len as i64;
		if delta != 0 {
			self.scroll.pushed =
				(self.scroll.pushed as i64 + delta).max(self.scroll.history.len() as i64) as u64;
			for (abs, _) in &mut self.tsp.anchors {
				*abs = abs.wrapping_add_signed(delta);
			}
			for (abs, _) in &mut *self.shell.bar_index {
				*abs = abs.wrapping_add_signed(delta);
			}
			self.elide_shift(delta);
			if let Some(row) = &mut self.shell.command_row {
				*row = row.wrapping_add_signed(delta);
			}
			self.selection = SelectionState::None;
			if held_in_tail {
				self.shift_held(delta);
			}
		}
		self.renumber(0);
		self.trim_history();
		self.scroll.offset = self.scroll.offset.min(self.scroll.history.len());
		self.touch();
	}

	/// Resizes interactively during a drag: keeps older landmark-free cold
	/// scrollback pages packed at their prior width so each drag frame only
	/// rewraps the visible viewport, hot tail, and live grid.
	pub fn resize_interactive(&mut self, cols: u16, rows: u16) {
		let (cols_u, rows_u) = (usize::from(cols.max(1)), usize::from(rows.max(1)));
		if (cols_u, rows_u) == (self.cols, self.rows) {
			return;
		}
		if cols_u != self.cols && self.scroll.deferred_history.is_none() && !self.scroll.blocks {
			let keep = self.scroll.offset + rows_u.max(self.rows) + 256;
			let oldest = self.scroll.pushed - self.scroll.history.len() as u64;
			let mut max_prefix = self.scroll.history.len();
			if let Some(abs) = self.elide_oldest_abs() {
				max_prefix = max_prefix.min(usize::try_from(abs.saturating_sub(oldest)).unwrap_or(0));
			}
			if let Some((abs, _)) = self.tsp.anchors.front() {
				max_prefix = max_prefix.min(usize::try_from(abs.saturating_sub(oldest)).unwrap_or(0));
			}
			if let Some((abs, _)) = self.shell.bar_index.front() {
				max_prefix = max_prefix.min(usize::try_from(abs.saturating_sub(oldest)).unwrap_or(0));
			}
			// A deferred reflow only shifts what lies past its pages.
			if let Some(row) = self.held_row() {
				max_prefix = max_prefix.min(row);
			}
			if let Some((row, _)) = self.lost_images(self.scroll.history.len()).iter().min() {
				max_prefix = max_prefix.min(usize::try_from(*row).unwrap_or(0));
			}
			if let Some(prefix) = self.scroll.history.split_cold_prefix(keep, max_prefix) {
				self.scroll.deferred_history =
					Some(DeferredHistory { history: prefix, width: self.cols });
			}
		}
		self.resize_inner(cols_u, rows_u);
	}

	/// Resizes the screen to `cols`×`rows`, settling any deferred cold reflow
	/// when width changes.
	pub fn resize(&mut self, cols: u16, rows: u16) {
		let (cols, rows) = (usize::from(cols.max(1)), usize::from(rows.max(1)));
		if (cols, rows) == (self.cols, self.rows) {
			return;
		}
		if cols != self.cols {
			self.settle_reflow();
		}
		self.resize_inner(cols, rows);
	}

	/// Shared resize implementation; fast-paths height-only resizes without
	/// unpacking or rewrapping scrollback when `cols == self.cols`.
	pub(super) fn resize_inner(&mut self, cols: usize, rows: usize) {
		self.touch();
		// A held synchronized update goes on holding: its frozen frame is
		// fitted to the new size, so renderers keep drawing the frame the
		// update began on. Ending the update here
		// would leak the half-drawn frame the program has in flight; it ends
		// with the update instead (ESU or the embedder's timeout).
		self.fit_held(cols, rows);
		// Hidden main-screen output can scroll past a frozen alternate
		// screen's anchor. Then track that boundary, not the live grid's.
		let alt_at_end = self.held().is_some_and(|frame| frame.alt_screen)
			&& self.held_first() == Some(self.scroll.pushed);
		let old_cols = self.cols;
		let main_active = !self.alt_screen();
		// kitty measures the lines below the cursor before the resize for
		// `scrollback_fill_enlarged_window`.
		let lines_after_cursor = self.rows - self.cursor.row;
		let cursor = (self.cursor.row.min(self.rows - 1), self.cursor.col);
		let main_saved =
			self.vt.saved[0].map(|saved| (saved.cursor.row.min(self.rows - 1), saved.cursor.col));
		let alt_saved =
			self.vt.saved[1].map(|saved| (saved.cursor.row.min(self.rows - 1), saved.cursor.col));

		// The shell is about to redraw the prompt the cursor is on: take those
		// rows out of the reflow so they stay put.
		let (prompt_lines, prompt_above_cursor) = if main_active {
			self.take_current_prompt()
		} else {
			(Vec::new(), 0)
		};
		self.shell.prompt_redraw |= !prompt_lines.is_empty();

		// The main buffer: height-only resize (`cols == old_cols`) skips
		// decoding and rewrapping the scrollback when the seam is clean.
		let history_len = self.scroll.history.len();
		let mut images = self.lost_images(history_len);
		let mut main_grid = self
			.scroll
			.main_stash
			.take()
			.unwrap_or_else(|| std::mem::take(&mut self.grid));
		let grid_content = reflow::content_rows(main_grid.iter());
		let content_before = history_len + grid_content;
		let main_cursor = main_active.then_some(cursor);
		let mut track = vec![
			// The main savepoint, then the cursor (which is only tracked on
			// the main screen), then where the source grid begins: kitty keeps
			// writing into the destination scrollback until the source reaches
			// its grid, so the rows before that point are the new scrollback.
			(
				history_len + main_saved.map_or_default(|saved| saved.0),
				main_saved.map_or_default(|saved| saved.1),
			),
			(history_len + main_cursor.map_or_default(|c| c.0), main_cursor.map_or_default(|c| c.1)),
			(history_len, 0),
		];
		let seam_clean = history_len == 0
			|| self
				.scroll
				.history
				.get(history_len - 1)
				.is_some_and(|line| !line.wrapped);
		let content = if grid_content > 0 {
			content_before
		} else {
			self
				.scroll
				.history
				.rposition(reflow::has_content)
				.map_or_default(|row| row + 1)
		};
		let height_only =
			cols == old_cols && !self.scroll.blocks && seam_clean && content >= history_len;
		let (main_len, split) = if height_only {
			let end = reflow::content_end(content, &track, |row| match row.checked_sub(history_len) {
				Some(row) => main_grid.get(row),
				None => self.scroll.history.get(row),
			});
			let grid_end = end.saturating_sub(history_len).min(main_grid.len());
			let main_len = if end == 0 { 0 } else { history_len + grid_end };
			for point in &mut track {
				point.1 = point.1.min(cols - 1);
				if point.0 >= main_len && main_len > 0 {
					point.0 = main_len;
				}
			}
			let grid_start = if history_len == 0 {
				0
			} else {
				history_len.min(main_len)
			};
			let split = main_len.saturating_sub(rows).max(grid_start).min(main_len);
			let spill = split.saturating_sub(history_len);
			for _ in 0..spill {
				if let Some(mut line) = main_grid.pop_front() {
					line.truncate(line.content_len());
					let anchor = line.surface;
					self.bar_line_pushed(self.scroll.pushed, &line);
					self.scroll.history.push_back(line);
					self.scroll.pushed += 1;
					if let Some(key) = anchor {
						self.tsp.anchors.push_back((self.scroll.pushed - 1, key));
					}
				}
			}
			main_grid.truncate(main_len.saturating_sub(split));
			(main_len, split)
		} else {
			// Width changed (or seam/block requires full rewrap): rewrap
			// scrollback and grid together.
			track.extend(self.elide_track(history_len));
			let covered_base = track.len();
			let covered = self.covered_track(history_len, &main_grid, &mut track);
			let end = reflow::content_end(content, &track, |row| match row.checked_sub(history_len) {
				Some(row) => main_grid.get(row),
				None => self.scroll.history.get(row),
			});
			// Tracked past `end`, so that a held frame never changes what the
			// live screen keeps.
			let held_row = self.held_row().filter(|_| !alt_at_end);
			track.extend(held_row.map(|row| (row, 0)));
			let images_at = track.len();
			track.extend(
				images
					.iter()
					.map(|&(row, col)| (usize::try_from(row).unwrap_or(0), col)),
			);
			let mut rewrap = reflow::Reflow::new(Rewrapped::new(rows), cols, &mut track, end);
			{
				let _span = tracing::trace_span!("reflow", lines = history_len + main_grid.len(), cols)
					.entered();
				for line in std::mem::take(&mut self.scroll.history)
					.into_lines()
					.chain(main_grid)
				{
					rewrap.push(line);
				}
			}
			let mut out = rewrap.finish();
			for ((row, _), (new, _)) in images.iter_mut().zip(track.drain(images_at..)) {
				if *row >= end as i64 {
					// On the blank rows below the text, as far below it.
					*row += out.len() as i64 - end as i64;
				} else if *row >= 0 {
					*row = new as i64;
				}
			}
			if let Some(old) = held_row
				&& let Some((new, _)) = track.pop()
			{
				self.shift_held(new as i64 - old as i64);
			}
			let main_len = out.len();
			// With no scrollback the reflowed rows all belong to the grid; with
			// one, the row its first cell landed in belongs to the scrollback too
			// when it already holds scrollback text.
			let grid_start = if history_len == 0 {
				0
			} else if track[2].0 >= main_len {
				main_len
			} else {
				track[2].0 + usize::from(track[2].1 > 0)
			};
			let split = main_len.saturating_sub(rows).max(grid_start).min(main_len);
			main_grid = out.grid_from(split);
			let Rewrapped { history, surfaces, bars, .. } = out;
			// The rewrap changes how many lines the scrollback holds, not how
			// many left it before: absolute numbers keep counting from there, so
			// `pushed` never falls below the scrollback's length.
			self.scroll.pushed = self.scroll.pushed - history_len as u64 + history.len() as u64;
			if history_len > 0 && cols != old_cols {
				self.renumber(0);
			}
			self.scroll.history = history;
			self.surface_history_rebuilt(surfaces);
			self.bar_history_rebuilt(bars);
			self.elide_rebuilt(&track[3..covered_base]);
			self.covered_rebuilt(&covered, &track[covered_base..]);
			(main_len, split)
		};
		let main_fitted = Fitted { content_before, content_after: main_len - split };
		// Rewrapped narrower, the scrollback can hold more rows than its cap.
		self.trim_history();
		// The reflow leaves its rows unpadded; the grid's take the full width.
		for line in &mut main_grid {
			line.pad(cols);
		}
		main_grid.resize_with(rows, || Line::blank(cols, Color::Default));
		// Tracked rows count the whole stream, including any rows that just
		// spilled into scrollback. The first retained row is `split`.
		let to_grid_row = |row: usize| row.saturating_sub(split).min(rows - 1);

		// The alternate buffer: fitted, never rewrapped. Rows it loses at the
		// bottom may hold part of an OSC 66 block, which only makes sense
		// whole, so any block reaching them is cleared first.
		let alt_fitted = if main_active {
			Fitted::default()
		} else {
			if self.grid.len() > rows {
				self.clear_multicells_intersecting(rows..self.grid.len(), 0..self.cols, false);
			}
			fit_grid(&mut self.grid, cols, rows)
		};

		// Where the cursor and the savepoints land. On the alternate screen
		// the cursor is only clamped (no rewrap tracked it).
		let mut cursor_row = if main_active {
			to_grid_row(track[1].0)
		} else {
			cursor.0.min(rows - 1)
		};
		let mut cursor_col = track[1].1.min(cols - 1);
		let mut index_after = false;
		if main_active {
			// A cursor that was below the content goes to the first row after
			// the reflowed content; when that is past the bottom of the grid,
			// kitty scrolls one line up to make room for it.
			if content_before > 0 && track[1].0 >= main_len {
				cursor_row = main_fitted.content_after;
				if cursor_row >= rows {
					cursor_row = rows - 1;
					index_after = true;
				}
			}
		} else {
			if alt_fitted.content_before > 0 && cursor.0 >= alt_fitted.content_before {
				cursor_row = alt_fitted.content_after.min(rows - 1);
			}
			cursor_col = cursor.1.min(cols - 1);
		}
		let main_saved_dest = (to_grid_row(track[0].0), track[0].1.min(cols - 1));

		// Once the first grid row (track[2]) spills into history, the extra
		// row below an inline anchor can have scrolled the grid instead of
		// advancing the cursor. Moving up alone would then overshoot.
		if let Some((_, anchored)) = &mut self.tsp.inline_undo
			&& main_len.saturating_sub(rows) > track[2].0
		{
			anchored.can_reclaim = false;
		}
		self.cols = cols;
		self.rows = rows;
		if main_active {
			self.grid = main_grid;
			self.scroll.main_stash = None;
		} else {
			self.scroll.main_stash = Some(main_grid);
		}
		self.cursor.row = cursor_row;
		self.cursor.col = cursor_col;
		self.cursor.wrap_pending = false;
		self.scroll.reached = 0;
		self.vt.saved[0] = self.vt.saved[0].map(|mut saved| {
			saved.cursor.row = main_saved_dest.0;
			saved.cursor.col = main_saved_dest.1;
			saved
		});
		self.vt.saved[1] = self.vt.saved[1].map(|mut saved| {
			saved.cursor.row = alt_saved.map_or_default(|saved| saved.0).min(rows - 1);
			saved.cursor.col = alt_saved.map_or_default(|saved| saved.1).min(cols - 1);
			saved
		});
		self.vt.top = 0;
		self.vt.bottom = rows - 1;
		self.vt.tabs = resized_tabs(&self.vt.tabs, cols, self.config.output_tab_width);
		self.scroll.offset = self.scroll.offset.min(self.scroll.history.len());
		self.scroll.last_visited_prompt = None;
		self.selection = SelectionState::None;
		self.rewrap_pager(cols);

		// Make room for a cursor that ended up past the content by scrolling
		// the top row into the scrollback.
		if index_after {
			self.index_up(0, rows - 1, 1, true);
		}
		// How far the text moved down since the rewrap.
		let mut moved = -i64::from(index_after);
		// A taller window is filled with lines from the scrollback when asked.
		if main_active && self.config.scrollback_fill_enlarged_window {
			let extra = (rows - self.cursor.row).saturating_sub(lines_after_cursor);
			for _ in 0..extra.min(rows - main_fitted.content_after) {
				if !self.pull_down_from_history() {
					break;
				}
				moved += 1;
				self.cursor.row += 1;
				if let Some(saved) = &mut self.vt.saved[0] {
					saved.cursor.row = (saved.cursor.row + 1).min(rows - 1);
				}
			}
		}
		if let Some(shown) = self.scroll.lost_rows {
			let used = reflow::content_rows(self.grid.iter());
			for _ in used..shown.min(rows) {
				if self.marker_ends_history() || !self.pull_down_from_history() {
					break;
				}
				moved += 1;
				self.cursor.row = (self.cursor.row + 1).min(rows - 1);
			}
		}
		// The placements move up with the rows that left the top of the grid;
		// a lost program's stay on their lines both ways.
		let fitted = if main_active { main_fitted } else { alt_fitted };
		let cut = if images.is_empty() {
			fitted.content_before.saturating_sub(fitted.content_after)
		} else {
			0
		};
		self.graphics_on_resize(old_cols, cols, cut);
		if !images.is_empty() {
			let top = split as i64 - moved;
			self
				.gfx
				.main
				.set_rows(images.iter().map(|&(row, _)| (row - top) as i32));
		}

		// Put the prompt back where it was, unreflowed, so it does not flicker
		// before the shell redraws it.
		if !prompt_lines.is_empty() {
			let start = self.cursor.row.saturating_sub(prompt_above_cursor);
			// A prompt clipped at the top is pasted starting at row zero instead.
			self.cursor.row = (start + prompt_above_cursor).min(rows - 1);
			for (offset, line) in prompt_lines.into_iter().enumerate() {
				let Some(row) = self.grid.get_mut(start + offset) else {
					break;
				};
				let mut line = line;
				line.fit(cols);
				*row = line;
			}
		}
		// The alternate screen's rows are numbered from the scrollback's end.
		if alt_at_end && let Some(first) = self.held_first() {
			self.shift_held(self.scroll.pushed as i64 - first as i64);
		}
		self.ahead_resized();
	}

	/// The (row, column) of each image in a lost program's text
	/// ([`Screen::program_lost`]), its rows counted from the start of the
	/// newest `history_len` lines of scrollback; none while it has a program,
	/// which draws its images again.
	fn lost_images(&self, history_len: usize) -> Vec<(i64, usize)> {
		if self.scroll.lost_rows.is_none() {
			return Vec::new();
		}
		self
			.gfx
			.main
			.cells()
			.map(|(row, col)| (history_len as i64 + i64::from(row), usize::try_from(col).unwrap_or(0)))
			.collect()
	}

	/// Takes the rows of the prompt the cursor is on out of the grid, blanking
	/// them, and reports how many of them were above the cursor; nothing
	/// without a
	/// [`Screen::current_prompt`].
	pub(super) fn take_current_prompt(&mut self) -> (Vec<Line>, usize) {
		let Some(first) = self.current_prompt() else {
			return (Vec::new(), 0);
		};
		let mut saved = Vec::with_capacity(self.rows - first);
		let mut above = 0;
		for row in first..self.rows {
			saved.push(self.grid[row].clone());
			self.grid[row] = self.default_line();
			if row <= self.cursor.row {
				// A cell holding a space keeps this row through the reflow:
				// the cursor is on it.
				if let Some(cell) = self.grid[row].cells_mut().first_mut() {
					cell.set_ch(' ');
				}
				if row < self.cursor.row {
					above += 1;
				}
			}
		}
		(saved, above)
	}

	/// The first row of the prompt the cursor is on when the shell redraws
	/// it on a resize: `None` when the shell does not redraw prompts, when
	/// no prompt mark is found above the cursor, or when the search reaches
	/// command output first.
	pub(super) fn current_prompt(&self) -> Option<usize> {
		if !self.prompt_settings().redraws_prompts {
			return None;
		}
		self.prompt_row()
	}

	/// The first row of the prompt the cursor is on: `None` when no prompt
	/// mark is found above the cursor, or when the search reaches command
	/// output first.
	pub(super) fn prompt_row(&self) -> Option<usize> {
		let mut row = self.cursor.row;
		loop {
			match self.grid[row].prompt {
				Prompt::Start | Prompt::Secondary => return Some(row),
				Prompt::Output => return None,
				Prompt::None => {},
			}
			row = row.checked_sub(1)?;
		}
	}

	/// Whether the shell sits at a prompt it redraws when told a new size
	/// (shell integration, main screen): [`Screen::resize`] keeps the
	/// prompt's rows out of the reflow for it. A redraw written for one
	/// width that lands on a screen of another leaves a copy of the prompt
	/// behind, so views resizing continuously tell such a shell only the
	/// size they settle on ([`crate::Terminal::reflow_pixels`]).
	#[must_use]
	pub fn redraws_prompt(&self) -> bool {
		!self.alt_screen() && self.current_prompt().is_some()
	}

	/// Whether the shell waits at its prompt for input: the cursor shows on
	/// the main screen inside a prompt shell integration marked (what
	/// `paste_actions quote-urls-at-prompt` asks).
	#[must_use]
	pub fn at_prompt(&self) -> bool {
		self.modes.show_cursor && !self.alt_screen() && self.prompt_row().is_some()
	}

	/// Whether shell integration reported that the current prompt is fully
	/// drawn (OSC 133;B). Unlike `at_prompt`, a partially drawn prompt is
	/// not ready for automatic command submission.
	#[must_use]
	pub fn shell_prompt_ready(&self) -> bool {
		self.shell.prompt_input.is_some() && self.at_prompt() && !self.shell.command_running
	}

	/// Whether the shell owes a redraw of its prompt: a resize kept the
	/// prompt the cursor was on out of the reflow for it to draw again at the
	/// new width ([`Screen::resize`]), and it has not completed one
	/// (`OSC 133;B`) or started a command since. Hosts that hold a size back
	/// from the shell ([`crate::Terminal::reflow_pixels`]) owe it until they
	/// tell it.
	#[must_use]
	pub const fn prompt_redraw_pending(&self) -> bool {
		self.shell.prompt_redraw
	}

	/// Where the shell's input line starts in the viewport (row, column):
	/// the cursor's position at the `OSC 133;B` that completed the prompt
	/// the cursor is on, moved with that prompt's rows. `None` without one,
	/// while a command runs, in the alternate screen and when it lies
	/// outside the viewport. Unlike [`Screen::shell_prompt_ready`] a hidden
	/// cursor (a shell redrawing its line) still counts.
	#[must_use]
	pub fn input_start(&self) -> Option<(u16, u16)> {
		let (below, col) = self.shell.prompt_input?;
		if self.alt_screen() || self.shell.command_running || col >= self.cols {
			return None;
		}
		let row = self.prompt_row()? + below + self.scroll.offset;
		(row < self.rows).then_some((row as u16, col as u16))
	}

	/// Tracks the start and end stream indices of multi-row lens blocks
	/// across a full rewrap so their `covered_rows` spans follow line wraps.
	fn covered_track(
		&self,
		history_len: usize,
		main_grid: &VecDeque<Line>,
		track: &mut Vec<(usize, usize)>,
	) -> Vec<crate::surface::SurfaceId> {
		if !self
			.tsp
			.surfaces
			.list
			.iter()
			.any(|s| s.mode == crate::surface::SurfaceMode::Block && s.covered_rows > 1)
		{
			return Vec::new();
		}
		let oldest = self.scroll.pushed - history_len as u64;
		let total = history_len + main_grid.len();
		let mut tracked = Vec::new();
		for surface in &self.tsp.surfaces.list {
			if surface.mode != crate::surface::SurfaceMode::Block || surface.covered_rows <= 1 {
				continue;
			}
			let start = if let Some(row) = main_grid
				.iter()
				.position(|l| l.surface == Some(surface.key))
			{
				history_len + row
			} else if let Some(&(abs, _)) = self.tsp.anchors.iter().rfind(|(_, k)| *k == surface.key) {
				let Some(idx) = abs
					.checked_sub(oldest)
					.and_then(|d| usize::try_from(d).ok())
				else {
					continue;
				};
				idx
			} else {
				continue;
			};
			if start >= total {
				continue;
			}
			let end = start.saturating_add(surface.covered_rows).min(total);
			track.push((start, 0));
			track.push((end, 0));
			tracked.push(surface.key);
		}
		tracked
	}

	/// Updates tracked multi-row lens block `covered_rows` from the rewritten
	/// reflow positions.
	fn covered_rebuilt(&mut self, keys: &[crate::surface::SurfaceId], points: &[(usize, usize)]) {
		for (i, &key) in keys.iter().enumerate() {
			let (Some(&(start, _)), Some(&(end, _))) = (points.get(i * 2), points.get(i * 2 + 1))
			else {
				break;
			};
			if let Some(surface) = self.tsp.surfaces.get_mut(key) {
				surface.covered_rows = end.saturating_sub(start).max(1);
			}
		}
	}
}
