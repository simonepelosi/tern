//! DB4S project files (`.sqbpro`) for a SQLite block: Open Project…, Save
//! Project, Save Project As…, Save All and Close Project.
//!
//! A block's project ([`SqliteBlock::project`]) is kept current by the
//! areas as they change (browse tabs and table settings, SQL tabs, plot
//! settings); saving adds what DB4S reads live (the database path,
//! read-only, the five pragmas, attached databases) on the connection and
//! the Structure area's expanded rows, and the engine builds its XML,
//! written to the file on the block's host as the block's document
//! ([`file::open_document`]; on every host). Opening hands the file to
//! the block's opening path, which applies it (another host's is read
//! the same way first). Where to open or save one is a path ask on the
//! block's host ([`pathask`]). Close Project asks to save
//! when saving now would write something other than the file holds (DB4S
//! "Do you want to save the changes made to the project file?").

use std::path::{Path, PathBuf};

use stencil_db::sqlite::{
	ops::Op,
	project::{self as sqbpro, Project},
};
use stencil_editor::Load;
use stencil_i18n::tr;
use stencil_kit::{MenuItem, ToastLevel};
use stencil_ui::Document;
use stencil_window::system::{DialogResult, FileFilter, MessageBox, MessageKind};
use tern_icons::Icon;

use super::{Reload, SqliteView, execute, structure, tools};
use crate::{
	session::{
		Pane,
		file::{FileRef, Where},
		hosts,
		sqlite::Target,
	},
	settings::sqlite::PROJECT_EXTENSION,
	view::{
		Tern,
		ask::Question,
		file::{self, DocHandle, SaveState},
		guard,
		keymap::{self, SqliteChord, sqlite::tools::Key as Chord},
		pathask::{self, PathAsk, PathKind},
	},
};

/// A project file read or written as its block's document.
pub struct Io {
	/// The block's document on it.
	handle: DocHandle,
	/// The file's path on the block's host.
	path:   PathBuf,
	/// What for.
	job:    Job,
}

/// What an [`Io`] does.
enum Job {
	/// Reads the file: for the block's open (`open`), else only to know
	/// what it holds ([`unsaved`]).
	Read {
		/// The open waits for it.
		open: bool,
	},
	/// Writes `xml`; closes the project after (`close`).
	Write {
		/// The project's XML.
		xml:   String,
		/// Close the project once saved.
		close: bool,
		/// The fileless SQL tabs it holds ([`execute::fileless`]).
		tabs:  Vec<(u32, u64)>,
	},
}

/// `path` on block `id`'s host.
fn host_file(id: u64, path: &Path) -> FileRef {
	FileRef { host: hosts::host_of(id), path: path.to_path_buf() }
}

/// Reads project `path` for block `id`'s open ([`super::project_read`]
/// takes it).
pub fn read(app: &mut Tern, id: u64, path: PathBuf) {
	start_io(app, id, path, Job::Read { open: true });
}

/// Writes block `id`'s project `xml` to `path` (its document on the
/// block's host); once written it is the block's project file ([`saved`]).
pub fn write(
	app: &mut Tern,
	id: u64,
	path: PathBuf,
	xml: String,
	close: bool,
	tabs: Vec<(u32, u64)>,
) {
	start_io(app, id, path, Job::Write { xml, close, tabs });
}

/// Starts `job` on `path` as block `id`'s document, replacing any it had
/// (a read for [`unsaved`] only gives way).
fn start_io(app: &mut Tern, id: u64, path: PathBuf, job: Job) {
	let file = host_file(id, &path);
	let create = matches!(job, Job::Write { .. });
	let handle = file::open_document(app, id, &file, create);
	if let Job::Write { xml, .. } = &job {
		file::replace_document(app, handle, xml);
		file::save_document(app, handle, None, None, false);
	}
	tracing::debug!(id, path = %path.display(), write = create, "project file as a document");
	let old = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.project_io.replace(Io { handle, path, job }));
	if let Some(old) = old.filter(|o| o.handle != handle) {
		file::close_document(app, old.handle);
	}
}

