//! The overlay scrollbar: the view and the marks' ticks on its rail, and
//! presses, drags and releases on it.

use super::*;

impl Grid {
	/// How far the dock `docked` lifts the end of the scrollbar's track
	/// (px): a flush one by its height and the grid's padding
	/// ([`Grid::dock_styles`]), else not at all.
	fn bar_lift(&self, docked: Option<Docked>) -> f32 {
		match docked {
			Some(Docked { h, docking: Docking::Flush, .. }) if h > 0.0 => h + self.options.padding.y,
			_ => 0.0,
		}
	}

	/// Places a tick on the track for every mark of the blocks laid out
	/// (`track` px tall over `total` px of content) as the rail's landmarks,
	/// labeled with the marks' labels, and lights the one being read: the
	/// last starting above [`READING`] of the viewport, or during a glide the
	/// mark it heads for, so the tick pressed lights at once instead of each
	/// one the glide passes. A tick moves only once it lands on another
	/// device pixel, so the sub-pixel drift of blocks re-measured while
	/// scrolling leaves it where it is drawn.
	fn sync_ticks(&mut self, ui: &mut Document, track: f32, total: f64) {
		let lead = self.view.view_h.mul_add(READING, self.view.scroll);
		let scale = ui.scale;
		let device = |y: f32| (y * scale).round();
		let Self {
			surfaces: Surfaces { anchors, blocks, .. },
			view: Viewport { layout, .. },
			track: Track { tick_at, .. },
			scrolling: Scrolling { glide, .. },
			..
		} = self;
		let heading = glide.and_then(|g| match g.aim {
			Aim::Mark { key, index, .. } => Some((key, index)),
			Aim::Prompt { .. } => None,
		});
		let mut n = 0;
		let mut reading = None;
		let mut target = None;
		for &(row, key) in anchors.iter() {
			let Some(block) = blocks.iter().find(|b| b.key == key) else {
				continue;
			};
			let base = layout.y(row);
			for (index, mark) in block.marks.iter().enumerate() {
				let content = base + f64::from(mark.top);
				if content <= lead {
					reading = Some(n);
				}
				if heading == Some((key, index)) {
					target = Some(n);
				}
				let y = (px(content / total) * track).clamp(1.0, (track - 1.0).max(1.0));
				// Whole device px apart differ by at least 1.
				let y = match tick_at.get(n) {
					Some(t) if (device(t.y) - device(y)).abs() < 0.5 => t.y,
					_ => y,
				};
				let tick = Tick { key, index, y, label: Rc::clone(&mark.label) };
				if n < tick_at.len() {
					tick_at[n] = tick;
				} else {
					tick_at.push(tick);
				}
				n += 1;
			}
		}
		tick_at.truncate(n);
		let lit = target.or(reading);
		// The rail measures in content px ([`Grid::sync_bar`]).
		let unit = total / f64::from(track);
		let marks = self.track.tick_at.iter().enumerate().map(|(i, t)| {
			overview::Mark::new(f64::from(t.y) * unit, 0.0, overview::Tone::Landmark)
				.lit(Some(i) == lit)
				.label(Rc::clone(&t.label))
		});
		overview::set_marks(ui, self.track.bar, marks);
	}

	/// Hides the scroll rail on the next draw while the host shows an empty
	/// chat. Startup notices can still scroll by wheel, touch or keys.
	pub const fn suppress_scrollbar(&mut self, suppressed: bool) {
		self.track.suppressed = suppressed;
	}

	/// Gives the scrollbar's rail the view and the ticks for the content (in
	/// content px: the viewport's height, the content's and the scroll
	/// position) and reveals the bar when a plain grid's view scrolled (not
	/// when output merely kept a scrolled-back view on its text; scrolls
	/// through surface blocks reveal it themselves). The track is measured
	/// as last laid out, with the dock it was laid out for (`docked`,
	/// [`Dock::docked`]), even before the bar shows, so placing the ticks
	/// needs no layout pass.
	pub(super) fn sync_bar(
		&mut self,
		ui: &mut Document,
		screen: &stencil_term::Screen,
		docked: Option<Docked>,
	) {
		let now = (screen.display_offset(), screen.lines_pushed());
		if !self.view.layout.segmented()
			&& let Some(was) = self.view.scrolled
			&& moved_by_other(was, now)
		{
			self.show_bar(ui);
		}
		self.view.scrolled = Some(now);
		let total = self.view.layout.total();
		let scrollable = total > self.view.view_h && !screen.alt_screen();
		let shown = scrollable && !self.track.suppressed;
		ui.toggle_class(self.track.bar, "has", shown);
		// The grid scrolls by itself: its root (`.tv`) reports the view to
		// scroll timelines as a scroll container's offset would (a phone top
		// bar's edge fades in as output scrolls under it). Nothing to scroll
		// back to (the alternate screen, content shorter than the view): the
		// timeline is inactive.
		let max = if scrollable {
			(total - self.view.view_h).max(0.0) as f32
		} else {
			0.0
		};
		let offset = (self.view.scroll as f32).clamp(0.0, max);
		ui.set_timeline_scroll(
			self.root,
			Some((gfx::Vec2::new(0.0, offset), gfx::Vec2::new(0.0, max))),
		);
		if !shown {
			self.track.tick_at.clear();
			overview::set_view(ui, self.track.bar, 0.0, 0.0, 0.0);
			overview::set_marks(ui, self.track.bar, std::iter::empty());
			overview::release(ui, self.track.bar);
			rail::cancel(ui, self);
			self.track.bar_until = 0.0;
			ui.remove_class(self.track.bar, "on");
			return;
		}
		// The track stays laid out while invisible. A dock this draw moved
		// moves its end by the same amount, through the pane's transforms.
		let bar = self.track.bar;
		let scale = match ui.box_size(bar).h {
			h if h > 0.0 => ui.rect_now(bar).raw().h / h,
			_ => 1.0,
		};
		let track = (self.bar_lift(docked) - self.bar_lift(self.dock.docked))
			.mul_add(scale, overview::track_rect(ui, bar).h);
		self.sync_ticks(ui, track, total);
		overview::set_view(ui, self.track.bar, self.view.view_h, total, self.view.scroll);
	}

