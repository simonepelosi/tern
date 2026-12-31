//! Moving the view: to a position, the live end, prompts, marks and replies,
//! and revealing what is out of view.

use super::*;

impl Grid {
	/// Whether the view keeps to the content's end (tail-locked): false
	/// once scrolled back from it, until it comes back.
	pub const fn follows(&self) -> bool {
		self.view.pos.follow
	}

	/// A chat is replacing its frozen document with a live one or vice
	/// versa. Ordinary document switches do not transfer the reading position.
	pub fn chat_transition(&self, screen: &stencil_term::Screen) -> bool {
		self.view.asleep.is_some_and(|asleep| {
			screen
				.surfaces()
				.active_inline()
				.is_some_and(|s| s.chat() && s.is_hibernated() != asleep)
		})
	}

	/// On wake, hold the same line in a matching virtual item of the new
	/// owner instead of keeping the distance from the end.
	pub const fn resume_item(
		&mut self,
		main: NodeId,
		index: usize,
		offset: f32,
		within: Option<ItemAnchor>,
	) {
		self.view.spot = None;
		self.view.resume = Some(Resume::Item { main, index, offset, within });
	}

	/// Scrolls the view to content y `s` (clamped) as the user asked,
	/// ending any glide: tail-locked when it reaches the end.
	pub(super) fn scroll_to(&mut self, ui: &mut Document, term: &mut Terminal, s: f64) {
		self.scrolling.glide = None;
		self.scrolling.motion.clear();
		self.place(ui, term, s);
	}

	/// Lets go of the content's end with the view where it is, for a fold the
	/// user opens in a block: what they opened grows below what shows, as if
	/// they had scrolled there. Wheel travel and glides under way end. A view
	/// already scrolled back keeps its hold. [`Grid::follow_at_end`] is due
	/// once the fold has settled.
	pub fn hold_place(&mut self, ui: &mut Document) {
		self.scrolling.glide = None;
		self.scrolling.motion.clear();
		self.fingers.coast = None;
		if !self.view.pos.follow {
			return;
		}
		self.view.pos.follow = false;
		// Without a box there is nothing to hold on: the next layout takes it.
		if ui.node(self.root).layout().has_box {
			self.view.spot = self.hold(ui);
		}
	}

	/// Follows the content's end again when the view shows it, as scrolling
	/// there does, once a fold the user flipped has settled; draws when it
	/// does.
	pub fn follow_at_end(&mut self, ui: &mut Document, term: &mut Terminal) {
		if !self.view.pos.follow && self.view.scroll >= self.tail() - 0.5 {
			self.view.pos.follow = true;
			self.draw(ui, term);
		}
	}

	/// Makes content y `s` (clamped) the viewport's top and draws:
	/// tail-locked when it reaches the end.
	///
	/// `s` is read off the view as last drawn. While content has moved
	/// under that view's held line since (a layout flushed but not drawn on,
	/// as a program's output read between two frames leaves it), the line
	/// moves by the scroll from where it is now: one taken at `s` would sit
	/// on whatever slid under that place, and the draw would keep the
	/// content's move instead of holding the view through it.
	fn place(&mut self, ui: &mut Document, term: &mut Terminal, s: f64) {
		self.view.resume = None;
		let tail = self.tail();
		let s = s.clamp(0.0, tail);
		// A clamped view's line holds content below the view, not at it.
		let moved = self
			.view
			.spot
			.filter(|_| !self.view.clamped && !self.anchor_held(ui))
			.and_then(|h| Some((h.key, f64::from(ui.scroll_anchor(h.el)?) + (s - self.view.scroll))));
		self.view.pos.follow = s >= tail - 0.5;
		self.settle(term, s);
		self.view.spot = self.hold(ui);
		if let Some(hold) = &mut self.view.spot
			&& let Some((key, y)) = moved
			&& hold.key == key
		{
			hold.at = y;
			ui.set_scroll_anchor(hold.el, Some(y as f32));
		}
		self.show_bar(ui);
		self.draw(ui, term);
	}

	/// Scrolls `lines` rows back into the scrollback (negative: towards the
	/// end), a surface block counting by the pixel.
	pub fn scroll_by(&mut self, ui: &mut Document, term: &mut Terminal, lines: i32) {
		self.scrolling.glide = None;
		self.scrolling.motion.clear();
		if self.view.layout.segmented() || self.view.pixels {
			let s = f64::from(lines).mul_add(-self.view.layout.row_h, self.view.scroll);
			let (s, _) = self.view.layout.snap(s);
			self.scroll_to(ui, term, s);
		} else {
			term.scroll(lines);
			self.draw(ui, term);
		}
	}

