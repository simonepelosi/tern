//! Find & Replace in the grid (DB4S `TableBrowser::find`,
//! `SqliteTableModel::nextMatch`, `replaceInValue`).
//!
//! ⌘F opens the find bar (⌥⌘F with its replace row): Match case, Whole
//! cell, Regular expression; ⏎/F3/⌘G next, ⇧⏎/⇧F3/⇧⌘G previous, Esc
//! closes. The search runs on the worker over the browse query itself,
//! page by page, so rows not loaded yet are searched too; it covers the
//! shown columns (the rowid when shown), starts at the current cell and
//! wraps. Replace writes the current match; Replace All replaces in every
//! matching cell once (a cell whose new value still matches is not
//! visited again, so "1" → "10" ends) and says "N replacement(s) made."
//! A browser tab has no regex engine of its own: there Replace too runs on
//! the engine, over the current cell.

use stencil_code::{
	CodePolicy,
	find::{
		FindAction, FindBar as SharedFindBar, FindDirection, FindOption, FindSkin, Mode, ReplaceScope,
	},
	keys::Chord as CodeChord,
};
#[cfg(native)]
use stencil_db::sqlite::{
	Value,
	conn::coerce_edit,
	find::{Matcher, searchable},
};
use stencil_db::sqlite::{
	find::{Options, Search},
	ops::{Op, Reply, Ticket},
};
use stencil_i18n::tr;
use stencil_kit::FieldHandle;
use stencil_ui::{Document, NodeId};

use super::{SqliteView, tab, with_current};
use crate::view::{
	Tern,
	keymap::{self, SqliteChord},
	keys::code_keys,
};

/// The find & replace bar.
pub struct FindBar {
	/// Container of the find controls.
	root:    NodeId,
	/// Shared find controls.
	bar:     SharedFindBar,
	/// The find field.
	field:   FieldHandle,
	/// The replace field.
	with:    FieldHandle,
	/// The options.
	options: Options,
	/// Shown.
	open:    bool,
	/// The last search found nothing (or the pattern is bad): the field
	/// turns red.
	failed:  Option<String>,
	/// The search in flight.
	pending: Option<Ticket>,
	/// What was shown, to skip unchanged syncs.
	shown:   Option<(bool, Options, Option<String>)>,
}

impl FindBar {
	/// The find text.
	pub fn query(&self, ui: &Document) -> String {
		if self.open {
			self.field.value(ui)
		} else {
			String::new()
		}
	}

	/// The bar's root while it is open.
	pub fn open_root(&self) -> Option<NodeId> {
		self.bar.open_root()
	}

	/// Whether a search runs.
	pub const fn busy(&self) -> bool {
		self.pending.is_some()
	}

	/// The bar's `state`.
	pub fn state(&self) -> serde_json::Value {
		serde_json::json!({
			"open": self.open,
			"replacing": self.bar.replacing(),
			"case": self.options.case,
			"whole": self.options.whole,
			"regex": self.options.regex,
			"failed": self.failed,
			"searching": self.pending.is_some(),
		})
	}
}