	/// Shows the scrollbar unless suppressed (it fades [`BAR_HOLD_MS`] after
	/// the last call).
	pub(super) fn show_bar(&mut self, ui: &mut Document) {
		if self.track.suppressed {
			return;
		}
		self.track.bar_until = ui.now + BAR_HOLD_MS;
		ui.add_class(self.track.bar, "on");
	}
}

/// Press on the scrollbar ([`overview::press`]).
///
/// Glides to a pressed mark's
/// tick, holds the thumb, or pages toward the press in the track. Never
/// reaches the grid (no selection, no focus change). Only the press's height
/// counts, so a host passes it a press beside the bar too (between the bar
/// and the window's edge); a held thumb takes the pointer's capture.
pub fn bar_down(doc: &mut Document, root: NodeId, ev: &mut Event) {
	ev.prevent();
	ev.stop();
	if rail::down(doc, root, ev) {
		return;
	}
	lend(doc, root, |grid, ui, term| {
		let Some(term) = term else {
			return;
		};
		let at = match overview::press(ui, grid.track.bar, ev) {
			Some(Hit::Mark(i)) => {
				if let Some(&Tick { key, index, .. }) = grid.track.tick_at.get(i) {
					grid.glide_to(ui, term, key, index, false);
				}
				return;
			},
			Some(Hit::Track(at)) => Some(at),
			Some(Hit::Thumb) => None,
			None => return,
		};
		grid.scrolling.glide = None;
		grid.scrolling.motion.clear();
		grid.show_bar(ui);
		// The rail measures in content px: a press above the thumb lies above
		// the scroll position.
		if let Some(at) = at {
			let page = i32::from(term.screen().rows().saturating_sub(1).max(1));
			grid.scroll_by(ui, term, if at < grid.view.scroll { page } else { -page });
		}
	});
}

/// A move over the scrollbar: drags the held thumb to the line under it
/// ([`overview::drag`]), or follows the pointer over the ticks
/// ([`overview::hover`]: the one under it lengthens and names its mark).
pub fn bar_move(doc: &mut Document, root: NodeId, ev: &mut Event) {
	ev.stop();
	if rail::moved(doc, root, ev) {
		return;
	}
	lend(doc, root, |grid, ui, term| {
		if !overview::held(ui, grid.track.bar) {
			overview::hover(ui, grid.track.bar, Some(ev.y));
			return;
		}
		let Some(term) = term else {
			return;
		};
		// The rail measures in content px: the thumb's offset is the scroll
		// position.
		let Some(Drag::Thumb(offset)) = overview::drag(ui, grid.track.bar, ev) else {
			return;
		};
		let back = grid.view.layout.max_scroll(grid.view.view_h) - offset;
		if grid.view.layout.segmented() || grid.view.pixels {
			let (s, _) = grid.view.layout.snap(offset);
			if (s - grid.view.scroll).abs() >= 0.5 {
				grid.scroll_to(ui, term, s);
			}
		} else {
			let screen = term.screen();
			let to = whole_rows((back / grid.view.layout.row_h - 0.5).max(0.0));
			let (to, from) = (i64::try_from(to), i64::try_from(screen.display_offset()));
			if let (Ok(to), Ok(from)) = (to, from)
				&& let Ok(delta) = i32::try_from(to - from)
				&& delta != 0
			{
				term.scroll(delta);
				grid.draw(ui, term);
			}
		}
		grid.show_bar(ui);
	});
}

/// Release of the scrollbar ([`overview::release`]): a click on a tick
/// under the thumb glides to its mark; the bar fades after the usual pause.
pub fn bar_up(doc: &mut Document, root: NodeId, ev: &mut Event) {
	ev.stop();
	if rail::up(doc, root, ev) {
		return;
	}
	lend(doc, root, |grid, ui, term| {
		if let Some(i) = overview::release(ui, grid.track.bar)
			&& let Some(term) = term
			&& let Some(&Tick { key, index, .. }) = grid.track.tick_at.get(i)
		{
			grid.glide_to(ui, term, key, index, false);
		}
		grid.show_bar(ui);
	});
}
