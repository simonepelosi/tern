//! Laying the content out (rows, surface blocks and the prompt bars' gaps,
//! [`Spans`]) and keeping the scroll position across layouts.

use super::*;

impl Grid {
	/// Whether the last [`Grid::draw`] laid the content out from the
	/// surface blocks' and the dock's last committed heights: false asks
	/// the host for another draw once the frame's layout has moved them.
	pub fn laid_out(&self, ui: &Document) -> bool {
		if self.surfaces.blocks.is_empty() {
			return true;
		}
		if !ui.node(self.root).layout().has_box {
			return false;
		}
		let held = |el: NodeId, h: f32| (ui.box_size(el).h - h).abs() < 0.01;
		let dock = ui.box_size(self.dock.el).h;
		!self.view.stale
			&& self
				.surfaces
				.anchors
				.iter()
				.filter_map(|&(_, key)| self.surfaces.blocks.iter().find(|b| b.key == key))
				.all(|b| held(b.el, b.height))
			&& self
				.dock
				.docked
				.is_none_or(|d| held(self.dock.el, d.h) && !d.moved(self.docked_for(ui, dock)))
			&& self.anchor_held(ui)
			&& self.seat_held(ui)
	}

	/// Whether the line the viewport's top is held on is where the last
	/// draw placed it (clamped or not): content settling above it inside its
	/// block can move it without changing the block's height.
	pub(super) fn anchor_held(&self, ui: &Document) -> bool {
		let Some(hold) = self.view.spot.filter(|_| !self.view.pos.follow) else {
			return true;
		};
		// A replacement document can be exactly as tall as the old one.
		// Its missing anchor still needs a draw to restore tail following.
		ui.scroll_anchor(hold.el)
			.is_some_and(|y| (f64::from(y) - hold.at).abs() < 0.5)
	}