/// Takes block `id`'s project file read or write once it ended, and reads
/// the project file for [`unsaved`] when its contents aren't known;
/// whether anything landed.
pub fn poll(app: &mut Tern, id: u64) -> bool {
	let Some(view) = app.stage.registered::<crate::view::sqlite::SqliteView>(id) else {
		return false;
	};
	let Some(io) = &view.project_io else {
		let file = app
			.session
			.pane(id)
			.and_then(Pane::sqlite)
			.and_then(|b| b.project_file.clone());
		if let Some(path) = file
			&& view.is_open()
			&& view.project_disk.as_ref().is_none_or(|(p, _)| *p != path)
		{
			start_io(app, id, path, Job::Read { open: false });
		}
		return false;
	};
	let (handle, reads) = (io.handle, matches!(io.job, Job::Read { .. }));
	let ended = if reads {
		let Some(state) = file::document(app, handle) else {
			return false;
		};
		match (&state.load, &state.text) {
			(Load::Opening | Load::Loading { .. }, _) => return false,
			(Load::Failed(failure), _) => Err(
				state
					.failed
					.as_ref()
					.map_or_else(|| failure.detail.clone(), ToString::to_string),
			),
			(_, None) => Err(tr!("sqlite.project.the_project_file_isn_t_text").into_owned()),
			(_, Some(text)) => Ok(text.to_string()),
		}
	} else {
		match file::document_save_state(app, handle) {
			SaveState::Saved { .. } => Ok(String::new()),
			SaveState::Failed(why) => Err(why),
			// Saving the project replaces what the file holds.
			SaveState::Changed(disk) => {
				file::save_document(app, handle, None, Some(disk.hash), false);
				return false;
			},
			SaveState::Idle | SaveState::Saving => return false,
		}
	};
	let Some(Io { path, job, .. }) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.project_io.take())
	else {
		return false;
	};
	file::close_document(app, handle);
	match job {
		Job::Read { open } => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::sqlite::SqliteView>(id)
			{
				// Unreadable: what it holds differs from any project.
				let xml = ended.clone().unwrap_or_default();
				view.project_disk = Some((path.clone(), xml));
			}
			if open {
				super::project_read(app, id, &path, ended);
			}
		},
		Job::Write { xml, close, tabs } => match ended {
			Ok(_) => {
				if let Some(view) = app
					.stage
					.registered_mut::<crate::view::sqlite::SqliteView>(id)
				{
					view.project_disk = Some((path.clone(), xml));
				}
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Success,
					&tr!("sqlite.project.saved_the_project"),
					&crate::session::display_path(&path),
				);
				saved(app, id, &path, close, &tabs);
			},
			Err(why) => {
				tracing::warn!(id, path = %path.display(), error = %why, "couldn't save the project");
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					&tr!("sqlite.project.couldn_t_save_the_project"),
					&why,
				);
				execute::project_unsaved(app, id);
			},
		},
	}
	true
}

/// The project file type the dialogs offer.
fn filters() -> Vec<FileFilter> {
	vec![
		FileFilter {
			name:       tr!("sqlite.project.sqlite_project_files_sqbpro").into_owned(),
			extensions: vec![PROJECT_EXTENSION.to_owned()],
		},
		FileFilter {
			name:       tr!("sqlite.project.all_files").into_owned(),
			extensions: vec![String::from("*")],
		},
	]
}

