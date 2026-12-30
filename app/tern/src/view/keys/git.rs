//! The git keys ([`GitKey`]): where they apply and what they do.
//!
//! They apply where focus is in a git block, or in the Files pane's
//! Changes or Refs tab, and act on that repository (the palette's
//! [`origin`](crate::view::git::palette::origin)). The graph's keys (⌘F
//! search, j/k ↓/↑, Space) need the block itself; the diff keys apply
//! while the repository has a file open in the diff surface, the keys they
//! share with the graph (W, ↓/↑) otherwise go to the graph. Text fields
//! keep every key without ⌘ or ⌃ (`keys`), and undo, redo, back and
//! forward stay theirs too. A review (`git::review`) has no graph: ↓ / ↑
//! (J K) move its diff's line cursor instead, the change and file keys
//! step through its side alone, C comments on its lines and V marks its
//! file reviewed.

use stencil_git::{
	model::Scope,
	ops::Op,
	repo::{OpenMode, RowAction, Selection, Travel},
};
use stencil_ui::Tag;

use crate::view::{
	Tern, files,
	git::{self, Origin, changes, dialog, diff, editor, graph, peek, refs, review, toolbar, travel},
	keymap::GitKey,
	prefs,
};

/// The focused git block, while keyboard focus is in it (not in the Files
/// pane, the preferences or a git form).
fn block(app: &Tern) -> Option<u64> {
	let pane = app.session.focused()?;
	pane.git()?;
	let elsewhere = files::has_focus(app) || prefs::has_focus(app) || dialog::is_open(app);
	(!elsewhere).then_some(pane.id)
}

/// Whether keyboard focus is in the Files pane's Changes or Refs tab.
fn tabs(app: &Tern) -> bool {
	changes::has_focus(app) || refs::has_focus(app)
}

/// The repository the git keys act on, while focus is in a git block or
/// the Changes or Refs tab.
fn origin(app: &Tern) -> Option<Origin> {
	if block(app).is_none() && !tabs(app) {
		return None;
	}
	git::palette::origin(app)
}

/// Whether a text field has keyboard focus (⌘ chords reach the keymap
/// from there too; undo, redo, back and forward stay the field's).
fn typing(app: &Tern) -> bool {
	app.ui
		.focused()
		.is_some_and(|n| matches!(app.ui.node(n).tag(), Some(Tag::Input | Tag::Textarea)))
}

/// Whether git key `key` applies where focus is now.
pub fn applies(app: &Tern, key: GitKey) -> bool {
	let Some(origin) = origin(app) else {
		return false;
	};
	let in_block = block(app).is_some();
	let reviewing = block(app).is_some_and(|id| review::is(app, id));
	let graph = in_block && !reviewing;
	let repo = app.session.repos.get(&origin.root);
	let open = repo.and_then(|r| r.open.as_ref());
	match key {
		GitKey::Find => in_block && repo.is_some(),
		GitKey::NewBranch => repo.is_some(),
		GitKey::Undo | GitKey::Redo | GitKey::Back | GitKey::Forward => {
			repo.is_some() && !typing(app)
		},
		GitKey::NextCommit | GitKey::PrevCommit => graph && repo.is_some() && open.is_none(),
		GitKey::NextLine | GitKey::PrevLine => {
			reviewing && open.is_some_and(|o| o.mode == OpenMode::Diff)
		},
		GitKey::Peek => {
			let on_button = app
				.ui
				.focused()
				.is_some_and(|n| app.ui.closest(n, "button,a").is_some());
			let selected = repo.is_some_and(|r| r.sel.commit().is_some());
			graph && !on_button && (peek::root(app).is_some() || (open.is_none() && selected))
		},
		GitKey::SelectWip => !reviewing && repo.is_some() && open.is_none(),
		GitKey::Composer => !reviewing && repo.is_some(),
		GitKey::Refresh => repo.is_some(),
		GitKey::FilterRefs => refs::has_focus(app),
		GitKey::NextHunk
		| GitKey::PrevHunk
		| GitKey::NextFile
		| GitKey::PrevFile
		| GitKey::Wrap
		| GitKey::Whitespace => open.is_some(),
		GitKey::ExpandContext | GitKey::AllContext => open.is_some_and(|o| o.mode != OpenMode::File),
		GitKey::Edit => open.is_some_and(|o| {
			o.home == Scope::Unstaged && editor::can_edit(app, &origin, &o.request.path)
		}),
		GitKey::Stage => {
			open.is_some_and(|o| matches!(o.request.scope, Scope::Staged | Scope::Unstaged))
		},
		GitKey::DiscardLines | GitKey::DiscardFile => {
			open.is_some_and(|o| o.request.scope == Scope::Unstaged)
		},
		GitKey::Comment => reviewing && open.is_some_and(|o| o.mode == OpenMode::Diff),
		GitKey::MarkReviewed => {
			reviewing
				&& open.is_some_and(|o| matches!(o.request.scope, Scope::Staged | Scope::Unstaged))
		},
	}
}

