//! The Execute area's results and message panes (DB4S
//! `SqlExecutionArea`'s results grid and `editErrors`).
//!
//! The grid shows what the current tab's last row-returning statement
//! returned: a query paged lazily through the browse grid's
//! [`QueryModel`] (read-only), or the rows a writing statement returned
//! (`… RETURNING`). Its head counts the rows and offers Save results
//! (Export to CSV, Export to JSON, Save as view); its menu copies (plain,
//! with headers, as SQL). Columns fit their contents (capped at 300px)
//! once per run. The current cell feeds the Edit Cell sheet (read-only)
//! and a double-click opens it there; the Plot sheet plots the rows. The
//! message pane under it reads DB4S's status text in mono, tinted when
//! the run failed.

use std::{
	borrow::Cow,
	cell::RefCell,
	ops::Range,
	rc::{Rc, Weak},
};

use stencil_db::sqlite::{Value, conn::Rows, ops::Engine};
use stencil_i18n::tr;
use stencil_kit::{
	Dialog, DialogSize, FieldHandle, GridEvent, GridHandle, MenuChild, MenuItem, SelectMode,
	TextField,
	grid::{Cell, CellKind, GridData, GridModel, Header, Pos},
};
use stencil_ui::{Document, NodeId, RetainedComponent, Tag, ui};
use stencil_window::grammar::Grammar;
use tern_icons::Icon;

use super::Chord;
use crate::view::{
	Tern,
	sqlite::{
		SqliteView,
		browse::{
			clipboard,
			model::{Display, Plain, QueryModel, RowCount, Source},
		},
		cell, grid as sqlite_grid, plot,
	},
};

/// What a tab's last run returned.
#[derive(Default)]
pub enum Results {
	/// Nothing (yet).
	#[default]
	None,
	/// A query's rows, paged.
	Query {
		/// The rows.
		model: Box<QueryModel>,
		/// The statement.
		sql:   String,
	},
	/// Rows a writing statement returned.
	Rows(Rows),
}

impl Results {
	/// Whether pages or the count are on their way.
	pub fn busy(&self) -> bool {
		matches!(self, Self::Query { model, .. } if model.busy())
	}

	/// Whether a statement returned rows (even none).
	pub const fn has_rows(&self) -> bool {
		!matches!(self, Self::None)
	}

	/// The query's model.
	pub fn query(&self) -> Option<&QueryModel> {
		match self {
			Self::Query { model, .. } => Some(model),
			_ => None,
		}
	}

	/// Releases any thumbnail GPU images uploaded by this result onto `owner`.
	pub(super) fn release_thumbs(&mut self, ui: &mut Document, owner: NodeId) {
		if let Self::Query { model, .. } = self {
			model.release_thumbs(ui, owner);
		}
	}

	/// The query's SQL.
	pub fn sql(&self) -> Option<&str> {
		match self {
			Self::Query { sql, .. } => Some(sql),
			_ => None,
		}
	}

	/// Shows `sql`'s rows through `source`.
	pub fn start_query(db: &dyn Engine, source: Source, sql: String) -> Self {
		let mut model = Box::new(QueryModel::new());
		model.start(db, source, false);
		Self::Query { model, sql }
	}

	/// The rows shown (the count when known).
	fn count(&self) -> Option<usize> {
		match self {
			Self::None => None,
			Self::Query { model, .. } => match model.count() {
				RowCount::Complete(n) => Some(n),
				RowCount::Partial(_) | RowCount::Unknown => None,
			},
			Self::Rows(rows) => Some(rows.rows.len()),
		}
	}

	/// What changes when the shown rows do.
	fn seq(&self) -> u64 {
		match self {
			Self::Query { model, .. } => model.seq(),
			_ => 0,
		}
	}

	/// The column names.
	fn columns(&self) -> &[String] {
		match self {
			Self::None => &[],
			Self::Query { model, .. } => model.columns(),
			Self::Rows(rows) => &rows.columns,
		}
	}

	/// Cell (`row`, `col`)'s value, when loaded.
	fn value(&self, row: usize, col: usize) -> Option<&Value> {
		match self {
			Self::None => None,
			Self::Query { model, .. } => model.value(row, col),
			Self::Rows(rows) => rows.rows.get(row)?.get(col),
		}
	}

