//! The Execute area's SQL tabs (DB4S `tabSqlAreas`): each a code view on
//! its own document, titled `SQL n` or after the file it edits, kept in
//! the block's project (`sql_tabs`, written a moment after typing stops).
//!
//! New (⌃T), open a file (⌃⇧T: the current tab is reused when it is empty
//! and shows no results), save and save as (a tab takes its file's name),
//! close (⌃W; asks to save changes, to stop statements still running; the
//! last one closing opens a fresh `SQL 1`), rename (double-click),
//! duplicate (`<base> (k)`, the lowest free k), reorder (drag a chip),
//! cycle (⌃⇥). A file-linked tab reads and writes its file on the block's
//! host through a block document ([`file::open_document`]), so it works
//! on remote hosts and in the browser alike: it fills once the document
//! loaded, and a change on disk reloads it silently when the tab follows
//! the file and holds no edits, else asks (Yes / Yes to All / No / No to
//! All, as DB4S).

use std::{
	cell::RefCell,
	path::{Path, PathBuf},
	rc::Rc,
};

use stencil_code::{
	CodeAction, CodeHandle, CodePolicy, CodeSource, Document, FileMeta, Kind, Layout,
};
use stencil_db::sqlite::project::{SqlSource, SqlTab};
use stencil_editor::Load;
use stencil_i18n::tr;
use stencil_kit::{InlineEdit, InlineEditAction, ToastLevel};
use stencil_textbuf::{ChangeSet, EditKind, Rope, Selections, Transaction, encoding};
use stencil_ui::{Document as UiDocument, Key, NodeId, PointerButton, RetainedComponent, Tag, ui};
use stencil_window::system::{FileFilter, MessageBox, MessageKind};
use tern_icons::Icon;

use super::{Applied, Asked, complete, results};
use crate::{
	session::{
		Pane,
		file::FileRef,
		hosts::{host_of, on_this_machine},
	},
	settings::sqlite::SqliteSettings,
	view::{
		Tern,
		ask::Question,
		file::{self, DocHandle, SaveState},
		keymap,
		pathask::{self, PathAsk, PathKind},
	},
};

/// How long after the last keystroke the tabs go into the project (ms).
const PERSIST_MS: f64 = 600.0;

/// What a file-linked tab waits for its document's text for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Loading {
	/// A tab of the project, its caret going back to this byte.
	Project(usize),
	/// Open SQL file….
	Open,
	/// A reload after a change on disk.
	Reload,
}

/// A save of a tab's SQL under way.
struct Saving {
	/// The document written: the tab's own, or the new file's (Save As).
	handle: DocHandle,
	/// The file written.
	path:   PathBuf,
	/// The text written.
	text:   Rope,
}

/// One SQL tab.
pub struct Tab {
	/// Its key (the code view's slot in [`crate::view::sqlite::code_id`]).
	pub key: u32,
	/// Its title, without the modified marker.
	pub title: String,
	/// The file it edits, on the block's host.
	pub file: Option<PathBuf>,
	/// The SQL.
	pub doc: Rc<RefCell<Document>>,
	/// Its editor.
	pub code: CodeHandle,
	/// `.sq-x-ed`, the editor's box.
	host: NodeId,
	/// Edited since it was opened, saved or loaded.
	pub modified: bool,
	/// The version of [`Tab::doc`] whose loss a close accepted.
	pub(super) let_go: Option<u64>,
	/// What its last run returned.
	pub results: Rc<RefCell<results::Results>>,
	/// Changes on every result replacement, including equal-shaped `RETURNING`
	/// rows.
	pub(super) result_version: u64,
	/// The message pane's text after its last run.
	pub message: results::Message,
	/// The block document on its file.
	handle: Option<DocHandle>,
	/// The document's text the tab last took or wrote: any other is not what
	/// its user saw ([`discard`]).
	read: Option<Rope>,
	/// The document's `disk_seq` last seen.
	disk_seq: u64,
	/// Waits for the document's text (edits are refused meanwhile).
	loading: Option<Loading>,
	/// A save under way.
	saving: Option<Saving>,
	/// Reload changes on disk without asking (Yes to All).
	follow: bool,
	/// Changes on disk are ignored until the next save (No to All).
	unwatched: bool,
	/// A reload question is open.
	asking: bool,
}

impl Tab {
	/// The grid is shared by all tabs: identify each result independently of its
	/// shape, releasing any GPU thumbnail images owned by the shared grid.
	pub(super) fn replace_results(
		&mut self,
		ui: &mut stencil_ui::Document,
		owner: NodeId,
		results: results::Results,
	) {
		let mut old = std::mem::replace(&mut *self.results.borrow_mut(), results);
		old.release_thumbs(ui, owner);
		self.result_version += 1;
	}
}

/// What a tab's chip shows (to skip unchanged strips).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chip {
	/// The tab.
	key:      u32,
	/// Title.
	title:    String,
	/// Its file's path.
	file:     Option<PathBuf>,
	/// Modified.
	modified: bool,
	/// Statements run in it.
	running:  bool,
	/// Shown.
	current:  bool,
	/// Being renamed.
	renaming: bool,
	/// Close buttons show.
	close:    bool,
}

/// A new SQL document holding `text`.
fn document(app: &Tern, waker: &stencil_thread::Wake, text: &str) -> Document {
	let mut meta = FileMeta::new(
		"query.sql",
		Kind::Code,
		u64::try_from(text.len()).unwrap_or(u64::MAX),
		encoding::Meta::default(),
		false,
	);
	meta.language = Some(String::from("SQL"));
	let s = &app.session.settings.sqlite;
	meta.indent = if s.indent_tabs {
		stencil_textbuf::encoding::Indent::Tabs
	} else {
		stencil_textbuf::encoding::Indent::Spaces(s.tab_size)
	};
	meta.tab_width = s.tab_size;
	Document::new(Rope::from(text), meta, waker)
}

/// Mounts a tab for `text` into block `id`'s editors; `None` when the
/// block is gone.
fn make(app: &mut Tern, id: u64, title: String, text: &str, cursor: usize) -> Option<u32> {
	let waker = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)?
		.execute
		.waker
		.clone();
	let doc = Rc::new(RefCell::new(document(app, &waker, text)));
	let Tern { ui, stage, .. } = app;
	let x = &mut stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)?
		.execute;
	let key = x.next_key;
	x.next_key += 1;
	let host = ui.create(Tag::Div);
	ui.add_class(host, "sq-x-ed");
	ui.append(x.eds, host);
	let source: CodeSource = doc.clone();
	let code = CodeHandle::mount(ui, host, source, Layout::Block);
	let eds = x.eds;
	let mut policy = crate::view::keys::code_policy();
	let base = policy.keeps.take();
	ui.provide(code.root(), CodePolicy {
		keeps: Some(Rc::new(move |doc, root, press| {
			let completion = doc.state::<super::CompletionOpen>(eds).is_some_and(|c| c.0)
				&& !(press.mods.primary || press.mods.secondary || press.mods.alt)
				&& matches!(
					press.key,
					Key::Up
						| Key::Down
						| Key::PageUp
						| Key::PageDown
						| Key::Enter
						| Key::Tab
						| Key::Escape
				);
			completion || base.as_ref().is_some_and(|keeps| keeps(doc, root, press))
		})),
		..policy
	});
	ui.on_action::<CodeAction>(code.root(), move |ui_doc, action| {
		match action {
			CodeAction::Edited(tx) => {
				let tx = tx.clone();
				crate::view::defer(ui_doc, move |app| edited(app, id, key, &tx));
			},
			CodeAction::SelectionChanged | CodeAction::SelectionSynced => {
				crate::view::defer(ui_doc, move |app| caret_moved(app, id, key));
			},
			CodeAction::Refused => {
				crate::view::defer(ui_doc, move |app| super::refused(app, id, key));
			},
			CodeAction::FontSize(px) => {
				let px = *px;
				crate::view::defer(ui_doc, move |app| super::set_font_size(app, id, px));
			},
			CodeAction::Menu { x, y, at } => {
				let (x, y, at) = (*x, *y, at.clone());
				crate::view::defer(ui_doc, move |app| super::menu(app, id, key, x, y, &at));
			},
			_ => {},
		}
		true
	});
	ui.set_attr(
		code.root(),
		"aria-label",
		tr!("sqlite.execute_tabs.sql_editor_title", title = stencil_i18n::Arg::display(&(title))),
	);
	code.with(ui, |ui, cv, doc| cv.set_caret(ui, doc, cursor.min(doc.text.len())));
	let mut tab = Tab {
		key,
		title,
		file: None,
		doc,
		code,
		host,
		modified: false,
		let_go: None,
		results: Rc::default(),
		result_version: 0,
		message: results::Message::default(),
		handle: None,
		read: None,
		disk_seq: 0,
		loading: None,
		saving: None,
		follow: false,
		unwatched: false,
		asking: false,
	};
	if let Some(applied) = &x.applied {
		apply_to(ui, &mut tab, applied);
	}
	x.tabs.push(tab);
	Some(key)
}

