//! Folds the user flips: what follows its end lets go of it while one opens,
//! and takes it up again once the flip has settled with the end in view.

use stencil_termview::Grid;
use stencil_ui::css::Invalidation;

use super::*;

/// A fold the user flipped, until its content has settled.
#[derive(Default)]
pub(crate) struct Unfold {
	/// It opened in `main`: the host's view has yet to let go of its end
	/// ([`View::hold_fold`]).
	opened: bool,
	/// The `scroll` nodes that let go of their ends for it.
	stuck:  Vec<String>,
	/// Document time the motion it started ends, once it is laid out. What
	/// moves later (output streaming in) is not the fold's.
	until:  Option<f64>,
}

impl State {
	/// The user opened (`open`) or closed a fold in the flow of node `id`,
	/// by its own handler. What the program or the host's find flips is not
	/// told here: a view at its end stays there through it.
	pub(crate) fn folded(&mut self, ui: &mut stencil_ui::Document, id: &str, open: bool) {
		if let Some(el) = self.nodes.get(id).map(|m| m.el) {
			self.folded_at(ui, el, open);
		}
	}

	/// [`Self::folded`] for a fold at element `el`.
	pub(crate) fn folded_at(&mut self, ui: &mut stencil_ui::Document, el: NodeId, open: bool) {
		let main = self.regions[0];
		let fold = self.scrolling.unfold.get_or_insert_default();
		fold.until = None;
		if !open {
			return;
		}
		// What opens grows every `scroll` node around it up to one that
		// scrolls already, which takes the growth inside its bound. One with
		// room left grows to its bound first, moving the end of those around.
		let mut at = Some(el);
		while let Some(el) = at {
			if el == main {
				fold.opened = true;
				return;
			}
			let parent = ui.parent(el);
			if ui.has_class(el, "sf-scroll-view") {
				let scrolls = ui.max_scroll(el)[1] > 0.5;
				if let Some(id) = parent
					.and_then(|node| ui.attr(node, "data-id"))
					.and_then(|v| v.text())
					.map(|v| v.into_owned())
					&& let Some(m) = self.nodes.get_mut(&id)
					&& kinds::scroll::hold(ui, m)
				{
					fold.stuck.push(id);
				}
				if scrolls {
					return;
				}
			}
			at = parent;
		}
	}
}

impl View {
	/// Lets `grid`, which scrolls this view's `main`, go of the content's end
	/// when the user opened a fold there, holding what it shows in place.
	/// Before each draw that may lay the fold out.
	pub fn hold_fold(&self, ui: &mut stencil_ui::Document, grid: &mut Grid) {
		if let Some(fold) = &mut self.st.borrow_mut().scrolling.unfold
			&& std::mem::take(&mut fold.opened)
		{
			grid.hold_place(ui);
		}
	}

	/// Whether a fold the user flipped still settles.
	pub fn folding(&self) -> bool {
		self.st.borrow().scrolling.unfold.is_some()
	}

	/// Whether a fold the user flipped has settled since the last call: a
	/// host scrolling this view's `main` follows its end again if it is in
	/// view ([`Grid::follow_at_end`]).
	pub fn take_fold_settled(&self) -> bool {
		std::mem::take(&mut self.st.borrow_mut().scrolling.unfolded)
	}

	/// After a fit: once a fold the user flipped is laid out, what it shows
	/// loaded and its motion over, the `scroll` nodes that let go of their
	/// ends for it follow them again if they are in view, and the host may
	/// ([`Self::take_fold_settled`]).
	pub(super) fn settle_fold(&self, ui: &mut stencil_ui::Document) {
		if !self.folding() || ui.needs_flush() || self.sync_pending() || self.window_pending(ui) {
			return;
		}
		let mut st = self.st.borrow_mut();
		let st = &mut *st;
		let regions = st.regions;
		// Out of the layout (a hidden tab) it has yet to be laid out.
		if st.resources.images.loading() || !ui.node(regions[0]).layout().has_box {
			return;
		}
		let Some(fold) = &mut st.scrolling.unfold else {
			return;
		};
		let until = *fold.until.get_or_insert_with(|| {
			ui.finishing_motion()
				.filter(|&(el, _)| {
					// A fade (a scrollbar's thumb) moves nothing.
					let anim = ui.node(el).anim();
					anim
						.overlay()
						.iter()
						.any(|(p, _)| p.invalidation() == Invalidation::Layout)
						&& ui.inclusive_ancestors(el).any(|a| regions.contains(&a))
				})
				.map(|(_, end)| end)
				.fold(ui.now, f64::max)
		});
		// The frame that lays it out commits its height last: judge the next.
		if ui.now <= until {
			ui.wake_at(until);
			return;
		}
		for id in std::mem::take(&mut fold.stuck) {
			if let Some(m) = st.nodes.get_mut(&id) {
				kinds::scroll::release(ui, m);
			}
		}
		st.scrolling.unfold = None;
		st.scrolling.unfolded = true;
	}
}