	/// For `state`.
	pub fn state(&self) -> serde_json::Value {
		match self {
			Self::None => serde_json::Value::Null,
			Self::Query { model, sql } => serde_json::json!({
				"sql": sql,
				"columns": model.columns(),
				"rows": model.rows(),
				"complete": matches!(model.count(), RowCount::Complete(_)),
				"first": (0..model.columns().len()).map(|c| model.value(0, c).map(|v| v.text().into_owned())).collect::<Vec<_>>(),
				"error": model.error(),
			}),
			Self::Rows(rows) => serde_json::json!({
				"columns": rows.columns,
				"rows": rows.rows.len(),
				"first": rows.rows.first().map(|r| r.iter().map(|v| v.text().into_owned()).collect::<Vec<_>>()),
			}),
		}
	}
}

/// The message pane's text after a run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Message {
	/// DB4S's status text.
	pub text:  String,
	/// The run failed.
	pub error: bool,
}

/// A tab and a particular result in it. A page does not change this key.
type ResultKey = (u32, u64);

#[derive(Clone, Copy)]
enum ResultsAct {
	SaveMenu(NodeId),
}

struct ResultsGridBox;

impl RetainedComponent for ResultsGridBox {
	type Action = std::convert::Infallible;
	type Props<'a> = ();
	type State = ();

	fn mount(doc: &mut Document, parent: NodeId, _props: ()) -> (NodeId, ()) {
		let root = doc.create(Tag::Div);
		doc.add_class(root, "sq-x-grid");
		doc.append(parent, root);
		(root, ())
	}

	fn patch(_doc: &mut Document, _root: NodeId, _state: &mut (), _props: ()) {}
}

#[derive(Clone, Default, PartialEq, Eq)]
struct ResultsProps {
	has_rows: bool,
	count:    String,
}

struct ResultsPaneState {
	props:    ResultsProps,
	dirty:    bool,
	grid_box: NodeId,
}

struct ResultsPane;

impl RetainedComponent for ResultsPane {
	type Action = ResultsAct;
	type Props<'a> = ResultsProps;
	type State = ResultsPaneState;

	fn mount(doc: &mut Document, parent: NodeId, props: Self::Props<'_>) -> (NodeId, Self::State) {
		let root = doc.create(Tag::Div);
		doc.add_class(root, "sq-x-res");
		doc.set_attr(root, "aria-label", tr!("sqlite.execute_results.results"));
		doc.append(parent, root);
		(root, ResultsPaneState { props, dirty: true, grid_box: NodeId::default() })
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut Self::State, props: Self::Props<'_>) {
		if state.props != props {
			state.props = props;
			state.dirty = true;
		}
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut Self::State) {
		if !state.dirty {
			return;
		}
		state.dirty = false;
		let p = &state.props;
		let save_dis = (!p.has_rows).then_some("");
		ui!(patch doc, root =>
			<div class="sq-x-res" class:has={p.has_rows} aria-label={tr!("sqlite.execute_results.results")}>
				<div class="sq-x-res-head">
					<span class="sq-x-res-t">{tr!("sqlite.execute_results.results")}</span>
					<span class="sq-x-count">{p.count.clone()}</span>
					<span class="sq-sp"/>
					<button class="btn sm quiet sq-x-save" class:dis={!p.has_rows} disabled={save_dis}
						title={tr!("sqlite.execute_results.save_the_results")}
						on:click={move |doc, ev| doc.emit(ev.current, ResultsAct::SaveMenu(ev.current))}>
						<i:download/>{tr!("sqlite.execute_results.save_results")}<i:chev/>
					</button>
				</div>
				<ResultsGridBox ref={&mut state.grid_box} memo={0u8} props={()}/>
				<div class="sq-x-empty">
					<div class="sq-x-empty-t">{tr!("sqlite.execute_results.no_results_yet")}</div>
					<div class="sq-x-empty-s">{tr!("sqlite.execute_results.statements_that_return_rows_show_them_here")}</div>
				</div>
			</div>
		);
	}
}

#[derive(Clone, Default, PartialEq, Eq)]
struct MessagesProps {
	text:  String,
	error: bool,
	ok:    bool,
}

struct MessagesPaneState {
	props: MessagesProps,
	dirty: bool,
}

struct MessagesPane;

impl RetainedComponent for MessagesPane {
	type Action = std::convert::Infallible;
	type Props<'a> = MessagesProps;
	type State = MessagesPaneState;