/// Links empty, fileless tab `key` of block `id` to `path` on the block's
/// host: it edits that file, refusing edits until its document's text
/// fills it (as `loading`).
fn link(app: &mut Tern, id: u64, key: u32, path: PathBuf, loading: Loading) {
	if find(app, id, key).is_none() {
		return;
	}
	let at = FileRef { host: host_of(id), path };
	let h = file::open_document(app, id, &at, false);
	if let Some(tab) = find_mut(app, id, key) {
		tab.file = Some(at.path);
		tab.handle = Some(h);
		tab.modified = false;
		tab.loading = Some(loading);
		tab.doc.borrow_mut().meta.read_only =
			Some(tr!("sqlite.execute_tabs.loading_the_file").into_owned());
	}
	poll_load(app, id, key);
}

/// Applies the editor settings to `tab`.
pub fn apply_to(ui: &mut UiDocument, tab: &mut Tab, applied: &Applied) {
	{
		let mut doc = tab.doc.borrow_mut();
		doc.meta.tab_width = applied.tab;
		doc.meta.indent = if applied.tabs {
			stencil_textbuf::encoding::Indent::Tabs
		} else {
			stencil_textbuf::encoding::Indent::Spaces(applied.tab)
		};
	}
	tab.code.with(ui, |ui, cv, doc| {
		cv.set_font(ui, applied.size);
		cv.set_tab_width(ui, doc, u32::from(applied.tab.max(1)));
		cv.set_wrap(ui, doc, applied.wrap);
	});
}

/// A file on this machine's text (UTF-8, invalid bytes replaced).
fn read_file(path: &Path) -> Result<String, String> {
	std::fs::read(path)
		.map(String::from_utf8_lossy_owned)
		.map_err(|e| e.to_string())
}

/// Tab `key` of block `id`.
fn find(app: &Tern, id: u64, key: u32) -> Option<&Tab> {
	let x = &app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)?
		.execute;
	x.tabs.get(x.index(key)?)
}

/// Tab `key` of block `id`, mutably.
fn find_mut(app: &mut Tern, id: u64, key: u32) -> Option<&mut Tab> {
	let x = &mut app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)?
		.execute;
	let i = x.index(key)?;
	x.tabs.get_mut(i)
}

/// Closes document `h` of block `id` unless a tab still reads or writes
/// it (tabs on the same file share it).
fn release(app: &mut Tern, id: u64, h: DocHandle) {
	let used = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(|v| {
			v.execute
				.tabs
				.iter()
				.any(|t| t.handle == Some(h) || t.saving.as_ref().is_some_and(|s| s.handle == h))
		});
	if !used {
		file::close_document(app, h);
	}
}

/// A file's name for a tab title.
fn file_title(path: &Path) -> String {
	path
		.file_name()
		.map_or_else(|| path.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned())
}

/// Reads block `id`'s tabs from its project (a first `SQL 1` when it has
/// none); file tabs fill once their documents loaded.
pub fn load(app: &mut Tern, id: u64) {
	let (tabs, current) = app
		.session
		.pane(id)
		.and_then(Pane::sqlite)
		.map_or_default(|b| (b.project.sql_tabs.clone(), b.project.current_sql_tab));
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		view.execute.loaded = true;
	}
	let _span = tracing::debug_span!("sql_tabs_load", block = id, tabs = tabs.len()).entered();
	let mut linked = Vec::new();
	for tab in &tabs {
		let (text, file) = match &tab.source {
			SqlSource::Text(text) => (text.as_str(), None),
			SqlSource::File(path) => ("", Some(path.as_path())),
		};
		let title = if tab.title.is_empty() {
			file.map_or_default(file_title)
		} else {
			tab.title.clone()
		};
		if let Some(key) = make(app, id, title, text, tab.cursor)
			&& let Some(path) = file
		{
			linked.push((key, path.to_path_buf(), tab.cursor));
		}
	}
	let empty = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_none_or(|v| v.execute.tabs.is_empty());
	if empty {
		let title = next_title(app, id);
		make(app, id, title, "", 0);
	}
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		let x = &mut view.execute;
		x.counter = x.counter.max(u32::try_from(x.tabs.len()).unwrap_or(0) + 1);
		x.current = current.min(x.tabs.len().saturating_sub(1));
	}
	show_current(app, id, false);
	for (key, path, cursor) in linked {
		link(app, id, key, path, Loading::Project(cursor));
	}
}

/// `SQL n` for the next new tab of block `id`.
fn next_title(app: &mut Tern, id: u64) -> String {
	let Some(x) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.map(|v| &mut v.execute)
	else {
		return String::from("SQL 1");
	};
	let n = x.counter;
	x.counter += 1;
	tr!("sqlite.execute_tabs.sql_n", n = stencil_i18n::Arg::display(&n))
}

/// A new tab in block `id` titled `title` (`SQL n` when `None`) holding
/// `text`; it shows and its editor takes focus.
pub fn new_tab(app: &mut Tern, id: u64, title: Option<String>, text: String) {
	add(app, id, title, &text);
}

/// [`new_tab`]; its key.
fn add(app: &mut Tern, id: u64, title: Option<String>, text: &str) -> Option<u32> {
	if app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_none_or(|v| !v.execute.loaded)
	{
		return None;
	}
	let title = title.unwrap_or_else(|| next_title(app, id));
	let key = make(app, id, title, text, 0)?;
	select_key(app, id, key);
	persist(app, id);
	Some(key)
}

/// Opens a new SQL tab titled `title` holding `sql` in block `id`, shows
/// the Execute area and, with `run`, executes it (Structure's checks,
/// Edit View / Trigger, Optimize, …).
pub fn open_sql(app: &mut Tern, id: u64, title: &str, sql: String, run: bool) {
	if app
		.session
		.pane(id)
		.and_then(Pane::sqlite)
		.is_some_and(|b| b.area != crate::session::sqlite::Area::Execute)
	{
		super::super::show_area(app, id, crate::session::sqlite::Area::Execute);
	}
	if app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(|v| v.is_open() && !v.execute.loaded)
	{
		load(app, id);
	}
	new_tab(app, id, Some(title.to_owned()), sql);
	if run {
		super::run::execute(app, id, stencil_db::sqlite::run::Scope::All);
	}
	app.render();
}

/// Inserts `text` at the caret of block `id`'s current SQL tab (what the
/// Structure area drops or sends), as one undo step.
pub fn insert_text(app: &mut Tern, id: u64, text: &str) {
	let Some(key) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.tab())
		.map(|t| t.key)
	else {
		return;
	};
	let tx = {
		let Tern { ui, stage, .. } = app;
		let Some(tab) = stage
			.registered_mut::<crate::view::sqlite::SqliteView>(id)
			.and_then(|v| v.execute.tab_mut())
		else {
			return;
		};
		tab.code.focus(ui);
		tab.code
			.with(ui, |ui, cv, doc| cv.insert_text(ui, doc, text))
			.flatten()
	};
	match tx {
		Some(tx) => edited(app, id, key, &tx),
		None => super::refused(app, id, key),
	}
}

/// Shows tab `key` of block `id`.
pub fn select_key(app: &mut Tern, id: u64, key: u32) {
	let Some(i) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.index(key))
	else {
		return;
	};
	complete::close(app, id);
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		view.execute.current = i;
	}
	show_current(app, id, true);
	persist(app, id);
	app.render();
}

/// Shows the current tab's editor and results (`focus`: the editor takes
/// keyboard focus).
fn show_current(app: &mut Tern, id: u64, focus: bool) {
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<crate::view::sqlite::SqliteView>(id) else {
		return;
	};
	let x = &mut view.execute;
	for (i, tab) in x.tabs.iter_mut().enumerate() {
		ui.toggle_class(tab.host, "on", i == x.current);
	}
	if let Some(tab) = x.tabs.get_mut(x.current) {
		tab.code.show(ui);
		if focus {
			tab.code.focus(ui);
		}
	}
}

/// The next (`by` 1) or previous (`-1`) tab, wrapping.
pub fn cycle(app: &mut Tern, id: u64, by: isize) {
	let Some((current, len)) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map(|v| (v.execute.current, v.execute.tabs.len()))
	else {
		return;
	};
	if len < 2 {
		return;
	}
	let len_i = isize::try_from(len).unwrap_or(isize::MAX);
	let to =
		usize::try_from((isize::try_from(current).unwrap_or(0) + by).rem_euclid(len_i)).unwrap_or(0);
	if let Some(key) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map(|v| v.execute.tabs[to].key)
	{
		select_key(app, id, key);
	}
}

/// Moves tab `from` (index) to index `to` of block `id`.
pub fn move_tab(app: &mut Tern, id: u64, from: usize, to: usize) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return;
	};
	let x = &mut view.execute;
	if from >= x.tabs.len() || from == to {
		return;
	}
	let to = to.min(x.tabs.len() - 1);
	let current = x.tabs[x.current].key;
	let tab = x.tabs.remove(from);
	x.tabs.insert(to, tab);
	x.current = x.index(current).unwrap_or(0);
	persist(app, id);
	app.render();
}

