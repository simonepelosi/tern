//! The SQL Log drawer (DB4S's SQL Log dock): every statement the
//! connection ran, the user's (Execute SQL runs, as one entry each), the
//! application's (savepoints, schema reads, pages), or SQLite's own error
//! log (`(code) message`, DB4S's Error Log).
//!
//! The entries show in a read-only SQL code view: every entry stays reachable
//! however long the log grows (the view lays out only what shows), the
//! text selects and copies, and ⌘F opens the editor's find bar (next,
//! previous, case, regex) while the log has focus. The view follows the
//! engine's statement log (`Engine::log`): new entries append to the
//! document and scroll into view, a switch of source or a Clear starts it
//! over.

use std::{borrow::Cow, cell::RefCell, rc::Rc};

use stencil_code::{
	CodeAction, CodeData, CodeHandle, CodeSource, Document, FileMeta, Kind, Layout, MenuContext,
	WrapMode, keys::Chord as CodeChord,
};
use stencil_db::sqlite::{
	conn::{Entry, Source},
	ops::Engine,
};
use stencil_i18n::tr;
use stencil_kit::{MenuItem, Segmented, SegmentedAction, Toolbar};
use stencil_textbuf::Rope;
use stencil_ui::{Document as UiDocument, NodeId, PointerButton, Tag, ui};
use tern_icons::Icon;

use crate::{
	session::Pane,
	settings::sqlite::SqliteSettings,
	view::{
		Tern,
		commands::Command,
		keymap::Action,
		keys::available_caps,
		menus,
		sqlite::{SqliteView, phone_query::PageHead},
	},
};

#[derive(Clone)]
enum LogAct {
	Find,
	Clear,
	Close,
	Source(String),
	PhoneOpen(Rc<str>),
	PhoneContext { sql: Rc<str>, x: f32, y: f32 },
}

struct OptDoc(Rc<RefCell<Option<Document>>>);

impl CodeData for OptDoc {
	fn with_doc(&self, f: &mut dyn FnMut(&mut Document)) -> bool {
		let Ok(mut guard) = self.0.try_borrow_mut() else {
			return false;
		};
		let Some(doc) = guard.as_mut() else {
			return false;
		};
		f(doc);
		true
	}
}

/// The SQL Log drawer.
pub struct LogView {
	/// `.sq-log`.
	pub root:    NodeId,
	/// Its shortcut can change without a new log entry.
	find_button: NodeId,
	/// The entries, read-only.
	code:        CodeHandle,
	/// Its document (made with the window's waker, [`prepare`]).
	doc:         Rc<RefCell<Option<Document>>>,
	/// The window's wake for its document.
	waker:       stencil_thread::Wake,
	/// Whose entries show.
	source:      Source,
	/// Last projection: log revision, source, whether the phone list is
	/// visible and the localization revision.
	shown:       Option<(u64, Source, bool, u64)>,
	/// Entries in the document.
	rows:        usize,
	/// The log's counter at the last poll.
	seen:        u64,
	/// The font (size, family) the view last applied.
	applied:     Option<(u8, String)>,
}

/// The most entries the phone's list shows.
const PHONE_ROWS: usize = 200;

/// An entry as the phone's list shows it: the statement without its `--`
/// comment lines, and the first of those (where it ran).
fn phone_entry(sql: &str) -> (String, String) {
	let mut meta = String::new();
	let mut body = Vec::new();
	for line in sql.lines() {
		let t = line.trim_start();
		if let Some(c) = t.strip_prefix("--") {
			if meta.is_empty() {
				c.trim().clone_into(&mut meta);
			}
		} else if !t.is_empty() {
			body.push(line);
		}
	}
	(body.join("\n"), meta)
}

