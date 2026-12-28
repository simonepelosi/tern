//! The diff's overlay scrollbar: kit's shared [`stencil_kit::Scrollbar`]
//! (`.kit-bar`) over the rows, carrying find hits while searching without
//! redundant green/red change bands.

use stencil_kit::rail::{Mark, Tone};
use stencil_ui::Document;

use super::{Diff, surface};
use crate::view::{Tern, git};

/// Empties block `id`'s scrollbar marks (nothing open).
pub fn clear(ui: &mut Document, diff: &mut Diff) {
	if let Some(bar) = diff.n.bar {
		bar.set_marks(ui, []);
		bar.sync(ui);
	}
}

/// Re-syncs block `id`'s scrollbar and find marks after rows rebuild.
pub fn rebuild(app: &mut Tern, id: u64) {
	marks(app, id);
	if let Some(bar) = surface(app, id).and_then(|d| d.n.bar) {
		bar.sync_flash(&mut app.ui);
	}
}

/// Brings block `id`'s find-hit marks up to date (in px along the scroll
/// height, matching [`Scrollbar::attach`]'s view units).
pub fn marks(app: &mut Tern, id: u64) {
	let Some(root) = git::root(app, id) else {
		return;
	};
	let Tern { ui, session, stage, .. } = app;
	let Some(open) = session.repos.get(&root).and_then(|r| r.open.as_ref()) else {
		return;
	};
	let Some(diff) = stage
		.registered::<crate::view::git::GitView>(id)
		.map(|g| &g.diff)
	else {
		return;
	};
	let Some(bar) = diff.n.bar else {
		return;
	};
	let rh = f64::from(diff.body.row_height());
	let layout = diff.body.layout();
	let hits = open.search.iter().flat_map(|s| {
		s.hits.iter().enumerate().map(move |(i, &row)| {
			Mark::new(layout.at(row) as f64 * rh, 0.0, Tone::Found).lit(i == s.cur)
		})
	});
	bar.set_marks(ui, hits);
}

/// Re-syncs block `id`'s thumb after a scroll.
pub fn view(app: &mut Tern, id: u64) {
	if let Some(bar) = surface(app, id).and_then(|d| d.n.bar) {
		bar.sync(&mut app.ui);
	}
}

/// Jumps to find hit `i` clicked on block `id`'s scrollbar.
pub fn jump(app: &mut Tern, id: u64, i: usize) {
	git::with_repo(app, id, |repo, _| repo.go_diff_hit(i));
	app.render();
}