	fn mount(doc: &mut Document, parent: NodeId, props: Self::Props<'_>) -> (NodeId, Self::State) {
		let root = doc.create(Tag::Div);
		doc.add_class(root, "sq-x-msg");
		doc.set_attr(root, "aria-label", tr!("sqlite.execute_results.messages"));
		doc.set_attr(
			root,
			"title",
			tr!("sqlite.execute_results.results_of_the_last_executed_statements"),
		);
		doc.append(parent, root);
		(root, MessagesPaneState { props, dirty: true })
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut Self::State, props: Self::Props<'_>) {
		if state.props != props {
			state.props = props;
			state.dirty = true;
		}
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut Self::State) {
		if !state.dirty {
			return;
		}
		state.dirty = false;
		let p = &state.props;
		ui!(patch doc, root =>
			<div class="sq-x-msg" class:error={p.error} class:ok={p.ok}
				aria-label={tr!("sqlite.execute_results.messages")}
				title={tr!("sqlite.execute_results.results_of_the_last_executed_statements")}>
				<pre class="sq-x-msg-t mono" role="status" aria-live="polite">{p.text.clone()}</pre>
			</div>
		);
	}
}

/// The results and message panes.
pub struct Pane {
	/// `.sq-x-res` (`ResultsPane`).
	pub root:     NodeId,
	/// `.sq-x-msg` (`MessagesPane`).
	pub msg_root: NodeId,
	/// The grid, reading [`Pane::rows`].
	pub grid:     GridHandle,
	/// What the grid reads: the current tab's results as the pane formats
	/// them.
	rows:         Rc<ResultsFeed>,
	/// The mounted result and page sequence.
	bound:        Option<(ResultKey, u64)>,
	/// The result whose columns were fitted.
	fitted:       Option<ResultKey>,
}

/// Mounts the results into `top` and the messages into `bottom` for
/// block `id`.
pub fn mount(ui: &mut Document, top: NodeId, bottom: NodeId, id: u64) -> Pane {
	let root = ui.mount_component::<ResultsPane>(top, ResultsProps::default());
	let grid_box = ui
		.component_state::<ResultsPane>(root)
		.map_or(NodeId::default(), |s| s.grid_box);
	ui.on_action(root, move |doc, act: &ResultsAct| {
		let ResultsAct::SaveMenu(anchor) = *act;
		crate::view::defer(doc, move |app| {
			let items = save_items(app, id, false);
			crate::view::menus::toggle_below(app, anchor, items);
		});
		true
	});
	let msg_root = ui.mount_component::<MessagesPane>(bottom, MessagesProps::default());
	let rows =
		Rc::new(ResultsFeed { results: RefCell::new(Weak::new()), display: RefCell::default() });
	let grid = sqlite_grid::mount(ui, grid_box, rows.clone(), move |app, event| {
		grid_event(app, id, event);
	});
	Pane { root, msg_root, grid, rows, bound: None, fitted: None }
}

/// A read-only grid model over rows a statement returned.
struct Fixed<'a> {
	/// The rows.
	rows:    &'a Rows,
	/// How cells read.
	display: &'a Display,
}

impl GridModel for Fixed<'_> {
	fn rows(&self) -> usize {
		self.rows.rows.len()
	}

	fn columns(&self) -> usize {
		self.rows.columns.len()
	}

	fn header(&self, col: usize) -> Header<'_> {
		Header::new(self.rows.columns.get(col).map_or_default(String::as_str))
	}

	fn cell(&self, row: usize, col: usize) -> Cell<'_> {
		let Some(value) = self.rows.rows.get(row).and_then(|r| r.get(col)) else {
			return Cell::new("", CellKind::Plain);
		};
		match value {
			Value::Null => Cell::new(self.display.null_text.clone(), CellKind::Absent),
			Value::Blob(_) => Cell::new(self.display.blob_text.clone(), CellKind::Binary),
			Value::Integer(_) | Value::Real(_) => Cell::new(value.display_text(), CellKind::Number),
			v => Cell::new(
				crate::view::sqlite::browse::model::truncated(v.text(), self.display.symbol_limit),
				CellKind::Plain,
			),
		}
	}

	fn edit_mode(&self, _row: usize, _col: usize) -> stencil_kit::grid::EditMode {
		stencil_kit::grid::EditMode::ReadOnly
	}

	fn edit_text(&self, row: usize, col: usize) -> Cow<'_, str> {
		self
			.rows
			.rows
			.get(row)
			.and_then(|r| r.get(col))
			.map_or(Cow::Borrowed(""), Value::text)
	}
}