/// Patches both layouts around the editor's permanent host. The phone
/// shows the newest entries first but keys them in append order.
fn patch_log(
	doc: &mut UiDocument,
	root: NodeId,
	source: Source,
	entries: &[Entry],
	phone: bool,
) -> (NodeId, NodeId) {
	let count = match entries.len() {
		0 => tr!("sqlite.execute_log.no_entries").into_owned(),
		1 => tr!("sqlite.execute_log.one_entry").into_owned(),
		n => tr!("sqlite.execute_log.n_entries", n = stencil_i18n::Arg::display(&n)),
	};
	let mut rows = entries
		.iter()
		.enumerate()
		.rev()
		.take(if phone { PHONE_ROWS } else { 0 })
		.filter_map(|(index, entry)| {
			let (sql, meta) = phone_entry(&entry.sql);
			if sql.is_empty() {
				return None;
			}
			let sql = Rc::<str>::from(sql);
			Some((index, Rc::clone(&sql), sql, meta))
		})
		.peekable();
	let seg = Segmented::<()>::default()
		.option("user", tr!("sqlite.execute_log.user"))
		.option("app", tr!("sqlite.execute_log.application"))
		.option("error", tr!("sqlite.execute_log.error_log"))
		.value(source_code(source))
		.class("mode-seg");
	let mut head = NodeId::default();
	let mut modes = NodeId::default();
	let mut host = NodeId::default();
	let mut find_button = NodeId::default();
	let page_title = tr!("sqlite.database.sql_log");
	ui!(patch doc, root =>
		<div class="sq-log" class:empty={entries.is_empty()}>
			<PageHead title={page_title.as_ref()} sub={count.as_str()}/>
			<div ref={&mut head} class="sq-log-head" aria-label={tr!("sqlite.execute_log.sql_log")}>
				<span class="sq-log-t">{tr!("sqlite.execute_log.sql_log")}</span>
				<Segmented ref={&mut modes} props={seg}
					on:action={move |doc, node, act: &SegmentedAction| {
						let SegmentedAction::Select(v) = act;
						doc.emit(node, LogAct::Source(v.clone()));
						true
					}}/>
				<span class="sq-sp"/>
				<span class="sq-log-n">{if entries.is_empty() { "" } else { count.as_str() }}</span>
				<button ref={&mut find_button} class="icon-btn sq-hb" aria-label={tr!("sqlite.execute_log.find_in_the_log")}
					on:click={LogAct::Find}><i:search/></button>
				<button class="btn sm quiet" title={tr!("sqlite.execute_log.clear_the_entries_shown")}
					on:click={LogAct::Clear}>{tr!("sqlite.execute_log.clear")}</button>
				<button class="icon-btn sq-hb" aria-label={tr!("sqlite.execute_log.close_the_log")}
					on:click={LogAct::Close}><i:x/></button>
			</div>
			<div class="sq-log-body">
				<div ref={&mut host} class="sq-log-ed" role="log" aria-label={tr!("sqlite.execute_log.log_entries")}/>
				<div class="sq-log-none"><div class="sq-log-none-text">{empty_text(source)}</div></div>
			</div>
			<div class="sqq-log-list" role="list" aria-label={tr!("sqlite.execute_log.log_entries")}>
				if rows.peek().is_none() {
					<p class="sqq-help">{empty_text(source)}</p>
				} else {
					for (index, sql, context, meta) in rows, key = (source_code(source), index) {
						<button class="sqq-log-row tp-press" type="button"
							on:click={LogAct::PhoneOpen(Rc::clone(&sql))}
							on:pointerdown={move |doc, ev| {
								if ev.button == PointerButton::Secondary {
									ev.prevent();
									ev.stop();
									doc.emit(ev.current, LogAct::PhoneContext { sql: Rc::clone(&context), x: ev.x, y: ev.y });
								}
							}}>
							<span class="sqq-log-sql mono">{sql.as_ref()}</span>
							<span class="sqq-log-meta">{meta}</span>
						</button>
					}
				}
			</div>
		</div>
	);
	Toolbar::attach(doc, head);
	doc.set_attr(modes, "aria-label", tr!("sqlite.execute_log.submitted_by"));
	doc.set_attr(modes, "title", tr!("sqlite.execute_log.show_what_the_user_or_the_application"));
	(host, find_button)
}

impl LogView {
	/// Whether the log moved since it last showed; whether to render.
	pub fn poll(&mut self, db: Option<&dyn Engine>) -> bool {
		let Some(seq) = db.map(|d| d.log().seq()) else {
			return false;
		};
		let moved = seq != self.seen;
		self.seen = seq;
		moved
	}
}

/// `source`'s name in the switch and `state`.
const fn source_code(source: Source) -> &'static str {
	match source {
		Source::User => "user",
		Source::App => "app",
		Source::Error => "error",
	}
}

