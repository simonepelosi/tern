//! DB4S's Tools menu and the database-level actions around the structure.
//!
//! Compact Database (a dialog choosing the schemas to `VACUUM`), Integrity
//! Check, Quick Integrity Check, Foreign-Key Check and Optimize (each runs
//! its `PRAGMA` in a new Execute tab, as DB4S does), Show Row Counts (the
//! `UNION` of counts in a new tab), Load Extension… (a path ask on the
//! block's host with extension filters), Attach Database… (a path ask on
//! the block's host, then the name to attach it under, its base name by
//! default) and Detach, and the
//! Schema sheet's Clipboard/Drop options (persisted in settings).
//!
//! The area's mutations run through [`run`]: a job on the connection that
//! toasts what happened (or SQLite's message under its own failure line),
//! refreshes dirty/undo and the schema, then does what [`Then`] says.
//! Confirmations run their action through [`confirm`]'s continuation.

use std::path::{Path, PathBuf};

use stencil_db::sqlite::{
	conn::default_alias,
	ops::{Op, Reply, Ticket},
};
#[cfg(native)]
use stencil_harness::{CommandError, Settle};
use stencil_i18n::tr;
use stencil_kit::{
	CheckAction, Checkbox, CheckboxHandle, Dialog, DialogHandle, DialogSize, FieldAction,
	FieldHandle, MenuItem, TextField, ToastLevel, form,
};
use stencil_ui::{Document, Tag, ui};
use stencil_window::{
	grammar::{Grammar, OnOff},
	system::{DialogResult, FileFilter, MessageBox, MessageKind},
};
use tern_icons::Icon;

use super::{Reload, SqliteView, execute, project, structure};
use crate::{
	session::{Pane, file::FileRef, hosts, sqlite::Target},
	settings::sqlite::DropSettings,
	view::{
		Tern,
		keymap::{self, SqliteChord, sqlite::tools::Key as Chord},
		pathask::{self, PathAsk, PathKind},
	},
};

/// What happens once a job of [`run`] worked.
pub enum Then {
	/// Nothing more.
	Nothing,
	/// A project was written to `path`: it becomes the block's project
	/// file; close the block after (`close`, Close Project's Save).
	ProjectSaved {
		/// The project file.
		path:  PathBuf,
		/// Close the project (and its database) once saved.
		close: bool,
		/// The fileless SQL tabs it holds ([`execute::fileless`]).
		tabs:  Vec<(u32, u64)>,
	},
	/// Save Database As… copied the database to `path` and the connection
	/// continues there: the block holds that file now.
	SavedAs {
		/// The new file.
		path: PathBuf,
	},
}

/// A job of [`run`] in flight.
struct Task {
	/// Its toast once it worked.
	ok:      String,
	/// Its toast's line when it failed (SQLite's message under it).
	fail:    String,
	/// Whether it may have changed data the areas show.
	changes: bool,
	/// What follows success.
	then:    Then,
	/// The detail its success toast shows instead of the op's.
	shown:   Option<String>,
	/// Its op.
	ticket:  Ticket,
}

/// The Compact Database dialog.
struct Vacuum {
	/// The dialog.
	handle: DialogHandle,
	/// Each schema's checkbox.
	picks:  Vec<(String, CheckboxHandle)>,
}

/// The Attach Database dialog (the name to attach under).
struct Attach {
	/// The dialog.
	handle: DialogHandle,
	/// The name field.
	field:  FieldHandle,
	/// The file.
	path:   PathBuf,
}

/// The tools' state in a block's view (on its Structure area).
#[derive(Default)]
pub struct Tools {
	/// Jobs in flight.
	tasks:  Vec<Task>,
	/// The open Compact Database dialog.
	vacuum: Option<Vacuum>,
	/// The open Attach Database dialog.
	attach: Option<Attach>,
}

impl Tools {
	/// Whether a job runs.
	pub const fn busy(&self) -> bool {
		!self.tasks.is_empty()
	}
}

/// Opens the structure's, tools' or project's confirmation `message`;
/// its button 0 runs `then` (deleting an object, detaching a database,
/// committing pending changes before saving pragmas).
pub fn confirm(app: &mut Tern, message: MessageBox, then: impl FnOnce(&mut Tern) + 'static) {
	super::message_box_then(app, message, move |app, result| {
		if matches!(result, DialogResult::Message { button: 0, .. }) {
			then(app);
		}
	});
}

/// Sends `op` (answered with [`Reply::Landed`]) to block `view`'s engine.
///
/// Once it lands, toasts `ok`
/// (with the op's detail) or `fail` with SQLite's message, refreshes the
/// status (and the schema when it came back; with [`Reload::Schema`] the
/// areas' data too), and on success does `then`.
pub fn run(view: &mut SqliteView, ok: String, fail: String, reload: Reload, op: Op, then: Then) {
	queue(view, ok, fail, reload, op, None, then);
}

/// [`run`], its success toast showing `shown` as the detail. With
/// [`Then::ProjectSaved`], `op` answers the project's XML
/// ([`Reply::Text`]), written to the project's path once it lands.
pub fn run_shown(
	view: &mut SqliteView,
	ok: String,
	fail: String,
	reload: Reload,
	op: Op,
	shown: String,
	then: Then,
) {
	queue(view, ok, fail, reload, op, Some(shown), then);
}