/// A model with nothing in it.
struct Empty;

impl GridModel for Empty {
	fn rows(&self) -> usize {
		0
	}

	fn columns(&self) -> usize {
		0
	}

	fn header(&self, _col: usize) -> Header<'_> {
		Header::new("")
	}

	fn cell(&self, _row: usize, _col: usize) -> Cell<'_> {
		Cell::new("", CellKind::Plain)
	}
}

/// The results grid's source: the current tab's results (one shared
/// model, never copied), formatted with the pane's display. A closed tab's
/// results are disconnected until the next sync binds the new current tab.
struct ResultsFeed {
	/// The current tab's results.
	results: RefCell<Weak<RefCell<Results>>>,
	/// How cells read.
	display: RefCell<Display>,
}

impl GridData for ResultsFeed {
	fn with_model(&self, f: &mut dyn FnMut(&dyn GridModel)) -> bool {
		let Some(results) = self.results.borrow().upgrade() else {
			return false;
		};
		let (Ok(results), Ok(display)) = (results.try_borrow(), self.display.try_borrow()) else {
			return false;
		};
		match &*results {
			Results::Query { model, .. } => f(&Plain { model, display: &display }),
			Results::Rows(rows) => f(&Fixed { rows, display: &display }),
			Results::None => f(&Empty),
		}
		true
	}
}

/// The results grid of block `id`.
fn grid_of(app: &Tern, id: u64) -> Option<GridHandle> {
	app.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map(|v| v.execute.res.grid)
}

/// What the results grid reports.
fn grid_event(app: &mut Tern, id: u64, event: &GridEvent) {
	match event {
		GridEvent::Need(rows) => need(app, id, rows.clone()),
		// Clicking a header selects its column (DB4S's results).
		&GridEvent::HeaderClick { col, mods } => {
			let mode = SelectMode::of(mods);
			if let Some(grid) = grid_of(app, id) {
				grid.with(&mut app.ui, |grid, ui, _| grid.select_columns(ui, col, mode));
			}
			follow_cell(app, id);
		},
		GridEvent::Selection => {
			follow_cell(app, id);
			follow_plot(app, id);
		},
		&(GridEvent::Denied { row, col } | GridEvent::EditRequested { row, col, .. }) => {
			if let Some(c) = cell_ref(app, id, Pos { row, col }) {
				cell::open(app, id, c);
			}
		},
		&GridEvent::Menu { x, y, .. } => grid_menu(app, id, x, y),
		_ => {},
	}
}

/// The rows the results grid wants mounted: the current tab's query loads
/// what is missing (landing what already arrived, repainting when it did).
fn need(app: &mut Tern, id: u64, rows: Range<usize>) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return;
	};
	let SqliteView { db, execute, inbox, .. } = view;
	let (Some(db), Some(tab)) = (db.as_deref(), execute.tabs.get(execute.current)) else {
		return;
	};
	let mut results = tab.results.borrow_mut();
	let Results::Query { model, .. } = &mut *results else {
		return;
	};
	let landed = model.bind_ready(Some(db), inbox);
	model.need(db, rows);
	drop(results);
	if landed {
		app.render();
	}
}

/// The Edit Cell sheet follows the results' current cell.
fn follow_cell(app: &mut Tern, id: u64) {
	let pos = grid_of(app, id).and_then(|g| g.get(&app.ui)?.current());
	let c = pos.and_then(|p| cell_ref(app, id, p));
	cell::follow(app, id, c);
}

/// The Plot sheet lights up the selected rows.
fn follow_plot(app: &mut Tern, id: u64) {
	let rows = grid_of(app, id).and_then(|g| {
		let b = g.get(&app.ui)?.selection().touched_rows();
		let start = b.first().map(|r| r.start)?;
		let end = b.last().map(|r| r.end)?;
		Some(start..end)
	});
	if let Some(rows) = rows {
		plot::follow_selection(app, id, rows);
	}
}

/// Cell `pos` of block `id`'s results for the Edit Cell sheet
/// (read-only, like DB4S's query results).
fn cell_ref(app: &Tern, id: u64, pos: Pos) -> Option<cell::CellRef> {
	let x = &app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)?
		.execute;
	let results = x.tab()?.results.borrow();
	let name = results.columns().get(pos.col)?.clone();
	let value = results.value(pos.row, pos.col)?.clone();
	Some(cell::CellRef {
		source: cell::Source::Execute,
		table: None,
		row: pos.row,
		column: pos.col,
		name,
		key: Value::Null,
		value,
		editable: false,
	})
}