	/// Back to the live end as a finger's tap on the back pill goes: a
	/// chat's view eases there (the wheel's glide, following output that
	/// arrives on the way) unless smooth scrolling is off; elsewhere it
	/// jumps ([`Grid::scroll_to_end`]).
	pub fn glide_to_end(&mut self, ui: &mut Document, term: &mut Terminal) {
		if !self.view.layout.segmented() || !self.options.smooth_scroll {
			self.scroll_to_end(ui, term);
			return;
		}
		self.scrolling.glide = None;
		self.scrolling.motion.clear();
		// A flick still coasting would scroll back and drop the glide.
		self.fingers.coast = None;
		let end = self.tail();
		self
			.scrolling
			.motion
			.push(end - self.view.scroll, ui.now, self.view.scroll, end);
		self.scrolling.wheel_end = true;
		self.show_bar(ui);
	}

	/// Back to the live end, tail-locked.
	pub fn scroll_to_end(&mut self, ui: &mut Document, term: &mut Terminal) {
		self.scrolling.glide = None;
		self.scrolling.motion.clear();
		self.follow();
		term.scroll(i32::MIN);
		self.draw(ui, term);
	}

	/// Scrolls the view `delta` prompts (shell integration marks): back for
	/// a negative `delta`, on for a positive one, to the last visited prompt
	/// for 0 ([`stencil_term::Screen::scroll_to_prompt`]). The view's own
	/// position moves with the terminal's, so a smooth or segmented view
	/// keeps the prompt at its top rather than settling back. Returns whether
	/// the view moved.
	pub fn scroll_to_prompt(&mut self, ui: &mut Document, term: &mut Terminal, delta: i32) -> bool {
		let screen = term.screen_mut();
		if !screen.scroll_to_prompt(delta) {
			return false;
		}
		let row = -i64::try_from(screen.display_offset()).unwrap_or(0);
		self.scrolling.glide = None;
		self.scrolling.motion.clear();
		if self.view.layout.segmented() || self.view.pixels {
			let (to, _) = self.view.layout.snap(self.view.layout.y(row));
			self.scroll_to(ui, term, to);
		} else {
			self.draw(ui, term);
		}
		true
	}

	/// Folds or unfolds the output of the command in view its block's Fold
	/// button would ([`Options::command_blocks`]), else the long command
	/// output nearest the view ([`stencil_term::Screen::toggle_fold_in_view`]);
	/// false when there is none.
	pub fn toggle_fold(&mut self, ui: &mut Document, term: &mut Terminal) -> bool {
		if self.fold_command(ui, term) {
			return true;
		}
		if !term.screen_mut().toggle_fold_in_view() {
			return false;
		}
		self.draw(ui, term);
		true
	}

	/// Tail-locks the view from the next layout on, ending a flick's coast.
	pub(super) fn follow(&mut self) {
		self.scrolling.motion.clear();
		self.scrolling.glide = None;
		self.fingers.coast = None;
		self.view.pos.follow = true;
		self.view.spot = None;
	}

	/// Scrolls the focused field's caret in a block ([`Grid::set_caret`])
	/// into view by as little as it takes, while it is out of view.
	pub(super) fn reveal_field(&mut self, ui: &mut Document, term: &mut Terminal) {
		let Some(caret) = self.editor.placement.field.filter(|&c| ui.contains(c)) else {
			return;
		};
		let Some((key, el)) = self
			.surfaces
			.blocks
			.iter()
			.find(|b| ui.ancestors(caret).any(|a| a == b.el))
			.map(|b| (b.key, b.el))
		else {
			return;
		};
		let Some(y) = self.block_y(key) else {
			return;
		};
		// In the block's own px, whatever scales the pane.
		let zoom = self.zoom(ui);
		let (at, origin) = (ui.rect(caret).raw(), ui.rect(el).raw());
		let (top, h) = ((at.y - origin.y) / zoom, at.h / zoom);
		let caret_y = y + f64::from(top);
		if caret_y >= self.view.scroll
			&& caret_y + f64::from(h) <= self.view.scroll + self.view.view_h
		{
			return;
		}
		self.reveal(ui, term, Target::Block { key, top, h }, Align::Nearest);
	}