/// Mounts block `id`'s find bar into `root`.
pub fn mount(ui: &mut Document, root: NodeId, id: u64) -> FindBar {
	let bar = SharedFindBar::mount(ui, root, FindSkin::EDITOR, true);
	let nodes = bar.nodes();
	ui.provide(nodes.root, CodePolicy {
		keys: |doc, chord| match chord {
			CodeChord::Find(true) => {
				keymap::shown_label(&keymap::Action::Sqlite(SqliteChord::Browse(super::Chord::Replace)))
			},
			chord => code_keys(doc, chord),
		},
		..CodePolicy::default()
	});
	ui.set_attr(nodes.within, "hidden", true);
	ui.set_attr(nodes.word, "title", tr!("sqlite.browse_find.whole_cell"));
	ui.set_text(nodes.word, &tr!("sqlite.browse_find.whole_cell"));
	ui.set_attr(nodes.query, "placeholder", tr!("sqlite.browse_find.find_in_the_table"));
	ui.on_action::<FindAction>(nodes.root, move |doc, action| {
		let action = *action;
		crate::view::defer(doc, move |app| match action {
			FindAction::Changed => live(app, id),
			FindAction::Toggle(option) => {
				let index = match option {
					FindOption::Case => 0,
					FindOption::Word => 1,
					FindOption::Regex => 2,
					FindOption::Within => return,
				};
				toggle(app, id, index);
			},
			FindAction::Step(direction) => step(app, id, direction == FindDirection::Previous),
			FindAction::Close => close(app, id),
			FindAction::Replace(scope) => match scope {
				ReplaceScope::Current => replace(app, id),
				ReplaceScope::All => replace_all(app, id),
			},
			FindAction::OpenReplace => open(app, id, true),
			FindAction::ToggleReplace => toggle_replace(app, id),
			FindAction::SubmitGoto => {},
		});
		true
	});
	let field_root = ui
		.parent(nodes.query)
		.expect("find query belongs to its field");
	let clear = ui
		.children(field_root)
		.iter()
		.copied()
		.find(|&node| ui.has_class(node, "fld-x"));
	let field = FieldHandle { root: field_root, input: nodes.query, clear };
	let with = FieldHandle { root: nodes.replace, input: nodes.replace, clear: None };
	FindBar {
		root,
		bar,
		field,
		with,
		options: Options::default(),
		open: false,
		failed: None,
		pending: None,
		shown: None,
	}
}

fn ui_set_find_label(ui: &mut Document, input: NodeId) {
	ui.set_attr(input, "placeholder", tr!("sqlite.browse_find.find_in_the_table"));
	ui.set_attr(input, "aria-label", tr!("sqlite.browse_find.find_in_the_table"));
}

/// Brings the bar up to date.
pub fn sync(ui: &mut Document, view: &mut SqliteView) {
	let bar = &mut view.browse.find;
	let key = (bar.open, bar.options, bar.failed.clone());
	if bar.shown.as_ref() == Some(&key) {
		return;
	}
	ui.set_attr(bar.root, "hidden", !bar.open);
	for (option, on) in [
		(FindOption::Case, bar.options.case),
		(FindOption::Word, bar.options.whole),
		(FindOption::Regex, bar.options.regex),
	] {
		bar.bar.set_toggle(ui, option, on);
	}
	bar.field.set_invalid(ui, bar.failed.is_some());
	bar.bar.set_count(ui, bar.failed.as_deref().unwrap_or(""));
	bar.shown = Some(key);
}

/// Opens the bar (with its replace row) and focuses the find field.
pub fn open(app: &mut Tern, id: u64, replacing: bool) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return;
	};
	let bar = &mut view.browse.find;
	bar.open = true;
	bar.bar.show(&mut app.ui, Mode::Find, replacing, None);
	ui_set_find_label(&mut app.ui, bar.bar.nodes().query);
	app.render();
}

/// Shows or hides the replace row.
fn toggle_replace(app: &mut Tern, id: u64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		view.browse.find.bar.toggle_replace(&mut app.ui);
	}
}

/// Closes the bar; the grid takes focus back.
pub fn close(app: &mut Tern, id: u64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		let bar = &mut view.browse.find;
		bar.open = false;
		bar.bar.hide(&mut app.ui);
		bar.failed = None;
		bar.pending = None;
	}
	super::focus_grid(app, id);
	app.render();
}

/// Flips option `i` (case, whole, regex) and searches again from the
/// current cell.
fn toggle(app: &mut Tern, id: u64, i: usize) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		let o = &mut view.browse.find.options;
		match i {
			0 => o.case = !o.case,
			1 => o.whole = !o.whole,
			_ => o.regex = !o.regex,
		}
	}
	live(app, id);
}

/// Typing in the field: finds from the current cell, itself included.
fn live(app: &mut Tern, id: u64) {
	search(app, id, false, true);
}

/// Next (`back`: previous) match after the current cell.
pub fn step(app: &mut Tern, id: u64, back: bool) {
	search(app, id, back, false);
}

/// The matcher for the bar's text, or the reason it can't be built.
#[cfg(native)]
fn matcher(app: &Tern, id: u64) -> Option<Result<Matcher, String>> {
	let bar = &app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)?
		.browse
		.find;
	let text = bar.field.value(&app.ui);
	(!text.is_empty()).then(|| Matcher::new(&text, bar.options))
}