/// Brings the results and the message pane up to date with the current
/// tab.
pub fn sync(
	ui: &mut Document,
	view: &mut SqliteView,
	settings: &crate::settings::sqlite::SqliteSettings,
) {
	let SqliteView { db, execute, .. } = view;
	let super::ExecuteView { res, tabs, current, .. } = execute;
	let Some(tab) = tabs.get_mut(*current) else {
		return;
	};
	// The grid reads the current tab's results from now on.
	if !Weak::ptr_eq(&res.rows.results.borrow(), &Rc::downgrade(&tab.results)) {
		*res.rows.results.borrow_mut() = Rc::downgrade(&tab.results);
	}
	let mut results = tab.results.borrow_mut();
	if let Results::Query { model, .. } = &mut *results {
		if let Some(db) = db.as_deref() {
			model.sync_paging(db, settings);
		}
		model.take_thumbs(ui, res.grid.root());
	}
	ui.patch_component::<MessagesPane>(res.msg_root, MessagesProps {
		text:  tab.message.text.clone(),
		error: tab.message.error && settings.error_indicators,
		ok:    !tab.message.text.is_empty() && !tab.message.error,
	});
	let result = (tab.key, tab.result_version);
	let bound = (result, results.seq());
	let format_changed = !res.rows.display.borrow().matches(settings);
	if !format_changed
		&& res.bound == Some(bound)
		&& !results.query().is_some_and(QueryModel::grid_invalidated)
	{
		return;
	}
	let same_grid = !format_changed && res.bound.is_some_and(|(key, _)| key == result);
	if format_changed {
		*res.rows.display.borrow_mut() = Display::of(settings);
	}
	let _span = tracing::trace_span!("execute_results_sync").entered();
	let has = results.has_rows();
	ui.patch_component::<ResultsPane>(res.root, ResultsProps {
		has_rows: has,
		count:    count_text(&results),
	});
	let fit = has && res.fitted != Some(result) && !results.columns().is_empty();
	let damage = match &mut *results {
		Results::Query { model, .. } => model.take_grid_rows().filter(|_| same_grid),
		_ => None,
	};
	// The tab's results are borrowed here: lend the grid a model over them.
	let display = res.rows.display.borrow();
	let grid = res.grid;
	let fitted = match &*results {
		Results::Query { model, .. } => {
			let m = Plain { model, display: &display };
			grid.with_model(ui, &m, |grid, ui, m| {
				match &damage {
					Some(rows) => grid.refresh_rows(ui, m, rows),
					None => grid.refresh(ui, m),
				};
				let fit = fit && model.first_page().is_some();
				if fit {
					grid.fit_all(ui, m);
				}
				fit
			})
		},
		Results::Rows(rows) => {
			grid.with_model(ui, &Fixed { rows, display: &display }, |grid, ui, m| {
				grid.refresh(ui, m);
				if fit {
					grid.fit_all(ui, m);
				}
				fit
			})
		},
		Results::None => grid.with_model(ui, &Empty, |grid, ui, m| {
			grid.refresh(ui, m);
			false
		}),
	};
	drop(display);
	if fitted == Some(true) {
		res.fitted = Some(result);
	}
	res.bound = Some(bound);
}

/// The results' head count: `25 rows`, a partial count while counting,
/// nothing before a run.
pub fn count_text(results: &Results) -> String {
	match (results, results.count()) {
		(Results::None, _) => String::new(),
		(_, Some(1)) => String::from("1 row"),
		(_, Some(n)) => tr!("sqlite.execute_results.n_rows", n = stencil_i18n::Arg::display(&n)),
		(Results::Query { model, .. }, None) => match model.count() {
			RowCount::Partial(n) => {
				tr!("sqlite.execute_results.n_rows_counting", n = stencil_i18n::Arg::display(&n))
			},
			_ => tr!("sqlite.execute_results.determining_row_count").into_owned(),
		},
		(Results::Rows(_), None) => String::new(),
	}
}

