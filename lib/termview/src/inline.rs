//! Touch controls over the cells, for a host on a touch screen
//! ([`Grid::set_touch`], `.tv.touch`): what a mouse finds by hovering or
//! clicking a row, a finger finds drawn on the row it belongs to. The cells
//! never change; the controls lie over them.
//!
//! - A failed shell command's prompt row carries a quiet pill on its right, `✕
//!   101 · 1.4s · ⋯` (`.tv-chip.fail`): the exit status its prompt's bar kept
//!   (`OSC 133;D`, [`stencil_term::prompt_bar::RowBar::status`]) and the
//!   duration the next prompt's shell state reported, when it did (the prompt
//!   bar's `s` message, [`stencil_term::prompt_bar::PromptBar::shell_state`]).
//!   Tapping it opens the grid's menu there ([`crate::TermAction::Menu`]). A
//!   command whose output a lens block shows has its own (the block's header).
//! - A fold of long output carries a pill over its marker row
//!   (`.tv-chip.fold`): `248 lines folded · Unfold`, or `248 lines · Fold` once
//!   open. Tapping it unfolds or folds the output, as a click on the marker
//!   does ([`stencil_term::Screen::click_marker`]).
//! - Away from the live end, a capsule floats bottom right (`.tv-step`):
//!   previous prompt, next prompt and back to the live end, which counts the
//!   lines that arrived below meanwhile (`⤓ 38 new`). It stands in for the
//!   back-to-live pill (`.tv-back`), which `.tv.touch` hides.
//!
//! Each tells the host what it did ([`crate::TermAction::Control`]) for its
//! feedback. Surface content may ask for the grid's menu too: a tap on an
//! element marked `data-grid-menu` opens it ([`click`]).
//!
//! DOM: `.tv-grid > div.tv-chips > button.tv-chip(.fail|.fold)[data-row] >
//! span.tv-chip-pill > …` and `.tv > div.tv-step > button.tv-step-btn × 3`.

use stencil_icons::{Icon, IconHandle};
use stencil_term::{MarkerClick, Screen, Terminal, prompt_bar::RowBar};
use stencil_ui::{Document, Event, EventKind, InlineStyle, NodeId, Tag, css::Property as P, ui};

use crate::{Grid, GridMenu, Metrics, TermAction, lend, px};

/// What a touch control did ([`crate::TermAction::Control`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
	/// The stepper moved the view to the previous or next prompt.
	Step,
	/// The stepper took the view back to the live end.
	Live,
	/// A fold's pill unfolded or folded its output.
	Fold,
}

/// A finished shell command that failed, by the range row of its prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Failed {
	/// The prompt's range row.
	row:    i64,
	/// The next prompt's range row: the command's output lies between.
	next:   i64,
	/// The exit status.
	status: i32,
	/// How long it ran (ms), when the next prompt's shell state says.
	ms:     Option<u64>,
}

/// What a pill shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
	/// A failed command's status.
	Fail,
	/// A fold's marker.
	Fold,
}

/// One pill element, shown or kept for reuse.
struct Chip {
	/// `button.tv-chip`.
	el:   NodeId,
	/// `span.lbl`, its text.
	lbl:  NodeId,
	/// What it is built as.
	kind: Kind,
	/// The text shown.
	text: String,
	/// The range row it sits on, as written to `data-row`.
	row:  Option<i64>,
	/// Its top as placed (px), `None` while hidden.
	top:  Option<f32>,
}

/// A pill a draw wants: its kind, range row, top (px) and text.
struct Want {
	/// What it is.
	kind: Kind,
	/// Its range row.
	row:  i64,
	/// The top of its row (px, viewport).
	top:  f32,
	/// Its text.
	text: String,
}

/// The touch controls of one grid (see the module docs).
pub struct Inline {
	/// `.tv-chips`, the pills' host in `.tv-grid`.
	host:     NodeId,
	/// The pills.
	chips:    Vec<Chip>,
	/// `.tv-step`, the prompt stepper.
	pub step: NodeId,
	/// The stepper's live button's label.
	live:     NodeId,
	/// The live label's text as shown.
	shown:    String,
	/// The roll animation's phase (alternates so each new count restarts it).
	odd:      bool,
	/// Lines pushed into the scrollback when the view left the live end.
	away:     Option<u64>,
	/// The screen's stamp of its scrollback's bars the failures were read
	/// at.
	stamp:    Option<(u64, u64)>,
	/// The scrollback's failed commands, oldest first.
	past:     Vec<Failed>,
	/// The scrollback's newest bar: its range row and the exit status of
	/// the command run at it (the grid's first bar follows that command).
	last:     Option<(i64, Option<i32>)>,
	/// The host's clip height as last applied (px).
	clip:     Option<f32>,
}