/// The source a switch value names (`user` for anything else).
fn source_of(code: &str) -> Source {
	match code {
		"app" => Source::App,
		"error" => Source::Error,
		_ => Source::User,
	}
}

/// What the log says while `source` has no entries.
fn empty_text(source: Source) -> std::borrow::Cow<'static, str> {
	match source {
		Source::User => tr!("sqlite.execute_log.no_statements_yet_what_you_execute_shows"),
		Source::App => tr!("sqlite.execute_log.no_statements_yet"),
		Source::Error => tr!("sqlite.execute_log.no_errors_logged_sqlite_reports_its_problems"),
	}
}

/// The document text of `entries`: each entry and a line break (DB4S
/// appends `sql + "\n"`).
fn text_of(entries: &[Entry]) -> String {
	let mut text = String::with_capacity(entries.iter().map(|e| e.sql.len() + 1).sum());
	for entry in entries {
		text.push_str(&entry.sql);
		text.push('\n');
	}
	text
}

/// The log's part of the area's `state`.
pub fn state(view: &SqliteView) -> serde_json::Value {
	let last = view.db.as_ref().and_then(|db| {
		db.log()
			.entries(view.log.source)
			.last()
			.map(|e| e.sql.clone())
	});
	serde_json::json!({
		"source": source_code(view.log.source),
		"rows": view.log.rows,
		"last": last,
		"lines": view.log.doc.borrow().as_ref().map(|d| d.text.len_lines()),
	})
}

/// Mounts block `id`'s SQL Log into the drawer's body.
pub fn mount_log(
	ui: &mut UiDocument,
	parent: NodeId,
	id: u64,
	waker: stencil_thread::Wake,
) -> LogView {
	let root = ui.create(Tag::Div);
	ui.append(parent, root);
	let (host, find_button) = patch_log(ui, root, Source::User, &[], false);
	ui.on_action(root, move |doc, act: &LogAct| {
		let act = act.clone();
		crate::view::defer(doc, move |app| match act {
			LogAct::Find => {
				find(app, id);
			},
			LogAct::Clear => clear_log(app, id),
			LogAct::Close => crate::view::sqlite::toggle_log(app, id),
			LogAct::Source(value) => {
				if let Some(view) = app
					.stage
					.registered_mut::<crate::view::sqlite::SqliteView>(id)
				{
					view.log.source = source_of(&value);
					tracing::debug!(block = id, source = source_code(view.log.source), "sql log source");
				}
				app.render();
			},
			LogAct::PhoneOpen(sql) => {
				super::tabs::open_sql(
					app,
					id,
					&tr!("sqlite.execute_log.log_tab"),
					sql.to_string(),
					false,
				);
				crate::view::sqlite::phone_query::open_sql(app, id);
			},
			LogAct::PhoneContext { sql, x, y } => {
				crate::view::touch::haptic(app, crate::view::touch::Haptic::Medium);
				let (a, b, c) = (Rc::clone(&sql), Rc::clone(&sql), sql);
				let items = vec![
					MenuItem::new(tr!("sqlite.execute_log.run_again")).on_click(
						move |doc: &mut UiDocument| {
							let sql = a.to_string();
							crate::view::defer(doc, move |app| {
								super::tabs::open_sql(
									app,
									id,
									&tr!("sqlite.execute_log.log_tab"),
									sql,
									true,
								);
								crate::view::sqlite::phone_query::open_sql(app, id);
							});
						},
					),
					MenuItem::new(tr!("sqlite.execute_log.copy")).on_click(
						move |doc: &mut UiDocument| {
							let sql = b.to_string();
							crate::view::defer(doc, move |app| {
								app.system.set_clipboard(stencil_window::ClipboardData {
									text: Some(sql),
									..stencil_window::ClipboardData::default()
								});
							});
						},
					),
					MenuItem::new(tr!("sqlite.execute_log.open_in_sql")).on_click(
						move |doc: &mut UiDocument| {
							let sql = c.to_string();
							crate::view::defer(doc, move |app| {
								super::tabs::open_sql(
									app,
									id,
									&tr!("sqlite.execute_log.log_tab"),
									sql,
									false,
								);
								crate::view::sqlite::phone_query::open_sql(app, id);
							});
						},
					),
				];
				crate::view::menus::open_at(app, x, y, items);
			},
		});
		true
	});
	let doc = Rc::new(RefCell::new(None));
	let source: CodeSource = Rc::new(OptDoc(Rc::clone(&doc)));
	let code = CodeHandle::mount(ui, host, source, Layout::Block);
	ui.provide(code.root(), crate::view::keys::code_policy());
	code.with_view(ui, |ui, cv| cv.set_line_numbers(ui, false));
	ui.set_attr(code.root(), "aria-label", tr!("sqlite.execute_log.sql_log"));
	ui.on_action::<CodeAction>(code.root(), move |ui_doc, action| {
		if let CodeAction::Menu { x, y, at } = action {
			let (x, y, at) = (*x, *y, at.clone());
			crate::view::defer(ui_doc, move |app| menu(app, id, x, y, &at));
		}
		true
	});
	LogView {
		root,
		find_button,
		code,
		doc,
		waker,
		source: Source::User,
		shown: None,
		rows: 0,
		seen: 0,
		applied: None,
	}
}