/// Takes landed result pages of every tab of block `id`; whether any did.
pub fn poll(app: &mut Tern, id: u64) -> bool {
	let visible = super::super::block_of(&app.session, id)
		.is_some_and(|b| b.area == super::super::Area::Execute);
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return false;
	};
	let SqliteView { db, execute, inbox, .. } = view;
	let mut landed = false;
	for (i, tab) in execute.tabs.iter().enumerate() {
		let mut results = tab.results.borrow_mut();
		let Results::Query { model, .. } = &mut *results else {
			continue;
		};
		if !visible || i != execute.current {
			model.invalidate_grid();
		}
		if model.poll(inbox) {
			landed = true;
			if let Some(db) = db.as_deref() {
				model.follow_up(db);
			}
		}
	}
	if landed {
		tracing::trace!(block = id, "execute result pages landed");
	}
	landed
}

/// Whether keyboard focus is in `view`'s results grid.
pub fn focused(app: &Tern, view: &SqliteView) -> bool {
	let root = view.execute.res.grid.root();
	app.ui
		.focused()
		.is_some_and(|f| f == root || app.ui.ancestors(f).any(|a| a == root))
}

/// Gives block `id`'s results grid keyboard focus.
pub fn focus(app: &mut Tern, id: u64) {
	if let Some(grid) = grid_of(app, id) {
		grid.focus(&mut app.ui);
	}
}

/// What a copy writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum CopyMode {
	/// The values.
	#[op("plain")]
	Plain,
	/// With the column names.
	#[op("headers")]
	Headers,
	/// As `INSERT` statements.
	#[op("sql")]
	Sql,
}

/// The results as a clipboard source.
struct Copied<'a>(&'a Results);

impl clipboard::Source for Copied<'_> {
	fn name(&self, col: usize) -> Cow<'_, str> {
		Cow::Borrowed(self.0.columns().get(col).map_or_default(String::as_str))
	}

	fn value(&self, row: usize, col: usize) -> Option<&Value> {
		self.0.value(row, col)
	}

	fn is_binary(&self, value: &Value) -> bool {
		stencil_db::sqlite::data::value_is_binary(value, None)
	}
}

/// Copies the selected results of block `id` (`mode`); whether anything
/// was selected.
pub fn copy(app: &mut Tern, id: u64, mode: CopyMode) -> bool {
	let Some(clip) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| {
			let x = &v.execute;
			let grid = x.res.grid.get(&app.ui)?;
			let picked = clipboard::pick(grid.selection(), |c| grid.is_hidden(c))?;
			let results = x.tab()?.results.borrow();
			let mode = match mode {
				CopyMode::Plain => clipboard::Copy::Plain,
				CopyMode::Headers => clipboard::Copy::Headers,
				CopyMode::Sql => clipboard::Copy::Sql,
			};
			Some(clipboard::copy(&picked, &Copied(&results), mode, None))
		})
	else {
		return false;
	};
	app.system.set_clipboard(stencil_window::ClipboardData {
		text: Some(clip.text),
		html: clip.html,
		..stencil_window::ClipboardData::default()
	});
	true
}

/// What Save results exports: the query (run again by the writer) or the
/// rows a writing statement returned (written as they are, never run
/// again: DB4S saves `… RETURNING` results without repeating the change).
enum Exported {
	/// The query's SQL.
	Query(String),
	/// The returned rows.
	Rows(Rows),
}

/// Export the results to a CSV (or, with `json`, a JSON) file: a query
/// through its SQL, `… RETURNING` rows as captured.
pub fn export(app: &mut Tern, id: u64, json: bool) {
	let Some((what, title)) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| {
			let tab = v.execute.tab()?;
			let what = match &*tab.results.borrow() {
				Results::None => return None,
				Results::Query { sql, .. } => Exported::Query(sql.clone()),
				Results::Rows(rows) => Exported::Rows(rows.clone()),
			};
			Some((what, tab.title.clone()))
		})
	else {
		return;
	};
	let kind = if json {
		crate::view::sqlite::dialogs::DataKind::Json
	} else {
		crate::view::sqlite::dialogs::DataKind::Csv
	};
	match what {
		Exported::Query(sql) => {
			tracing::debug!(block = id, json, "export the results' query");
			crate::view::sqlite::dialogs::export_query(app, id, sql, title, kind);
		},
		Exported::Rows(rows) => {
			tracing::debug!(block = id, json, rows = rows.rows.len(), "export returned rows");
			crate::view::sqlite::dialogs::export_rows(app, id, rows.columns, rows.rows, title, kind);
		},
	}
}

/// Save as view: asks the view's name (again while an object of that
/// name exists).
pub fn ask_view_name(app: &mut Tern, id: u64) {
	view_name_dialog(app, id, String::new(), None);
}