/// Open Project…: asks which file on block `id`'s host.
pub fn ask_open(app: &mut Tern, id: u64) {
	let host = hosts::host_of(id);
	let ask = PathAsk {
		host,
		dir: super::host_dialog_dir(app, host),
		title: tr!("sqlite.project.open_project").into_owned(),
		kind: PathKind::Open { exts: vec![PROJECT_EXTENSION.to_owned()] },
		button: Some(tr!("sqlite.project.open").into_owned()),
		filters: filters(),
	};
	pathask::ask(app, ask, |app: &mut Tern, file: Option<FileRef>| {
		if let Some(file) = file {
			super::note_host_dir(app, &file);
			app.session.switch_host(file.host);
			open_path(app, &file.path);
		}
	});
}

/// Opens project `path`: its database in a block with the project applied.
pub fn open_path(app: &mut Tern, path: &Path) {
	super::open_path(app, path, false, Where::Default);
}

/// Whether block `id` holds a database a project can name (not in
/// memory).
fn has_file(app: &Tern, id: u64) -> bool {
	app.session
		.pane(id)
		.and_then(Pane::sqlite)
		.is_some_and(|b| !matches!(b.target, Target::Memory))
}

/// Save Project: to the block's project file, or asks where first;
/// `close` closes the project once saved. Every save that does not start or
/// fails stops a close waiting for it ([`execute::project_unsaved`]).
pub fn save(app: &mut Tern, id: u64, close: bool) {
	if !has_file(app, id) {
		return execute::project_unsaved(app, id);
	}
	match app
		.session
		.pane(id)
		.and_then(Pane::sqlite)
		.and_then(|b| b.project_file.clone())
	{
		Some(path) => save_to(app, id, &path, close),
		None => ask_save_as(app, id, close),
	}
}

/// Save Project As…: asks where (DB4S's default: the database's name with
/// `.sqbpro`, beside it).
pub fn ask_save_as(app: &mut Tern, id: u64, close: bool) {
	if !has_file(app, id) {
		return execute::project_unsaved(app, id);
	}
	let block = app.session.pane(id).and_then(Pane::sqlite);
	let current = block.and_then(|b| b.project_file.clone());
	let db = block.and_then(|b| b.target.path().map(Path::to_path_buf));
	let base = current.as_deref().or(db.as_deref());
	let name = base
		.and_then(Path::file_stem)
		.map(|s| format!("{}.{PROJECT_EXTENSION}", s.display()));
	let host = hosts::host_of(id);
	let dir = base
		.and_then(Path::parent)
		.map(Path::to_path_buf)
		.or_else(|| super::host_dialog_dir(app, host));
	let ask = PathAsk {
		host,
		dir,
		title: tr!("sqlite.project.save_project").into_owned(),
		kind: PathKind::Save {
			name: name.unwrap_or_else(|| {
				tr!(
					"sqlite.project.project_project_extension",
					PROJECT_EXTENSION = stencil_i18n::Arg::display(&(PROJECT_EXTENSION))
				)
			}),
			exts: vec![PROJECT_EXTENSION.to_owned()],
		},
		button: Some(tr!("sqlite.project.save").into_owned()),
		filters: filters(),
	};
	pathask::ask(app, ask, move |app: &mut Tern, file: Option<FileRef>| {
		if let Some(file) = file {
			super::note_host_dir(app, &file);
			save_to(app, id, &sqbpro::with_extension(&file.path), close);
		} else {
			execute::project_unsaved(app, id);
		}
		app.render();
	});
}

/// The block's project as saving it now writes it, before what the
/// connection adds: the Structure area's expanded rows put in.
fn current(app: &Tern, id: u64) -> Option<Project> {
	let view = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)?;
	let block = app.session.pane(id).and_then(Pane::sqlite)?;
	let mut project = block.project.clone();
	project.structure.expanded = structure::expanded(view);
	super::set_main_tab(&mut project, block.area);
	Some(project)
}