/// Makes every view's log document once the window's waker is known (the
/// document's highlighter wakes the window with it).
pub fn prepare(app: &mut Tern) {
	let Tern { ui, stage, .. } = app;
	for view in stage.registered_views_mut::<crate::view::sqlite::SqliteView>() {
		let log = &mut view.log;
		if log.doc.borrow().is_some() {
			continue;
		}
		let mut meta = FileMeta::new("sql-log.sql", Kind::Code, 0, Default::default(), false);
		meta.language = Some(String::from("SQL"));
		meta.read_only = Some(tr!("sqlite.execute_log.the_sql_log_is_read_only").into_owned());
		let doc = Document::new(Rope::from(""), meta, &log.waker);
		*log.doc.borrow_mut() = Some(doc);
		log.code.with(ui, |ui, cv, doc| {
			cv.set_wrap(ui, doc, WrapMode::Word);
			cv.show(ui, doc);
		});
		log.shown = None;
	}
}

/// Clears the shown source's entries from block `id`'s log.
fn clear_log(app: &mut Tern, id: u64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		&& let Some(db) = &view.db
	{
		db.log().clear(view.log.source);
		view.log.shown = None;
		tracing::debug!(block = id, source = source_code(view.log.source), "sql log cleared");
	}
	app.render();
}