/// The key of tab `key`, or the current tab's.
fn key_or_current(app: &Tern, id: u64, key: Option<u32>) -> Option<u32> {
	let x = &app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)?
		.execute;
	key.or_else(|| x.tab().map(|t| t.key))
}

/// Duplicates tab `key` (the current one): its SQL in a new tab named
/// `<base> (k)`.
pub fn duplicate(app: &mut Tern, id: u64, key: Option<u32>) {
	let Some(key) = key_or_current(app, id, key) else {
		return;
	};
	let Some((title, text)) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| {
			let x = &v.execute;
			let tab = &x.tabs[x.index(key)?];
			let titles: Vec<&str> = x.tabs.iter().map(|t| t.title.as_str()).collect();
			Some((duplicate_title(&tab.title, &titles), tab.doc.borrow().text.to_string()))
		})
	else {
		return;
	};
	new_tab(app, id, Some(title), text);
}

/// DB4S's title for a duplicate of `title` among `taken`: `&`, `*` and an
/// old ` (n)` stripped, then ` (k)` with the lowest k not taken.
pub fn duplicate_title(title: &str, taken: &[&str]) -> String {
	let mut base = title.replace(['&', '*'], "");
	if let Some(open) = base.rfind(" (")
		&& base.ends_with(')')
		&& base[open + 2..base.len() - 1]
			.chars()
			.all(|c| c.is_ascii_digit())
		&& open + 3 < base.len()
	{
		base.truncate(open);
	}
	let base = base.trim_end().to_owned();
	(1..u32::MAX)
		.map(|k| format!("{base} ({k})"))
		.find(|t| !taken.contains(&t.as_str()))
		.unwrap_or(base)
}

/// Starts renaming tab `key` (the current one) in its chip.
pub fn start_rename(app: &mut Tern, id: u64, key: Option<u32>) {
	let Some(key) = key_or_current(app, id, key) else {
		return;
	};
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		view.execute.renaming = Some(key);
	}
	app.render();
}

/// Renames tab `key` to `title` (blank: kept); ends renaming.
pub fn rename(app: &mut Tern, id: u64, key: u32, title: &str) {
	let title = title.trim().trim_end_matches('*').trim();
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		let x = &mut view.execute;
		x.renaming = None;
		if let Some(i) = x.index(key)
			&& !title.is_empty()
		{
			title.clone_into(&mut x.tabs[i].title);
			let label = tr!(
				"sqlite.execute_tabs.sql_editor_title",
				title = stencil_i18n::Arg::display(&(title))
			);
			let root = x.tabs[i].code.root();
			app.ui.set_attr(root, "aria-label", label);
		}
	}
	persist(app, id);
	focus_current(app, id);
	app.render();
}

/// Gives the current editor focus.
fn focus_current(app: &mut Tern, id: u64) {
	super::focus_editor(app, id);
}

/// Closes tab `key` (the current one), asking first when its statements
/// run or its changes aren't saved.
pub fn ask_close(app: &mut Tern, id: u64, key: Option<u32>) {
	let Some(key) = key_or_current(app, id, key) else {
		return;
	};
	let Some(view) = app.stage.registered::<crate::view::sqlite::SqliteView>(id) else {
		return;
	};
	let x = &view.execute;
	let Some(tab) = x.index(key).map(|i| &x.tabs[i]) else {
		return;
	};
	let title = tab.title.clone();
	if x.running.as_ref().is_some_and(|r| r.tab == key) {
		super::ask(
			app,
			id,
			MessageBox {
				kind:     MessageKind::Warning,
				title:    Some(tr!("sqlite.execute_tabs.close_sql_tab_2").into_owned()),
				message:  format!(
					"The statements in the tab '{title}' are still executing. Closing the tab will \
					 stop the execution. This might leave the database in an inconsistent state. Are \
					 you sure you want to close the tab?"
				),
				detail:   None,
				buttons:  vec![
					tr!("sqlite.execute_tabs.close_tab").into_owned(),
					tr!("sqlite.execute_tabs.cancel").into_owned(),
				],
				default:  1,
				cancel:   Some(1),
				checkbox: None,
			},
			Asked::CloseRunning(key),
		);
		return;
	}
	let unsaved =
		tab.modified && (tab.file.is_some() || !tab.doc.borrow().text.to_string().trim().is_empty());
	if unsaved {
		let message = if let Some(path) = &tab.file {
			tr!(
				"sqlite.execute_tabs.do_you_want_to_save_the_changes",
				value = stencil_i18n::Arg::display(&(file_title(path)))
			)
		} else {
			tr!(
				"sqlite.execute_tabs.do_you_want_to_save_the_sql",
				title = stencil_i18n::Arg::display(&(title))
			)
		};
		super::ask(
			app,
			id,
			Question::safe(MessageBox {
				kind: MessageKind::Warning,
				title: Some(tr!("sqlite.execute_tabs.unsaved_sql").into_owned()),
				message,
				detail: Some(
					tr!("sqlite.execute_tabs.closing_the_tab_without_saving_loses_its").into_owned(),
				),
				buttons: vec![
					if tab.file.is_some() {
						tr!("sqlite.execute_tabs.save")
					} else {
						tr!("sqlite.menus.save_as")
					}
					.into_owned(),
					tr!("sqlite.execute_tabs.discard").into_owned(),
					tr!("sqlite.execute_tabs.cancel").into_owned(),
				],
				default: 0,
				cancel: Some(2),
				checkbox: None,
			}),
			Asked::CloseUnsaved(key),
		);
		return;
	}
	close(app, id, key);
}

/// The unsaved-tab question's answer: 0 saves then closes, 1 closes.
pub fn answer_unsaved(app: &mut Tern, id: u64, key: u32, button: usize) {
	match button {
		0 => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::sqlite::SqliteView>(id)
			{
				view.execute.close_after_save = Some(key);
			}
			save(app, id, Some(key), false);
		},
		1 => {
			discard(app, id, key);
			close(app, id, key);
		},
		_ => {},
	}
}

/// The user lets go of tab `key`'s text: the unsaved changes its file had when
/// the tab took them go too. Others stay (kept over a restart while the tab
/// went on with its own text): its user was not asked about those.
pub(super) fn discard(app: &mut Tern, id: u64, key: u32) {
	let Some((h, read)) = find(app, id, key).and_then(|t| t.handle.zip(t.read.as_ref())) else {
		return;
	};
	if file::unsaved_text(app, h).is_some_and(|text| text == *read) {
		file::discard_document(app, h);
	}
}

/// Closes tab `key` once the statements running in it stopped.
pub fn close_after_stop(app: &mut Tern, id: u64, key: u32) {
	if let Some(r) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.running.as_mut())
	{
		r.close_tab = Some(key);
		return;
	}
	close(app, id, key);
}

/// Closes tab `key` of block `id` without asking; the last one leaves a
/// fresh `SQL 1`.
pub fn close(app: &mut Tern, id: u64, key: u32) {
	complete::close(app, id);
	let (last, docs) = {
		let Tern { ui, stage, .. } = app;
		let Some(view) = stage.registered_mut::<crate::view::sqlite::SqliteView>(id) else {
			return;
		};
		let x = &mut view.execute;
		let Some(i) = x.index(key) else {
			return;
		};
		let owner = x.res.grid.root();
		let tab = x.tabs.remove(i);
		tab.results.borrow_mut().release_thumbs(ui, owner);
		ui.remove(tab.host);
		if x.current > i || x.current >= x.tabs.len() {
			x.current = x.current.saturating_sub(1);
		}
		(x.tabs.is_empty(), [tab.handle, tab.saving.map(|s| s.handle)])
	};
	for h in docs.into_iter().flatten() {
		release(app, id, h);
	}
	if last {
		if let Some(view) = app
			.stage
			.registered_mut::<crate::view::sqlite::SqliteView>(id)
		{
			view.execute.counter = 1;
		}
		let title = next_title(app, id);
		make(app, id, title, "", 0);
	}
	show_current(app, id, true);
	persist(app, id);
	app.render();
}

/// Open SQL file…: asks for a file on the block's host (DB4S's "Select SQL
/// file to open").
pub fn open_dialog(app: &mut Tern, id: u64) {
	let near = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.tab())
		.and_then(|t| t.file.clone());
	let ask = PathAsk {
		host:    host_of(id),
		dir:     ask_dir(app, id, near.as_deref()),
		title:   tr!("sqlite.execute_tabs.select_sql_file_to_open").into_owned(),
		kind:    PathKind::Open { exts: vec![String::from("sql"), String::from("txt")] },
		button:  Some(tr!("sqlite.execute_tabs.open").into_owned()),
		filters: sql_filters(),
	};
	pathask::ask(app, ask, move |app: &mut Tern, file: Option<FileRef>| {
		if let Some(file) = file {
			open_files(app, id, &[file.path]);
		}
	});
}