/// The view-name dialog, prefilled with `name`, showing `error`.
fn view_name_dialog(app: &mut Tern, id: u64, name: String, error: Option<&str>) {
	let Some(scope) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map(|v| v.root)
	else {
		return;
	};
	let field = std::rc::Rc::new(std::cell::Cell::new(None::<FieldHandle>));
	let f = std::rc::Rc::clone(&field);
	let handle = Dialog::new(tr!("sqlite.execute_results.save_as_view"))
		.subtitle(tr!("sqlite.execute_results.please_specify_the_view_name"))
		.size(DialogSize::Sm)
		.primary(tr!("sqlite.execute_results.save_view"), move |doc: &mut Document| {
			let Some(h) = f.get() else { return };
			let name = h.value(doc).trim().to_owned();
			crate::view::defer(doc, move |app| save_view(app, id, &name));
		})
		.body(move |ui, body| {
			let h = TextField::<()>::default()
				.value(name.clone())
				.placeholder(tr!("sqlite.execute_results.view_name"))
				.spellcheck(false)
				.render(ui, body);
			field.set(Some(h));
			h.focus(ui);
		})
		.open(&mut app.ui, scope);
	if let Some(error) = error {
		handle.set_error(&mut app.ui, Some(error));
	}
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		view.execute.view_dialog = Some(handle);
	}
}

/// Saves the results as view `name` without asking (world commands); an
/// existing name opens the dialog with DB4S's error.
#[cfg(native)]
pub fn save_view_named(app: &mut Tern, id: u64, name: &str) {
	let taken = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(|v| {
			v.schema.objects("main").is_some_and(|o| {
				o.tables
					.keys()
					.chain(o.views.keys())
					.chain(o.indices.keys())
					.chain(o.triggers.keys())
					.any(|k| k.eq_ignore_ascii_case(name))
			})
		});
	if taken {
		view_name_dialog(
			app,
			id,
			name.to_owned(),
			Some(&tr!("sqlite.execute_results.there_is_already_an_object_with_that")),
		);
	} else {
		save_view(app, id, name);
	}
}

/// Selects results cell (`row`, `col`) of block `id`.
#[cfg(native)]
pub fn select_cell(app: &mut Tern, id: u64, row: usize, col: usize) {
	let Some(grid) = grid_of(app, id) else {
		return;
	};
	grid.with(&mut app.ui, |grid, ui, _| {
		grid.select(ui, Pos { row, col }, SelectMode::Replace);
		grid.focus(ui);
	});
	follow_cell(app, id);
}

/// Creates view `name` from the results' query (DB4S `saveAsView`).
fn save_view(app: &mut Tern, id: u64, name: &str) {
	let Some(view) = app.stage.registered::<crate::view::sqlite::SqliteView>(id) else {
		return;
	};
	let Some(sql) = view
		.execute
		.tab()
		.and_then(|t| t.results.borrow().sql().map(str::to_owned))
	else {
		return;
	};
	let dialog = view.execute.view_dialog;
	if name.is_empty() {
		return;
	}
	let taken = view.schema.objects("main").is_some_and(|o| {
		o.tables
			.keys()
			.chain(o.views.keys())
			.chain(o.indices.keys())
			.chain(o.triggers.keys())
			.any(|k| k.eq_ignore_ascii_case(name))
	});
	if taken {
		if let Some(d) = dialog {
			d.set_error(
				&mut app.ui,
				Some(&tr!("sqlite.execute_results.there_is_already_an_object_with_that")),
			);
			d.shake(&mut app.ui);
		}
		return;
	}
	if let Some(d) = dialog {
		d.close(&mut app.ui);
	}
	let name = name.to_owned();
	tracing::debug!(block = id, "save the results as a view");
	let create = format!(
		"CREATE VIEW {} AS {};",
		stencil_db::sqlite::ident::quote(&name),
		sql.trim().trim_end_matches(';')
	);
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	{
		view.execute.view_dialog = None;
		view.submit(
			tr!("sqlite.execute_results.view_successfully_created"),
			true,
			stencil_db::sqlite::ops::Op::Exec {
				sql:    create,
				source: stencil_db::sqlite::conn::Source::App,
				points: stencil_db::sqlite::ops::Points::Undo,
				detail: name,
			},
		);
	}
	app.render();
}

