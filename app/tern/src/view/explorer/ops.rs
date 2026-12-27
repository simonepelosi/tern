//! File operations, clipboard, navigation, and Tern integrations for the Files
//! (Explorer) block.

use std::path::{Path, PathBuf};

use stencil_files::ops::{Op, UndoRecord};
use stencil_i18n::tr;
use stencil_kit::ToastLevel;

use super::{ExplorerClipboard, backend::OpFinished, model::EntryItem};
use crate::{
	session::{
		file::{FileRef, Open, Where},
		hosts::{self, HostId},
	},
	view::{Tern, file},
};

/// Navigates Explorer block `pane_id` to `dir`, resetting selection and scroll.
pub fn navigate(app: &mut Tern, pane_id: u64, dir: PathBuf) {
	if !app.session.navigate_explorer(pane_id, dir) {
		return;
	}
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
	{
		view.clear_selection_and_transient();
	}
	app.render();
}

/// Navigates to the pane's working directory, where the block opened (Home).
pub fn go_home(app: &mut Tern, pane_id: u64) {
	let Some(home) = app.session.pane(pane_id).map(|p| p.dir.path.clone()) else {
		return;
	};
	navigate(app, pane_id, home);
}

/// Steps Back in history.
pub fn go_back(app: &mut Tern, pane_id: u64) {
	if app
		.session
		.update_explorer(pane_id, |b| b.go_back())
		.unwrap_or(false)
	{
		if let Some(view) = app
			.stage
			.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
		{
			view.clear_selection_and_transient();
		}
		app.render();
	}
}

/// Steps Forward in history.
pub fn go_forward(app: &mut Tern, pane_id: u64) {
	if app
		.session
		.update_explorer(pane_id, |b| b.go_forward())
		.unwrap_or(false)
	{
		if let Some(view) = app
			.stage
			.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
		{
			view.clear_selection_and_transient();
		}
		app.render();
	}
}

/// Steps Up to the parent directory.
pub fn go_up(app: &mut Tern, pane_id: u64) {
	let prev = app
		.session
		.pane(pane_id)
		.and_then(|p| p.explorer())
		.map(|b| b.dir.clone());
	if app
		.session
		.update_explorer(pane_id, |b| b.go_up())
		.unwrap_or(false)
	{
		if let Some(view) = app
			.stage
			.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
		{
			view.clear_selection_and_transient();
			// Remember the folder we came from so we can select it once listed.
			view.pending_select = prev;
		}
		app.render();
	}
}

/// Activates an entry: enters folders, opens files as a Tern File block
/// (or SQLite/Board/Notebook block via `file::open_from`!).
pub fn activate_entry(app: &mut Tern, pane_id: u64, entry: &EntryItem, beside: bool) {
	if entry.is_dir() {
		navigate(app, pane_id, entry.path.clone());
		return;
	}
	let host = hosts::host_of(pane_id);
	let how = if beside {
		Where::Beside
	} else {
		Where::Default
	};
	file::open_from(
		app,
		Open::new(FileRef { host, path: entry.path.clone() }, how),
		crate::plugins::Origin::Files,
	);
}

/// Opens a file path in a Tern File block with explicit placement.
pub fn open_file(app: &mut Tern, host: HostId, path: PathBuf, how: Where) {
	file::open_from(app, Open::new(FileRef { host, path }, how), crate::plugins::Origin::Files);
}

/// Opens a new terminal shell pane in `dir` beside the Files block.
pub fn open_terminal_here(app: &mut Tern, pane_id: u64, dir: PathBuf) {
	app.session.focus(pane_id);
	app.session.split_in(crate::layout::Axis::Row, dir);
	app.render();
}

/// Opens a Git block on the repository containing `dir`.
pub fn open_git_block(app: &mut Tern, pane_id: u64, repo: PathBuf) {
	let host = hosts::host_of(pane_id);
	let place = stencil_git::repos::Place { host, root: repo };
	app.session.new_git(place, Where::Beside);
	app.render();
}

/// Copies the selected paths to the Explorer clipboard (`cut = false`).
pub fn copy_selected(app: &mut Tern, pane_id: u64) {
	let paths = selected_paths(app, pane_id);
	if paths.is_empty() {
		return;
	}
	let count = paths.len();
	app.explorer.clipboard =
		Some(ExplorerClipboard { host: hosts::host_of(pane_id), paths, cut: false });
	toast(app, ToastLevel::Info, tr!("files_carly.explorer.copied_items", count = count));
	app.render();
}