/// Where block `id`'s SQL file asks start: the dialogs' folder on this
/// machine, `near`'s folder elsewhere.
fn ask_dir(app: &Tern, id: u64, near: Option<&Path>) -> Option<PathBuf> {
	if on_this_machine(host_of(id)) {
		super::super::dialog_dir(app)
	} else {
		near.and_then(Path::parent).map(Path::to_path_buf)
	}
}

/// The SQL file dialogs' filters (DB4S: SQL files, text files, all).
fn sql_filters() -> Vec<FileFilter> {
	vec![
		FileFilter {
			name:       tr!("sqlite.execute_tabs.sql_files_sql").into_owned(),
			extensions: vec![String::from("sql")],
		},
		FileFilter {
			name:       tr!("sqlite.execute_tabs.text_files_txt").into_owned(),
			extensions: vec![String::from("txt")],
		},
		FileFilter {
			name:       tr!("sqlite.execute_tabs.all_files").into_owned(),
			extensions: vec![String::from("*")],
		},
	]
}

/// Opens `files` of the block's host into tabs: the first into the current
/// tab when it is empty and shows no results, the rest into new ones. Each
/// fills once its document loaded.
pub fn open_files(app: &mut Tern, id: u64, files: &[PathBuf]) {
	for path in files {
		if on_this_machine(host_of(id)) {
			super::super::note_dir(app, path);
		}
		let reuse = app
			.stage
			.registered::<crate::view::sqlite::SqliteView>(id)
			.and_then(|v| v.execute.tab())
			.filter(|t| {
				t.doc.borrow().text.is_empty() && t.file.is_none() && !t.results.borrow().has_rows()
			})
			.map(|t| t.key);
		let key = match reuse {
			Some(key) => {
				if let Some(tab) = find_mut(app, id, key) {
					tab.title = file_title(path);
				}
				Some(key)
			},
			None => add(app, id, Some(file_title(path)), ""),
		};
		let Some(key) = key else {
			continue;
		};
		link(app, id, key, path.clone(), Loading::Open);
		persist(app, id);
	}
	app.render();
}

/// A file dropped on the editor replaces the current tab's SQL with the
/// file's text (DB4S `ExtendedScintilla::dropEvent`), as one undo step.
pub fn drop_file(app: &mut Tern, id: u64, path: &Path) {
	match read_file(path) {
		Ok(text) => {
			if let Some(key) = app
				.stage
				.registered::<crate::view::sqlite::SqliteView>(id)
				.and_then(|v| v.execute.tab())
				.map(|t| t.key)
			{
				set_text(app, id, key, &text);
				super::focus_editor(app, id);
			}
		},
		Err(e) => {
			tracing::warn!(path = %path.display(), error = %e, "cannot read the dropped SQL file");
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("sqlite.execute_tabs.couldn_t_read_the_dropped_file"),
				&tr!(
					"sqlite.execute_tabs.couldn_t_read_file_value_e",
					value = stencil_i18n::Arg::display(&(path.display())),
					e = stencil_i18n::Arg::display(&(e))
				),
			);
		},
	}
}

/// Replaces tab `key`'s whole text with `text` (a file opened into it, a
/// reload): one fresh document state, the caret at byte `caret`.
fn replace_text(app: &mut Tern, id: u64, key: u32, text: &str, caret: usize) {
	let Tern { ui, stage, .. } = app;
	let Some(x) = stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.map(|v| &mut v.execute)
	else {
		return;
	};
	let Some(i) = x.index(key) else {
		return;
	};
	let tab = &mut x.tabs[i];
	tab.doc.borrow_mut().reset(Rope::from(text));
	tab.code.with(ui, |ui, cv, doc| {
		cv.show(ui, doc);
		cv.set_caret(ui, doc, caret.min(doc.text.len()));
	});
}

/// Save SQL file (`as_new`: Save SQL file as…) of tab `key` (the current
/// one): a tab without a file asks where.
pub fn save(app: &mut Tern, id: u64, key: Option<u32>, as_new: bool) {
	let Some(key) = key_or_current(app, id, key) else {
		return;
	};
	let Some((file, title)) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.index(key).map(|i| &v.execute.tabs[i]))
		.map(|t| (t.file.clone(), t.title.clone()))
	else {
		return;
	};
	if !as_new && let Some(path) = file {
		save_to(app, id, key, path);
		return;
	}
	let is_sql = Path::new(&title)
		.extension()
		.is_some_and(|e| e.eq_ignore_ascii_case("sql"));
	let name = if is_sql {
		title
	} else {
		format!("{title}.sql")
	};
	let ask = PathAsk {
		host:    host_of(id),
		dir:     ask_dir(app, id, file.as_deref()),
		title:   tr!("sqlite.execute_tabs.select_file_name").into_owned(),
		kind:    PathKind::Save { name, exts: vec![String::from("sql")] },
		button:  Some(tr!("sqlite.execute_tabs.save").into_owned()),
		filters: sql_filters(),
	};
	pathask::ask(app, ask, move |app: &mut Tern, to: Option<FileRef>| {
		if let Some(to) = to {
			save_to(app, id, key, to.path);
		} else if let Some(x) = app
			.stage
			.registered_mut::<crate::view::sqlite::SqliteView>(id)
			.map(|v| &mut v.execute)
			&& x.close_after_save == Some(key)
		{
			// Dismissed: the unsaved-tab question's close is off.
			x.close_after_save = None;
		}
		app.render();
	});
}

/// Saves tab `key`'s SQL to `path` on the block's host through a block
/// document (the tab's own for its file, a new one for another file);
/// [`poll`] takes how it went, and once written the tab edits that file
/// and takes its name. False when the save couldn't start (the tab is
/// gone, or its file is still loading).
pub fn save_to(app: &mut Tern, id: u64, key: u32, path: PathBuf) -> bool {
	let Some((text, own, pending)) = find(app, id, key).filter(|t| t.loading.is_none()).map(|t| {
		let own = t.handle.filter(|_| t.file.as_ref() == Some(&path));
		(t.doc.borrow().text.snapshot(), own, t.saving.as_ref().map(|s| s.handle))
	}) else {
		return false;
	};
	let h = own.unwrap_or_else(|| {
		file::open_document(app, id, &FileRef { host: host_of(id), path: path.clone() }, true)
	});
	tracing::debug!(block = id, path = %path.display(), "SQL file saving");
	file::replace_document(app, h, &text.to_string());
	file::save_document(app, h, None, None, false);
	// A document that refuses changes keeps its text.
	let wrote = own.is_some() && file::unsaved_text(app, h).is_some_and(|now| now == text);
	if let Some(tab) = find_mut(app, id, key) {
		if wrote {
			tab.read = Some(text.snapshot());
		}
		tab.saving = Some(Saving { handle: h, path, text });
	}
	if let Some(old) = pending.filter(|old| *old != h) {
		release(app, id, old);
	}
	app.render();
	true
}

/// Tab `key`'s save ended as `state`: written, the tab edits the file
/// (its own write no change on disk to react to); refused over a change on
/// disk, it saves again over it (the user asked to save); failed, it
/// toasts. A close waiting for the save goes on, or stops.
fn saved(app: &mut Tern, id: u64, key: u32, state: SaveState) {
	let Some(s) = find_mut(app, id, key).and_then(|t| t.saving.take()) else {
		return;
	};
	match state {
		SaveState::Idle | SaveState::Saving => {
			if let Some(tab) = find_mut(app, id, key) {
				tab.saving = Some(s);
			}
		},
		SaveState::Changed(disk) => {
			tracing::info!(block = id, path = %s.path.display(), "SQL file changed on disk; saving over it");
			file::save_document(app, s.handle, None, Some(disk.hash), false);
			if let Some(tab) = find_mut(app, id, key) {
				tab.saving = Some(s);
			}
		},
		SaveState::Saved { .. } => {
			tracing::info!(block = id, path = %s.path.display(), "SQL file saved");
			if on_this_machine(host_of(id)) {
				super::super::note_dir(app, &s.path);
			}
			if find(app, id, key).is_some_and(|t| t.handle != Some(s.handle)) {
				// What the tab took from the old file is in the new one.
				discard(app, id, key);
			}
			let seq = file::document(app, s.handle).map_or_default(|d| d.disk_seq);
			let (close_now, old) = app
				.stage
				.registered_mut::<crate::view::sqlite::SqliteView>(id)
				.map_or_default(|view| {
					let x = &mut view.execute;
					let close = x.close_after_save == Some(key);
					if close {
						x.close_after_save = None;
					}
					let old = x.index(key).and_then(|i| {
						let tab = &mut x.tabs[i];
						tab.title = file_title(&s.path);
						tab.file = Some(s.path.clone());
						// Typing while it saved keeps the tab modified.
						tab.modified = tab.doc.borrow().text != s.text;
						tab.read = Some(s.text);
						tab.unwatched = false;
						tab.disk_seq = seq;
						tab.handle.replace(s.handle).filter(|h| *h != s.handle)
					});
					(close, old)
				});
			if let Some(old) = old {
				release(app, id, old);
			}
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Success,
				&tr!(
					"sqlite.execute_tabs.saved_value",
					value = stencil_i18n::Arg::display(&(file_title(&s.path)))
				),
				&s.path.to_string_lossy(),
			);
			persist(app, id);
			super::close::file_saved(app, id, key);
			if close_now {
				close(app, id, key);
			}
		},
		SaveState::Failed(message) => {
			tracing::error!(path = %s.path.display(), error = %message, "cannot save the SQL file");
			if let Some(x) = app
				.stage
				.registered_mut::<crate::view::sqlite::SqliteView>(id)
				.map(|v| &mut v.execute)
				&& x.close_after_save == Some(key)
			{
				x.close_after_save = None;
			}
			release(app, id, s.handle);
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("sqlite.execute_tabs.couldn_t_save_the_sql_file"),
				&tr!(
					"sqlite.execute_tabs.couldn_t_save_file_message",
					message = stencil_i18n::Arg::display(&(message))
				),
			);
			super::close::file_unsaved(app, id, key);
		},
	}
}