	/// Measures the surface blocks and the dock, lays the content out and
	/// settles the scroll position: tail-locked at the end, else on the line
	/// held inside the top block ([`Hold`]), which the engine keeps on the
	/// same content as it settles.
	///
	/// Sizes are read as last laid out, and may be passing (style or layout
	/// pending, a view remounting): the clamp to the content may cut the
	/// line's place short. The hold stays as it is, only where it was placed
	/// recorded; only the user's scrolling moves it. A view without one takes
	/// it here once it reads in a block on a current layout, unclamped. A
	/// hold the engine let go (another document in the block) follows the
	/// end.
	pub(super) fn lay_out(&mut self, ui: &mut Document, term: &mut Terminal, m: Metrics) {
		let screen = term.screen();
		let was_pixels = self.view.pixels;
		self.view.pixels = self.options.smooth_scroll && !screen.alt_screen();
		let was_on_foot = std::mem::take(&mut self.view.on_foot);
		if screen.alt_screen() {
			self.scrolling.motion.clear();
		}
		let rows = i64::from(screen.rows());
		let history = screen.history_len();
		let offset = screen.display_offset();
		// A live or hibernated inline surface owns the pane: its anchor
		// starts the content, and no scrollback, shell row or older block
		// shows around it.
		let owner = screen.owning_anchor();
		if self.chat_transition(screen) {
			if !self.view.pos.follow && self.view.resume.is_none() {
				self.view.resume = Some(Resume::FromEnd(self.tail() - self.view.scroll));
			}
			self.view.spot = None;
			self.view.scrolled = None;
		} else if let Some(Resume::Item { main, .. }) = self.view.resume
			&& !ui.contains(main)
		{
			// The user switched documents before the new one was laid out.
			self.view.resume = None;
		}
		self.view.asleep = owner.and_then(|(_, key)| {
			screen
				.surfaces()
				.get(key)
				.filter(|s| s.chat())
				.map(stencil_term::Surface::is_hibernated)
		});
		self.surfaces.anchors = if screen.alt_screen() {
			Vec::new()
		} else {
			owner.map_or_else(|| screen.anchors(), |a| vec![a])
		};
		let row_h = f64::from(m.h);
		let rows_h = segments::rows(rows) * row_h;
		let foot = f64::from(ui.box_size(self.root).h - self.cut(ui) - 2.0 * self.options.padding.y);
		// The foot slides over rows; a full screen is just cut there.
		let covered = self.sizing.covered && !screen.alt_screen() && foot < rows_h;
		let has_box = ui.node(self.root).layout().has_box;
		self.view.stale = !self.surfaces.blocks.is_empty() && (ui.needs_flush() || !has_box);
		let next = &mut self.view.spans.next;
		next.clear();
		next.extend(self.surfaces.anchors.iter().map(|&(row, key)| {
			let h = self
				.surfaces
				.blocks
				.iter_mut()
				.find(|b| b.key == key)
				.map_or_default(|b| {
					b.height = ui.box_size(b.el).h;
					b.height
				});
			let covered = screen
				.surfaces()
				.get(key)
				.map_or(1, |s| i64::try_from(s.covered_rows().max(1)).unwrap_or(1));
			Span { row, rows: covered, h: f64::from(h).max(row_h) }
		}));
		let used = || i64::from(screen.used_rows());
		let cleared = owner.is_none() && screen.cleared();
		let first = owner.map_or_else(|| -i64::try_from(history).unwrap_or(i64::MAX), |(row, _)| row);
		// Prompt bars: a row's height above their rows, on the main screen.
		let regapped = self.view.spans.sync(
			screen,
			!(screen.alt_screen() || owner.is_some()),
			row_h,
			first,
			cleared,
		);
		// A block or a bar on the screen ends the content at the rows in use,
		// so the transcript isn't followed by a screenful of blank rows (which
		// would push its top out of view). A cleared screen keeps all of them
		// below its top row, which the tail pins to the view's top: the blank
		// rows, not that row, go out of view under what blocks and bars add.
		let end = if let Some((row, _)) = owner {
			row + 1
		} else if !cleared
			&& (self.view.spans.next.iter().any(|s| s.row + s.rows > 0) || self.view.spans.grid_bar)
		{
			used()
		} else {
			rows
		};
		let dock = if self.surfaces.blocks.is_empty() {
			0.0
		} else {
			ui.box_size(self.dock.el).h
		};
		// What ends above the dock takes its height itself: a custom property
		// on `.tv` would restyle every surface block whenever the dock grows.
		// While the grid itself has no box (a hidden tab returning before its
		// first layout), `floor` and `slot` both read unboxed; keep the
		// last valid dock styles instead of clobbering them and restarting
		// `rise`.
		if has_box || self.dock.docked.is_none() {
			let docked = self.docked_for(ui, dock);
			if self.dock.docked != Some(docked) {
				self.dock_styles(ui, docked);
				self.dock.docked = Some(docked);
			}
		}
		// The live bar stays in sight while its prompt is up; its command's
		// output may scroll it away.
		self.view.pin = if cleared {
			Some(0)
		} else {
			self.view.spans.live().filter(|_| screen.prompt_bar_up())
		};
		// Scrolled out of the viewport, the cursor is at most on the last
		// row in use.
		self.view.cursor_at = screen.cursor_cell().map_or_else(
			|| {
				if owner.is_none() && !screen.alt_screen() {
					screen.cursor_cell_range().0
				} else {
					end.min(used()) - 1
				}
			},
			|(row, _)| i64::from(row) - i64::try_from(offset).unwrap_or(0),
		);
		// Under a sliding foot the last row in use stays in sight. The blank
		// rows below it go first: nothing moves until the foot reaches it.
		if covered && owner.is_none() {
			self.view.cursor_at = used() - 1;
			if end == rows {
				self.view.pin = Some(0);
			}
		}
		let spans = &mut self.view.spans;
		if regapped
			|| spans.blocks != spans.next
			|| (self.view.layout.row_h, self.view.layout.first, self.view.layout.end)
				!= (row_h, first, end)
		{
			std::mem::swap(&mut spans.blocks, &mut spans.next);
			self.view.layout = Layout::new(row_h, first, end, &spans.blocks, &spans.gaps);
		}
		// The dock sits on the pane's bottom edge, not on its last whole row:
		// ending at the rows instead would leave a gap above the dock that
		// grows with the pane's height and snaps shut a row at a time, the
		// tail-locked content lurching against a dock gliding with the edge.
		// A foot that slides over the rows ends them too.
		let floor = if dock > 0.0 || covered { foot } else { rows_h };
		// Seated over a slot, the dock reserves no room at the bottom.
		let seated = if has_box {
			self.slotted(ui).is_some()
		} else {
			self.dock.seat.is_some()
		};
		let reserved = if seated { 0.0 } else { dock };
		self.view.view_h = (floor - f64::from(reserved)).max(row_h);
		let back = i64::try_from(offset).unwrap_or(0);
		if !self.view.layout.segmented() && !self.view.pixels && !covered {
			self.view.pos = Pos { lead: 0, px: 0.0, follow: offset == 0 };
			self.view.scroll = self.view.layout.y(-back);
			self.view.spot = None;
			self.layout_blocks(ui, term.screen());
			return;
		}
		// Someone else moved the terminal's view (find, keys): take its row.
		// Output moves it back by the lines it pushed, keeping the text.
		if let Some(was) = self.view.scrolled
			&& moved_by_other(was, (offset, screen.lines_pushed()))
		{
			self.view.pos = Pos { lead: 0, px: 0.0, follow: offset == 0 };
			self.view.spot = None;
			self.scrolling.motion.clear();
			// Long output leaving the scrollback or folding moves the view by
			// other than the lines it pushed, too: a glide to a prompt goes on
			// from there. One whose prompt went ends at its next step.
			match &mut self.scrolling.glide {
				Some(Glide { from, aim: Aim::Prompt { generation, .. }, .. })
					if *generation != screen.history_generation() =>
				{
					*from = self.view.layout.y(-back);
				},
				glide => *glide = None,
			}
		}
		let mut top = self.view.pos.lead - back;
		if !self.view.pos.follow
			&& let Some(hold) = &mut self.view.spot
			&& let Some(&(row, _)) = self.surfaces.anchors.iter().find(|&&(_, k)| k == hold.key)
		{
			// The view stays in its block wherever the block's row went:
			// output scrolling the live screen moves it up a row per line
			// while the display offset stays at the live end. The line is
			// where the layout as flushed left it.
			top = row;
			if let Some(y) = ui.scroll_anchor(hold.el) {
				self.view.pos.px = f64::from(y);
				hold.at = self.view.pos.px;
			} else if has_box && !self.view.stale {
				// Everything it held went: another document shows there.
				self.view.pos.follow = true;
			}
		}
		let mut awaiting_item = false;
		let s = if self.view.pos.follow {
			self.view.clamped = false;
			self.tail()
		} else if let Some(resume) = self.view.resume {
			let tail = self.tail();
			let want = match resume {
				Resume::FromEnd(gap) => tail - gap,
				Resume::Item { main, index, mut offset, within } => {
					if let Some(anchor) = within {
						if let Some(el) = ui
							.item_element(main, index)
							.filter(|&el| ui.node(el).layout().has_box)
						{
							if let Ok(parts) = ui.query_all_in(el, anchor.selector)
								&& let Some(&part) = parts.get(anchor.index)
							{
								offset = ui.offset_in(part, el)[1] + anchor.offset;
							}
						} else {
							awaiting_item = true;
						}
					}
					let origin = ui
						.parent(main)
						.map_or_default(|block| ui.offset_in(main, block)[1]);
					f64::from(
						origin + ui.node(main).layout().border.top + ui.item_top(main, index) + offset,
					)
				},
			};
			self.view.clamped = false;
			want.clamp(0.0, tail)
		} else {
			let want = self.view.layout.y(top) + self.view.pos.px;
			let max = self.view.layout.max_scroll(self.view.view_h);
			self.view.clamped = !(0.0..=max).contains(&want);
			want.clamp(0.0, max)
		};
		let s = if was_pixels && !self.view.pixels {
			self.view.layout.snap(s).0
		} else {
			s
		};
		self.settle(term, s);
		if self.view.pos.follow || !(self.view.stale || awaiting_item) {
			self.view.resume = None;
		}
		if self.view.pos.follow && owner.is_none() {
			let last = Some(self.view.cursor_at);
			if covered {
				self.view.on_foot = s > self.view.layout.tail(rows_h, self.view.pin, last);
			} else if was_on_foot && !self.sizing.covered {
				// The foot rests, and the terminal took the rows that fit: less
				// than one is left between the last row in use and the foot. A
				// finger may hold the band meanwhile.
				let used = i64::from(term.screen().used_rows());
				let left = foot - (self.view.layout.y(used - 1) + row_h - s);
				if (0.0..row_h).contains(&left) && self.scrolling.band.over == 0.0 {
					wheel::spring_from(ui, self, left as f32);
				}
			}
		}
		if self.view.pos.follow {
			self.view.spot = None;
			self.let_go(ui, None);
		} else if self.view.spot.is_none()
			&& !awaiting_item
			&& !self.view.clamped
			&& !self.view.stale
			&& ui.node(self.root).layout().has_box
		{
			// A grid out of the render tree (a hidden tab's pane, drawn for
			// its thumbnails) has nothing laid out to anchor on, and a
			// clamped one would anchor on where the content ended for now.
			self.view.spot = self.hold(ui);
		}
		self.layout_blocks(ui, term.screen());
	}

