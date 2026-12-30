//! What Find reaches in the focused pane.
//!
//! The find bar ([`super::open`]) searches scrollback and web pages. Every
//! other block searches itself: with a find bar of its own, a search field in
//! its header, or a filter that always shows. [`run`] opens whichever the
//! focused pane has, and [`toggle`] (the tab bar's Find button) closes it
//! again.

use stencil_code::find::FindAction;
use stencil_ui::NodeId;

use crate::{
	github::Target,
	session::Body,
	view::{
		Tern, board, disasm, explorer, file, git, github, notebook, palette, procs, profiler, sqlite,
	},
};

/// A find that is open in a pane.
enum Shown {
	/// A find bar, by its root.
	Bar(NodeId),
	/// Git block's graph search.
	Graph(u64),
	/// GitHub block's find in a job's log.
	JobLog(u64),
}

/// Whether the focused pane has something to find in: the tab bar's button
/// is off and the palette's row absent without.
pub fn offered(app: &Tern) -> bool {
	app.session.focused().is_some_and(|pane| match &pane.body {
		Body::Program
		| Body::Browser(_)
		| Body::Procs(_)
		| Body::Git(_)
		| Body::Sqlite(_)
		| Body::Notebook(_)
		| Body::Board(_)
		| Body::Profile(_)
		| Body::Disasm(_)
		| Body::Explorer(_) => true,
		Body::File(block) => block.mode.finds(block.kind),
		// A run's job shows its log.
		Body::GitHub(block) => matches!(block.target, Target::Run { job: Some(_), .. }),
		Body::Canvas(_) | Body::Screen(_) | Body::Carly | Body::Workplane(_) | Body::Chooser => false,
	})
}

/// Whether the focused pane's find is the bar over its scrollback.
pub fn in_scrollback(app: &Tern) -> bool {
	app.session
		.focused()
		.is_some_and(|pane| pane.body.is_program())
}

/// Opens the focused pane's find; nothing where none is [`offered`].
pub fn run(app: &mut Tern) {
	let Some(pane) = app.session.focused().filter(|_| offered(app)) else {
		return;
	};
	let id = pane.id;
	match &pane.body {
		Body::Program | Body::Browser(_) => super::open(app),
		Body::File(_) => file::find(app, id),
		Body::Git(_) => git::find(app, id),
		Body::GitHub(_) => github::find_in_log(app, id),
		Body::Explorer(_) => explorer::focus_filter(app, id),
		Body::Sqlite(_) => {
			sqlite::find(app);
		},
		Body::Notebook(_) => {
			notebook::find(app);
		},
		Body::Board(_) => {
			board::find(app);
		},
		Body::Procs(_) => {
			procs::focus_filter(app);
		},
		Body::Profile(_) => {
			profiler::focus_filter(app);
		},
		Body::Disasm(_) => {
			disasm::focus_filter(app);
		},
		Body::Canvas(_) | Body::Screen(_) | Body::Carly | Body::Workplane(_) | Body::Chooser => {},
	}
}

/// The focused pane's find, while it is open.
fn shown(app: &Tern) -> Option<Shown> {
	let pane = app.session.focused()?;
	let id = pane.id;
	if app.find.pane == Some(id) {
		return Some(Shown::Bar(app.find.bar().root()));
	}
	let bar = match &pane.body {
		Body::File(_) => file::find_bar(app, id),
		Body::Git(_)
			if git::repo(app, id).is_some_and(|r| r.open.is_none() && r.search.is_some()) =>
		{
			return Some(Shown::Graph(id));
		},
		Body::Git(_) => git::diff::find_bar(app, id),
		Body::Sqlite(_) => sqlite::find_bar(app, id),
		Body::Notebook(_) => notebook::find_bar(app, id),
		Body::GitHub(_) if offered(app) && github::finding_in_log(app, id) => {
			return Some(Shown::JobLog(id));
		},
		_ => None,
	};
	bar.map(Shown::Bar)
}

/// Whether the focused pane's find is open.
pub fn is_shown(app: &Tern) -> bool {
	shown(app).is_some()
}

/// Closes the focused pane's find, or opens it.
pub fn toggle(app: &mut Tern) {
	palette::close(app);
	match shown(app) {
		Some(Shown::Bar(root)) => {
			app.ui.emit(root, FindAction::Close);
		},
		Some(Shown::Graph(id)) => git::graph::close_search(app, id),
		Some(Shown::JobLog(id)) => github::close_find(app, id),
		None => run(app),
	}
}