/// Brings the SQL Log up to date with the connection's log: new entries
/// append (and scroll into view), another source or a Clear starts over.
pub fn sync_log(
	ui: &mut UiDocument,
	view: &mut SqliteView,
	find_keys: &[Cow<'static, str>],
	settings: &SqliteSettings,
) {
	let SqliteView { db, log, .. } = view;
	ui.set_attr(
		log.find_button,
		"title",
		super::super::title_with_keys(
			tr!("sqlite.execute_log.find_in_the_log"),
			&crate::view::keymap::label(find_keys),
		),
	);
	let font = (settings.results_font_size.max(6), settings.editor_font.clone());
	if log.applied.as_ref() != Some(&font) {
		log.code
			.with_view(ui, |ui, cv| cv.set_font(ui, super::super::code_font_px(font.0)));
		super::apply_editor_font(ui, log.root, &font.1);
		log.applied = Some(font);
	}
	let Some(db) = db.as_ref() else {
		return;
	};
	let phone = crate::view::sqlite::phone_query::on(ui);
	let key = (db.log().seq(), log.source, phone, stencil_i18n::revision());
	if log.shown == Some(key) {
		return;
	}
	let _span = tracing::trace_span!("sql_log_sync", source = source_code(log.source)).entered();
	let restart = log.shown.is_none_or(|(_, source, ..)| source != log.source);
	let entries = db.log().entries(log.source);
	patch_log(ui, log.root, log.source, &entries, phone);
	let grew = {
		let mut doc_ref = log.doc.borrow_mut();
		let Some(doc) = doc_ref.as_mut() else {
			return;
		};
		if restart || entries.len() < log.rows {
			doc.reset(Rope::from(text_of(&entries)));
			true
		} else if entries.len() > log.rows {
			doc.append(Rope::from(text_of(&entries[log.rows..])));
			true
		} else {
			false
		}
	};
	log.rows = entries.len();
	log.shown = Some(key);
	log.code.with(ui, |ui, cv, doc| {
		cv.show(ui, doc);
		if grew {
			cv.reveal(ui, doc, doc.text.len(), false);
		}
	});
}

/// Whether block `id`'s log drawer is open.
fn log_open(app: &Tern, id: u64) -> bool {
	app.session
		.pane(id)
		.and_then(Pane::sqlite)
		.is_some_and(|b| b.log_open)
}

/// Every frame while block `id`'s log shows: its code view (highlighting,
/// caret, wrap); whether frames are still needed.
pub fn tick(app: &mut Tern, id: u64, window: bool) -> bool {
	if !log_open(app, id) {
		return false;
	}
	let now = app.ui.now;
	let Tern { ui, stage, .. } = app;
	let Some(code) = stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map(|v| v.log.code)
	else {
		return false;
	};
	code.tick(ui, now, window)
}

/// Whether keyboard focus is anywhere in `view`'s SQL Log (its find goes
/// to the log).
pub fn focused(app: &Tern, view: &SqliteView) -> bool {
	let root = view.log.root;
	app.ui
		.focused()
		.is_some_and(|f| f == root || app.ui.ancestors(f).any(|a| a == root))
}

/// Whether keyboard focus is in `view`'s log text (the editor chords
/// apply there: copy, select all, find steps).
pub fn editor_focused(app: &Tern, view: &SqliteView) -> bool {
	view
		.log
		.code
		.view(&app.ui)
		.is_some_and(|cv| cv.focused(&app.ui))
}

/// The log's find bar while it is open.
pub fn find_bar(app: &Tern, view: &SqliteView) -> Option<stencil_ui::NodeId> {
	view.log.code.view(&app.ui)?.find_bar()
}

/// ⌘F in the log: its find bar (in the editor showing the log); whether
/// the log took it.
pub fn find(app: &mut Tern, id: u64) -> bool {
	if !log_open(app, id) {
		return false;
	}
	let Tern { ui, stage, .. } = app;
	let Some(code) = stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map(|v| v.log.code)
	else {
		return false;
	};
	if code
		.with(ui, |ui, cv, doc| cv.open_find(ui, doc, stencil_code::find::Mode::Find, false))
		.is_none()
	{
		return false;
	}
	tracing::debug!(block = id, "sql log find");
	true
}

/// Opens block `id`'s log find bar searching for `query` (world
/// commands); false when the log isn't open.
#[cfg(native)]
pub fn search(app: &mut Tern, id: u64, query: &str) -> bool {
	if !log_open(app, id) {
		return false;
	}
	let Tern { ui, stage, .. } = app;
	let Some(code) = stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map(|v| v.log.code)
	else {
		return false;
	};
	code
		.with(ui, |ui, cv, doc| cv.search(ui, doc, query, false, false))
		.is_some()
}

/// Shows `source`'s entries in block `id`'s log (world commands).
#[cfg(native)]
pub fn set_source(app: &mut Tern, id: u64, source: Source) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		view.log.source = source;
	}
	app.render();
}

/// Global Find also routes to the log, even when rebinding its shortcut
/// removed the editor's own Find from that key.
pub(in crate::view::sqlite) fn find_keys(app: &Tern, view: &SqliteView) -> Vec<Cow<'static, str>> {
	if super::super::focused(app) != Some(view.id) || !focused(app, view) || !log_open(app, view.id)
	{
		return Vec::new();
	}
	if editor_focused(app, view) {
		let keys = available_caps(app, &Action::Code(CodeChord::Find(false)));
		if !keys.is_empty() {
			return keys;
		}
	}
	available_caps(app, &Action::Run(Command::Find))
}