/// Sends `op` and keeps its [`Task`].
fn queue(
	view: &mut SqliteView,
	ok: String,
	fail: String,
	reload: Reload,
	op: Op,
	shown: Option<String>,
	then: Then,
) {
	let Some(db) = &view.db else {
		return;
	};
	tracing::debug!(id = view.id, job = %ok, "tools job queued");
	let ticket = db.submit(op);
	let changes = reload == Reload::Schema;
	view
		.structure
		.tools
		.tasks
		.push(Task { ok, fail, changes, then, shown, ticket });
}

/// Takes block `id`'s finished jobs: toasts, status, schema, follow-ups;
/// whether any landed.
pub fn poll(app: &mut Tern, id: u64) -> bool {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return false;
	};
	let mut landed = Vec::new();
	let mut writes = Vec::new();
	let mut i = 0;
	while i < view.structure.tools.tasks.len() {
		let Some(reply) = view.inbox.take_ticket(view.structure.tools.tasks[i].ticket) else {
			i += 1;
			continue;
		};
		let task = view.structure.tools.tasks.remove(i);
		// The project's XML goes to its file as the block's document; that
		// write says how it went.
		let reply = match (reply, &task.then) {
			(Reply::Text(Ok(xml)), Then::ProjectSaved { path, close, tabs }) => {
				writes.push((path.clone(), xml, *close, tabs.clone()));
				continue;
			},
			(reply, _) => reply,
		};
		let result = match (reply, &task.then) {
			(Reply::Landed(done), _) => {
				view.set_status(done.status);
				if let Some(schema) = done.schema {
					view.set_schema(schema);
				}
				done.result
			},
			(Reply::Text(xml), Then::ProjectSaved { .. }) => xml,
			(other, _) => {
				tracing::warn!(id, ?other, "a tools job got an unexpected reply");
				Err(tr!("sqlite.tools.the_engine_answered_something_else").into_owned())
			},
		};
		if task.changes {
			view.data_seq += 1;
		}
		let result = match &task.shown {
			Some(shown) => result.map(|_| shown.clone()),
			None => result,
		};
		landed.push((task, result));
	}
	let any = !landed.is_empty() || !writes.is_empty();
	for (path, xml, close, tabs) in writes {
		project::write(app, id, path, xml, close, tabs);
	}
	for (task, result) in landed {
		match result {
			Ok(detail) => {
				if !task.ok.is_empty() {
					stencil_kit::toast_level(&mut app.ui, ToastLevel::Success, &task.ok, &detail);
				}
				follow(app, id, task.then);
			},
			Err(message) => {
				tracing::warn!(id, job = %task.fail, "tools job failed");
				stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, &task.fail, &message);
				if matches!(task.then, Then::ProjectSaved { .. }) {
					execute::project_unsaved(app, id);
				}
			},
		}
	}
	any
}

/// Does what a job's [`Then`] says once it worked.
fn follow(app: &mut Tern, id: u64, then: Then) {
	match then {
		Then::Nothing => {},
		Then::ProjectSaved { path, close, tabs } => project::saved(app, id, &path, close, &tabs),
		Then::SavedAs { path } => super::saved_as(app, id, path),
	}
}

/// The block's view when its database is open.
fn open_view(app: &mut Tern, id: u64) -> Option<&mut SqliteView> {
	app.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.filter(|v| v.is_open())
}

// ── Compact Database ─────────────────────────────────────────────────

/// Every schema of block `view`, `main` first then `temp`, then attached.
fn schemata(view: &SqliteView) -> Vec<String> {
	let mut names: Vec<String> = view.schema.schemata.keys().cloned().collect();
	if !names.iter().any(|n| n == "main") {
		names.push(String::from("main"));
	}
	names.sort_by_key(|n| (n != "main", n != "temp", n.to_lowercase()));
	names
}

/// Compact Database… (DB4S `VacuumDialog`): the schemas to compact, `main`
/// chosen; a warning that pending changes get written while there are
/// any.
pub fn compact(app: &mut Tern, id: u64) {
	let Some(view) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.filter(|v| v.writable())
	else {
		return;
	};
	let (root, dirty, names) = (view.root, view.status.dirty, schemata(view));
	close_dialogs(app, id);
	let handle = Dialog::new(tr!("sqlite.tools.compact_database"))
		.subtitle(tr!("sqlite.tools.vacuum_rebuilds_each_file_reclaiming_free_space"))
		.icon(Icon::Database)
		.size(DialogSize::Sm)
		.primary(tr!("sqlite.tools.compact"), move |doc: &mut Document| {
			crate::view::defer(doc, move |app| compact_run(app, id));
		})
		.on_close(move |doc: &mut Document| {
			crate::view::defer(doc, move |app| {
				if let Some(v) = app
					.stage
					.registered_mut::<crate::view::sqlite::SqliteView>(id)
				{
					v.structure.tools.vacuum = None;
				}
			});
		})
		.open(&mut app.ui, root);
	let ui = &mut app.ui;
	if dirty {
		let note = ui.create(Tag::Div);
		ui.append(handle.body, note);
		ui!(patch ui, note =>
			<div class="sq-note warn"><i:warn/><span>{tr!("sqlite.tools.compacting_writes_all_your_pending_changes_first")}</span></div>
		);
	}
	let rows = form::section(ui, handle.body, Some(&tr!("sqlite.tools.databases_to_compact")));
	let list = ui.create(Tag::Div);
	ui.append(rows, list);
	ui!(patch ui, list => <div class="sq-checks" role="group" aria-label={tr!("sqlite.tools.databases_to_compact")}/>);
	let mut picks = Vec::new();
	for name in names {
		let label = match name.as_str() {
			"temp" => String::from("temp (temporary objects)"),
			other => other.to_owned(),
		};
		let check = Checkbox::<()>::default()
			.label(label)
			.checked(name == "main")
			.render(ui, list);
		ui.on_action(check.root, move |doc, _: &CheckAction| {
			crate::view::defer(doc, move |app| compact_changed(app, id));
			true
		});
		picks.push((name, check));
	}
	handle.focus_first(ui);
	if let Some(v) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		v.structure.tools.vacuum = Some(Vacuum { handle, picks });
	}
	app.render();
}