	/// Scrolls `target` into view, placed by `align`.
	pub fn reveal(&mut self, ui: &mut Document, term: &mut Terminal, target: Target, align: Align) {
		self.scrolling.glide = None;
		self.scrolling.motion.clear();
		let (top, h) = match target {
			Target::Row(row) => (self.view.layout.y(row), self.view.layout.row_h),
			Target::Block { key, top, h } => {
				let Some(y) = self.block_y(key) else {
					return;
				};
				(y + f64::from(top), f64::from(h))
			},
		};
		let (s, view) = (self.view.scroll, self.view.view_h);
		let shows = top >= s && top + h <= s + view;
		let to = match align {
			Align::Start => top,
			Align::End => top + h - view,
			Align::Nearest | Align::Third if shows => s,
			Align::Nearest if top < s => top,
			Align::Nearest => top + h - view,
			Align::Third => top - (view / 3.0).floor(),
		};
		if self.view.layout.segmented() || self.view.pixels {
			let (to, _) = self.view.layout.snap(to);
			self.scroll_to(ui, term, to);
			return;
		}
		let (row, _) = self.view.layout.at(to.max(0.0));
		let screen = term.screen();
		let want = (-row).clamp(0, i64::try_from(screen.history_len()).unwrap_or(i64::MAX));
		let offset = i64::try_from(screen.display_offset()).unwrap_or(0);
		if want != offset {
			term.scroll(i32::try_from(want - offset).unwrap_or(0));
		}
		self.draw(ui, term);
	}

	/// The content y of surface `key`'s block, while it is laid out.
	pub(super) fn block_y(&self, key: SurfaceId) -> Option<f64> {
		let &(row, _) = self.surfaces.anchors.iter().find(|(_, k)| *k == key)?;
		Some(self.view.layout.y(row))
	}

	/// Where the view glides to for mark `index` of surface `key`'s block,
	/// or with `reply` for the reply after it (the child of the block's
	/// view after the mark's: [`Grid::scroll_to_reply`]); content y,
	/// snapped and clamped, while they exist.
	pub(super) fn mark_scroll(&self, key: SurfaceId, index: usize, reply: bool) -> Option<f64> {
		let block = self.surfaces.blocks.iter().find(|b| b.key == key)?;
		let mark = block.marks.get(index)?;
		let at = f64::from(if reply { mark.reply? } else { mark.top });
		let top = self.block_y(key)? + at - MARK_LEAD;
		Some(self.view.layout.snap(top.clamp(0.0, self.tail())).0)
	}

	/// Where a glide to `aim` lands in the content as last laid out (content
	/// y, snapped and clamped); `None` once `aim` is gone or not laid out.
	fn aim_scroll(&self, screen: &stencil_term::Screen, aim: Aim) -> Option<f64> {
		let layout = &self.view.layout;
		match aim {
			Aim::Mark { key, index, reply } => layout
				.segmented()
				.then(|| self.mark_scroll(key, index, reply))
				.flatten(),
			Aim::Prompt { line, generation, cols } => {
				let row = line.wrapping_sub(screen.lines_pushed()).cast_signed();
				// Older lines put above renumber the prompt, and its number may
				// be another prompt's now; a fold below it leaves it.
				let there = cols == screen.cols()
					&& screen.history_numbered_below(generation, line + 1)
					&& row >= layout.first
					&& screen.prompt_rows(row..row + 1).next().is_some();
				there.then(|| layout.snap(layout.y(row).clamp(0.0, self.tail())).0)
			},
		}
	}

	/// Draws unless no line went into the scrollback since the view was last
	/// settled: the layout has every row where it was before them.
	fn catch_up(&mut self, ui: &mut Document, term: &mut Terminal) {
		let pushed = term.screen().lines_pushed();
		if self.view.scrolled.is_none_or(|(_, drawn)| drawn != pushed) {
			self.draw(ui, term);
		}
	}

	/// Glides the view to the prompt on absolute line `line`, or jumps there
	/// where the view scrolls by whole rows. It heads for the line, not over
	/// a distance: output arriving before or during the glide, also at the
	/// live end, which the view follows until it leaves, doesn't move where
	/// it lands.
	pub(super) fn glide_to_prompt(&mut self, ui: &mut Document, term: &mut Terminal, line: u64) {
		self.scrolling.glide = None;
		self.scrolling.motion.clear();
		// A flick still coasting would scroll on and drop the glide.
		self.fingers.coast = None;
		// `line` is numbered as of now: drawing may settle a rewrap.
		let screen = term.screen();
		let (generation, cols) = (screen.history_generation(), screen.cols());
		self.catch_up(ui, term);
		let screen = term.screen();
		let Some(to) = self.aim_scroll(screen, Aim::Prompt { line, generation, cols }) else {
			return;
		};
		let aim = Aim::Prompt { line, generation: screen.history_generation(), cols };
		if !self.view.pixels || (to - self.view.scroll).abs() < 1.0 {
			self.scroll_to(ui, term, to);
			return;
		}
		self.scrolling.glide = Some(Glide { from: self.view.scroll, aim, start: ui.now });
		self.show_bar(ui);
	}