/// The log's context menu: copy (with a selection) and select all, find,
/// then clear; an empty log offers only find.
fn menu(app: &mut Tern, id: u64, x: f32, y: f32, at: &MenuContext) {
	let MenuContext::Text { selection, .. } = *at else {
		return;
	};
	let Some(view) = app.stage.registered::<SqliteView>(id) else {
		return;
	};
	let code = view.log.code;
	let empty = view.log.rows == 0;
	let mut items = Vec::new();
	if selection {
		items.push(
			MenuItem::new(tr!("sqlite.execute_log.copy"))
				.sub(menus::spelled("cmd+c"))
				.on_click(move |doc: &mut UiDocument| {
					code.command(doc, stencil_ui::EditCommand::Copy);
				}),
		);
	}
	if !empty {
		items.extend([
			MenuItem::new(tr!("sqlite.execute_log.select_all"))
				.sub(menus::spelled("cmd+a"))
				.on_click(move |doc: &mut UiDocument| {
					code.command(doc, stencil_ui::EditCommand::SelectAll);
				}),
			MenuItem::separator(),
		]);
	}
	items.push(
		MenuItem::new(tr!("sqlite.execute_log.find"))
			.sub(menus::chord_fragment(find_keys(app, view)))
			.on_click(move |doc: &mut UiDocument| {
				code.run_chord(doc, CodeChord::Find(false));
			}),
	);
	if !empty {
		items.extend([
			MenuItem::separator(),
			MenuItem::new(tr!("sqlite.execute_log.clear")).on_click(move |doc: &mut UiDocument| {
				crate::view::defer(doc, move |app| clear_log(app, id));
			}),
		]);
	}
	crate::view::menus::open_at(app, x, y, items);
}

#[cfg(test)]
mod tests {
	use stencil_db::sqlite::conn::{Entry, Source};

	use super::{source_code, source_of, text_of};

	#[cfg(desktop)]
	#[test]
	fn log_find_hint_follows_global_find_when_it_replaces_editor_find() {
		use crate::{
			settings::Binding,
			view::sqlite::{SqliteView, host_tests::shortcut_app},
		};

		let apple = cfg!(target_os = "macos");
		let primary_f = if apple { "cmd+f" } else { "ctrl+f" };
		let (_dir, mut app, id) = shortcut_app([
			(primary_f, Binding::One("find".into())),
			("f6", Binding::Many(vec!["palette".into(), "editor.find".into()])),
		]);
		app.session.set_sqlite_log(id, true);
		app.render();
		let view = app.stage.registered::<SqliteView>(id).unwrap();
		let root = view.root;
		let code = view.log.code;
		let button = app.ui.query_all(".sq-log-head .sq-hb").unwrap()[0];
		let title = |app: &crate::view::Tern| {
			app.ui
				.attr(button, "title")
				.unwrap()
				.text()
				.unwrap()
				.into_owned()
		};
		let label = stencil_i18n::tr!("sqlite.execute_log.find_in_the_log");
		code.focus(&mut app.ui);
		app.ui.dispatch_pending();
		app.drain_deferred();
		let view = app.stage.registered::<SqliteView>(id).unwrap();
		assert_eq!(super::find_keys(&app, view), [if apple { "⌘" } else { "Ctrl" }, "F"]);
		let key = if apple { "⌘F" } else { "Ctrl+F" };
		assert_eq!(title(&app), format!("{label}  {key}"));

		// A new editor shortcut takes precedence without another log entry.
		app.session
			.settings
			.keybinds
			.insert("f7".into(), Binding::One("editor.find".into()));
		crate::view::keys::apply(&mut app);
		app.render();
		assert_eq!(title(&app), format!("{label}  F7"));
		app.ui.focus(button);
		app.ui.dispatch_pending();
		app.drain_deferred();
		assert_eq!(title(&app), format!("{label}  {key}"));
		app.ui.focus(root);
		app.ui.dispatch_pending();
		app.drain_deferred();
		let view = app.stage.registered::<SqliteView>(id).unwrap();
		assert!(super::find_keys(&app, view).is_empty());
		assert_eq!(title(&app), label);
	}

	#[test]
	fn entries_read_one_after_another_like_db4s() {
		let entries = [Entry { source: Source::User, sql: String::from("SELECT 1;") }, Entry {
			source: Source::User,
			sql:    String::from("-- EXECUTING ALL\nSELECT 2;"),
		}];
		assert_eq!(text_of(&entries), "SELECT 1;\n-- EXECUTING ALL\nSELECT 2;\n");
		assert_eq!(text_of(&entries[1..]), "-- EXECUTING ALL\nSELECT 2;\n", "an appended tail");
		assert_eq!(text_of(&[]), "");
	}

	#[test]
	fn the_switch_names_every_source() {
		for source in [Source::User, Source::App, Source::Error] {
			assert_eq!(source_of(source_code(source)), source);
		}
	}
}