/// The schemas the Compact dialog has chosen.
fn compact_picks(app: &Tern, id: u64) -> Vec<String> {
	let Some(v) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.structure.tools.vacuum.as_ref())
	else {
		return Vec::new();
	};
	v.picks
		.iter()
		.filter(|(_, c)| c.checked(&app.ui))
		.map(|(n, _)| n.clone())
		.collect()
}

/// A checkbox of the Compact dialog changed: Compact needs one chosen.
fn compact_changed(app: &mut Tern, id: u64) {
	let any = !compact_picks(app, id).is_empty();
	if let Some(handle) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.structure.tools.vacuum.as_ref())
		.map(|v| v.handle)
	{
		handle.set_primary_enabled(&mut app.ui, any);
	}
	app.render();
}

/// Compact: commits, then `VACUUM`s each chosen schema.
fn compact_run(app: &mut Tern, id: u64) {
	let picks = compact_picks(app, id);
	if picks.is_empty() {
		return;
	}
	let Some(view) = open_view(app, id) else {
		return;
	};
	let handle = view.structure.tools.vacuum.take().map(|v| v.handle);
	run(
		view,
		tr!("sqlite.tools.compacted_the_database").into_owned(),
		tr!("sqlite.tools.couldn_t_compact_the_database").into_owned(),
		Reload::Schema,
		Op::Vacuum { schemas: picks },
		Then::Nothing,
	);
	if let Some(handle) = handle {
		handle.close(&mut app.ui);
	}
	app.render();
}

/// Closes the tools' open dialogs in block `id`.
fn close_dialogs(app: &mut Tern, id: u64) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return;
	};
	let t = &mut view.structure.tools;
	let handles: Vec<DialogHandle> = t
		.vacuum
		.take()
		.map(|v| v.handle)
		.into_iter()
		.chain(t.attach.take().map(|a| a.handle))
		.collect();
	for handle in handles {
		handle.close(&mut app.ui);
	}
}

// ── Checks in Execute ────────────────────────────────────────────────

/// Runs `sql` in a new Execute tab titled `title` (DB4S `runSqlNewTab`
/// with auto-run).
fn in_new_tab(app: &mut Tern, id: u64, title: &str, sql: &str) {
	if open_view(app, id).is_none() {
		return;
	}
	execute::open_sql(app, id, title, sql.to_owned(), true);
}

/// Integrity Check: `PRAGMA integrity_check;` in a new tab.
pub fn integrity_check(app: &mut Tern, id: u64) {
	in_new_tab(app, id, &tr!("sqlite.tools.integrity_check"), "PRAGMA integrity_check;");
}

/// Quick Integrity Check: `PRAGMA quick_check;`.
pub fn quick_check(app: &mut Tern, id: u64) {
	in_new_tab(app, id, &tr!("sqlite.tools.quick_integrity_check"), "PRAGMA quick_check;");
}

/// Foreign-Key Check: `PRAGMA foreign_key_check;` (no rows: none broken).
pub fn foreign_key_check(app: &mut Tern, id: u64) {
	in_new_tab(app, id, &tr!("sqlite.tools.foreign_key_check"), "PRAGMA foreign_key_check;");
}

/// Optimize: `PRAGMA optimize;`.
pub fn optimize(app: &mut Tern, id: u64) {
	in_new_tab(app, id, &tr!("sqlite.tools.optimize"), "PRAGMA optimize;");
}

/// Show Row Counts: every table's and view's count in `main`, as one
/// `UNION` query in a new tab.
pub fn row_counts(app: &mut Tern, id: u64) {
	let Some(sql) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.filter(|v| v.is_open())
		.map(|v| structure::row_counts_sql(&v.schema))
	else {
		return;
	};
	match sql {
		Some(sql) => in_new_tab(app, id, &tr!("sqlite.tools.row_counts"), &format!("{sql};")),
		None => stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&tr!("sqlite.tools.no_tables_to_count"),
			"",
		),
	}
}

// ── Extensions ───────────────────────────────────────────────────────