/// Writes block `id`'s project to `path` (the connection adds the
/// database, read-only, pragmas and attachments); `close` closes it after.
pub fn save_to(app: &mut Tern, id: u64, path: &Path, close: bool) {
	execute::flush(app, id);
	let tabs = execute::fileless(app, id);
	let Some(project) = current(app, id) else {
		return execute::project_unsaved(app, id);
	};
	let expanded = project.structure.expanded.clone();
	app.session
		.update_sqlite_project(id, |p| p.structure.expanded = expanded);
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.filter(|v| v.is_open())
	else {
		// Its XML takes the connection: a project that never opened has none.
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("sqlite.project.couldn_t_save_the_project"),
			&crate::session::display_path(path),
		);
		return execute::project_unsaved(app, id);
	};
	tools::run_shown(
		view,
		tr!("sqlite.project.saved_the_project").into_owned(),
		tr!("sqlite.project.couldn_t_save_the_project").into_owned(),
		Reload::Status,
		Op::ProjectXml { project: Box::new(project), path: path.to_path_buf() },
		crate::session::display_path(path),
		tools::Then::ProjectSaved { path: path.to_path_buf(), close, tabs },
	);
	// A close waiting for it may have waited in the path's dialog before.
	super::bound_step(app, id);
	app.render();
}

/// A save to `path` worked: it is the block's project file now, in the
/// recent list; a save the close sequence asked for lets it go on. `tabs`:
/// the fileless SQL tabs it holds.
pub fn saved(app: &mut Tern, id: u64, path: &Path, close: bool, tabs: &[(u32, u64)]) {
	tracing::debug!(id, path = %path.display(), "project saved");
	app.session
		.set_sqlite_project_file(id, Some(path.to_path_buf()));
	if let Some(block) = app.session.pane(id).and_then(Pane::sqlite).cloned() {
		super::remember(app, &block, Some(path));
	}
	execute::project_saved(app, id, tabs);
	if close {
		super::cleared(app, id, super::Stage::Project);
	}
	app.render();
}

/// Save All (DB4S's Ctrl+Shift+S): every changed SQL file, the project
/// when it has a file, then Write Changes.
pub fn save_all(app: &mut Tern, id: u64) {
	execute::flush(app, id);
	if !execute::save_files(app, id) {
		return;
	}
	let file = app
		.session
		.pane(id)
		.and_then(Pane::sqlite)
		.and_then(|b| b.project_file.clone());
	if let Some(path) = file {
		save_to(app, id, &path, false);
	}
	super::write(app, id);
	app.render();
}

/// What saving block `id`'s project now would write, if that changes its
/// file.
///
/// That is something other
/// than its file holds (the file read back through the same writer, so
/// only what a project stores counts): its browse settings, tabs and
/// layout, and the connection's read-only state, project pragmas and
/// attachments as they are now (DB4S marks the project changed by them).
pub fn unsaved(app: &Tern, id: u64) -> Option<String> {
	let path = app
		.session
		.pane(id)
		.and_then(Pane::sqlite)
		.and_then(|b| b.project_file.clone())?;
	let view = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)?;
	let mut now = current(app, id)?;
	let columns = |t: &stencil_db::sqlite::ident::ObjectId| sqbpro::schema_columns(&view.schema, t);
	// What the file held when last read or written (not known yet: a read
	// is on its way, nothing to ask about).
	let (_, xml) = view.project_disk.as_ref().filter(|(p, _)| *p == path)?;
	let Ok(disk) = sqbpro::read(xml, &path, columns) else {
		return Some(sqbpro::write(&now, &path, columns));
	};
	// The database is the block's own: it can't have changed under it. The
	// rest is the connection as it is now (closed: as the file says).
	now.db.clone_from(&disk.db);
	if view.is_open() {
		now.read_only = view.status.read_only;
		now.pragmas.clone_from(&view.status.pragmas);
		now.attached.clone_from(&view.status.attached);
	} else {
		now.read_only = disk.read_only;
		now.pragmas.clone_from(&disk.pragmas);
		now.attached.clone_from(&disk.attached);
	}
	Some(sqbpro::write(&now, &path, columns))
		.filter(|xml| *xml != sqbpro::write(&disk, &path, columns))
}