/// Saves every modified file-linked tab of block `id` (Save All): the
/// saves start now and land later through [`poll`] (a failed one toasts);
/// false when one couldn't start.
pub fn save_files(app: &mut Tern, id: u64) -> bool {
	let todo: Vec<(u32, PathBuf)> = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map_or_default(|v| {
			v.execute
				.tabs
				.iter()
				.filter(|t| t.modified)
				.filter_map(|t| t.file.clone().map(|f| (t.key, f)))
				.collect()
		});
	let mut ok = true;
	for (key, path) in todo {
		ok &= save_to(app, id, key, path);
	}
	ok
}

/// Puts the tabs into the project soon (after typing stops).
pub fn persist(app: &mut Tern, id: u64) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return;
	};
	if view.execute.persist_due {
		return;
	}
	view.execute.persist_due = true;
	let owner = view.execute.parts(&app.ui).strip;
	app.ui.after_for(owner, PERSIST_MS, move |doc| {
		doc.emit(owner, TabAct::PersistFlush);
	});
}

/// Puts block `id`'s SQL tabs into its project now (Save Project calls it
/// first): text tabs keep their text, file tabs their file.
pub fn flush(app: &mut Tern, id: u64) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return;
	};
	let x = &mut view.execute;
	x.persist_due = false;
	if !x.loaded {
		return;
	}
	let tabs: Vec<SqlTab> = x
		.tabs
		.iter()
		.map(|t| SqlTab {
			title:  t.title.clone(),
			source: match &t.file {
				Some(path) => SqlSource::File(path.clone()),
				None => SqlSource::Text(t.doc.borrow().text.to_string()),
			},
			cursor: t
				.code
				.view(&app.ui)
				.map_or(0, |cv| cv.selections().primary().head),
		})
		.collect();
	let current = x.current;
	app.session.update_sqlite_project(id, move |p| {
		if p.sql_tabs != tabs || p.current_sql_tab != current {
			p.sql_tabs = tabs;
			p.current_sql_tab = current;
		}
	});
}

/// Tab `key` of block `id` was edited: it is modified, persisted soon,
/// and completion follows the typing.
pub fn edited(app: &mut Tern, id: u64, key: u32, tx: &Transaction) {
	let flipped = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(|view| {
			let x = &mut view.execute;
			let Some(i) = x.index(key) else { return false };
			let was = std::mem::replace(&mut x.tabs[i].modified, true);
			!was
		});
	persist(app, id);
	let typed = matches!(tx.kind, EditKind::Insert);
	let open = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(|v| v.execute.completion.is_some());
	if open || typed {
		let inserted_dot = tx.changes.edits().iter().any(|e| e.text.ends_with('.'));
		follow_completion(app, id, key, typed, inserted_dot);
	}
	if flipped {
		app.render();
	}
}

/// Opens, narrows or closes the completion list after an edit in tab
/// `key`: it opens once [`complete::THRESHOLD`] characters are typed, or
/// after a `.` that names something.
fn follow_completion(app: &mut Tern, id: u64, key: u32, typed: bool, dot: bool) {
	if !app.session.settings.sqlite.completion {
		return;
	}
	let asked = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.completion.as_ref())
		.is_some_and(|c| c.asked);
	let open = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(|v| v.execute.completion.is_some());
	let Some((word, text)) = word_now(app, id, key) else {
		complete::close(app, id);
		return;
	};
	let enough =
		word.prefix.chars().count() >= complete::THRESHOLD || (dot && word.qualifier.is_some());
	if !(open && (asked || !word.prefix.is_empty()) || typed && enough) {
		complete::close(app, id);
		return;
	}
	show_completion(app, id, key, word, &text, asked);
}

/// The word at tab `key`'s caret and the text.
fn word_now(app: &Tern, id: u64, key: u32) -> Option<(complete::Word, String)> {
	let x = &app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)?
		.execute;
	let tab = &x.tabs[x.index(key)?];
	let sel = tab.code.view(&app.ui)?.selections().primary();
	if !sel.is_empty() {
		return None;
	}
	let text = tab.doc.borrow().text.to_string();
	Some((complete::word_at(&text, sel.head), text))
}

/// Shows the candidates for `word` in tab `key`.
fn show_completion(
	app: &mut Tern,
	id: u64,
	key: u32,
	word: complete::Word,
	text: &str,
	asked: bool,
) {
	let case = app.session.settings.sqlite.keyword_case;
	let Some(caret) = ({
		let Tern { ui, stage, .. } = &mut *app;
		stage
			.registered_mut::<crate::view::sqlite::SqliteView>(id)
			.and_then(|v| {
				let x = &mut v.execute;
				let i = x.index(key)?;
				let tab = &mut x.tabs[i];
				tab.code
					.with(ui, |ui, cv, doc| cv.caret_box(ui, doc))
					.flatten()
			})
	}) else {
		return;
	};
	let hits = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map_or_default(|v| complete::candidates(&v.schema, text, &word, case));
	complete::show(app, id, key, word, hits, asked, caret);
}

/// ⌃Space: the completion list for the word at the caret, whatever its
/// length.
pub fn complete(app: &mut Tern, id: u64, asked: bool) {
	let Some(key) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.tab())
		.map(|t| t.key)
	else {
		return;
	};
	let Some((word, text)) = word_now(app, id, key) else {
		return;
	};
	show_completion(app, id, key, word, &text, asked);
}

/// The caret moved in tab `key`: a completion list whose word it left
/// closes.
pub fn caret_moved(app: &mut Tern, id: u64, key: u32) {
	let Some((start, len)) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.completion.as_ref())
		.filter(|c| c.tab == key)
		.map(|c| (c.word.start, c.word.prefix.len()))
	else {
		return;
	};
	let head = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| {
			v.execute
				.index(key)
				.and_then(|i| v.execute.tabs[i].code.view(&app.ui))
				.map(|cv| cv.selections().primary().head)
		});
	if head.is_none_or(|h| h < start || h > start + len + 4) {
		complete::close(app, id);
	}
}

/// Replaces bytes `start..caret` of tab `key` with `insert` (a chosen
/// completion), as one undo step.
pub fn replace_word(app: &mut Tern, id: u64, key: u32, start: usize, insert: &str) {
	let tx = {
		let Tern { ui, stage, .. } = app;
		let Some(x) = stage
			.registered_mut::<crate::view::sqlite::SqliteView>(id)
			.map(|v| &mut v.execute)
		else {
			return;
		};
		let Some(i) = x.index(key) else {
			return;
		};
		let tab = &mut x.tabs[i];
		if tab.doc.borrow().read_only() {
			return;
		}
		let now = ui.now;
		tab.code.with(ui, |ui, cv, doc| {
			let caret = cv.selections().primary().head;
			let start = start.min(caret);
			let changes = ChangeSet::replace(doc.text.len(), start..caret, insert);
			let after = Selections::caret(start + insert.len());
			let tx = Transaction {
				changes,
				before: cv.selections().clone(),
				after,
				kind: EditKind::Replace,
				at_ms: now,
			};
			cv.apply(ui, doc, &tx);
			cv.focus(ui);
			tx
		})
	};
	if let Some(tx) = tx {
		edited(app, id, key, &tx);
	}
}

/// Applies `changes` to tab `key` of block `id` as an edit of `kind`
/// leaving the caret at `caret`, and tells [`edited`].
fn edit(
	app: &mut Tern,
	id: u64,
	key: u32,
	kind: EditKind,
	change: impl FnOnce(&Document, stencil_textbuf::Selection) -> (ChangeSet, usize),
) {
	let tx = {
		let Tern { ui, stage, .. } = app;
		let Some(x) = stage
			.registered_mut::<crate::view::sqlite::SqliteView>(id)
			.map(|v| &mut v.execute)
		else {
			return;
		};
		let Some(i) = x.index(key) else {
			return;
		};
		let tab = &mut x.tabs[i];
		if tab.doc.borrow().read_only() {
			return;
		}
		let now = ui.now;
		tab.code.with(ui, |ui, cv, doc| {
			let (changes, caret) = change(doc, cv.selections().primary());
			let tx = Transaction {
				changes,
				before: cv.selections().clone(),
				after: Selections::caret(caret),
				kind,
				at_ms: now,
			};
			cv.apply(ui, doc, &tx);
			tx
		})
	};
	if let Some(tx) = tx {
		edited(app, id, key, &tx);
	}
}