/// Load Extension…: asks for the library (DB4S's filters).
pub fn ask_extension(app: &mut Tern, id: u64) {
	if open_view(app, id).is_none() {
		return;
	}
	let host = hosts::host_of(id);
	let ask = PathAsk {
		host,
		dir: super::host_dialog_dir(app, host),
		title: tr!("sqlite.tools.load_extension").into_owned(),
		kind: PathKind::Open { exts: ["so", "dylib", "dll"].map(String::from).to_vec() },
		button: Some(tr!("sqlite.tools.load").into_owned()),
		filters: vec![
			FileFilter {
				name:       tr!("sqlite.tools.extensions_so_dylib_dll").into_owned(),
				extensions: ["so", "dylib", "dll"].map(String::from).to_vec(),
			},
			FileFilter {
				name:       tr!("sqlite.tools.all_files").into_owned(),
				extensions: vec![String::from("*")],
			},
		],
	};
	pathask::ask(app, ask, move |app: &mut Tern, file: Option<FileRef>| {
		if let Some(file) = file {
			super::note_host_dir(app, &file);
			load_extension(app, id, &file.path);
		}
	});
}

/// Loads the extension library at `path` (SQL's own `load_extension()`
/// stays as the preference says).
pub fn load_extension(app: &mut Tern, id: u64, path: &Path) {
	let Some(view) = open_view(app, id) else {
		return;
	};
	let path = path.to_path_buf();
	run(
		view,
		tr!("sqlite.tools.loaded_the_extension").into_owned(),
		tr!("sqlite.tools.couldn_t_load_the_extension").into_owned(),
		Reload::Schema,
		Op::LoadExtension { path },
		Then::Nothing,
	);
	app.render();
}

// ── Attach and detach ────────────────────────────────────────────────

/// Attach Database…: asks for the file.
pub fn ask_attach(app: &mut Tern, id: u64) {
	if open_view(app, id).is_none() {
		return;
	}
	let host = hosts::host_of(id);
	let ask = PathAsk {
		host,
		dir: super::host_dialog_dir(app, host),
		title: tr!("sqlite.tools.attach_database").into_owned(),
		kind: PathKind::Open { exts: super::database_exts(&app.session.settings.sqlite) },
		button: Some(tr!("sqlite.tools.choose").into_owned()),
		filters: super::database_filters(&app.session.settings.sqlite),
	};
	pathask::ask(app, ask, move |app: &mut Tern, file: Option<FileRef>| {
		if let Some(file) = file {
			super::note_host_dir(app, &file);
			attach_path(app, id, &file.path);
			app.render();
		}
	});
}

/// Attach Database… with `path` chosen: asks the name to attach it under
/// (its base name by default, DB4S's question), then attaches.
pub fn attach_path(app: &mut Tern, id: u64, path: &Path) {
	let Some(view) = open_view(app, id) else {
		return;
	};
	let (root, dirty) = (view.root, view.status.dirty);
	close_dialogs(app, id);
	let alias = default_alias(path);
	let handle = Dialog::new(tr!("sqlite.tools.attach_database"))
		.subtitle(crate::session::display_path(path))
		.icon(Icon::Database)
		.size(DialogSize::Sm)
		.primary(tr!("sqlite.tools.attach"), move |doc: &mut Document| {
			crate::view::defer(doc, move |app| attach_run(app, id));
		})
		.on_close(move |doc: &mut Document| {
			crate::view::defer(doc, move |app| {
				if let Some(v) = app
					.stage
					.registered_mut::<crate::view::sqlite::SqliteView>(id)
				{
					v.structure.tools.attach = None;
				}
			});
		})
		.open(&mut app.ui, root);
	let ui = &mut app.ui;
	let rows = form::section(ui, handle.body, None);
	let row = form::row(ui, rows, &tr!("sqlite.tools.name"));
	let field = TextField::<()>::default()
		.spellcheck(false)
		.value(alias)
		.render(ui, row.control);
	ui.on_action(field.root, move |doc, act: &FieldAction| {
		if matches!(act, FieldAction::Input(_)) {
			crate::view::defer(doc, move |app| attach_changed(app, id));
		}
		true
	});
	form::help(ui, rows, &tr!("sqlite.tools.the_name_sql_reaches_its_tables_by"));
	if dirty {
		let note = ui.create(Tag::Div);
		ui.append(handle.body, note);
		ui!(patch ui, note =>
			<div class="sq-note warn"><i:warn/><span>{tr!("sqlite.tools.your_pending_changes_are_written_first_sqlite")}</span></div>
		);
	}
	field.focus(ui);
	if let Some(v) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		v.structure.tools.attach = Some(Attach { handle, field, path: path.to_path_buf() });
	}
	attach_changed(app, id);
}

/// Why `alias` can't name an attachment in `view`, if it can't.
fn alias_problem(view: &SqliteView, alias: &str) -> Option<std::borrow::Cow<'static, str>> {
	if alias.is_empty() {
		Some(tr!("sqlite.tools.give_it_a_name"))
	} else if view
		.schema
		.schemata
		.keys()
		.any(|s| s.eq_ignore_ascii_case(alias))
	{
		Some(tr!("sqlite.tools.a_database_is_attached_under_that_name"))
	} else {
		None
	}
}

/// The Attach dialog's name changed: Attach needs a free name.
fn attach_changed(app: &mut Tern, id: u64) {
	let Some(view) = app.stage.registered::<crate::view::sqlite::SqliteView>(id) else {
		return;
	};
	let Some(a) = &view.structure.tools.attach else {
		return;
	};
	let alias = a.field.value(&app.ui).trim().to_owned();
	let problem = alias_problem(view, &alias);
	let (handle, field) = (a.handle, a.field);
	field.set_invalid(&mut app.ui, problem.is_some() && !alias.is_empty());
	handle.set_error(&mut app.ui, problem.as_deref().filter(|_| !alias.is_empty()));
	handle.set_primary_enabled(&mut app.ui, problem.is_none());
	app.render();
}