/// The close sequence's project question.
///
/// DB4S "Do you want to save the
/// changes made to the project file?": Save / Don't Save / Cancel; its
/// answer runs `then`. Whether it asked (not when the block has no project
/// file).
pub fn ask_close(
	app: &mut Tern,
	id: u64,
	then: impl FnOnce(&mut Tern, DialogResult) + 'static,
) -> bool {
	let Some(file) = app
		.session
		.pane(id)
		.and_then(Pane::sqlite)
		.and_then(|b| b.project_file.clone())
	else {
		return false;
	};
	let name = file
		.file_name()
		.map_or_default(|n| n.to_string_lossy().into_owned());
	let message = MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(tr!("sqlite.project.save_the_project").into_owned()),
		message:  tr!(
			"sqlite.project.do_you_want_to_save_the_changes",
			name = stencil_i18n::Arg::display(&(name))
		),
		detail:   Some(
			tr!("sqlite.project.its_browse_settings_sql_tabs_layout_pragmas").into_owned(),
		),
		buttons:  vec![
			tr!("sqlite.project.save").into_owned(),
			tr!("sqlite.project.don_t_save").into_owned(),
			tr!("sqlite.project.cancel").into_owned(),
		],
		default:  0,
		cancel:   Some(2),
		checkbox: None,
	};
	super::message_box_once(app, &[id], Question::safe(message), then);
	true
}

/// Close Project: closes the block — its project and its database.
///
/// It goes through the close sequence, which asks about a pending cell edit,
/// unsaved SQL tabs, a changed project and unwritten changes first;
/// cancelling any of them keeps everything open, the project association
/// included.
pub fn close(app: &mut Tern, id: u64) {
	guard::close(app, guard::Target::Pane(id));
	app.render();
}

/// A menu row running project `chord` in block `id`.
fn row(chord: Chord, label: &str, icon: Option<Icon>, enabled: bool, id: u64) -> MenuItem {
	let caps = keymap::shown_caps(&keymap::Action::Sqlite(SqliteChord::Tools(chord)));
	let mut item = MenuItem::new(label)
		.sub(crate::view::menus::chord(&caps))
		.disabled(!enabled);
	if let Some(icon) = icon {
		item = item.lead(icon);
	}
	item.on_click(move |doc: &mut Document| {
		crate::view::defer(doc, move |app| tools::run_chord(app, id, chord))
	})
}

/// The ⋯ Database menu's Project ▸ submenu.
pub fn project_menu(app: &Tern, id: u64) -> MenuItem {
	let open = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(SqliteView::is_open);
	let file = open && has_file(app, id);
	let has_project = app
		.session
		.pane(id)
		.and_then(Pane::sqlite)
		.is_some_and(|b| b.project_file.is_some());
	let mut items = vec![
		row(
			Chord::OpenProject,
			&tr!("sqlite.project.open_project_2"),
			Some(Icon::FolderOpen),
			true,
			id,
		),
		row(Chord::SaveProject, &tr!("sqlite.project.save_project"), Some(Icon::Save), file, id),
		row(Chord::SaveProjectAs, &tr!("sqlite.project.save_project_as"), None, file, id),
		row(Chord::SaveAll, &tr!("sqlite.project.save_all"), None, file, id),
		MenuItem::separator(),
		row(
			Chord::CloseProject,
			&tr!("sqlite.project.close_project"),
			Some(Icon::X),
			has_project,
			id,
		),
	];
	if let Some(path) = app
		.session
		.pane(id)
		.and_then(Pane::sqlite)
		.and_then(|b| b.project_file.as_deref())
	{
		items.insert(0, MenuItem::section(crate::session::display_path(path)));
	}
	MenuItem::submenu(tr!("sqlite.project.project"), items).lead(Icon::Layers)
}
