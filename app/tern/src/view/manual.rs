//! Tern's manual, built in, in the window ([`crate::manual`]): its pages
//! are read-only Markdown files a file block shows rendered, their links
//! leading from page to page in that block. Open Tern manual opens the
//! contents; Search Tern manual lists the pages, and the sections a query
//! finds, in the palette (`palette::Scope::Manual`), each opening its page
//! at its line.

use super::{
	Tern,
	file::{self, FileRef, Open, Where},
};

/// Opens page `page` of the book ([`tern_docs::pages`]; `None`: the
/// contents) at `line` (1-based), where `how` says. A book that cannot be
/// written is a toast saying why.
pub(super) fn open(app: &mut Tern, page: Option<usize>, line: Option<u32>, how: Where) {
	let root = match crate::manual::root() {
		Ok(root) => root,
		Err(error) => {
			tracing::warn!(%error, "cannot write the manual");
			stencil_kit::toast_level(
				&mut app.ui,
				stencil_kit::ToastLevel::Error,
				&stencil_i18n::tr!("core.manual.cannot_open"),
				&error.to_string(),
			);
			return;
		},
	};
	let path = match page.and_then(|n| tern_docs::pages().get(n)) {
		Some(page) => crate::manual::file(&root, page),
		None => crate::manual::contents(&root),
	};
	let open = Open { file: FileRef::local(path), line: line.map(Into::into), col: None, how };
	file::open_from(app, open, crate::plugins::Origin::Palette);
	super::stage::focus_grid(app);
}