/// Attach: writes pending changes first, then `ATTACH`.
fn attach_run(app: &mut Tern, id: u64) {
	let Some(field) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.structure.tools.attach.as_ref())
		.map(|a| a.field)
	else {
		return;
	};
	let alias = field.value(&app.ui).trim().to_owned();
	let Some(view) = open_view(app, id) else {
		return;
	};
	if alias_problem(view, &alias).is_some() {
		return;
	}
	let Some(a) = view.structure.tools.attach.take() else {
		return;
	};
	let path = a.path;
	run(
		view,
		tr!("sqlite.tools.attached_alias", alias = stencil_i18n::Arg::display(&(alias))),
		tr!("sqlite.tools.couldn_t_attach_the_database").into_owned(),
		Reload::Schema,
		Op::Attach { path, alias },
		Then::Nothing,
	);
	a.handle.close(&mut app.ui);
	app.render();
}

/// Detach `alias`: asks first while changes are pending (they get
/// written), else detaches.
pub fn detach(app: &mut Tern, id: u64, alias: &str) {
	let Some(view) = open_view(app, id) else {
		return;
	};
	if alias == "main" || alias == "temp" {
		return;
	}
	if !view.status.dirty {
		detach_now(app, id, alias);
		return;
	}
	let message = MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(tr!(
			"sqlite.tools.detach_alias",
			alias = stencil_i18n::Arg::display(&(alias))
		)),
		message:  tr!(
			"sqlite.tools.detach_the_database_attached_as_alias",
			alias = stencil_i18n::Arg::display(&(alias))
		),
		detail:   Some(
			tr!("sqlite.tools.your_pending_changes_are_written_first_sqlite_2").into_owned(),
		),
		buttons:  vec![
			tr!("sqlite.tools.write_and_detach").into_owned(),
			tr!("sqlite.tools.cancel").into_owned(),
		],
		default:  0,
		cancel:   Some(1),
		checkbox: None,
	};
	let alias = alias.to_owned();
	confirm(app, message, move |app| detach_now(app, id, &alias));
}

/// Detaches `alias` (DB4S `DETACH "alias";`).
fn detach_now(app: &mut Tern, id: u64, alias: &str) {
	let Some(view) = open_view(app, id) else {
		return;
	};
	run(
		view,
		tr!("sqlite.tools.detached_alias", alias = stencil_i18n::Arg::display(&(alias))),
		tr!("sqlite.tools.couldn_t_detach_the_database").into_owned(),
		Reload::Schema,
		Op::Detach { alias: alias.to_owned() },
		Then::Nothing,
	);
	app.render();
}

/// The attached databases of block `id` (not `main`, not `temp`).
fn attached(app: &Tern, id: u64) -> Vec<String> {
	app.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map_or_default(|v| {
			schemata(v)
				.into_iter()
				.filter(|n| n != "main" && n != "temp")
				.collect()
		})
}

// ── Drop options ─────────────────────────────────────────────────────

/// Changes the Schema sheet's drop options and saves the settings.
fn set_drop(app: &mut Tern, f: impl FnOnce(&mut DropSettings)) {
	f(&mut app.session.settings.sqlite.drop);
	app.session.save_settings();
	app.render();
}

/// Runs a drop-option chord.
fn drop_chord(app: &mut Tern, chord: Chord) {
	set_drop(app, |d| match chord {
		Chord::DropSelect => {
			d.select_query = true;
			d.insert = false;
		},
		Chord::DropInsert => {
			d.select_query = false;
			d.insert = true;
		},
		Chord::DropNames => {
			d.select_query = false;
			d.insert = false;
		},
		Chord::DropQualified => d.qualified = !d.qualified,
		Chord::DropQuoted => d.quoted = !d.quoted,
		_ => {},
	});
}

/// DB4S's Clipboard/Drop options as menu rows: what a drop or copy
/// writes (one of three), qualified and quoted names.
pub fn drop_items(app: &Tern) -> Vec<MenuItem> {
	let d = app.session.settings.sqlite.drop;
	let row = |chord: Chord, label: &str| {
		MenuItem::new(label).on_click(move |doc: &mut Document| {
			crate::view::defer(doc, move |app| drop_chord(app, chord))
		})
	};
	vec![
		MenuItem::section(tr!("sqlite.tools.dropped_or_copied")),
		row(Chord::DropSelect, &tr!("sqlite.tools.select_statement")).radio(d.select_query),
		row(Chord::DropInsert, &tr!("sqlite.tools.insert_statement"))
			.radio(!d.select_query && d.insert),
		row(Chord::DropNames, &tr!("sqlite.tools.just_names")).radio(!d.select_query && !d.insert),
		MenuItem::separator(),
		row(Chord::DropQualified, &tr!("sqlite.tools.qualified_names")).checked(d.qualified),
		row(Chord::DropQuoted, &tr!("sqlite.tools.quoted_names")).checked(d.quoted),
	]
}

// ── Menus, chords, state ─────────────────────────────────────────────