/// Replaces tab `key`'s SQL with `text` (one undo step), the caret at the
/// end.
pub fn set_text(app: &mut Tern, id: u64, key: u32, text: &str) {
	edit(app, id, key, EditKind::Replace, |doc, _| {
		(ChangeSet::replace(doc.text.len(), 0..doc.text.len(), text), text.len())
	});
}

/// Types `text` over the current tab's selection, as keys would.
#[cfg(native)]
pub fn type_text(app: &mut Tern, id: u64, text: &str) {
	let Some(key) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.tab())
		.map(|t| t.key)
	else {
		return;
	};
	edit(app, id, key, EditKind::Insert, |doc, sel| {
		let range = sel.range();
		(ChangeSet::replace(doc.text.len(), range.clone(), text), range.start + text.len())
	});
}

/// Selects bytes `from..to` of the current tab (a caret when equal).
#[cfg(native)]
pub fn select_range(app: &mut Tern, id: u64, from: usize, to: usize) {
	let key = {
		let Tern { ui, stage, .. } = app;
		let Some(tab) = stage
			.registered_mut::<crate::view::sqlite::SqliteView>(id)
			.and_then(|v| v.execute.tab_mut())
		else {
			return;
		};
		tab.code.with(ui, |ui, cv, doc| {
			let len = doc.text.len();
			cv.set_selections(
				ui,
				doc,
				Selections::single(stencil_textbuf::Selection::new(from.min(len), to.min(len))),
			);
		});
		tab.key
	};
	caret_moved(app, id, key);
}

#[derive(Clone)]
pub(super) enum TabAct {
	Select(u32),
	StartRename(u32),
	CommitRename(u32, String),
	CancelRename,
	Close(u32),
	ChipMenu { key: u32, x: f32, y: f32 },
	ChipDown { key: u32, node: NodeId, x: f32 },
	ChipMove(f32),
	ChipUp,
	PersistFlush,
}

pub(super) fn render_strip(doc: &mut UiDocument, root: NodeId, chips: &[Chip]) {
	let had_focus = doc.focused_within(root).is_some();
	ui!(patch doc, root =>
		<div class="sq-x-tabs">
			for chip in chips, key = chip.key {
				<TabChip props={chip.clone()}/>
			}
		</div>
	);
	if had_focus
		&& doc.focused_within(root).is_none()
		&& let Some(active) = doc
			.children(root)
			.iter()
			.copied()
			.find(|&n| doc.has_class(n, "on"))
			.or_else(|| doc.children(root).first().copied())
	{
		doc.focus(active);
	}
}

struct TabChip;

impl RetainedComponent for TabChip {
	type Action = std::convert::Infallible;
	type Props<'a> = Chip;
	type State = Chip;

	fn mount(doc: &mut UiDocument, parent: NodeId, chip: Self::Props<'_>) -> (NodeId, Self::State) {
		let root = doc.create(Tag::Div);
		doc.add_class(root, "sq-x-tab");
		doc.append(parent, root);
		(root, chip)
	}

	fn patch(_doc: &mut UiDocument, _root: NodeId, state: &mut Self::State, chip: Self::Props<'_>) {
		*state = chip;
	}

	fn render(doc: &mut UiDocument, root: NodeId, chip: &mut Self::State) {
		let key = chip.key;
		let renaming = chip.renaming;
		let title = match &chip.file {
			Some(path) => path.to_string_lossy().into_owned(),
			None => chip.title.clone(),
		};
		ui!(patch doc, root =>
			<div class="sq-x-tab" class:on={chip.current} class:running={chip.running}
				role="tab"
				aria-selected={if chip.current { "true" } else { "false" }}
				tabindex={if chip.current { "0" } else { "-1" }}
				title={title}
				on:click={TabAct::Select(key)}
				on:dblclick={TabAct::StartRename(key)}
				on:pointerdown={move |doc, ev| match ev.button {
					PointerButton::Secondary => {
						ev.prevent();
						ev.stop();
						doc.emit(ev.current, TabAct::ChipMenu { key, x: ev.x, y: ev.y });
					},
					PointerButton::Auxiliary => {
						ev.prevent();
						doc.emit(ev.current, TabAct::Close(key));
					},
					PointerButton::Primary if !renaming => {
						doc.emit(ev.current, TabAct::ChipDown { key, node: ev.current, x: ev.x });
					},
					_ => {},
				}}
				on:pointermove={move |doc, ev| doc.emit(ev.current, TabAct::ChipMove(ev.x))}
				on:pointerup={TabAct::ChipUp}>
				<span class="sq-x-tab-ic">
					if chip.running {
						<span class="sq-x-live" aria-label={tr!("sqlite.execute_tabs.executing")}/>
					} else if chip.file.is_some() {
						<i:file-code/>
					} else {
						<i:code/>
					}
				</span>
				<span class="sq-x-tab-t">
					if chip.renaming {
						<InlineEdit props={InlineEdit::<()>::default().class("sq-x-rename").label(tr!("sqlite.execute_tabs.tab_name")).value(&chip.title)}
							on:action={move |doc, node, act: &InlineEditAction| {
								match act {
									InlineEditAction::Commit(value) => {
										doc.emit(node, TabAct::CommitRename(key, value.clone()));
									},
									InlineEditAction::Cancel => {
										doc.emit(node, TabAct::CancelRename);
									},
									_ => {},
								}
								true
							}}/>
					} else {
						{chip.title.clone()}
					}
				</span>
				if chip.modified {
					<span class="sq-x-dot" role="img" aria-label={tr!("sqlite.execute_tabs.modified")}/>
				}
				if chip.close {
					<button class="sq-x-close" aria-label={tr!("sqlite.execute_tabs.close_sql_tab")}
						title={tr!(
							"sqlite.execute_tabs.close_sql_tab_w",
							shortcut = keymap::shown_label(&keymap::Action::Sqlite(keymap::SqliteChord::Execute(
								super::Chord::CloseTab
							)))
						)}
						on:pointerdown={|_, ev| ev.stop()}
						on:click={move |doc, ev| {
							ev.stop();
							doc.emit(ev.current, TabAct::Close(key));
						}}><i:x/></button>
				}
			</div>
		);
	}
}

/// Wires block `id`'s tab strip actions.
pub(super) fn wire_strip(ui: &mut UiDocument, strip: NodeId, id: u64) {
	ui.on_action(strip, move |doc, act: &TabAct| {
		match act {
			TabAct::ChipDown { node, .. } => doc.set_pointer_capture(*node),
			TabAct::ChipUp => doc.release_pointer_capture(),
			_ => {},
		}
		let act = act.clone();
		crate::view::defer(doc, move |app| match act {
			TabAct::Select(key) => {
				if app
					.stage
					.registered_mut::<crate::view::sqlite::SqliteView>(id)
					.is_some_and(|v| v.execute.drag_ended_at.take() == Some(app.ui.now))
				{
					return;
				}
				select_key(app, id, key);
			},
			TabAct::StartRename(key) => start_rename(app, id, Some(key)),
			TabAct::CommitRename(key, value) => {
				if app
					.stage
					.registered::<crate::view::sqlite::SqliteView>(id)
					.is_some_and(|v| v.execute.renaming == Some(key))
				{
					rename(app, id, key, &value);
				}
			},
			TabAct::CancelRename => {
				if let Some(view) = app
					.stage
					.registered_mut::<crate::view::sqlite::SqliteView>(id)
				{
					view.execute.renaming = None;
				}
				focus_current(app, id);
				app.render();
			},
			TabAct::Close(key) => ask_close(app, id, Some(key)),
			TabAct::ChipMenu { key, x, y } => {
				app.session.focus(id);
				chip_menu(app, id, key, x, y);
			},
			TabAct::ChipDown { key, x, .. } => {
				app.session.focus(id);
				if let Some(view) = app
					.stage
					.registered_mut::<crate::view::sqlite::SqliteView>(id)
				{
					view.execute.chip_drag = Some(ChipDrag { key, x, moved: false });
				}
			},
			TabAct::ChipMove(x) => chip_move_x(app, id, x),
			TabAct::ChipUp => chip_up_end(app, id),
			TabAct::PersistFlush => flush(app, id),
		});
		true
	});
}

/// The strip's model in editor order. Tab identity survives reordering.
pub(super) fn chips(x: &super::ExecuteView, settings: &SqliteSettings) -> Vec<Chip> {
	let running = x.running.as_ref().map(|r| r.tab);
	x.tabs
		.iter()
		.enumerate()
		.map(|(i, t)| Chip {
			key:      t.key,
			title:    t.title.clone(),
			file:     t.file.clone(),
			// Text tabs live in the project; only a file can be unsaved.
			modified: t.modified && t.file.is_some(),
			running:  running == Some(t.key),
			current:  i == x.current,
			renaming: x.renaming == Some(t.key),
			close:    settings.close_buttons,
		})
		.collect()
}