/// Runs git key `key` (where it [`applies`]).
pub fn run(app: &mut Tern, key: GitKey) {
	let _span = tracing::trace_span!("git_key", kind = ?key).entered();
	let Some(origin) = origin(app) else {
		return;
	};
	match key {
		GitKey::Find => in_block(app, &origin, git::find),
		GitKey::NewBranch => toolbar::new_branch(app, &origin),
		GitKey::Undo => toolbar::undo(app, &origin),
		GitKey::Redo => toolbar::redo(app, &origin),
		GitKey::Back => in_block(app, &origin, |app, id| {
			travel::go(app, id, Travel::Back);
		}),
		GitKey::Forward => in_block(app, &origin, |app, id| {
			travel::go(app, id, Travel::Forward);
		}),
		GitKey::NextCommit => step(app, &origin, 1),
		GitKey::PrevCommit => step(app, &origin, -1),
		GitKey::Peek => peek_selected(app, &origin),
		GitKey::SelectWip => {
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.select_wip());
			changes::show(app, &origin);
		},
		GitKey::Composer => changes::focus_composer(app, &origin),
		GitKey::Refresh => app.session.repos.reload(&origin.root),
		GitKey::FilterRefs => refs::focus_filter(app),
		GitKey::NextHunk => in_block(app, &origin, |app, id| diff::hunk(app, id, 1)),
		GitKey::PrevHunk => in_block(app, &origin, |app, id| diff::hunk(app, id, -1)),
		GitKey::NextLine => in_block(app, &origin, |app, id| review::step_line(app, id, 1)),
		GitKey::PrevLine => in_block(app, &origin, |app, id| review::step_line(app, id, -1)),
		GitKey::NextFile => in_block(app, &origin, |app, id| diff::step_file(app, id, 1)),
		GitKey::PrevFile => in_block(app, &origin, |app, id| diff::step_file(app, id, -1)),
		GitKey::Wrap => crate::view::diff::toggle_wrap(app),
		GitKey::Whitespace => in_block(app, &origin, diff::cycle_whitespace),
		GitKey::ExpandContext => in_block(app, &origin, diff::expand_context),
		GitKey::AllContext => in_block(app, &origin, diff::toggle_all_context),
		GitKey::Edit => {
			if let Some(path) = open_path(app, &origin) {
				editor::start(app, &origin, &path);
			}
		},
		GitKey::Stage => stage_key(app, &origin),
		GitKey::DiscardLines => discard_key(app, &origin),
		GitKey::DiscardFile => {
			if let Some(path) = open_path(app, &origin) {
				changes::confirm_discard(app, &origin, &[path]);
			}
		},
		GitKey::Comment => in_block(app, &origin, diff::comment),
		GitKey::MarkReviewed => in_block(app, &origin, review::toggle_open_read),
	}
	app.render();
}

/// Runs `f` with the git block showing `origin`'s repository: the focused
/// one, else one revealed on it.
fn in_block(app: &mut Tern, origin: &Origin, f: impl FnOnce(&mut Tern, u64)) {
	let id = origin
		.block
		.filter(|&id| git::view(app, id).is_some())
		.or_else(|| git::reveal(app, &origin.root));
	if let Some(id) = id {
		f(app, id);
	}
}

/// The path of the file open in `origin`'s diff surface.
fn open_path(app: &Tern, origin: &Origin) -> Option<String> {
	let open = app.session.repos.get(&origin.root)?.open.as_ref()?;
	Some(open.request.path.clone())
}