/// A menu row running tools `chord` in block `id`.
fn chord_row(chord: Chord, label: &str, icon: Option<Icon>, enabled: bool, id: u64) -> MenuItem {
	let caps = keymap::shown_caps(&keymap::Action::Sqlite(SqliteChord::Tools(chord)));
	let mut item = MenuItem::new(label)
		.sub(crate::view::menus::chord(&caps))
		.disabled(!enabled);
	if let Some(icon) = icon {
		item = item.lead(icon);
	}
	item.on_click(move |doc: &mut Document| {
		crate::view::defer(doc, move |app| run_chord(app, id, chord))
	})
}

/// The ⋯ Database menu's Attach database… row.
pub fn attach_item(app: &Tern, id: u64) -> MenuItem {
	let open = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(SqliteView::is_open);
	chord_row(
		Chord::Attach,
		&tr!("sqlite.tools.attach_database_2"),
		Some(Icon::FolderPlus),
		open,
		id,
	)
}

/// The ⋯ Database menu's Detach ▸ submenu: each attached database; none
/// with nothing attached.
pub fn detach_item(app: &Tern, id: u64) -> Option<MenuItem> {
	let names = attached(app, id);
	let items: Vec<MenuItem> = names
		.iter()
		.map(|n| {
			let alias = n.clone();
			MenuItem::new(n.clone())
				.lead(Icon::Database)
				.on_click(move |doc: &mut Document| {
					let alias = alias.clone();
					crate::view::defer(doc, move |app| detach(app, id, &alias));
				})
		})
		.collect();
	(!items.is_empty()).then(|| {
		MenuItem::submenu(tr!("sqlite.tools.detach_database"), items).lead(Icon::FolderMinus)
	})
}

/// The ⋯ Database menu's Tools ▸ submenu (DB4S's Tools menu).
pub fn tools_menu(app: &Tern, id: u64) -> MenuItem {
	let view = app.stage.registered::<crate::view::sqlite::SqliteView>(id);
	let open = view.is_some_and(SqliteView::is_open);
	let writable = view.is_some_and(SqliteView::writable);
	MenuItem::submenu(tr!("sqlite.tools.tools"), vec![
		chord_row(
			Chord::Compact,
			&tr!("sqlite.tools.compact_database_2"),
			Some(Icon::Shrink),
			writable,
			id,
		),
		MenuItem::separator(),
		chord_row(
			Chord::IntegrityCheck,
			&tr!("sqlite.tools.integrity_check"),
			Some(Icon::ListChecks),
			open,
			id,
		),
		chord_row(Chord::QuickCheck, &tr!("sqlite.tools.quick_integrity_check"), None, open, id),
		chord_row(
			Chord::ForeignKeyCheck,
			&tr!("sqlite.tools.foreign_key_check"),
			Some(Icon::Link),
			open,
			id,
		),
		chord_row(Chord::Optimize, &tr!("sqlite.tools.optimize"), Some(Icon::Gauge), open, id),
		chord_row(Chord::RowCounts, &tr!("sqlite.tools.show_row_counts"), Some(Icon::Hash), open, id),
		MenuItem::separator(),
		chord_row(
			Chord::LoadExtension,
			&tr!("sqlite.tools.load_extension_2"),
			Some(Icon::Plug),
			open,
			id,
		),
	])
	.lead(Icon::Wrench)
}

/// Whether tools `chord` can run in block `view`.
pub fn applies(app: &Tern, view: &SqliteView, chord: Chord) -> bool {
	let block = app.session.pane(view.id).and_then(Pane::sqlite);
	let file = block.is_some_and(|b| !matches!(b.target, Target::Memory));
	match chord {
		Chord::Compact => view.writable(),
		Chord::IntegrityCheck
		| Chord::QuickCheck
		| Chord::ForeignKeyCheck
		| Chord::Optimize
		| Chord::RowCounts
		| Chord::LoadExtension
		| Chord::Attach => view.is_open(),
		Chord::Detach => view.is_open() && !attached(app, view.id).is_empty(),
		Chord::OpenProject | Chord::DropSelect | Chord::DropInsert | Chord::DropNames => true,
		Chord::DropQualified | Chord::DropQuoted => true,
		Chord::SaveProject | Chord::SaveProjectAs | Chord::SaveAll => view.is_open() && file,
		Chord::CloseProject => block.is_some_and(|b| b.project_file.is_some()),
		// DB4S disables Save Database As while there are changes to write.
		Chord::SaveDatabaseAs => view.is_open() && !view.status.dirty,
		Chord::Recent(n) => super::recent_entry(app, n).is_some(),
		Chord::RecentFlipped(n) => {
			app.session.settings.sqlite.recent_ro_keys && super::recent_entry(app, n).is_some()
		},
	}
}

/// Runs tools `chord` in block `id`.
pub fn run_chord(app: &mut Tern, id: u64, chord: Chord) {
	match chord {
		Chord::Compact => compact(app, id),
		Chord::IntegrityCheck => integrity_check(app, id),
		Chord::QuickCheck => quick_check(app, id),
		Chord::ForeignKeyCheck => foreign_key_check(app, id),
		Chord::Optimize => optimize(app, id),
		Chord::RowCounts => row_counts(app, id),
		Chord::LoadExtension => ask_extension(app, id),
		Chord::Attach => ask_attach(app, id),
		Chord::Detach => detach_menu(app, id),
		Chord::OpenProject => project::ask_open(app, id),
		Chord::SaveProject => project::save(app, id, false),
		Chord::SaveProjectAs => project::ask_save_as(app, id, false),
		Chord::SaveAll => project::save_all(app, id),
		Chord::CloseProject => project::close(app, id),
		Chord::SaveDatabaseAs => super::ask_save_as(app, id),
		Chord::Recent(n) => super::open_recent_entry(app, n, false),
		Chord::RecentFlipped(n) => super::open_recent_entry(app, n, true),
		Chord::DropSelect
		| Chord::DropInsert
		| Chord::DropNames
		| Chord::DropQualified
		| Chord::DropQuoted => {
			drop_chord(app, chord);
		},
	}
}