/// Cuts the selected paths to the Explorer clipboard (`cut = true`).
pub fn cut_selected(app: &mut Tern, pane_id: u64) {
	let paths = selected_paths(app, pane_id);
	if paths.is_empty() {
		return;
	}
	let count = paths.len();
	app.explorer.clipboard =
		Some(ExplorerClipboard { host: hosts::host_of(pane_id), paths, cut: true });
	toast(app, ToastLevel::Info, tr!("files_carly.explorer.cut_items_toast", count = count));
	app.render();
}

/// Pastes clipboard items into `pane_id`'s current directory (or `into` if
/// given).
pub fn paste_into(app: &mut Tern, pane_id: u64, into: Option<PathBuf>) {
	let Some(clip) = app.explorer.clipboard.clone() else {
		return;
	};
	let host = hosts::host_of(pane_id);
	if clip.host != host {
		toast(
			app,
			ToastLevel::Warning,
			tr!("files_carly.explorer.cannot_paste_across_different_hosts_yet"),
		);
		return;
	}
	let dest = into.or_else(|| {
		app.session
			.pane(pane_id)
			.and_then(|p| p.explorer())
			.map(|b| b.dir.clone())
	});
	let Some(dest) = dest else {
		return;
	};
	let op = if clip.cut {
		Op::Move { items: clip.paths.clone(), into: dest }
	} else {
		Op::Copy { items: clip.paths.clone(), into: dest }
	};
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
	{
		view.backend.run_op(op);
	}
	if clip.cut {
		app.explorer.clipboard = None;
	}
	app.render();
}

/// Duplicates the selected items inside the current folder.
pub fn duplicate_selected(app: &mut Tern, pane_id: u64) {
	let paths = selected_paths(app, pane_id);
	if paths.is_empty() {
		return;
	}
	let Some(dir) = app
		.session
		.pane(pane_id)
		.and_then(|p| p.explorer())
		.map(|b| b.dir.clone())
	else {
		return;
	};
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
	{
		view.backend.run_op(Op::Copy { items: paths, into: dir });
	}
	app.render();
}

/// Moves the selected items to the Trash (undoable).
pub fn trash_selected(app: &mut Tern, pane_id: u64) {
	let paths = selected_paths(app, pane_id);
	if paths.is_empty() {
		return;
	}
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
	{
		view.backend.run_op(Op::Trash { items: paths });
	}
	app.render();
}

/// Creates a new folder or file inside `pane_id`'s current directory with a
/// unique name, then immediately enters inline rename on it.
pub fn create_new(app: &mut Tern, pane_id: u64, is_dir: bool) {
	let Some(dir) = app
		.session
		.pane(pane_id)
		.and_then(|p| p.explorer())
		.map(|b| b.dir.clone())
	else {
		return;
	};
	let base_name = if is_dir {
		"Untitled Folder"
	} else {
		"untitled.txt"
	};
	let existing: Vec<String> = app
		.stage
		.registered::<crate::view::explorer::ExplorerView>(pane_id)
		.map(|v| v.visible.iter().map(|e| e.name.clone()).collect())
		.unwrap_or_default();
	let name = unique_name(base_name, &existing);
	let target = dir.join(&name);
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
	{
		view.pending_rename = Some(target.clone());
		view.pending_select = Some(target.clone());
		view
			.backend
			.run_op(Op::Create { path: target, dir: is_dir });
	}
	app.render();
}

/// Begins inline renaming of `path` (or the primary selected entry).
pub fn start_rename(app: &mut Tern, pane_id: u64, path: Option<PathBuf>) {
	let target = path.or_else(|| primary_selected_path(app, pane_id));
	let Some(target) = target else {
		return;
	};
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
	{
		view.renaming = Some(target);
		view.rename_needs_focus = true;
	}
	app.render();
}

/// Commits an inline rename from `from` to `new_name`.
pub fn commit_rename(app: &mut Tern, pane_id: u64, from: PathBuf, new_name: &str) {
	let trimmed = new_name.trim();
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
	{
		view.renaming = None;
		view.rename_needs_focus = false;
	}
	if trimmed.is_empty()
		|| trimmed.contains('/')
		|| trimmed.contains('\\')
		|| trimmed == "."
		|| trimmed == ".."
	{
		app.render();
		return;
	}
	let Some(parent) = from.parent() else {
		app.render();
		return;
	};
	let to = parent.join(trimmed);
	if to == from {
		app.render();
		return;
	}
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
	{
		view.pending_select = Some(to.clone());
		view.backend.run_op(Op::Rename { from, to });
	}
	app.render();
}