/// The Save results rows: Export to CSV, to JSON, Save as view. The
/// toolbar's menu shows them all, those that can't run now disabled; a
/// context menu (`hide`) only those that can.
pub(super) fn save_items(app: &Tern, id: u64, hide: bool) -> Vec<MenuItem> {
	let Some(view) = app.stage.registered::<crate::view::sqlite::SqliteView>(id) else {
		return Vec::new();
	};
	[
		(Chord::ExportCsv, tr!("sqlite.execute_results.export_to_csv")),
		(Chord::ExportJson, tr!("sqlite.execute_results.export_to_json")),
		(Chord::SaveView, tr!("sqlite.execute_results.save_as_view_2")),
	]
	.into_iter()
	.filter_map(|(k, label)| {
		let can = super::applies(app, view, k);
		(can || !hide).then(|| {
			MenuItem::new(label)
				.sub(super::chord_sub(k))
				.disabled(!can)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| super::chord(app, id, k))
				})
		})
	})
	.collect()
}

/// The results grid's menu: copy (plain, with headers, as SQL), then
/// Save results; only what applies (no copies without rows).
fn grid_menu(app: &mut Tern, id: u64, x: f32, y: f32) {
	let any = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(|v| {
			v.execute
				.tab()
				.is_some_and(|t| t.results.borrow().has_rows())
		});
	let copy_row = |label: &str, keys: MenuChild, mode: CopyMode| {
		MenuItem::new(label)
			.sub(keys)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					copy(app, id, mode);
				});
			})
	};
	let mut items = Vec::new();
	if any {
		items.extend([
			copy_row(
				&tr!("sqlite.execute_results.copy"),
				crate::view::menus::keycaps(crate::view::commands::Command::Copy),
				CopyMode::Plain,
			),
			copy_row(
				&tr!("sqlite.execute_results.copy_with_headers"),
				super::chord_sub(Chord::CopyHeaders),
				CopyMode::Headers,
			),
			copy_row(
				&tr!("sqlite.execute_results.copy_as_sql"),
				super::chord_sub(Chord::CopySql),
				CopyMode::Sql,
			),
		]);
	}
	let saves = save_items(app, id, true);
	if !saves.is_empty() {
		if !items.is_empty() {
			items.push(MenuItem::separator());
		}
		items.push(MenuItem::submenu(tr!("sqlite.execute_results.save_results"), saves));
	}
	if !items.is_empty() {
		crate::view::menus::open_at(app, x, y, items);
	}
}

/// Reads the current tab's result rows for the Plot sheet with `f`.
pub fn plot_feed<R>(view: &SqliteView, f: impl FnOnce(&plot::Feed<'_>) -> R) -> Option<R> {
	let tab = view.execute.tab()?;
	let results = tab.results.borrow();
	match &*results {
		Results::None => None,
		Results::Query { model, .. } => Some(f(&plot::Feed {
			source:  (tab.key, tab.result_version),
			table:   None,
			columns: model.columns(),
			rows:    plot::Rows::Cache(model.cache()),
			offset:  model.offset(),
			total:   match model.count() {
				RowCount::Complete(n) => Some(n),
				_ => None,
			},
			seq:     model.seq(),
		})),
		Results::Rows(rows) => Some(f(&plot::Feed {
			source:  (tab.key, tab.result_version),
			table:   None,
			columns: &rows.columns,
			rows:    plot::Rows::Dense(&rows.rows),
			offset:  0,
			total:   Some(rows.rows.len()),
			seq:     0,
		})),
	}
}

/// Loads every result row of block `id`'s current tab (DB4S
/// `completeCache`: the Plot sheet's Load all data).
pub fn load_all(app: &mut Tern, id: u64) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		return;
	};
	let SqliteView { db, execute, .. } = view;
	let (Some(db), Some(tab)) = (db.as_deref(), execute.tabs.get(execute.current)) else {
		return;
	};
	if let Results::Query { model, .. } = &mut *tab.results.borrow_mut() {
		model.load_all(db);
	}
}

/// Selects result rows `rows` of block `id` (a click or span in the Plot
/// sheet).
pub fn select_rows(app: &mut Tern, id: u64, rows: Range<usize>) {
	let Some(grid) = grid_of(app, id) else {
		return;
	};
	if rows.is_empty() {
		return;
	}
	grid.with(&mut app.ui, |grid, ui, _| {
		grid.select_rows(ui, rows.start, SelectMode::Replace);
		if rows.len() > 1 {
			grid.select_rows(ui, rows.end - 1, SelectMode::Extend);
		}
	});
	app.render();
}
