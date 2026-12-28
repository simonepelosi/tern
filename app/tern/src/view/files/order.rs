//! Sort by Manual: the selection moves one place up or down its folder
//! (⇧⌘↑ / ⇧⌘↓, the row menu's Move Up / Move Down); [`super::drag`] drops
//! rows between their siblings. Either way the folder's order is kept
//! ([`filetree::reorder`]); folders stay first, so a file never passes a
//! folder.

use stencil_files::model::NodeIx;

use super::{Tern, input};
use crate::{filetree, settings::FilesSort};

/// Whether the tree shows a manual order (not the filter's results).
pub fn manual(app: &Tern) -> bool {
	app.session.window_chrome().files.sort == FilesSort::Manual
		&& app.session.files.root().is_some_and(|r| !r.filtering())
}

/// A move of the selection (else the cursor row) one place up or down
/// (`down`) among its shown siblings: their folder, the moving entries in
/// row order, the sibling they pass and whether they land after it. `None`
/// when the rows sit in different folders, mix folders and files, or have
/// no sibling of their kind that way.
fn plan(app: &Tern, down: bool) -> Option<(NodeIx, Vec<NodeIx>, NodeIx, bool)> {
	if !manual(app) {
		return None;
	}
	let root = app.session.files.root()?;
	let (tree, flat, _) = root.shown();
	let rows = filetree::top_most(root);
	let rows = if rows.is_empty() {
		input::cursor(app).into_iter().collect()
	} else {
		rows
	};
	let moving: Vec<NodeIx> = rows
		.iter()
		.filter_map(|&i| flat.get(i))
		.map(|r| r.node)
		.collect();
	let first = *moving.first()?;
	let (dir, kind) = (tree.parent(first), tree.kind(first).is_dir());
	if moving
		.iter()
		.any(|&m| tree.parent(m) != dir || tree.kind(m).is_dir() != kind)
	{
		return None;
	}
	let view = filetree::view_of(&app.session);
	let kids = view.kids(tree, dir);
	let shown = kids.iter().copied().filter(|&k| view.shows(tree, k));
	let anchor = if down {
		let mut after = shown.skip_while(|k| !moving.contains(k));
		after.find(|k| !moving.contains(k))
	} else {
		shown.take_while(|k| !moving.contains(k)).last()
	}?;
	(tree.kind(anchor).is_dir() == kind).then_some((dir, moving, anchor, down))
}

/// Whether Move Up (`down`: Move Down) can move the selection.
pub fn can_move(app: &Tern, down: bool) -> bool {
	plan(app, down).is_some()
}

/// Moves the selection one place up or down its folder, keeping the
/// cursor in view.
pub fn move_selection(app: &mut Tern, down: bool) {
	let Some((dir, moving, anchor, after)) = plan(app, down) else {
		return;
	};
	filetree::reorder(&mut app.session, dir, &moving, anchor, after);
	match input::cursor(app) {
		Some(row) => input::after_move(app, row),
		None => app.render_files(),
	}
}