impl Inline {
	/// Mounts the controls of grid `grid_root` into its `.tv-grid` (`body`)
	/// and `grid_root`.
	fn mount(ui: &mut Document, body: NodeId, grid_root: NodeId) -> Self {
		let host = ui.create(Tag::Div);
		ui.add_class(host, "tv-chips");
		ui.append(body, host);
		let (mut prev, mut next, mut live_btn, mut live) =
			(NodeId::default(), NodeId::default(), NodeId::default(), NodeId::default());
		let step = ui.create(Tag::Div);
		ui.append(grid_root, step);
		ui!(patch ui, step =>
			<div class="tv-step" role="toolbar" aria-label={stencil_i18n::tr!("prompt.toolbar")}>
				<button ref={&mut prev} class="tv-step-btn" title={stencil_i18n::tr!("prompt.previous")}
					aria-label={stencil_i18n::tr!("prompt.previous")}/>
				<button ref={&mut next} class="tv-step-btn" title={stencil_i18n::tr!("prompt.next")}
					aria-label={stencil_i18n::tr!("prompt.next")}/>
				<button ref={&mut live_btn} class="tv-step-btn live" title={stencil_i18n::tr!("grid.back_to_live")}>
					<span ref={&mut live} class="lbl">{stencil_i18n::tr!("prompt.live")}</span>
				</button>
			</div>
		);
		IconHandle::mount(Icon::ArrowUp, ui, prev);
		IconHandle::mount(Icon::ArrowDown, ui, next);
		let pull = IconHandle::mount(Icon::Pull, ui, live_btn).root;
		ui.insert_before(live_btn, pull, Some(live));
		ui.on_event(step, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(prev, EventKind::Click, move |doc, _| step_prompt(doc, grid_root, -1));
		ui.on_event(next, EventKind::Click, move |doc, _| step_prompt(doc, grid_root, 1));
		ui.on_event(live_btn, EventKind::Click, move |doc, _| to_live(doc, grid_root));
		Self {
			host,
			chips: Vec::new(),
			step,
			live,
			shown: stencil_i18n::tr!("prompt.live").into_owned(),
			odd: false,
			away: None,
			stamp: None,
			past: Vec::new(),
			last: None,
			clip: None,
		}
	}

	/// Hides every pill (a reset grid).
	pub fn hide(&mut self, ui: &mut Document) {
		for chip in &mut self.chips {
			if chip.top.take().is_some() {
				ui.add_class(chip.el, "gone");
			}
		}
		self.away = None;
	}

	/// Unmounts the controls.
	fn unmount(self, ui: &mut Document) {
		ui.remove(self.host);
		ui.remove(self.step);
	}

	/// Brings the scrollback's failures up to date with `screen`'s bars:
	/// read again only when their stamp changed.
	fn read_past(&mut self, screen: &Screen) {
		let stamp = screen.history_bars_stamp();
		if self.stamp == Some(stamp) {
			return;
		}
		self.stamp = Some(stamp);
		self.past.clear();
		self.last = None;
		for (row, bar) in screen.history_bars() {
			if let Some(above) = self.last
				&& let Some(f) = failed(above, row, bar)
			{
				self.past.push(f);
			}
			self.last = Some((row, bar.status()));
		}
	}

	/// Shows `wants` (in any order), reusing the pills' elements.
	fn place(&mut self, ui: &mut Document, wants: Vec<Want>) {
		let n = wants.len();
		for (i, want) in wants.into_iter().enumerate() {
			if i == self.chips.len() {
				let chip = build(ui, self.host, want.kind);
				self.chips.push(chip);
			}
			let chip = &mut self.chips[i];
			if chip.kind != want.kind {
				ui.remove(chip.el);
				let fresh = build(ui, self.host, want.kind);
				*chip = fresh;
			}
			if chip.text != want.text {
				ui.set_text(chip.lbl, &want.text);
				chip.text = want.text;
			}
			if chip.row != Some(want.row) {
				ui.set_attr(chip.el, "data-row", want.row.to_string());
				chip.row = Some(want.row);
			}
			if chip.top.map(f32::to_bits) != Some(want.top.to_bits()) {
				if chip.top.is_none() {
					ui.remove_class(chip.el, "gone");
				}
				ui.set_style(chip.el, InlineStyle::new().with(P::Top, want.top));
				chip.top = Some(want.top);
			}
		}
		for chip in &mut self.chips[n..] {
			if chip.top.take().is_some() {
				ui.add_class(chip.el, "gone");
			}
		}
	}

	/// Shows `new` lines arrived below on the live button (`Live` for
	/// none), rolling the count in when it changes.
	fn count(&mut self, ui: &mut Document, new: u64) {
		let text = if new == 0 {
			stencil_i18n::tr!("prompt.live").into_owned()
		} else {
			stencil_i18n::tr!("prompt.new_lines", count = new)
		};
		if text == self.shown {
			return;
		}
		ui.set_text(self.live, &text);
		self.shown = text;
		if new > 0 {
			self.odd = !self.odd;
			ui.toggle_class(self.live, "roll-a", self.odd);
			ui.toggle_class(self.live, "roll-b", !self.odd);
		}
	}
}

/// Mounts pill element of `kind` in `host`.
fn build(ui: &mut Document, host: NodeId, kind: Kind) -> Chip {
	let el = ui.create(Tag::Button);
	ui.add_class(el, "tv-chip");
	ui.add_class(el, "gone");
	ui.append(host, el);
	let pill = ui.create(Tag::Span);
	ui.add_class(pill, "tv-chip-pill");
	ui.append(el, pill);
	let lbl = ui.create(Tag::Span);
	ui.add_class(lbl, "lbl");
	match kind {
		Kind::Fail => {
			ui.add_class(el, "fail");
			ui.set_attr(el, "title", stencil_i18n::tr!("prompt.failed"));
			ui.set_attr(el, "aria-label", stencil_i18n::tr!("prompt.failed_actions"));
			let x = ui.create(Tag::Span);
			ui.add_class(x, "x");
			ui.append_text(x, "✕");
			ui.append(pill, x);
			ui.append(pill, lbl);
			let more = ui.create(Tag::Span);
			ui.add_class(more, "more");
			ui.append_text(more, "· ⋯");
			ui.append(pill, more);
		},
		Kind::Fold => {
			ui.add_class(el, "fold");
			ui.append(pill, lbl);
		},
	}
	Chip { el, lbl, kind, text: String::new(), row: None, top: None }
}

/// The failure of the command run at the prompt on range row `above.0`,
/// which finished with status `above.1`, followed by the next prompt's bar
/// `bar` on range row `next` (whose shell state times it): `None` when it
/// succeeded or no command ran there (an empty line).
fn failed(above: (i64, Option<i32>), next: i64, bar: &RowBar) -> Option<Failed> {
	let (row, status) = above;
	let status = status.filter(|&s| s != 0)?;
	let ms = bar.bar.shell_state().and_then(|state| state.duration_ms);
	Some(Failed { row, next, status, ms })
}

/// `ms` as a command's duration: `840ms`, `1.4s`, `2m 05s`.
pub fn duration(ms: u64) -> String {
	if ms < 1000 {
		stencil_i18n::tr!("duration.milliseconds", ms = ms)
	} else if ms < 60_000 {
		stencil_i18n::tr!("duration.seconds", seconds = ms / 1000, tenths = ms % 1000 / 100)
	} else {
		let s = ms / 1000;
		let seconds = format!("{:02}", s % 60);
		stencil_i18n::tr!("duration.minutes_seconds", minutes = s / 60, seconds = seconds)
	}
}

/// A fold pill's text for `lines` lines, `open` or folded.
fn fold_text(lines: u64, open: bool) -> String {
	let digits = grouped(lines);
	if open {
		stencil_i18n::tr!("prompt.fold", count = lines, digits = digits)
	} else {
		stencil_i18n::tr!("prompt.unfold", count = lines, digits = digits)
	}
}

/// `n` with its thousands grouped by commas, as the fold's marker counts
/// (`100,030`).
fn grouped(n: u64) -> String {
	let digits = n.to_string();
	let mut out = String::with_capacity(digits.len() + digits.len() / 3);
	for (i, c) in digits.chars().enumerate() {
		if i > 0 && (digits.len() - i) % 3 == 0 {
			out.push(',');
		}
		out.push(c);
	}
	out
}

impl Grid {
	/// Draws touch controls over the cells (`on`: the host is on a touch
	/// screen, e.g. a phone) or takes them away: pills on failed commands'
	/// prompt rows and on folds' markers, and a prompt stepper in place of
	/// the back-to-live pill (see `inline.rs`). Off by default.
	pub fn set_touch(&mut self, ui: &mut Document, on: bool) {
		if on == self.fingers.inline.is_some() {
			return;
		}
		ui.toggle_class(self.root, "touch", on);
		let name = if on {
			stencil_i18n::tr!("grid.latest")
		} else {
			stencil_i18n::tr!("grid.back_to_live")
		};
		ui.set_attr(self.pill.el, "aria-label", name);
		if on {
			self.fingers.inline = Some(Inline::mount(ui, self.body, self.root));
		} else if let Some(inline) = self.fingers.inline.take() {
			inline.unmount(ui);
		}
		let now = ui.now;
		ui.wake_at(now);
	}