/// The search of block `id`'s current tab from its current cell.
fn prepare(app: &Tern, id: u64, back: bool, include: bool) -> Option<Search> {
	let tab = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(tab)?;
	let source = tab.model.source()?;
	let grid = tab.grid.get(&app.ui)?;
	let cols: Vec<usize> = (0..=tab.meta.columns.len())
		.filter(|&c| !grid.is_hidden(c))
		.collect();
	let current = grid.current().unwrap_or_default();
	let start_col = cols.iter().position(|&c| c >= current.col).unwrap_or(0);
	Some(Search {
		sql: source.sql.clone(),
		encoding: source.encoding.map(|e| e.name().to_owned()),
		cols,
		rows: tab.model.rows(),
		start: (current.row.min(tab.model.rows().saturating_sub(1)), start_col),
		include,
		back,
	})
}

/// Starts a search; its match is selected when it lands (the engine
/// compiles the pattern: a bad one comes back as the failure).
fn search(app: &mut Tern, id: u64, back: bool, include: bool) {
	let Some(view) = app.stage.registered::<crate::view::sqlite::SqliteView>(id) else {
		return;
	};
	let pattern = view.browse.find.field.value(&app.ui);
	if pattern.is_empty() {
		set_failed(app, id, None);
		return;
	}
	let options = view.browse.find.options;
	let Some(search) = prepare(app, id, back, include) else {
		return;
	};
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return;
	};
	let Some(db) = &view.db else {
		return;
	};
	let ticket = db.submit(Op::Find { search, pattern, options });
	view.browse.find.pending = Some(ticket);
	app.render();
}

/// Sets the bar's failure note (`None` clears it).
fn set_failed(app: &mut Tern, id: u64, failed: Option<String>) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		view.browse.find.failed = failed;
	}
	app.render();
}

/// Takes a landed search: selects its match or turns the field red.
pub fn poll(app: &mut Tern, id: u64) -> bool {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return false;
	};
	let Some(reply) = view.inbox.take(&mut view.browse.find.pending) else {
		return false;
	};
	let found = match reply {
		Reply::Found(found) => found,
		other => {
			Err(tr!("sqlite.browse_find.unexpected_reply_other", other = format!("{:?}", other)))
		},
	};
	match found {
		Ok(Some((row, col))) => {
			view.browse.find.failed = None;
			let p = stencil_kit::grid::Pos::new(row, col);
			with_current(app, id, |grid, ui, model| {
				grid.select(ui, p, stencil_kit::SelectMode::Replace);
				grid.scroll_to(ui, model, p, true);
			});
			super::selection_changed(app, id);
		},
		Ok(None) => view.browse.find.failed = Some(tr!("sqlite.browse_find.no_match").into_owned()),
		Err(e) => view.browse.find.failed = Some(e),
	}
	app.render();
	true
}

/// Replace: the current cell when it matches (else the next match is
/// found first, as DB4S's replace-next includes the start cell).
#[cfg(native)]
pub fn replace(app: &mut Tern, id: u64) {
	let Some(Ok(matcher)) = matcher(app, id) else {
		return;
	};
	let with = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map_or_default(|v| v.browse.find.with.value(&app.ui));
	let Some(Some((p, rowid, value))) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(tab)
		.map(|tab| {
			let p = tab
				.grid
				.get(&app.ui)
				.and_then(stencil_kit::Grid::current)
				.filter(|p| p.col > 0)?;
			let encoding = tab.model.source().and_then(|s| s.encoding);
			let hit = tab
				.model
				.value(p.row, p.col - 1)
				.and_then(|v| searchable(v, encoding))
				.filter(|t| matcher.matches(t))
				.map(|t| matcher.replace(&t, &with).into_owned());
			let (Some(new), Some(rowid), Some(meta)) =
				(hit, tab.model.lead(p.row, 0).cloned(), tab.meta.column(p.col))
			else {
				return None;
			};
			let value = meta
				.edit
				.map_or_else(|| Value::Text(new.clone()), |e| coerce_edit(&new, e));
			Some((p, rowid, value))
		})
	else {
		search(app, id, false, true);
		return;
	};
	super::edit::write_many(
		app,
		id,
		vec![(p.row, p.col, rowid, value)],
		Some(tr!("sqlite.browse_find.1_replacement_made").into_owned()),
	);
	search(app, id, false, false);
}

