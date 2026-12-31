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
	notes::Level,
	ops::Op,
	repo::{OpenMode, RowAction, Selection, Travel},
};
use stencil_i18n::tr;
use stencil_ui::{NodeId, Tag};

use crate::view::{
	Tern, files,
	git::{
		self, Origin, changes, dialog, diff, editor, graph, merge, peek, rebase, refs, review,
		toolbar, travel,
	},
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
	if block(app).is_some_and(|id| editor::is_editing(app, id)) {
		return matches!(key, GitKey::Find | GitKey::NextHunk | GitKey::PrevHunk);
	}
	let reviewing = block(app).is_some_and(|id| review::is(app, id));
	let graph = in_block && !reviewing;
	let repo = app.session.repos.get(&origin.root);
	let open = repo.and_then(|r| r.open.as_ref());
	let phone = crate::view::phone::on(app);
	let rebasing = !phone && repo.is_some_and(|r| r.rebase.is_some());
	let rewording = !phone
		&& repo
			.and_then(|r| r.rebase.as_ref())
			.is_some_and(|s| s.rewording_sha.is_some());
	let merge_open = !phone && repo.is_some_and(|r| r.merge.is_some());
	match key {
		GitKey::Find => in_block && repo.is_some() && !rebasing,
		GitKey::NewBranch => repo.is_some() && !rebasing,
		GitKey::Fetch => in_block && repo.is_some() && !rebasing,
		GitKey::Undo | GitKey::Redo => repo.is_some() && !typing(app) && !rebasing,
		GitKey::Back | GitKey::Forward => repo.is_some() && !typing(app) && !rebasing,
		GitKey::NextCommit | GitKey::PrevCommit => {
			(graph && repo.is_some() && open.is_none() && !rewording && !merge_open)
				|| (in_block
					&& !typing(app)
					&& !rebasing
					&& !merge_open
					&& open.is_some_and(|o| {
						o.mode == OpenMode::History && o.history.as_ref().is_some_and(|h| !h.is_empty())
					}))
		},
		GitKey::FirstParent
		| GitKey::FirstChild
		| GitKey::JumpHead
		| GitKey::JumpUpstream
		| GitKey::FirstCommit
		| GitKey::LastCommit => graph && repo.is_some() && open.is_none() && !rebasing && !merge_open,
		GitKey::FileHistory => {
			!typing(app)
				&& !rebasing
				&& !merge_open
				&& repo.is_some_and(|r| {
					open.is_some()
						|| changes::files::focused_file(app).is_some()
						|| git::palette::context_file(r).is_some()
				})
		},
		GitKey::NextLine | GitKey::PrevLine => {
			reviewing && open.is_some_and(|o| o.mode == OpenMode::Diff)
		},
		GitKey::Peek => {
			let on_button = app
				.ui
				.focused()
				.is_some_and(|n| app.ui.closest(n, "button,a").is_some());
			let selected = repo.is_some_and(|r| r.sel.commit().is_some());
			graph
				&& !rebasing
				&& !on_button
				&& !merge_open
				&& (peek::root(app).is_some() || (open.is_none() && selected))
		},
		GitKey::SelectWip => {
			!reviewing && !rebasing && repo.is_some() && open.is_none() && !merge_open
		},
		GitKey::Composer => !reviewing && !rebasing && repo.is_some(),
		GitKey::Refresh => repo.is_some() && !rebasing,
		GitKey::FilterRefs => refs::has_focus(app),
		GitKey::NextHunk | GitKey::PrevHunk | GitKey::Wrap => open.is_some() || merge_open,
		GitKey::NextFile | GitKey::PrevFile | GitKey::Whitespace => open.is_some(),
		GitKey::ExpandContext | GitKey::AllContext => open.is_some_and(|o| o.mode != OpenMode::File),
		GitKey::Edit => open.is_some_and(|o| {
			o.home == Scope::Unstaged && editor::can_edit(app, &origin, &o.request.path)
		}),
		GitKey::Stage => {
			!rebasing
				&& open.is_some_and(|o| matches!(o.request.scope, Scope::Staged | Scope::Unstaged))
		},
		GitKey::DiscardLines | GitKey::DiscardFile => {
			!rebasing && open.is_some_and(|o| o.request.scope == Scope::Unstaged)
		},
		GitKey::Comment => reviewing && open.is_some_and(|o| o.mode == OpenMode::Diff),
		GitKey::MarkReviewed => {
			reviewing
				&& open.is_some_and(|o| matches!(o.request.scope, Scope::Staged | Scope::Unstaged))
		},
		GitKey::ExternalDiff => {
			cfg!(desktop)
				&& in_block
				&& git::menus::here(&origin)
				&& open.is_some_and(|o| o.mode == OpenMode::Diff)
		},
		GitKey::SaveMerge => merge_open,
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
		GitKey::FirstParent => {
			git::flush_deferred_detail(app);
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.step_first_parent());
		},
		GitKey::FirstChild => {
			git::flush_deferred_detail(app);
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.step_first_child());
		},
		GitKey::JumpHead => {
			git::flush_deferred_detail(app);
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.jump_head());
		},
		GitKey::JumpUpstream => {
			git::flush_deferred_detail(app);
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.jump_head_upstream());
		},
		GitKey::FirstCommit => {
			git::flush_deferred_detail(app);
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.jump_first_commit());
		},
		GitKey::LastCommit => {
			git::flush_deferred_detail(app);
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.jump_last_commit());
		},
		GitKey::Fetch => app.session.repos.fetch(&origin.root),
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
		GitKey::FileHistory => open_file_history(app, &origin),
		GitKey::NextHunk => in_block(app, &origin, |app, id| {
			if !crate::view::phone::on(app) && git::repo(app, id).is_some_and(|r| r.merge.is_some()) {
				merge::step_conflict(app, id, 1);
			} else {
				diff::hunk(app, id, 1);
			}
		}),
		GitKey::PrevHunk => in_block(app, &origin, |app, id| {
			if !crate::view::phone::on(app) && git::repo(app, id).is_some_and(|r| r.merge.is_some()) {
				merge::step_conflict(app, id, -1);
			} else {
				diff::hunk(app, id, -1);
			}
		}),
		GitKey::NextLine => in_block(app, &origin, |app, id| review::step_line(app, id, 1)),
		GitKey::PrevLine => in_block(app, &origin, |app, id| review::step_line(app, id, -1)),
		GitKey::NextFile => in_block(app, &origin, |app, id| diff::step_file(app, id, 1)),
		GitKey::PrevFile => in_block(app, &origin, |app, id| diff::step_file(app, id, -1)),
		GitKey::Wrap => {
			if !crate::view::phone::on(app)
				&& app
					.session
					.repos
					.get(&origin.root)
					.is_some_and(|r| r.merge.is_some())
			{
				in_block(app, &origin, merge::toggle_wrap);
			} else {
				crate::view::diff::toggle_wrap(app);
			}
		},
		GitKey::Whitespace => in_block(app, &origin, diff::cycle_whitespace),
		GitKey::ExpandContext => in_block(app, &origin, diff::expand_context),
		GitKey::AllContext => in_block(app, &origin, diff::toggle_all_context),
		GitKey::Edit => {
			if let Some(id) = block(app) {
				editor::start_inline(app, id);
			} else if let Some(path) = open_path(app, &origin) {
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
		GitKey::ExternalDiff =>
		{
			#[cfg(desktop)]
			if let Some(path) = open_path(app, &origin) {
				git::menus::external_diff(app, &origin, &path);
			}
		},
		GitKey::SaveMerge => in_block(app, &origin, merge::save),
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

/// Moves the commit selection (no diff open), deferring commit detail on rapid
/// key repeats, steps File History commits when History mode is active, or
/// steps in the active interactive rebase panel.
fn step(app: &mut Tern, origin: &Origin, delta: isize) {
	let phone = crate::view::phone::on(app);
	let (in_history, rebasing) = app
		.session
		.repos
		.get(&origin.root)
		.map_or((false, false), |r| {
			(
				r.open.as_ref().is_some_and(|o| o.mode == OpenMode::History),
				!phone && r.rebase.is_some(),
			)
		});
	if in_history {
		app.session.repos.with(&origin.root, |repo, _| {
			repo.step_history(delta);
		});
	} else if rebasing {
		app.session.repos.with(&origin.root, |repo, _| {
			repo.step_rebase_selection(delta);
		});
	} else {
		let repeat = app.input.key_repeat;
		git::step_commit(app, origin, delta, repeat);
	}
}

/// ⌥H / Alt+H: opens File History for the active or focused file
/// (toggling back to Diff if already in History mode for that file).
fn open_file_history(app: &mut Tern, origin: &Origin) {
	let open_mode = app
		.session
		.repos
		.get(&origin.root)
		.and_then(|r| r.open.as_ref())
		.map(|o| o.mode);
	if let Some(mode) = open_mode {
		let next = if mode == OpenMode::History {
			OpenMode::Diff
		} else {
			OpenMode::History
		};
		if dialog::guard_unsaved(app, origin, dialog::AfterUnsaved::SetMode(next)) {
			return;
		}
		in_block(app, origin, |app, id| {
			git::with_repo(app, id, |repo, _| repo.set_mode(next));
		});
		return;
	}
	let request = changes::files::focused_file(app).or_else(|| {
		app.session
			.repos
			.get(&origin.root)
			.and_then(git::palette::context_file)
	});
	let Some(mut request) = request else {
		return;
	};
	let wip = matches!(request.scope, Scope::Staged | Scope::Unstaged);
	in_block(app, origin, |app, id| {
		git::with_repo(app, id, |repo, _| {
			if wip && repo.sel != Selection::Wip {
				repo.select_wip();
			}
			request.whitespace = repo.whitespace;
			repo.open_file(request, OpenMode::History);
		});
	});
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

/// Whether keyboard focus is missing, detached, or stranded inside `hidden`.
fn focus_stranded(app: &Tern, hidden: Option<NodeId>) -> bool {
	app.ui
		.focused()
		.is_none_or(|f| !app.ui.contains(f) || !app.ui.is_attached(f))
		|| hidden.is_some_and(|root| app.ui.contains(root) && app.ui.focused_within(root).is_some())
}

/// Moves focus out of a newly hidden File History pane back into the open
/// Diff or File surface.
fn refocus_surface_mode(app: &mut Tern, id: u64, mode: OpenMode) {
	let history = diff::history_node(app, id);
	if !focus_stranded(app, history) {
		return;
	}
	if mode == OpenMode::File {
		editor::focus(app, id);
	}
	if focus_stranded(app, history) {
		diff::focus(app, id);
	}
}

/// `Cmd+W` 3-tier close stack inside a git block:
/// 1. File History open → close File History (returning to Diff/File if open
///    underneath, else to the graph).
/// 2. Expanded Diff / File view open → close Diff/File view back to the graph.
/// 3. Otherwise return `false` so `Cmd+W` closes the pane normally.
pub fn close_layer(app: &mut Tern) -> bool {
	let Some(id) = block(app) else {
		return false;
	};
	let Some(origin) = Origin::block(app, id) else {
		return false;
	};
	if review::is(app, id) {
		let mut unwound = None;
		app.session.repos.with(&origin.root, |repo, _| {
			if let Some(open) = &repo.open
				&& open.mode == OpenMode::History
			{
				let prev = open.prev_mode.unwrap_or(OpenMode::Diff);
				repo.set_mode(prev);
				unwound = Some(prev);
			}
		});
		if let Some(prev) = unwound {
			app.render();
			refocus_surface_mode(app, id, prev);
			return true;
		}
		return false;
	}
	if dialog::guard_unsaved(app, &origin, dialog::AfterUnsaved::CloseFile) {
		app.render();
		return true;
	}
	let mut closed = false;
	app.session.repos.with(&origin.root, |repo, _| {
		closed = repo.close_layer();
	});
	if !closed {
		return false;
	}
	app.render();
	let open_mode = app
		.session
		.repos
		.get(&origin.root)
		.and_then(|r| r.open.as_ref())
		.map(|o| o.mode);
	match open_mode {
		None => {
			let surface = git::view(app, id).map(|v| v.regions.surface);
			if focus_stranded(app, surface) {
				graph::focus(app, id);
			}
		},
		Some(mode) => refocus_surface_mode(app, id, mode),
	}
	true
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
	if let Some(id) = block(app)
		&& (git::prompt::cancel(app, id) || graph::escape(app, id))
	{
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
	let phone = crate::view::phone::on(app);
	let (open, merge_open, diff_search, search, sel, rebasing, planned, rewording) = (
		repo.open.is_some(),
		!phone && repo.merge.is_some(),
		repo.open.as_ref().is_some_and(|o| o.search.is_some()),
		repo.search.is_some(),
		repo.sel != Selection::None,
		!phone && repo.rebase.is_some(),
		repo
			.rebase
			.as_ref()
			.is_some_and(stencil_git::rebase::RebaseSession::is_modified),
		!phone
			&& repo
				.rebase
				.as_ref()
				.is_some_and(|r| r.rewording_sha.is_some()),
	);
	if !diff_search
		&& let Some((id, _)) = shown
		&& git::inspector::cancel_inline_reword(app, id)
	{
		app.render();
		git::inspector::focus(app, id);
		return true;
	}
	if rebasing && !open && !merge_open {
		if let Some((id, _)) = shown
			&& rebase::cancel_drag(app, id)
		{
			app.render();
			return true;
		}
		if rewording {
			app.session.repos.with(&origin.root, |repo, _| {
				repo.edit_rebase(stencil_git::rebase::RebaseSession::cancel_reword);
			});
			app.render();
			if let Some((id, _)) = shown {
				rebase::focus(app, id);
			}
			return true;
		}
		// Esc is pressed in passing: only the Cancel button drops a plan the
		// user worked on.
		if planned {
			app.session.repos.notes.push(
				Level::Info,
				tr!("git.rebase.plan_stays_open"),
				tr!("git.rebase.cancel_discards_it"),
			);
			app.render();
			return true;
		}
		app.session
			.repos
			.with(&origin.root, |repo, _| repo.cancel_rebase());
		app.render();
		if let Some((id, _)) = shown {
			graph::focus(app, id);
		}
		return true;
	}
	if !diff_search && !open && !merge_open && in_inspector {
		if let Some((id, _)) = shown {
			graph::focus(app, id);
		}
		return true;
	}
	if !diff_search && merge_open {
		if let Some((id, _)) = shown {
			merge::escape(app, id);
		} else {
			app.session
				.repos
				.with(&origin.root, |repo, _| repo.close_conflict());
		}
	} else {
		if !diff_search
			&& open
			&& dialog::guard_unsaved(app, &origin, dialog::AfterUnsaved::CloseFile)
		{
			app.render();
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
	}
	app.render();
	if let Some((id, _)) = shown
		&& app
			.ui
			.focused()
			.is_none_or(|f| !app.ui.contains(f) || !app.ui.is_attached(f))
	{
		graph::focus(app, id);
	}
	diff_search || merge_open || open || search || sel
}