	/// Lets go of the lines held on every block but `except`'s element.
	fn let_go(&self, ui: &mut Document, except: Option<NodeId>) {
		for block in self.surfaces.blocks.iter().filter(|b| Some(b.el) != except) {
			ui.set_scroll_anchor(block.el, None);
		}
	}

	/// The tail-locked scroll position: the content's end at the viewport's
	/// bottom, or higher when that would hide a cleared screen's top row or
	/// the live prompt's bar, but not the cursor.
	pub(super) fn tail(&self) -> f64 {
		self
			.view
			.layout
			.tail(self.view.view_h, self.view.pin, Some(self.view.cursor_at))
	}

	/// Makes content y `s` the viewport's top: moves `term`'s display offset
	/// so its visible rows start at the first grid row the viewport shows,
	/// and keeps the position relative to it.
	pub(super) fn settle(&mut self, term: &mut Terminal, s: f64) {
		let (top, px) = self.view.layout.at(s);
		let first_row = match self.view.layout.block(top) {
			Some(b) => top + b.rows,
			None => top,
		};
		let screen = term.screen();
		let (history, pushed) = (screen.history_len(), screen.lines_pushed());
		let want = (-first_row).clamp(0, i64::try_from(history).unwrap_or(i64::MAX));
		let offset = i64::try_from(screen.display_offset()).unwrap_or(0);
		if want != offset {
			term.scroll(i32::try_from(want - offset).unwrap_or(0));
		}
		self.view.pos.lead = top + want;
		self.view.pos.px = px;
		self.view.scroll = s;
		self.view.scrolled = Some((usize::try_from(want).unwrap_or(0), pushed));
	}