/// Moves the commit selection (no diff open).
fn step(app: &mut Tern, origin: &Origin, delta: isize) {
	app.session
		.repos
		.with(&origin.root, |repo, _| repo.step(delta));
}

/// Space: opens the peek for the selected commit under its graph row, or
/// closes the open one.
fn peek_selected(app: &mut Tern, origin: &Origin) {
	if peek::close(app) {
		return;
	}
	let Some(id) = origin.block else {
		return;
	};
	let Some(commit) = git::repo(app, id).and_then(|r| r.sel.commit().map(str::to_owned)) else {
		return;
	};
	let Some(row) = graph::row_of(app, id, &commit) else {
		return;
	};
	let x = app.ui.rect(row).raw().x + 120.0;
	peek::open(app, id, &commit, row, x);
}

/// `s` / `u`: the open working-tree side's picked lines, else the whole
/// file go to the other side.
fn stage_key(app: &mut Tern, origin: &Origin) {
	let Some(open) = app
		.session
		.repos
		.get(&origin.root)
		.and_then(|r| r.open.as_ref())
	else {
		return;
	};
	let staged = match open.request.scope {
		Scope::Staged => true,
		Scope::Unstaged => false,
		_ => return,
	};
	let (picked, path) = (!open.rows.is_empty(), open.request.path.clone());
	let action = if staged {
		RowAction::Unstage
	} else {
		RowAction::Stage
	};
	app.session.repos.with(&origin.root, |repo, notes| {
		if picked {
			repo.apply_rows(action, notes);
		} else if staged {
			repo.run(Op::Unstage(vec![path]), notes);
		} else {
			repo.run(Op::Stage(vec![path]), notes);
		}
	});
}

/// `x`: asks to discard the picked lines (unstaged side only).
fn discard_key(app: &mut Tern, origin: &Origin) {
	let picked = app
		.session
		.repos
		.get(&origin.root)
		.and_then(|r| r.open.as_ref())
		.is_some_and(|o| !o.rows.is_empty());
	if picked {
		dialog::open(app, origin, dialog::Form::DiscardRows);
	}
}

/// Esc: closes the commit peek, else, with focus in a git block or tab,
/// the topmost of the repository's transients: the diff's find, the diff,
/// focus in the inspector (back to the graph), the graph's search, the
/// selection. Focus left on a closed part goes to the block's graph. A
/// review's diff stays: only its find closes (the glimpse closes the
/// review). False when nothing closed.
pub fn escape(app: &mut Tern) -> bool {
	if peek::close(app) {
		return true;
	}
	let Some(origin) = origin(app) else {
		return false;
	};
	if block(app).is_some_and(|id| review::is(app, id)) {
		let finding = app
			.session
			.repos
			.get(&origin.root)
			.and_then(|r| r.open.as_ref())
			.is_some_and(|o| o.search.is_some());
		if finding {
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.set_diff_search(None));
			app.render();
		}
		return finding;
	}
	let shown = block(app).and_then(|id| git::view(app, id).map(|v| (id, v.regions.inspector)));
	let in_inspector = shown.is_some_and(|(_, region)| {
		app.ui
			.focused()
			.is_some_and(|f| app.ui.ancestors(f).any(|a| a == region))
	});
	let Some(repo) = app.session.repos.get(&origin.root) else {
		return false;
	};
	let (open, diff_search, search, sel) = (
		repo.open.is_some(),
		repo.open.as_ref().is_some_and(|o| o.search.is_some()),
		repo.search.is_some(),
		repo.sel != Selection::None,
	);
	if !diff_search && !open && in_inspector {
		if let Some((id, _)) = shown {
			graph::focus(app, id);
		}
		return true;
	}
	app.session.repos.with(&origin.root, |repo, _| {
		if diff_search {
			repo.set_diff_search(None);
		} else if open {
			repo.close_file();
		} else if search {
			repo.close_search();
		} else if sel {
			repo.clear_selection();
		}
	});
	app.render();
	if let Some((id, _)) = shown
		&& app
			.ui
			.focused()
			.is_none_or(|f| !app.ui.contains(f) || !app.ui.is_attached(f))
	{
		graph::focus(app, id);
	}
	diff_search || open || search || sel
}