/// Detach… from the keyboard: the attached databases as a menu over the
/// block (one detaches at once).
fn detach_menu(app: &mut Tern, id: u64) {
	let names = attached(app, id);
	match names.as_slice() {
		[] => {},
		[only] => {
			let only = only.clone();
			detach(app, id, &only);
		},
		_ => {
			let Some(root) = app
				.stage
				.registered::<crate::view::sqlite::SqliteView>(id)
				.map(|v| v.root)
			else {
				return;
			};
			let r = app.ui.rect(root).raw();
			let items = names
				.into_iter()
				.map(|n| {
					let alias = n.clone();
					MenuItem::new(n)
						.lead(Icon::Database)
						.on_click(move |doc: &mut Document| {
							let alias = alias.clone();
							crate::view::defer(doc, move |app| detach(app, id, &alias));
						})
				})
				.collect();
			let z = crate::view::zoom::factor(app);
			let handle = crate::view::menus::open_at(app, r.x + 24.0 * z, r.y + 24.0 * z, items);
			let _ = handle;
		},
	}
}

/// The tools' `state`: dialogs open, jobs, the drop options.
pub fn state(view: &SqliteView) -> serde_json::Value {
	let t = &view.structure.tools;
	serde_json::json!({
		"tasks": t.tasks.len(),
		"compact": t.vacuum.as_ref().map(|v| v.picks.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>()),
		"attach": t.attach.as_ref().map(|a| a.path.clone()),
	})
}

/// A `sqlite tools …` world command.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Script {
	/// Ticks or clears a schema in the Compact dialog.
	#[op("sqlite tools pick {schema} {state}")]
	Pick(String, OnOff),
	/// Types the name to attach under into the Attach dialog.
	#[op("sqlite tools alias {name}")]
	Alias(String),
	/// Presses the open tools dialog's primary button.
	#[op("sqlite tools ok")]
	Ok,
	/// Closes the open tools dialog.
	#[op("sqlite tools cancel")]
	Cancel,
	/// Loads the extension library at a path.
	#[op("sqlite tools load-extension {path}")]
	LoadExtension(String),
	/// Opens the Attach dialog for a database file.
	#[op("sqlite tools attach {path}")]
	Attach(String),
	/// Detaches an attached database.
	#[op("sqlite tools detach {name}")]
	Detach(String),
	/// Opens a project file.
	#[op("sqlite tools open-project {path}")]
	OpenProject(String),
	/// Saves the project to a file.
	#[op("sqlite tools save-project-as {path}")]
	SaveProjectAs(String),
	/// Saves the database to another file (Save Database As…).
	#[op("sqlite tools save-database-as {path}")]
	SaveDatabaseAs(String),
	/// Runs a Clipboard/Drop option of the Schema sheet.
	#[op("sqlite tools drop {option}")]
	Drop(DropOption),
	/// Runs a Tools action as its menu row runs it.
	///
	/// Tried last: it reads any one word after `sqlite tools`.
	#[op("sqlite tools {action}")]
	Chord(Action),
}

/// A tools or project action `sqlite tools` runs by its word.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Action {
	/// Compact Database… (the dialog).
	#[op("compact")]
	Compact,
	/// Integrity Check.
	#[op("integrity")]
	IntegrityCheck,
	/// Quick Integrity Check.
	#[op("quick-check")]
	QuickCheck,
	/// Foreign-Key Check.
	#[op("fk-check")]
	ForeignKeyCheck,
	/// Optimize.
	#[op("optimize")]
	Optimize,
	/// Show Row Counts.
	#[op("row-counts")]
	RowCounts,
	/// Save Project.
	#[op("save-project")]
	SaveProject,
	/// Save All.
	#[op("save-all")]
	SaveAll,
	/// Close Project.
	#[op("close-project")]
	CloseProject,
	/// Detach… from the keyboard (the menu of attached databases).
	#[op("detach-menu")]
	Detach,
	/// Save Project As… (the dialog).
	#[op("save-project-as-dialog")]
	SaveProjectAs,
	/// Save Database As… (the dialog).
	#[op("save-database-as-dialog")]
	SaveDatabaseAs,
}

impl From<Action> for Chord {
	fn from(action: Action) -> Self {
		match action {
			Action::Compact => Self::Compact,
			Action::IntegrityCheck => Self::IntegrityCheck,
			Action::QuickCheck => Self::QuickCheck,
			Action::ForeignKeyCheck => Self::ForeignKeyCheck,
			Action::Optimize => Self::Optimize,
			Action::RowCounts => Self::RowCounts,
			Action::SaveProject => Self::SaveProject,
			Action::SaveAll => Self::SaveAll,
			Action::CloseProject => Self::CloseProject,
			Action::Detach => Self::Detach,
			Action::SaveProjectAs => Self::SaveProjectAs,
			Action::SaveDatabaseAs => Self::SaveDatabaseAs,
		}
	}
}

