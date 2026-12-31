//! The wheel and finger pans: scrolling the scrollback, wheel reports to
//! programs, the rubber band past the ends and a flick's coast.

use stencil_term::{Screen, SurfaceMode, SurfaceState};

use super::*;

/// Follows a trackpad or finger scroll step of `delta` px (web convention)
/// on the cells' rubber band ([`scroll::Band`]); `past` when the scrollback
/// had nothing left that way. Stretches the band and schedules the spring
/// back, or springs it back when the fingers lift.
fn overscroll(ui: &mut Document, grid: &mut Grid, ev: &Event, delta: f32, past: bool) {
	let restart = match grid.scrolling.band.pull(delta, past, ev.phase, ev.momentum) {
		Pull::Keep => return,
		Pull::Release => {
			if let Some(timer) = grid.scrolling.settle.take() {
				ui.cancel_timer_for(grid.root, timer);
			}
			spring_back(ui, grid);
			return;
		},
		Pull::Stretch => true,
		Pull::Coast => grid.scrolling.settle.is_none(),
	};
	stretch(ui, grid);
	if restart {
		let_go_after(ui, grid, SETTLE_MS);
	}
}

/// Springs the cells into place from `px` below it.
pub fn spring_from(ui: &mut Document, grid: &mut Grid, px: f32) {
	grid.scrolling.band.over = px;
	stretch(ui, grid);
	let_go_after(ui, grid, 0.0);
}

/// Shows the band as far as it is stretched.
fn stretch(ui: &mut Document, grid: &Grid) {
	ui.remove_class(grid.body, "settle");
	ui.style(grid.body)
		.set(P::Transform, Transform::translate_y(grid.scrolling.band.over));
}

/// Releases the band in `ms`, unless it is stretched again before.
fn let_go_after(ui: &mut Document, grid: &mut Grid, ms: f64) {
	if let Some(timer) = grid.scrolling.settle.take() {
		ui.cancel_timer_for(grid.root, timer);
	}
	let root = grid.root;
	grid.scrolling.settle = Some(ui.after_for(root, ms, move |doc| {
		run_bare(doc, root, |grid, doc| {
			grid.scrolling.settle = None;
			grid.scrolling.band.release();
			spring_back(doc, grid);
		});
	}));
}

/// Eases the cells back to rest (the band was just released).
fn spring_back(ui: &mut Document, grid: &Grid) {
	ui.add_class(grid.body, "settle");
	ui.style(grid.body)
		.set(P::Transform, Transform::translate_y(0.0));
}

/// Whether a flick coasts on over the grid at `root`: a finger landing now
/// catches it rather than tapping what is under it.
pub fn coasting(doc: &Document, root: NodeId) -> bool {
	doc.state::<GridNode>(root)
		.is_some_and(|node| node.grid.fingers.coast.is_some())
}

/// A frame's step of a flick's [`Coast`]: the travel its decaying speed
/// covers since the last one, scrolled as the finger would; it goes on while
/// faster than the document's fling stop speed and short of an end.
pub fn coast(ui: &mut Document, grid: &mut Grid, term: &mut Terminal) {
	let Some(mut c) = grid.fingers.coast.take() else {
		return;
	};
	#[expect(clippy::cast_possible_truncation, reason = "a frame's milliseconds")]
	let dt = (ui.now - c.last) as f32;
	// The frame the finger lifted in.
	if dt <= 0.0 {
		grid.fingers.coast = Some(c);
		return;
	}
	let _span = tracing::trace_span!("coast", dt).entered();
	c.last = ui.now;
	let tuning = &ui.host_config().tuning;
	let (rate, stop) = (tuning.fling_decay, tuning.fling_stop);
	// Exponential decay: the distance is the speed's integral over `dt`.
	let decay = rate.powf(dt);
	let travel = c.speed * (1.0 - decay) / -rate.ln();
	c.speed *= decay;
	scroll_by(ui, grid, term, &c.lift, travel, true);
	// At an end, the band takes the rest of the flick and springs back.
	if c.speed.abs() >= stop && grid.scrolling.band.over == 0.0 {
		grid.fingers.coast = Some(c);
	}
}