	/// Holds the viewport's top where it is now: a line on what lies there
	/// inside the block it falls in ([`Hold`]), the lines on other blocks
	/// let go; `None` on a grid row or a gap.
	pub(super) fn hold(&self, ui: &mut Document) -> Option<Hold> {
		let (row, into) = self.view.layout.at(self.view.scroll);
		let hold = self
			.surfaces
			.anchors
			.iter()
			.find(|&&(r, _)| r == row)
			.and_then(|&(_, key)| self.surfaces.blocks.iter().find(|b| b.key == key))
			.map(|b| Hold { key: b.key, el: b.el, at: into });
		self.let_go(ui, hold.map(|h| h.el));
		if let Some(h) = hold {
			ui.set_scroll_anchor(h.el, Some(h.at as f32));
		}
		hold
	}
}

impl Spans {
	/// Brings the gaps up to date with the prompt bars of `screen`, none
	/// unless `barred` (not on the alternate screen, nor under a surface
	/// owning the pane), for rows of `row_h` px from `first`; whether they
	/// changed.
	///
	/// A bar's gap is a row; a spaced one adds a blank row above it when
	/// something is above (not at the content's top, not on a cleared
	/// screen's first row). A collapsed bar has none.
	fn sync(
		&mut self,
		screen: &stencil_term::Screen,
		barred: bool,
		row_h: f64,
		first: i64,
		cleared: bool,
	) -> bool {
		let gap = |row: i64, spaced: bool| {
			let above = row > first && !(cleared && row == 0);
			let rows = if spaced && above { 2.0 } else { 1.0 };
			Span { row, rows: 1, h: rows * row_h }
		};
		let mut changed = false;
		let history = barred.then(|| (screen.history_bars_stamp(), first, row_h));
		if self.history != history {
			self.history = history;
			self.gaps.clear();
			self.live = None;
			if barred {
				for (row, bar) in screen.history_bars() {
					if bar.live() && self.live.is_none() {
						self.live = Some(row);
					}
					if bar.state != BarState::Collapsed {
						self.gaps.push(gap(row, bar.bar.spaced));
					}
				}
			}
			self.past = self.gaps.len();
			changed = true;
		}
		self.grid.clear();
		self.grid_live = None;
		self.grid_bar = false;
		if barred {
			for (row, bar) in screen.grid_bars() {
				self.grid_bar = true;
				if bar.live() && self.grid_live.is_none() {
					self.grid_live = Some(row);
				}
				if bar.state != BarState::Collapsed {
					self.grid.push(gap(row, bar.bar.spaced));
				}
			}
		}
		if self.gaps[self.past..] != self.grid {
			self.gaps.truncate(self.past);
			self.gaps.extend_from_slice(&self.grid);
			changed = true;
		}
		changed
	}

	/// The range row of the live bar: the scrollback's before the grid's.
	fn live(&self) -> Option<i64> {
		self.live.or(self.grid_live)
	}
}
