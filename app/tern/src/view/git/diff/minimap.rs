//! The diff's overlay scrollbar: kit's shared [`stencil_kit::Scrollbar`]
//! (`.kit-bar`) over the rows, carrying find hits while searching.
//!
//! Change bands join them only while every unchanged line shows
//! ([`Rows::unfolded`]): folded, a diff is mostly changes, and bands would
//! paint the whole track.
//!
//! [`Rows::unfolded`]: crate::view::diff::rows::Rows::unfolded

use std::rc::Rc;

use stencil_diff::layout::{Layout, Side, Vis};
use stencil_git::model::{DiffDoc, RowKind};
use stencil_i18n::tr;
use stencil_kit::rail::{Mark, Tone};
use stencil_ui::Document;

use super::{Diff, surface, surface_mut};
use crate::view::{Tern, git};

/// A run of rows changed alike, as one mark on the scrollbar.
#[derive(Debug)]
pub struct Band {
	/// Its first visual row.
	first: usize,
	/// Its visual rows.
	rows:  usize,
	/// What changed.
	tone:  Tone,
	/// The hunk it belongs to.
	hunk:  usize,
	/// Its tooltip: the hunk's place among the file's.
	label: Rc<str>,
}

/// Empties block `id`'s scrollbar marks (nothing open).
pub fn clear(ui: &mut Document, diff: &mut Diff) {
	diff.bands.clear();
	if let Some(bar) = diff.n.bar {
		bar.set_marks(ui, []);
		bar.sync(ui);
	}
}

/// Recomputes block `id`'s change bands for new rows, then its marks and
/// thumb.
pub fn rebuild(app: &mut Tern, id: u64) {
	if let Some(diff) = surface_mut(app, id) {
		diff.bands = match diff.body.doc_ref() {
			Some(doc) if diff.body.unfolded() == Some(true) => bands(doc, diff.body.layout()),
			_ => Vec::new(),
		};
	}
	marks(app, id);
	if let Some(bar) = surface(app, id).and_then(|d| d.n.bar) {
		bar.sync_flash(&mut app.ui);
	}
}

/// The change bands of `doc` laid out as `layout`, top to bottom.
fn bands(doc: &DiffDoc, layout: &Layout) -> Vec<Band> {
	let n = doc.hunks.len();
	let mut out: Vec<Band> = Vec::new();
	let mut current: Option<(usize, Rc<str>)> = None;
	for (at, &vis) in layout.vis.iter().enumerate() {
		if let Vis::Hunk { hunk, .. } = vis {
			let label = tr!("git.diff_minimap.change_k_of_n", k = hunk + 1, n = n);
			current = Some((hunk, Rc::from(label)));
			continue;
		}
		let (Some(tone), Some((hunk, label))) = (tone(doc, vis), &current) else {
			continue;
		};
		match out.last_mut() {
			Some(last) if last.tone == tone && last.first + last.rows == at => last.rows += 1,
			_ => {
				out.push(Band { first: at, rows: 1, tone, hunk: *hunk, label: Rc::clone(label) });
			},
		}
	}
	out
}

/// How visual row `vis` of `doc` changed, if it did.
fn tone(doc: &DiffDoc, vis: Vis) -> Option<Tone> {
	match vis {
		Vis::Line { side: Side::Old, .. } => Some(Tone::Deleted),
		Vis::Line { side: Side::New, .. } => Some(Tone::Added),
		Vis::Pair { row } => match doc.rows[row].kind {
			RowKind::Added => Some(Tone::Added),
			RowKind::Deleted => Some(Tone::Deleted),
			RowKind::Changed => Some(Tone::Changed),
			RowKind::Hunk | RowKind::Context => None,
		},
		_ => None,
	}
}

/// Brings block `id`'s marks up to date (in px along the scroll height,
/// matching [`stencil_kit::Scrollbar::attach`]'s view units): the change
/// bands, lit with the current hunk, then the find hits.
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
	let bands = diff.bands.iter().map(|b| {
		Mark::new(b.first as f64 * rh, b.rows as f64 * rh, b.tone)
			.lit(b.hunk == open.hunk)
			.label(Rc::clone(&b.label))
	});
	let hits = open.search.iter().flat_map(|s| {
		s.hits.iter().enumerate().map(move |(i, &row)| {
			Mark::new(layout.at(row) as f64 * rh, 0.0, Tone::Found).lit(i == s.cur)
		})
	});
	bar.set_marks(ui, bands.chain(hits));
}

/// Re-syncs block `id`'s thumb after a scroll.
pub fn view(app: &mut Tern, id: u64) {
	if let Some(bar) = surface(app, id).and_then(|d| d.n.bar) {
		bar.sync(&mut app.ui);
	}
}

/// Goes to mark `i` clicked on block `id`'s scrollbar: a band's hunk, or a
/// find hit.
pub fn jump(app: &mut Tern, id: u64, i: usize) {
	let Some(bands) = surface(app, id).map(|d| &d.bands) else {
		return;
	};
	match bands.get(i).map(|b| b.hunk) {
		Some(hunk) => git::with_repo(app, id, |repo, _| repo.go_hunk(hunk)),
		None => {
			let hit = i - bands.len();
			git::with_repo(app, id, |repo, _| repo.go_diff_hit(hit));
		},
	}
	app.render();
}
