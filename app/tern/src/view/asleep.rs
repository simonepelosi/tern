//! A sleeping program pane's look ([`super::drain`]).
//!
//! A pane whose program goes to sleep drains to grey, its colour shrinking
//! into its middle; it stays as readable as before. Woken, a circle of the
//! pane in colour grows back out from the middle, quickly at first and ever
//! slower; once its program is back the pane is whole at once, with nothing
//! left to play over a chat that is ready. A wake
//! that takes a moment shows three bobbing dots on a card in the middle
//! (`.tn-resume`, shown 250 ms in, stage.css).
//!
//! The resting looks are CSS (`.tn-pane.asleep`, `.tn-pane.waking`); the
//! motion between is an `animate()` run on the grid from wherever the look
//! stood, which [`Asleep`] reads off the run it started.

use stencil_kit::motion::{Keyframe, timing};
use stencil_ui::{
	Document, NodeId,
	anim::{AnimId, Fill},
	css::{Property, TimingFunction},
};

/// How far a wake's circle reaches until its program is back (of the half
/// diagonal).
const HOLD: f32 = 0.7;
/// A wake's growth: the circle's way to [`HOLD`] shrinks by a factor e every
/// `TAU_MS`.
const TAU_MS: f64 = 700.0;
/// How long a wake's run lasts before it rests at [`HOLD`].
const WAKE_MS: f64 = 6000.0;
/// How long the circle takes to close (falling asleep, a failed wake).
const TURN_MS: f64 = 300.0;
/// Keyframes a wake's run samples its curve at (linear between).
const SAMPLES: usize = 12;

/// Where a program pane stands with sleep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sleep {
	/// Its program runs.
	Awake,
	/// Its program sleeps ([`crate::session::Pane::hibernated`]).
	Asleep,
	/// Its program is starting again ([`crate::session::Pane::waking`]).
	Waking,
}

impl Sleep {
	/// The circle in colour (of the half diagonal) that rests on a pane so.
	const fn reveal(self) -> f32 {
		match self {
			Self::Awake => 1.0,
			Self::Asleep => 0.0,
			Self::Waking => HOLD,
		}
	}

	/// How long a run toward it lasts (ms).
	const fn span(self) -> f64 {
		match self {
			Self::Waking => WAKE_MS,
			Self::Awake | Self::Asleep => TURN_MS,
		}
	}
}

/// One program pane's look: the sleep it shows and the run moving it there.
#[derive(Default)]
pub(super) struct Asleep {
	/// The sleep shown; `None` until the first [`Asleep::sync`], which shows
	/// its look without motion (a window opening on sleeping panes).
	shown: Option<Sleep>,
	/// The run moving the look to [`Self::shown`].
	run:   Option<Run>,
}

/// A run of the look toward a sleep.
#[derive(Clone, Copy)]
struct Run {
	/// Its animation, on the grid.
	id:    AnimId,
	/// When it started (`ui.now`).
	start: f64,
	/// The reveal it started from.
	from:  f32,
	/// Where it goes.
	to:    Sleep,
}

impl Asleep {
	/// Shows `sleep` on pane `root` (its grid `grid`) at `now`: the classes
	/// its resting look and card follow and, for a pane in sight, the run
	/// from the look it shows now. A program that is back shows whole at once.
	pub(super) fn sync(
		&mut self,
		ui: &mut Document,
		root: NodeId,
		grid: NodeId,
		sleep: Sleep,
		now: f64,
		visible: bool,
	) {
		if self.shown == Some(sleep) {
			return;
		}
		let from = self.reveal_at(now);
		let first = self.shown.replace(sleep).is_none();
		ui.toggle_class(root, "asleep", sleep == Sleep::Asleep);
		ui.toggle_class(root, "waking", sleep == Sleep::Waking);
		if let Some(run) = self.run.take() {
			ui.anim_cancel(run.id);
		}
		if first || !visible || sleep == Sleep::Awake {
			return;
		}
		let span = sleep.span();
		let keys = keys(sleep, from)
			.into_iter()
			.map(|(t, reveal)| {
				Keyframe::new()
					.at((t / span) as f32)
					.text(Property::Filter, &format!("drain({reveal:.4})"))
			})
			.collect();
		let id = ui.animate(grid, keys, timing(span, TimingFunction::Linear, Fill::None));
		self.run = Some(Run { id, start: now, from, to: sleep });
	}

	/// The reveal shown at `now`.
	fn reveal_at(&self, now: f64) -> f32 {
		match (self.run, self.shown) {
			(Some(run), _) => reveal(run.to, run.from, now - run.start),
			(None, Some(sleep)) => sleep.reveal(),
			(None, None) => Sleep::Awake.reveal(),
		}
	}
}

/// The reveal `t` ms into a run toward `to` from `from`.
fn reveal(to: Sleep, from: f32, t: f64) -> f32 {
	match to {
		Sleep::Awake | Sleep::Asleep => {
			let ease = 1.0 - (1.0 - (t / TURN_MS).clamp(0.0, 1.0)).powi(3);
			from + (to.reveal() - from) * ease as f32
		},
		Sleep::Waking => {
			let grown = 1.0 - (-t.min(WAKE_MS) / TAU_MS).exp() as f32;
			from + (HOLD - from) * grown
		},
	}
}

/// The keyframes (ms into the run, reveal) of a run toward `to` from
/// `from`: evenly over a turn, over a wake ever more sparsely as it
/// flattens.
fn keys(to: Sleep, from: f32) -> Vec<(f64, f32)> {
	let span = to.span();
	(0..=SAMPLES)
		.map(|i| {
			let at = i as f64 / SAMPLES as f64;
			let t = span * if to == Sleep::Waking { at * at } else { at };
			(t, reveal(to, from, t))
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_wake_grows_ever_slower_toward_its_hold() {
		let at = |t| reveal(Sleep::Waking, 0.0, t);
		assert_eq!(at(0.0), 0.0, "starts drained");
		let (a, b, c) = (at(500.0), at(1000.0), at(1500.0));
		assert!(0.0 < a && a < b && b < c && c < HOLD, "grows");
		assert!(b - a > c - b, "ever slower");
		assert_eq!(at(WAKE_MS), at(WAKE_MS * 2.0), "rests once run");
	}

	/// A run cut short starts the next from the look it showed.
	#[test]
	fn a_new_run_starts_where_the_last_one_stood() {
		let mut ui = Document::new();
		let body = ui.body();
		let root = ui.create(stencil_ui::Tag::Div);
		let grid = ui.create(stencil_ui::Tag::Div);
		ui.append(body, root);
		ui.append(root, grid);
		let mut asleep = Asleep::default();
		asleep.sync(&mut ui, root, grid, Sleep::Asleep, 0.0, true);
		assert!(asleep.run.is_none(), "the first state shows without motion");
		asleep.sync(&mut ui, root, grid, Sleep::Waking, 1000.0, true);
		asleep.sync(&mut ui, root, grid, Sleep::Asleep, 1600.0, true);
		let run = asleep.run.expect("closing after a failed wake");
		assert_eq!(run.from, reveal(Sleep::Waking, 0.0, 600.0));
	}
}