/// Cancels an active inline rename.
pub fn cancel_rename(app: &mut Tern, pane_id: u64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
	{
		view.renaming = None;
		view.rename_needs_focus = false;
	}
	app.render();
}

/// Undoes the last file operation in `pane_id`.
pub fn undo(app: &mut Tern, pane_id: u64) {
	let ran = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
		.is_some_and(|v| v.backend.undo());
	if ran {
		app.render();
	}
}

/// Redoes the last undone file operation in `pane_id`.
pub fn redo(app: &mut Tern, pane_id: u64) {
	let ran = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
		.is_some_and(|v| v.backend.redo());
	if ran {
		app.render();
	}
}

/// Copies the selected path(s) (or current directory) to the system clipboard.
pub fn copy_paths_to_clipboard(app: &mut Tern, pane_id: u64, paths: Vec<PathBuf>) {
	let text = if paths.is_empty() {
		app.session
			.pane(pane_id)
			.and_then(|p| p.explorer())
			.map(|b| b.dir.display().to_string())
			.unwrap_or_default()
	} else {
		paths
			.iter()
			.map(|p| p.display().to_string())
			.collect::<Vec<_>>()
			.join("\n")
	};
	if !text.is_empty() {
		app.system.set_clipboard(stencil_window::ClipboardData {
			text: Some(text),
			..stencil_window::ClipboardData::default()
		});
		toast(app, ToastLevel::Info, tr!("files_carly.files_phone_acts.copied_path"));
	}
}

/// Reveals `path` in the OS file manager (macOS Finder / Windows Explorer /
/// Linux).
pub fn reveal_in_os(app: &mut Tern, host: HostId, path: &Path) {
	if hosts::on_this_machine(host) {
		app.system.reveal_path(path.to_path_buf());
	}
}

/// Opens `path` with the OS default application.
pub fn open_in_default_app(app: &mut Tern, host: HostId, path: &Path) {
	if hosts::on_this_machine(host) {
		app.system.open_path(path.to_path_buf());
	}
}

/// Has open files follow what a finished file operation in `pane_id` renamed
/// or moved, and surfaces its outcome as a toast.
pub fn handle_op_done(app: &mut Tern, pane_id: u64, done: OpFinished) {
	let pairs = match &done.outcome.record {
		Some(UndoRecord::Renamed { from, to }) => vec![(from.clone(), to.clone())],
		Some(UndoRecord::Moved { pairs }) => pairs.clone(),
		_ => Vec::new(),
	};
	let host = hosts::host_of(pane_id);
	for (from, to) in pairs {
		file::moved(app, &FileRef { host, path: from }, &FileRef { host, path: to });
	}
	if let Some((_, err)) = done.outcome.errors.first() {
		toast(app, ToastLevel::Error, err.clone());
		return;
	}
	if done.was_undo {
		toast(app, ToastLevel::Info, tr!("files_carly.explorer.undid_file_operation"));
	} else if done.was_redo {
		toast(app, ToastLevel::Info, tr!("files_carly.explorer.redid_file_operation"));
	}
}

/// Returns all currently selected paths in `pane_id`.
pub fn selected_paths(app: &Tern, pane_id: u64) -> Vec<PathBuf> {
	let Some(view) = app
		.stage
		.registered::<crate::view::explorer::ExplorerView>(pane_id)
	else {
		return Vec::new();
	};
	view.selected_paths()
}

/// Returns the cursor/primary selected path in `pane_id`.
pub fn primary_selected_path(app: &Tern, pane_id: u64) -> Option<PathBuf> {
	let view = app
		.stage
		.registered::<crate::view::explorer::ExplorerView>(pane_id)?;
	view.primary_selected().map(|e| e.path.clone())
}

fn unique_name(base: &str, existing: &[String]) -> String {
	if !existing.iter().any(|n| n.eq_ignore_ascii_case(base)) {
		return base.to_owned();
	}
	let (stem, ext) = match base.rsplit_once('.') {
		Some((s, e)) if !s.is_empty() => (s, Some(e)),
		_ => (base, None),
	};
	for n in 2..1000 {
		let cand = match ext {
			Some(e) => format!("{stem} {n}.{e}"),
			None => format!("{stem} {n}"),
		};
		if !existing.iter().any(|e| e.eq_ignore_ascii_case(&cand)) {
			return cand;
		}
	}
	format!("{base}-new")
}

fn toast(app: &mut Tern, level: ToastLevel, text: impl Into<String>) {
	let msg = text.into();
	stencil_kit::toast_level(&mut app.ui, level, &msg, "");
}