/// Wheel: reported to a program tracking the mouse, else scrolls the
/// scrollback by pixels or whole lines, or sends arrow keys to a full-screen
/// program (alternate screen).
pub fn wheel(doc: &mut Document, root: NodeId, ev: &mut Event) {
	// The grid scrolls only vertically: mostly sideways travel stays with the
	// DOM, where a surface block's wide code fence or table scrolls itself.
	if ev.delta[0].abs() > ev.delta[1].abs() {
		return;
	}
	lend(doc, root, |grid, ui, term| {
		let Some(term) = term else {
			return;
		};
		if scrolls_itself(ui, ev.target) {
			return;
		}
		ev.prevent();
		ev.stop();
		// The program took the wheel since the middle press: it is not sent
		// what the user meant for the view.
		if ui.middle_scrolling() && !scrolls_view(term.screen(), ev.mods.shift) {
			ui.end_middle_scroll();
			return;
		}
		grid.fingers.coast = None;
		scroll_by(ui, grid, term, ev, ev.delta[1], ev.precise);
	});
}

/// Whether `target`'s own content takes the wheel, left to the DOM: a
/// covering surface's (a settings page), a surface overlay's (a picker) or
/// a scrollable box's in the dock (the todo popover).
pub fn scrolls_itself(ui: &Document, target: NodeId) -> bool {
	ui.closest(target, ".tv-cover,.tv-layer").is_some() || in_dock_scroller(ui, target)
}

/// Whether the wheel (with ⇧ held for `shift`) scrolls the view of `screen`:
/// not while its program takes the wheel itself (mouse tracking, the
/// alternate screen), unless a live inline surface (omp's transcript) owns
/// the pane, which a Windows `ConPTY` turns mouse tracking on for as for any
/// program reading mouse input.
pub fn scrolls_view(screen: &Screen, shift: bool) -> bool {
	let owned = screen
		.surfaces()
		.live()
		.is_some_and(|s| s.mode() == SurfaceMode::Inline && s.state() == SurfaceState::Live);
	let report = screen.mouse_reporting() && !shift && !owned;
	screen.local_navigation() || !(report || screen.alt_screen())
}

/// Whether `target` sits in a vertically scrollable box inside the dock; the
/// rest of the dock (the composer, status chips) scrolls the scrollback.
pub fn in_dock_scroller(ui: &Document, target: NodeId) -> bool {
	ui.closest(target, ".tv-dock").is_some_and(|dock| {
		ui.inclusive_ancestors(target)
			.take_while(|&n| n != dock)
			.any(|n| ui.user_scrollable(n)[1])
	})
}

/// Scrolls by `dy` px of wheel travel (positive: toward the live screen) at
/// `ev`'s pointer, as [`wheel`] does; `precise` travel (a trackpad, a
/// finger) rubber-bands past the ends.
pub fn scroll_by(
	ui: &mut Document,
	grid: &mut Grid,
	term: &mut Terminal,
	ev: &Event,
	dy: f32,
	precise: bool,
) {
	if wheel_scrollback(ui, grid, term, ev, dy, precise) {
		return;
	}
	if term.screen().local_navigation() {
		return;
	}
	let Some(m) = grid.sizing.metrics else {
		return;
	};
	grid.scrolling.wheel += dy / m.h;
	let whole = grid.scrolling.wheel.trunc();
	if whole == 0.0 {
		return;
	}
	grid.scrolling.wheel -= whole;
	#[expect(clippy::cast_possible_truncation, reason = "a wheel event's line count")]
	let lines = whole as i32;
	let count = lines.abs().min(WHEEL_MAX);
	if term.screen().mouse_reporting() && !ev.mods.shift {
		if let Some((at, px)) = grid.cell_at(ui, term, ev.x, ev.y) {
			let button = if lines > 0 {
				MouseButton::WheelDown
			} else {
				MouseButton::WheelUp
			};
			for _ in 0..count {
				let _ = term.mouse(&MouseEvent {
					action: MouseAction::Press,
					button: Some(button),
					mods:   term_mods(grid.options.keyboard, ev.mods),
					col:    at.1,
					row:    at.0,
					x:      px.0,
					y:      px.1,
				});
			}
		}
		return;
	}
	// The alternate screen: full-screen programs scroll by arrow keys.
	let code = if lines > 0 {
		TermKey::Down
	} else {
		TermKey::Up
	};
	for _ in 0..count {
		send_key(term, code, Mods::EMPTY, None);
	}
	grid.draw(ui, term);
}