/// Replace on the engine (a browser tab): the current cell, replaced when it
/// matches (the engine says "No match" otherwise, and a bad pattern), then
/// the next match is found.
#[cfg(wasm)]
pub fn replace(app: &mut Tern, id: u64) {
	let Some(found) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(tab)
		.map(|tab| {
			let p = tab
				.grid
				.get(&app.ui)
				.and_then(stencil_kit::Grid::current)
				.filter(|p| p.col > 0)?;
			let source = tab.model.source()?;
			Some((format!("SELECT * FROM ({}) LIMIT 1 OFFSET {}", source.sql, p.row), p.col))
		})
	else {
		return;
	};
	let Some((sql, col)) = found else {
		search(app, id, false, true);
		return;
	};
	submit_replace(app, id, Some((sql, col)), &tr!("sqlite.browse_find.replace"));
	search(app, id, false, false);
}

/// Replace All: every matching cell of the shown columns, once.
pub fn replace_all(app: &mut Tern, id: u64) {
	#[cfg(native)]
	match matcher(app, id) {
		Some(Ok(_)) => {},
		Some(Err(e)) => {
			set_failed(
				app,
				id,
				Some(tr!("sqlite.browse_find.bad_pattern_e", e = stencil_i18n::Arg::display(&(e)))),
			);
			return;
		},
		None => return,
	}
	submit_replace(app, id, None, &tr!("sqlite.browse_find.replace_all"));
}

/// Replaces matches on the engine: in the shown editable columns, or with
/// `cell` (a query of its row, and its grid column) in that cell only;
/// `done` is the job's toast.
fn submit_replace(app: &mut Tern, id: u64, cell: Option<(String, usize)>, done: &str) {
	let Some(mut search) = prepare(app, id, false, true) else {
		return;
	};
	if let Some((sql, col)) = cell {
		search.sql = sql;
		search.cols = vec![col];
		search.rows = 1;
		search.start = (0, 0);
	}
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return;
	};
	if !view.writable() {
		return;
	}
	let with = view.browse.find.with.value(&app.ui);
	let pattern = view.browse.find.field.value(&app.ui);
	if pattern.is_empty() {
		return;
	}
	let options = view.browse.find.options;
	let Some(tab) = view.browse.tab() else {
		return;
	};
	if !super::editable(view.writable(), &tab) {
		return;
	}
	// Only editable data columns are written.
	search.cols.retain(|&c| {
		tab.meta
			.column(c)
			.is_some_and(|m| !m.generated && !tab.query.formats.contains_key(&m.name))
	});
	let columns: Vec<(String, Option<stencil_db::sqlite::conn::EditColumn>)> = tab
		.meta
		.columns
		.iter()
		.map(|c| (c.name.clone(), c.edit))
		.collect();
	let table = tab.table.clone();
	let pseudo = tab.meta.pseudo_pk.clone();
	drop(tab);
	view.submit(done, true, Op::ReplaceAll {
		search,
		pattern,
		options,
		with,
		columns,
		table,
		pseudo,
	});
	app.render();
}

/// Opens the bar and finds `text` with `options` (`sqlite browse find`).
pub fn run(app: &mut Tern, id: u64, text: &str, options: Options) {
	open(app, id, false);
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		view.browse.find.options = options;
		let field = view.browse.find.field;
		field.set_value(&mut app.ui, text);
	}
	search(app, id, false, true);
}

/// Replaces the match, or every match with `all`, by `with` in the open bar
/// (`sqlite browse replace`).
pub fn run_replace(app: &mut Tern, id: u64, with: &str, all: bool) {
	open(app, id, true);
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		let field = view.browse.find.with;
		field.set_value(&mut app.ui, with);
	}
	if all {
		replace_all(app, id);
	} else {
		replace(app, id);
	}
}