	/// Glides the view to content y `to` as a smooth wheel step does, or
	/// jumps there where the view scrolls by whole rows; `end`: `to` is the
	/// live end, which output arriving on the way moves along.
	fn glide_view(&mut self, ui: &mut Document, term: &mut Terminal, to: f64, end: bool) {
		let from = self.view.scroll;
		if !self.view.pixels || (to - from).abs() < 1.0 {
			if end {
				self.scroll_to_end(ui, term);
			} else {
				self.scroll_to(ui, term, to);
			}
			return;
		}
		let max = self.tail();
		self.scrolling.glide = None;
		self.scrolling.motion.clear();
		self.scrolling.motion.push(to - from, ui.now, from, max);
		self.scrolling.wheel_end = end;
		self.show_bar(ui);
	}
}

/// Places `grid`'s touch controls for the frame just drawn from `screen`
/// with cell metrics `m`.
pub fn sync(grid: &mut Grid, ui: &mut Document, screen: &Screen, m: Metrics) {
	let Some(mut inline) = grid.fingers.inline.take() else {
		return;
	};
	let this = &*grid;
	{
		let view = px(this.view.view_h);
		if inline.clip.map(f32::to_bits) != Some(view.to_bits()) {
			inline.clip = Some(view);
			ui.style(inline.host).set(P::Height, view);
		}
		let mut wants = Vec::new();
		if !screen.alt_screen() {
			inline.read_past(screen);
			let mut above = inline.last;
			let mut fails = inline.past.clone();
			for (row, bar) in screen.grid_bars() {
				if let Some(at) = above
					&& let Some(f) = failed(at, row, bar)
				{
					fails.push(f);
				}
				above = Some((row, bar.status()));
			}
			let offset = i64::try_from(screen.display_offset()).unwrap_or(0);
			let rows = i64::from(screen.rows());
			let top_of = |range: i64| {
				let top = px(this.view.layout.y(range) - this.view.scroll);
				this.shows(range, top, m.h).then_some(top)
			};
			// A lens block shows its command's status in its header.
			let lensed = |f: &Failed| {
				this
					.surfaces
					.anchors
					.iter()
					.any(|&(row, _)| row > f.row && row < f.next)
			};
			for f in &fails {
				let in_view = if this.drawn.ranges.is_empty() {
					(0..rows).contains(&(f.row + offset))
				} else {
					this.slot_of(f.row).is_some()
				};
				if !in_view || lensed(f) {
					continue;
				}
				if let Some(top) = top_of(f.row) {
					let text = match f.ms {
						Some(ms) => stencil_i18n::tr!(
							"prompt.status_duration",
							status = f.status,
							duration = duration(ms),
						),
						None => f.status.to_string(),
					};
					wants.push(Want { kind: Kind::Fail, row: f.row, top, text });
				}
			}
			if this.drawn.ranges.is_empty() {
				for v in 0..screen.rows() {
					let Some((lines, open)) = screen.fold_at(v) else {
						continue;
					};
					let range = i64::from(v) - offset;
					if let Some(top) = top_of(range) {
						let text = fold_text(lines, open);
						wants.push(Want { kind: Kind::Fold, row: range, top, text });
					}
				}
			} else {
				for &range in &this.drawn.ranges {
					let Some((lines, open)) = screen.fold_at_range(range) else {
						continue;
					};
					if let Some(top) = top_of(range) {
						let text = fold_text(lines, open);
						wants.push(Want { kind: Kind::Fold, row: range, top, text });
					}
				}
			}
		}
		inline.place(ui, wants);
		let new = if this.pill.up > 0 {
			let pushed = screen.lines_pushed();
			pushed - *inline.away.get_or_insert(pushed)
		} else {
			inline.away = None;
			0
		};
		inline.count(ui, new);
	}
	grid.fingers.inline = Some(inline);
}

/// The stepper's ↑ (`delta` -1) or ↓ (1) on grid `root`: the view moves to the
/// previous or next prompt, gliding there.
fn step_prompt(doc: &mut Document, root: NodeId, delta: i32) {
	let mut moved = false;
	lend(doc, root, |grid, ui, term| {
		let Some(term) = term else {
			return;
		};
		let from = grid.view.scroll;
		moved = grid.scroll_to_prompt(ui, term, delta);
		if moved && grid.view.pixels {
			// Back where it was, then on there smoothly.
			let to = grid.view.scroll;
			grid.scroll_to(ui, term, from);
			grid.glide_view(ui, term, to, false);
		}
	});
	if moved {
		doc.emit(root, TermAction::Control(Control::Step));
	}
}

/// The stepper's live button on grid `root`: the view glides back to the live
/// end.
fn to_live(doc: &mut Document, root: NodeId) {
	let mut ok = false;
	lend(doc, root, |grid, ui, term| {
		let Some(term) = term else {
			return;
		};
		let end = grid.tail();
		grid.glide_view(ui, term, end, true);
		ok = true;
	});
	if ok {
		doc.emit(root, TermAction::Control(Control::Live));
	}
}

/// What a tap on a touch control asks of the host.
enum Tapped {
	/// The grid's menu, where it landed.
	Menu,
	/// Feedback for what the control did.
	Did(Control),
}

/// A click on grid `root`: a fold's pill folds or unfolds its output; a failed
/// command's pill, or surface content marked `data-grid-menu`, opens the
/// grid's menu where it landed.
pub fn click(doc: &mut Document, root: NodeId, ev: &mut Event) {
	let (x, y) = (ev.x, ev.y);
	let mut done = None;
	lend(doc, root, |grid, ui, term| {
		done = if ui
			.closest(ev.target, "[data-grid-menu],.tv-chip.fail")
			.is_some()
		{
			Some(Tapped::Menu)
		} else if grid.fingers.inline.is_some()
			&& let Some(el) = ui.closest(ev.target, ".tv-chip.fold")
			&& let Some(row) = ui
				.attr(el, "data-row")
				.and_then(|v| v.text())
				.and_then(|v| v.parse::<i64>().ok())
			&& let Some(term) = term
		{
			let clicked = term.screen_mut().click_marker_at_range(row);
			match clicked {
				Some(MarkerClick::Unfolded | MarkerClick::Folded) => {
					grid.draw(ui, term);
					Some(Tapped::Did(Control::Fold))
				},
				Some(MarkerClick::Output(_)) | None => None,
			}
		} else {
			None
		};
	});
	match done {
		Some(Tapped::Menu) => {
			ev.stop();
			doc.emit(root, TermAction::Menu(GridMenu { x, y, ..GridMenu::default() }));
		},
		Some(Tapped::Did(control)) => {
			ev.stop();
			doc.emit(root, TermAction::Control(control));
		},
		None => {},
	}
}

#[cfg(test)]
mod tests {
	use super::{duration, fold_text};

	#[test]
	fn durations_read_as_a_prompt_shows_them() {
		assert_eq!(duration(3), "3ms");
		assert_eq!(duration(1_430), "1.4s");
		assert_eq!(duration(125_000), "2m 05s");
	}

	#[test]
	fn fold_pills_name_the_lines_and_what_a_tap_does() {
		assert_eq!(fold_text(248, false), "248 lines folded · Unfold");
		assert_eq!(fold_text(248, true), "248 lines · Fold");
		assert_eq!(fold_text(100_030, false), "100,030 lines folded · Unfold");
	}
}