/// The scrollback's share of [`scroll_by`]: pixel scrolling with eased wheel
/// steps when enabled, otherwise whole rows; ⌥ multiplies wheel travel by
/// [`stencil_ui::InputTuning::fast_wheel`]. Pushing
/// past either end under a trackpad or finger rubber-bands the cells.
/// Returns false for programs that take the wheel themselves (mouse
/// tracking without a live inline surface owning the pane, the alternate
/// screen).
fn wheel_scrollback(
	ui: &mut Document,
	grid: &mut Grid,
	term: &mut Terminal,
	ev: &Event,
	dy: f32,
	precise: bool,
) -> bool {
	let screen = term.screen();
	if !scrolls_view(screen, ev.mods.shift) {
		grid.scrolling.motion.clear();
		grid.scrolling.glide = None;
		return false;
	}
	let Some(m) = grid.sizing.metrics else {
		return true;
	};
	let (offset, history) = (screen.display_offset(), screen.history_len());
	let max = grid.tail();
	// A finger's pan (a pointer move) always follows the finger.
	let travel = if ev.kind == EventKind::Wheel && ev.mods.alt {
		dy * ui.host_config().tuning.fast_wheel
	} else {
		dy
	};
	let smooth = grid.options.smooth_scroll;
	if precise && dy != 0.0 {
		grid.scrolling.motion.clear();
	}
	let position = if smooth {
		grid.scrolling.motion.target(grid.view.scroll, max)
	} else {
		grid.view.scroll
	};
	let past = if grid.view.layout.segmented() || smooth {
		(dy < 0.0 && position <= 0.0) || (dy > 0.0 && position >= max)
	} else {
		(dy < 0.0 && offset >= history) || (dy > 0.0 && offset == 0)
	};
	if precise && scroll::bounces(ui) {
		overscroll(ui, grid, ev, dy, past);
	}
	if past {
		// Nothing to scroll that way: travel goes to the rubber band.
		grid.scrolling.wheel = 0.0;
		if max > 0.0 {
			grid.show_bar(ui);
		}
		return true;
	}
	grid.scrolling.glide = None;
	if smooth {
		grid.scrolling.wheel = 0.0;
		if precise {
			grid.scroll_to(ui, term, grid.view.scroll + f64::from(travel));
		} else if travel != 0.0 {
			grid
				.scrolling
				.motion
				.push(f64::from(travel), ui.now, grid.view.scroll, max);
			grid.scrolling.wheel_end =
				travel > 0.0 && grid.scrolling.motion.target(grid.view.scroll, max) >= max - 0.5;
			grid.show_bar(ui);
		}
		return true;
	}
	grid.scrolling.motion.clear();
	if grid.view.layout.segmented() {
		// Surface blocks scroll by the pixel, grid rows whole: the snap's
		// remainder carries to the next event.
		let target = grid.view.scroll + f64::from(travel + grid.scrolling.wheel * m.h);
		let (s, rest) = grid.view.layout.snap(target.clamp(0.0, max));
		grid.scrolling.wheel = px(rest) / m.h;
		if (s - grid.view.scroll).abs() >= 0.5 {
			grid.scroll_to(ui, term, s);
		}
		return true;
	}
	grid.scrolling.wheel += travel / m.h;
	let whole = grid.scrolling.wheel.trunc();
	if whole != 0.0 {
		grid.scrolling.wheel -= whole;
		#[expect(clippy::cast_possible_truncation, reason = "a wheel event's line count")]
		let lines = whole as i32;
		term.scroll(-lines);
		grid.draw(ui, term);
	}
	true
}