/// A drag of a chip under way: the tab and where the press was.
#[derive(Clone, Copy, Debug)]
pub struct ChipDrag {
	/// The tab dragged.
	key:   u32,
	/// The press's x.
	x:     f32,
	/// It moved far enough to be a drag.
	moved: bool,
}

/// A chip dragged: past a few px, the tab moves to the slot under the
/// pointer.
fn chip_move_x(app: &mut Tern, id: u64, ev_x: f32) {
	let Some(drag) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.chip_drag)
	else {
		return;
	};
	if !drag.moved && (ev_x - drag.x).abs() < 6.0 {
		return;
	}
	let Some(view) = app.stage.registered::<crate::view::sqlite::SqliteView>(id) else {
		return;
	};
	let strip = view.execute.parts(&app.ui).strip;
	let chips = app.ui.children(strip).to_vec();
	let from = view.execute.index(drag.key);
	let to = chips
		.iter()
		.position(|&c| {
			let r = app.ui.rect(c).raw();
			ev_x < r.x + r.w
		})
		.unwrap_or_else(|| chips.len().saturating_sub(1));
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		&& let Some(d) = view.execute.chip_drag.as_mut()
	{
		d.moved = true;
	}
	if let Some(from) = from
		&& from != to
	{
		move_tab(app, id, from, to);
	}
}

/// The chip drag ends.
fn chip_up_end(app: &mut Tern, id: u64) {
	let now = app.ui.now;
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		&& view.execute.chip_drag.take().is_some_and(|d| d.moved)
	{
		view.execute.drag_ended_at = Some(now);
	}
	app.ui.release_pointer_capture();
}

/// Tab `key`'s menu: rename, duplicate, save, close. Rows name no noun:
/// the menu is the tab's own.
fn chip_menu(app: &mut Tern, id: u64, key: u32, x: f32, y: f32) {
	use super::super::super::keymap::sqlite::execute::Key as Chord;
	let row = |label: &str, chord: Option<Chord>, f: fn(&mut Tern, u64, u32)| {
		let mut item = stencil_kit::MenuItem::new(label).on_click(move |doc: &mut UiDocument| {
			crate::view::defer(doc, move |app| f(app, id, key));
		});
		if let Some(chord) = chord {
			item = item.sub(super::chord_sub(chord));
		}
		item
	};
	let items = vec![
		row(&tr!("sqlite.menus.rename"), None, |app, id, key| {
			start_rename(app, id, Some(key));
		}),
		row(&tr!("sqlite.phone_row.duplicate"), None, |app, id, key| {
			duplicate(app, id, Some(key));
		}),
		stencil_kit::MenuItem::separator(),
		row(&tr!("sqlite.execute_tabs.save"), None, |app, id, key| {
			save(app, id, Some(key), false);
		}),
		row(&tr!("sqlite.menus.save_as"), None, |app, id, key| {
			save(app, id, Some(key), true);
		}),
		stencil_kit::MenuItem::separator(),
		row(&tr!("core.menus.close"), Some(Chord::CloseTab), |app, id, key| {
			ask_close(app, id, Some(key));
		}),
	];
	super::super::super::menus::open_at(app, x, y, items);
}

/// Takes what block `id`'s tab documents did since the last poll (saves
/// that landed, files that loaded or changed on disk); whether anything
/// did.
pub fn poll(app: &mut Tern, id: u64) -> bool {
	let keys: Vec<u32> = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map_or_default(|v| {
			v.execute
				.tabs
				.iter()
				.filter(|t| t.handle.is_some() || t.saving.is_some())
				.map(|t| t.key)
				.collect()
		});
	let mut landed = false;
	for key in keys {
		if let Some(h) = find(app, id, key).and_then(|t| t.saving.as_ref().map(|s| s.handle)) {
			let state = file::document_save_state(app, h);
			if !matches!(state, SaveState::Idle | SaveState::Saving) {
				saved(app, id, key, state);
				landed = true;
			}
		}
		landed |= poll_load(app, id, key);
		landed |= poll_disk(app, id, key);
	}
	landed
}

/// Tab `key`'s document loaded: its text fills the tab, or why it
/// couldn't toasts (the tab stays linked, empty); whether either happened.
fn poll_load(app: &mut Tern, id: u64, key: u32) -> bool {
	let Some((h, loading, path)) =
		find(app, id, key).and_then(|t| Some((t.handle?, t.loading?, t.file.clone()?)))
	else {
		return false;
	};
	let Some(state) = file::document(app, h) else {
		return false;
	};
	let text = match (&state.load, &state.text) {
		(Load::Opening | Load::Loading { .. }, _) => return false,
		(Load::Failed(failure), _) => Err(
			state
				.failed
				.as_ref()
				.map_or_else(|| failure.detail.clone(), ToString::to_string),
		),
		(Load::Ready, None) => Err(state.failed.as_ref().map_or_else(
			|| tr!("sqlite.execute_tabs.it_isn_t_text").into_owned(),
			ToString::to_string,
		)),
		(Load::Ready, Some(text)) => Ok(text),
	};
	if let Some(tab) = find_mut(app, id, key) {
		tab.loading = None;
		tab.doc.borrow_mut().meta.read_only = None;
		tab.disk_seq = state.disk_seq;
	}
	match text {
		Ok(text) => {
			tracing::info!(block = id, path = %path.display(), ?loading, "SQL file read");
			let caret = match loading {
				Loading::Project(at) => at,
				Loading::Open | Loading::Reload => 0,
			};
			replace_text(app, id, key, &text.to_string(), caret);
			if let Some(tab) = find_mut(app, id, key) {
				tab.modified = false;
				tab.read = Some(text.snapshot());
			}
		},
		Err(e) => {
			tracing::warn!(path = %path.display(), error = %e, ?loading, "cannot read the SQL file");
			let title = match loading {
				Loading::Project(_) => tr!("sqlite.execute_tabs.couldn_t_open_an_sql_tab_s"),
				Loading::Open => tr!("sqlite.execute_tabs.couldn_t_open_the_sql_file"),
				Loading::Reload => tr!("sqlite.execute_tabs.couldn_t_reload_the_sql_file"),
			};
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&title,
				&tr!(
					"sqlite.execute_tabs.couldn_t_read_file_value_e",
					value = stencil_i18n::Arg::display(&(path.display())),
					e = stencil_i18n::Arg::display(&(e))
				),
			);
		},
	}
	true
}

/// Tab `key`'s file changed on disk since it was last seen (its
/// document's `disk_seq` moved): it reloads silently when the tab follows
/// the file and holds no edits, else asks; whether it changed.
fn poll_disk(app: &mut Tern, id: u64, key: u32) -> bool {
	let Some((h, seen, path)) = find(app, id, key)
		.filter(|t| t.loading.is_none() && t.saving.is_none() && !t.unwatched && !t.asking)
		.and_then(|t| Some((t.handle?, t.disk_seq, t.file.clone()?)))
	else {
		return false;
	};
	let Some(seq) = file::document(app, h)
		.filter(|d| d.load == Load::Ready)
		.map(|d| d.disk_seq)
		.filter(|seq| *seq != seen)
	else {
		return false;
	};
	let Some((silent, modified)) = find_mut(app, id, key).map(|tab| {
		tab.disk_seq = seq;
		(tab.follow && !tab.modified, tab.modified)
	}) else {
		return false;
	};
	if silent {
		reload(app, id, key);
		return true;
	}
	if let Some(tab) = find_mut(app, id, key) {
		tab.asking = true;
	}
	let lost = if modified {
		" Your changes will be lost when reloading it!"
	} else {
		""
	};
	super::ask(
		app,
		id,
		MessageBox {
			kind:     MessageKind::Question,
			title:    Some(tr!("sqlite.execute_tabs.file_changed").into_owned()),
			message:  tr!(
				"sqlite.execute_tabs.the_file_value_was_modified_by_another",
				value = stencil_i18n::Arg::display(&(path.display())),
				lost = stencil_i18n::Arg::display(&(lost))
			),
			detail:   Some(tr!("sqlite.execute_tabs.answer_yes_to_all_to_reload_the").into_owned()),
			buttons:  vec![
				tr!("sqlite.execute_tabs.yes").into_owned(),
				tr!("sqlite.execute_tabs.yes_to_all").into_owned(),
				tr!("sqlite.execute_tabs.no").into_owned(),
				tr!("sqlite.execute_tabs.no_to_all").into_owned(),
			],
			default:  0,
			cancel:   Some(2),
			checkbox: None,
		},
		Asked::Reload(key),
	);
	true
}