	/// Glides the view to mark `index` of surface `key`'s block (a tick
	/// pressed), or with `reply` to the reply after it.
	pub(super) fn glide_to(
		&mut self,
		ui: &mut Document,
		term: &mut Terminal,
		key: SurfaceId,
		index: usize,
		reply: bool,
	) {
		self.scrolling.motion.clear();
		let Some(to) = self.mark_scroll(key, index, reply) else {
			return;
		};
		if !self.view.layout.segmented() || (to - self.view.scroll).abs() < 1.0 {
			self.scroll_to(ui, term, to);
			return;
		}
		let aim = Aim::Mark { key, index, reply };
		self.scrolling.glide = Some(Glide { from: self.view.scroll, aim, start: ui.now });
		self.show_bar(ui);
	}

	/// Glides the view to the start of the reply above its top: of the
	/// children of a block's view that follow a mark ([`Grid::set_marks`]:
	/// a chat's prompts), the nearest starting above the view's top. A long
	/// reply read from its end goes back to its start, then on to the one
	/// before (from where a glide under way lands, so presses in a row
	/// step back reply by reply). False when no reply starts above it.
	pub fn scroll_to_reply(&mut self, ui: &mut Document, term: &mut Terminal) -> bool {
		let from = self
			.scrolling
			.glide
			.and_then(|g| self.aim_scroll(term.screen(), g.aim))
			.unwrap_or(self.view.scroll);
		let mut found: Option<(f64, SurfaceId, usize)> = None;
		for block in &self.surfaces.blocks {
			for index in 0..block.marks.len() {
				let Some(to) = self.mark_scroll(block.key, index, true) else {
					continue;
				};
				if to < from - 0.5 && found.is_none_or(|(best, ..)| to > best) {
					found = Some((to, block.key, index));
				}
			}
		}
		let Some((_, key, index)) = found else {
			return false;
		};
		self.glide_to(ui, term, key, index, true);
		true
	}

	/// One frame of the glide: eases toward its aim (found again, so it
	/// follows the content settling on the way) and lands on it at the
	/// end. An aim or layout gone ends it where it is.
	pub(super) fn step_glide(&mut self, ui: &mut Document, term: &mut Terminal) {
		if matches!(self.scrolling.glide, Some(Glide { aim: Aim::Prompt { .. }, .. })) {
			self.catch_up(ui, term);
		}
		let Some(glide) = self.scrolling.glide else {
			return;
		};
		let Some(to) = self.aim_scroll(term.screen(), glide.aim) else {
			self.scrolling.glide = None;
			return;
		};
		if let Some(Glide { aim: Aim::Prompt { generation, .. }, .. }) = &mut self.scrolling.glide {
			*generation = term.screen().history_generation();
		}
		let t = ((ui.now - glide.start) / GLIDE_MS).clamp(0.0, 1.0);
		if t >= 1.0 {
			self.scroll_to(ui, term, to);
			return;
		}
		#[expect(clippy::cast_possible_truncation, reason = "a progress in 0..1")]
		let eased = f64::from(stencil_kit::motion::OUT.evaluate(t as f32));
		let s = (to - glide.from).mul_add(eased, glide.from);
		let s = match glide.aim {
			Aim::Prompt { .. } if self.view.pixels => s,
			_ => self.view.layout.snap(s).0,
		};
		self.place(ui, term, s);
		self.show_bar(ui);
	}

	/// Applies one frame of discrete wheel travel relative to the anchored
	/// view, so output arriving during the animation does not move its goal.
	pub(super) fn step_wheel(&mut self, ui: &mut Document, term: &mut Terminal) {
		if !self.scrolling.motion.active() {
			return;
		}
		if term.screen().alt_screen() {
			self.scrolling.motion.clear();
			return;
		}
		let animate = self.options.smooth_scroll;
		let end = self.tail();
		if self.scrolling.wheel_end {
			// Wheeled to the end: the end output moved on since is the goal,
			// or the glide would stop short of it and no longer follow.
			let to = self
				.scrolling
				.motion
				.target(self.view.scroll, f64::INFINITY);
			if end > to {
				self
					.scrolling
					.motion
					.push(end - to, ui.now, self.view.scroll, end);
			}
		}
		let delta = self.scrolling.motion.step(ui.now, animate);
		if delta == 0.0 {
			return;
		}
		let target = (self.view.scroll + delta).clamp(0.0, end);
		if target == 0.0 || target == end {
			self.scrolling.motion.clear();
		}
		let s = if animate {
			target
		} else {
			self.view.layout.snap(target).0
		};
		self.place(ui, term, s);
	}
}