/// A Schema-sheet Clipboard/Drop option `sqlite tools drop` runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum DropOption {
	/// Drops and copies write a `SELECT` of the dragged names.
	#[op("select")]
	Select,
	/// Drops and copies write an `INSERT` of them.
	#[op("insert")]
	Insert,
	/// Drops and copies write just the names.
	#[op("names")]
	Names,
	/// Toggles schema-qualified names.
	#[op("qualified")]
	Qualified,
	/// Toggles quoted names.
	#[op("quoted")]
	Quoted,
}

impl From<DropOption> for Chord {
	fn from(option: DropOption) -> Self {
		match option {
			DropOption::Select => Self::DropSelect,
			DropOption::Insert => Self::DropInsert,
			DropOption::Names => Self::DropNames,
			DropOption::Qualified => Self::DropQualified,
			DropOption::Quoted => Self::DropQuoted,
		}
	}
}

impl Script {
	/// Runs it on block `id`.
	#[cfg(native)]
	pub fn run(&self, app: &mut Tern, id: u64) -> Result<Settle<Tern>, CommandError> {
		let failed = |what: &str| CommandError::Failed(what.to_owned());
		let run_ready = |app: &mut Tern, chord: Chord| {
			let ready = app
				.stage
				.registered::<crate::view::sqlite::SqliteView>(id)
				.is_some_and(|v| applies(app, v, chord));
			if !ready {
				return Err(failed(&tr!(
					"sqlite.tools.value_can_t_run_now",
					value = stencil_i18n::Arg::display(&(chord.label()))
				)));
			}
			run_chord(app, id, chord);
			Ok(())
		};
		match self {
			Self::Chord(action) => run_ready(app, (*action).into())?,
			Self::Drop(option) => run_ready(app, (*option).into())?,
			Self::Pick(schema, on) => {
				let check = app
					.stage
					.registered::<crate::view::sqlite::SqliteView>(id)
					.and_then(|v| v.structure.tools.vacuum.as_ref())
					.and_then(|v| v.picks.iter().find(|(n, _)| n == schema).map(|(_, c)| *c))
					.ok_or_else(|| failed(&tr!("sqlite.tools.no_compact_dialog_lists_that_schema")))?;
				check.set_state(&mut app.ui, on.on());
				compact_changed(app, id);
			},
			Self::Alias(name) => {
				let field = app
					.stage
					.registered::<crate::view::sqlite::SqliteView>(id)
					.and_then(|v| v.structure.tools.attach.as_ref())
					.map(|a| a.field)
					.ok_or_else(|| failed(&tr!("sqlite.tools.the_attach_dialog_isn_t_open")))?;
				field.set_value(&mut app.ui, name);
				attach_changed(app, id);
			},
			Self::Ok => {
				let t = app
					.stage
					.registered::<crate::view::sqlite::SqliteView>(id)
					.map(|v| (v.structure.tools.vacuum.is_some(), v.structure.tools.attach.is_some()));
				match t {
					Some((true, _)) => compact_run(app, id),
					Some((_, true)) => attach_run(app, id),
					_ => return Err(failed(&tr!("sqlite.tools.no_tools_dialog_is_open"))),
				}
			},
			Self::Cancel => close_dialogs(app, id),
			Self::LoadExtension(path) => load_extension(app, id, Path::new(path)),
			Self::Attach(path) => attach_path(app, id, Path::new(path)),
			Self::Detach(alias) => detach(app, id, alias),
			Self::OpenProject(path) => project::open_path(app, Path::new(path)),
			Self::SaveProjectAs(path) => {
				project::save_to(
					app,
					id,
					&stencil_db::sqlite::project::with_extension(Path::new(path)),
					false,
				);
			},
			Self::SaveDatabaseAs(path) => {
				let ready = app
					.stage
					.registered::<crate::view::sqlite::SqliteView>(id)
					.is_some_and(|v| applies(app, v, Chord::SaveDatabaseAs));
				if !ready {
					return Err(failed(&tr!("sqlite.tools.save_database_as_can_t_run_now")));
				}
				super::save_as(app, id, Path::new(path));
			},
		}
		Ok(Settle::Until { done: super::settled, then: super::world::SETTLE_MS })
	}
}

#[cfg(test)]
mod tests {
	use super::Script;

	#[test]
	fn scripts_round_trip() {
		for text in [
			"sqlite tools compact",
			"sqlite tools pick temp on",
			"sqlite tools alias \"aux\"",
			"sqlite tools ok",
			"sqlite tools attach \":memory:\"",
			"sqlite tools attach \"/tmp/a b.db\"",
			"sqlite tools drop qualified",
			"sqlite tools save-all",
			"sqlite tools save-project-as \"/tmp/p.sqbpro\"",
			"sqlite tools save-database-as \"/tmp/copy.db\"",
			"sqlite tools save-database-as-dialog",
		] {
			let script: Script = text.parse().unwrap_or_else(|e| panic!("{text}: {e}"));
			assert_eq!(script.to_string().parse::<Script>(), Ok(script), "{text}");
		}
		assert!("sqlite tools bogus".parse::<Script>().is_err());
	}
}