/// Reloads tab `key` from its document (the file's text as on disk).
fn reload(app: &mut Tern, id: u64, key: u32) {
	if let Some(tab) = find_mut(app, id, key)
		&& tab.handle.is_some()
	{
		tab.loading = Some(Loading::Reload);
		tab.doc.borrow_mut().meta.read_only =
			Some(tr!("sqlite.execute_tabs.loading_the_file").into_owned());
	}
	poll_load(app, id, key);
}

/// The reload question's answer: Yes (0), Yes to All (1), No (2), No to
/// All (3).
pub fn reload_answer(app: &mut Tern, id: u64, key: u32, button: usize) {
	let linked = find_mut(app, id, key).is_some_and(|tab| {
		tab.asking = false;
		tab.file.is_some()
	});
	if !linked {
		return;
	}
	match button {
		0 | 1 => {
			reload(app, id, key);
			if button == 1
				&& let Some(tab) = app
					.stage
					.registered_mut::<crate::view::sqlite::SqliteView>(id)
					.and_then(|v| {
						let i = v.execute.index(key)?;
						v.execute.tabs.get_mut(i)
					}) {
				tab.follow = true;
			}
		},
		_ => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::sqlite::SqliteView>(id)
				&& let Some(i) = view.execute.index(key)
			{
				let tab = &mut view.execute.tabs[i];
				tab.modified = true;
				tab.unwatched = button == 3;
			}
		},
	}
}

#[cfg(test)]
mod tests {
	use super::duplicate_title;

	/// Quitting asks again about an SQL file edited after Don't Save, while
	/// Quit Tern's own question was open.
	#[test]
	fn an_sql_file_edited_after_dont_save_is_asked_about_again() {
		use stencil_window::system::DialogResult;

		use crate::{
			session::{
				Session,
				file::Where,
				sqlite::{Start, Target},
			},
			settings::{ConfirmClose, Settings},
			view::{Tern, commands::Command},
		};

		let dir = tempfile::tempdir().unwrap();
		let settings = Settings { confirm_close: ConfirmClose::Always, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, dir.path().to_path_buf(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.session.set_wake(stencil_thread::Wake::Noop);
		let id = app
			.session
			.new_sqlite(Target::Memory, Start::Open, Where::Beside);
		app.render();
		let key = super::make(&mut app, id, String::from("a"), "", 0).unwrap();
		let x = &mut app
			.stage
			.registered_mut::<crate::view::sqlite::SqliteView>(id)
			.unwrap()
			.execute;
		x.current = x.index(key).unwrap();
		let at = x.current;
		x.tabs[at].file = Some(dir.path().join("a.sql"));
		let answer = |app: &mut Tern, button| {
			let [question] = app.system.dialogs().collect::<Vec<_>>()[..] else {
				panic!("one question is open");
			};
			let result = DialogResult::Message { button, checked: false };
			stencil_window::system::answer_dialog(app, question, result);
		};

		super::insert_text(&mut app, id, "SELECT 1;");
		Command::Quit.run(&mut app);
		// Don't Save, then the question whether to quit.
		answer(&mut app, 1);
		super::insert_text(&mut app, id, "SELECT 2;");
		answer(&mut app, 0);
		assert!(!app.quit, "the second statement would be lost");
		answer(&mut app, 1);
		assert!(app.quit);
	}

	#[test]
	fn same_shape_sql_results_repaint_after_replacement_and_tab_switch() {
		use stencil_db::sqlite::{Value, conn::Rows};

		use super::results::{self, Results};
		use crate::{
			session::{
				Session,
				file::Where,
				sqlite::{Start, Target},
			},
			settings::Settings,
			view::{
				Tern,
				sqlite::{Inbox, browse::model::Source, memory_db},
			},
		};

		let dir = tempfile::tempdir().unwrap();
		let mut app = Tern::new(Session::new(Settings::default(), dir.path().to_path_buf(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.session.set_wake(stencil_thread::Wake::Noop);
		let id = app
			.session
			.new_sqlite(Target::Memory, Start::Open, Where::Beside);
		app.render();
		let a = super::make(&mut app, id, String::from("a"), "", 0).unwrap();
		let b = super::make(&mut app, id, String::from("b"), "", 0).unwrap();
		let Tern { ui, stage, session, .. } = &mut app;
		let settings = &session.settings.sqlite;
		let view = stage
			.registered_mut::<crate::view::sqlite::SqliteView>(id)
			.unwrap();
		let a = view.execute.index(a).unwrap();
		let b = view.execute.index(b).unwrap();
		view.execute.current = a;
		let owner = view.execute.res.grid.root();
		for name in ["first_returning", "second_returning"] {
			view.execute.tabs[a].replace_results(
				ui,
				owner,
				Results::Rows(Rows {
					columns: vec![name.to_owned()],
					rows: vec![vec![Value::Integer(1)]],
					..Rows::default()
				}),
			);
			results::sync(ui, view, settings);
			assert!(ui.text_content(view.execute.res.grid.root()).contains(name));
		}

		let db = memory_db("");
		for (i, header) in [(a, "left_query"), (b, "right_query")] {
			let sql = format!("SELECT 1 AS {header}");
			let mut result = Results::start_query(&db, Source::new(sql.clone(), settings), sql);
			let Results::Query { model, .. } = &mut result else {
				unreachable!()
			};
			db.settle();
			let mut inbox = Inbox::default();
			inbox.fill(&db);
			model.poll(&mut inbox);
			view.execute.tabs[i].replace_results(ui, owner, result);
		}
		// Returning to a query with no pending row damage must still
		// replace the other tab's headers on the shared results grid.
		for (i, header) in [(a, "left_query"), (b, "right_query"), (a, "left_query")] {
			view.execute.current = i;
			results::sync(ui, view, settings);
			assert!(
				ui.text_content(view.execute.res.grid.root())
					.contains(header)
			);
		}

		// The shown tab goes with its results: the grid's source is
		// disconnected, so input and reads leave what it shows alone
		// rather than reading another tab's model, until the next sync
		// binds the tab that is current then.
		let grid = view.execute.res.grid;
		let right = view.execute.tabs[b].key;
		view.execute.tabs.remove(a);
		assert!(grid.with(ui, |_, _, _| ()).is_none(), "no model while disconnected");
		assert!(!grid.refresh(ui));
		assert!(ui.text_content(grid.root()).contains("left_query"));
		view.execute.current = view.execute.index(right).unwrap();
		results::sync(ui, view, settings);
		assert!(ui.text_content(grid.root()).contains("right_query"));
	}

	/// ⌃Tab recorded for Next tab (Settings › Keyboard) still steps through a
	/// block's SQL tabs; with one SQL tab it is Next tab's.
	#[test]
	fn recorded_ctrl_tab_steps_through_sql_tabs_first() {
		use stencil_ui::{Held, Key, KeyPress};

		use crate::{
			session::{
				Session,
				file::Where,
				sqlite::{Start, Target},
			},
			settings::Settings,
			view::{
				Tern,
				commands::Command,
				keymap::{self, Action, SqliteChord, sqlite::execute::Key as Chord},
				keys::{self, Resolved},
				sqlite::{Phase, SqliteView},
			},
		};

		let dir = tempfile::tempdir().unwrap();
		let mut app = Tern::new(Session::new(Settings::default(), dir.path().to_path_buf(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		let next_tab = Action::Run(Command::NextTab);
		let ctrl_tab = keymap::extra_key(&app.session.settings, "ctrl+tab").unwrap();
		assert!(keymap::bind(&mut app.session.settings, &ctrl_tab, &next_tab).is_empty());
		keys::apply(&mut app);
		let id = app
			.session
			.new_sqlite(Target::Memory, Start::Open, Where::Beside);
		app.render();
		super::make(&mut app, id, String::from("a"), "", 0).unwrap();
		super::make(&mut app, id, String::from("b"), "", 0).unwrap();
		app.stage
			.registered_mut::<SqliteView>(id)
			.unwrap()
			.set_phase(Phase::Open);

		let held = Held { ctrl: true, ..Held::default() };
		let press = KeyPress::new(Key::Tab, held.modifiers(app.session.settings.keyboard().keymap()));
		let next_sql_tab = Action::Sqlite(SqliteChord::Execute(Chord::NextTab));
		assert_eq!(keys::resolve(&app, &press), Some(Resolved::Run(next_sql_tab)));

		let view = app.stage.registered_mut::<SqliteView>(id).unwrap();
		view.execute.tabs.truncate(1);
		view.execute.current = 0;
		assert_eq!(keys::resolve(&app, &press), Some(Resolved::Run(next_tab)));
	}

	#[test]
	fn duplicates_take_the_lowest_free_number_on_the_bare_base() {
		assert_eq!(duplicate_title("SQL 1", &["SQL 1"]), "SQL 1 (1)");
		assert_eq!(duplicate_title("SQL 1 (1)", &["SQL 1", "SQL 1 (1)"]), "SQL 1 (2)");
		assert_eq!(duplicate_title("Re&port*", &["Report (1)"]), "Report (2)");
		assert_eq!(duplicate_title("x (a)", &[]), "x (a) (1)", "only a number suffix is stripped");
	}
}
