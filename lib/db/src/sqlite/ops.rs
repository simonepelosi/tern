//! The operations a database view asks of its engine, as data.
//!
//! A view hands an [`Engine`] [`Op`]s ([`Engine::submit`]) and takes the
//! [`Event`]s they produce ([`Engine::drain`]), each under the [`Ticket`]
//! its op got. The engine is the in-process worker ([`crate::sqlite::Db`]) or a
//! session in a host's daemon; either way nothing but owned, serializable
//! data crosses, so a view builds on every target.

use std::{ops::Range, path::PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use stencil_encoding::base64::{Engine as _, STANDARD};

use crate::sqlite::{
	ObjectId, Value,
	alter::{Altered, Track},
	conn::{EditColumn, Log, ObjectKind, OpenOptions, Rows, Source, Target},
	export::{DataFormat, DumpOptions},
	find,
	format::CondFormat,
	ident::Quotes,
	import::{self, Decision, ImportOptions, ImportOutcome, Preview},
	project::{Attached, Pragmas, Project},
	run::{Batch, Scope, Statement, Step},
	schema::{Schema, Table},
};

/// An op's number, given by [`Engine::submit`].
pub type Ticket = u64;

/// One operation on the engine's connection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Op {
	/// Opens `target` (closing what was open), applies a project's
	/// attachments and pragmas and reads its settings: `project` is its
	/// path and XML. Generated SQL quotes names with `quotes` from now on.
	/// → [`Reply::Opened`].
	Open {
		/// What to open.
		target:  Target,
		/// The preferences it opens with.
		options: OpenOptions,
		/// How generated SQL quotes names.
		quotes:  Quotes,
		/// A project to apply: its path and XML.
		project: Option<(PathBuf, String)>,
	},
	/// Closes the database without committing. → [`Reply::Landed`].
	Close,
	/// Generated SQL quotes names with `quotes` from now on. →
	/// [`Reply::Landed`].
	Configure {
		/// The style.
		quotes: Quotes,
	},
	/// Reads the status (and the schema again with `schema`). →
	/// [`Reply::Landed`].
	Refresh {
		/// Read the schema again.
		schema: bool,
	},
	/// Answers once the data file that opened on its leading rows
	/// ([`Opened::loading`]) is read whole and its table holds every row
	/// (at once when none is being read). → [`Reply::Landed`] with the
	/// schema, whose column types may differ; `Err` when the file didn't
	/// read whole and the table keeps the leading rows.
	///
	/// Until then it reports how far the read got ([`Event::Progress`]),
	/// pages read the leading rows and never end, and every op that reads
	/// rows but those waits for it.
	Loaded,
	/// Write Changes: releases every savepoint. → [`Reply::Landed`].
	Write,
	/// Revert Changes: rolls every savepoint back. → [`Reply::Landed`]
	/// with the schema.
	Revert,
	/// Undo: back to the last undo point. → [`Reply::Landed`] with the
	/// schema.
	Undo,
	/// Allows the stand-in for collation `name`, or for every collation
	/// from now on with `None`. → [`Reply::Landed`] with the schema.
	AllowCollation(Option<String>),
	/// Counts the rows of model `model`'s query (`count_sql` instead when
	/// given); skipped once the model moved past `generation`
	/// ([`Engine::stale`]). → [`Reply::Counted`].
	Count {
		/// The model asking.
		model:      u32,
		/// The model's generation when it asked.
		generation: u64,
		/// The query.
		sql:        String,
		/// The query counting it, when not `sql` itself.
		count_sql:  Option<String>,
		/// The relation `sql` reads every row of, unfiltered: an engine
		/// that knows how many it holds (a data file's table) answers
		/// without counting them.
		#[serde(default)]
		whole:      Option<ObjectId>,
	},
	/// Reads `asked` rows of model `model`'s query from row `start`;
	/// skipped once the model moved past `generation`. → [`Reply::Paged`].
	Page {
		/// The model asking.
		model:      u32,
		/// The model's generation when it asked.
		generation: u64,
		/// The query.
		sql:        String,
		/// The first row.
		start:      u64,
		/// Rows asked for.
		asked:      u64,
		/// Leading values per row that are never cut (rowid, keys).
		lead:       u32,
		/// The text encoding's label (`encoding_rs`), when not UTF-8.
		encoding:   Option<String>,
		/// Decode image thumbnails.
		thumbs:     bool,
		/// Rows to send ahead as soon as they are read ([`Event::Part`]),
		/// so the first of a large page show before the rest is read.
		#[serde(default)]
		ahead:      Option<u64>,
	},
	/// The first value of `sql`'s first row. → [`Reply::Value`].
	Value {
		/// The query.
		sql: String,
	},
	/// Every row of `sql` (at most `limit`); with `readonly`, only a
	/// read-only statement returning columns runs. → [`Reply::Rows`].
	Rows {
		/// The query.
		sql:      String,
		/// Rows at most.
		limit:    Option<u64>,
		/// Refuse statements that write.
		readonly: bool,
	},
	/// Column `column` of the row of `table` with rowid `rowid`, and the
	/// rows before it. → [`Reply::Cell`].
	LoadCell {
		/// The table.
		table:  ObjectId,
		/// The column.
		column: String,
		/// The row.
		rowid:  i64,
	},
	/// The databases open on the connection: (schema, file). →
	/// [`Reply::Databases`].
	Databases,
	/// The values of pragmas `names` on `main`. → [`Reply::Values`].
	Pragmas {
		/// The pragmas.
		names: Vec<String>,
	},
	/// Vets custom display format `expr` of `column` in `table`. →
	/// [`Reply::Text`] (empty when it is fine).
	CheckFormat {
		/// The table.
		table:  ObjectId,
		/// The column.
		column: String,
		/// The expression.
		expr:   String,
	},
	/// Whether each cell text matches its conditional format, as SQLite
	/// decides (`escape`: the filter escape character). →
	/// [`Reply::Verdicts`], in order.
	Verdicts {
		/// The filter escape character.
		escape: Option<char>,
		/// Each format with the text of the cell asked about.
		batch:  Vec<(CondFormat, String)>,
	},
	/// The first match of `pattern` under `options` in `search`. →
	/// [`Reply::Found`].
	Find {
		/// Where to look.
		search:  find::Search,
		/// What to look for.
		pattern: String,
		/// How.
		options: find::Options,
	},
	/// The text a drag of schema objects carries: each `CREATE` statement
	/// followed, for tables, by their rows as `INSERT`s. → [`Reply::Text`].
	Inserts {
		/// Each object's statement, and the table whose rows follow it.
		objects: Vec<(String, Option<ObjectId>)>,
	},
	// Group 5: find and replace
	/// Replace All: every match of `pattern` under `options` in `search`
	/// replaced by `with` in one undoable write of `table` (`columns`:
	/// each row value's column name and edit typing, after the rowid;
	/// `pseudo`: a view's pseudo primary key). → [`Reply::Landed`].
	ReplaceAll {
		/// Where to look.
		search:  find::Search,
		/// What to look for.
		pattern: String,
		/// How.
		options: find::Options,
		/// The replacement.
		with:    String,
		/// Each column's name and edit typing.
		columns: Vec<(String, Option<EditColumn>)>,
		/// The table written.
		table:   ObjectId,
		/// A view's pseudo primary key.
		pseudo:  Vec<String>,
	},
	// Group 6: record edits
	/// Stores each cell (column, rowid, value) of `table`, text through the
	/// `encoding` label. → [`Reply::Landed`].
	SetCells {
		/// The table.
		table:    ObjectId,
		/// Each cell: column, rowid, value.
		cells:    Vec<(String, Value, Value)>,
		/// A view's pseudo primary key.
		pseudo:   Vec<String>,
		/// The table's text encoding label, when not UTF-8.
		encoding: Option<String>,
	},
	/// Adds a blank record to `table`. → [`Reply::Record`] with its rowid.
	AddRecord {
		/// The table.
		table: ObjectId,
	},
	/// Deletes the records of `table` with `rowids`. → [`Reply::Record`].
	DeleteRecords {
		/// The table.
		table:    ObjectId,
		/// The records.
		rowids:   Vec<Value>,
		/// A view's pseudo primary key.
		pseudo:   Vec<String>,
		/// The table's text encoding label, when not UTF-8.
		encoding: Option<String>,
	},
	/// Duplicates the records of `table` with `rowids`. →
	/// [`Reply::Record`] with the last copy's rowid.
	DuplicateRecords {
		/// The table.
		table:    ObjectId,
		/// The records.
		rowids:   Vec<Value>,
		/// A view's pseudo primary key.
		pseudo:   Vec<String>,
		/// The table's text encoding label, when not UTF-8.
		encoding: Option<String>,
	},
	/// Runs Add Record's `INSERT` after an undo point (dropped again when
	/// it fails). → [`Reply::Landed`].
	Insert {
		/// The statement.
		sql: String,
	},
	// Group 7: DDL and dialog transactions
	/// Runs `sql` after `points`; `detail` is the toast's detail. →
	/// [`Reply::Landed`] with the schema.
	Exec {
		/// The statements.
		sql:    String,
		/// Whose SQL it is, for the log.
		source: Source,
		/// The savepoints set first.
		points: Points,
		/// What the toast says on success.
		detail: String,
	},
	/// Drops object `id` of `kind`, undoably. → [`Reply::Landed`] with the
	/// schema.
	Drop {
		/// The object's kind.
		kind: ObjectKind,
		/// The object.
		id:   ObjectId,
	},
	/// Whether foreign keys are on and changes wait (Modify Table asks
	/// to write first then). → [`TableReply::Probed`].
	TableProbe,
	/// Edit Table opens: writes and turns foreign keys off with `fk_on`,
	/// reads the collations and sets `savepoint`. →
	/// [`TableReply::Begun`].
	TableBegin {
		/// Foreign keys are on.
		fk_on:     bool,
		/// The dialog's savepoint.
		savepoint: String,
	},
	/// Whether `column` of `table` holds data `flag` allows. →
	/// [`TableReply::Checked`].
	DataCheck {
		/// The table.
		table:  ObjectId,
		/// The column.
		column: String,
		/// The table's rowid column.
		rowid:  String,
		/// The flag going on.
		flag:   DataFlag,
	},
	/// Edit Table's Save: creates or rebuilds the table. →
	/// [`TableReply::Committed`].
	TableCommit(Box<TableCommit>),
	/// Edit Table's Cancel: back to `savepoint`, then the foreign key
	/// check with `fk_restore`. → [`TableReply::Cancelled`].
	TableCancel {
		/// The dialog's savepoint.
		savepoint:  String,
		/// The table's schema.
		schema:     String,
		/// Foreign keys were turned off for the dialog.
		fk_restore: bool,
	},
	/// Sets savepoint `name`. → [`Reply::Landed`].
	Savepoint {
		/// The savepoint.
		name: String,
	},
	/// Edit Index's Save: runs `drop` then `create`, back to `savepoint`
	/// (set again) when either fails. → [`Reply::Landed`].
	IndexSave {
		/// The old index's `DROP`, when editing one.
		drop:      Option<String>,
		/// The `CREATE INDEX`.
		create:    String,
		/// The dialog's savepoint.
		savepoint: String,
	},
	/// Rolls back to savepoint `name`. → [`Reply::Landed`].
	RevertTo {
		/// The savepoint.
		name: String,
	},
	// Group 8: scripts
	/// Starts an Execute SQL run of `text` (ending one under way) and steps
	/// it to its first pause: `at` is the selection for
	/// [`Scope::Selection`], its start the caret for [`Scope::Line`]. →
	/// [`Event::Ran`]s, then [`Reply::Paused`].
	RunStart {
		/// The editor buffer.
		text:  String,
		/// What runs.
		scope: Scope,
		/// The selection, or the caret at its start.
		at:    Range<usize>,
	},
	/// Steps the run on to its next pause (a statement returning rows or
	/// failing, a commit question, the end, an interrupt). →
	/// [`Event::Ran`]s, then [`Reply::Paused`].
	RunContinue,
	/// Answers the run's commit question: `allow` commits and goes on, else
	/// the run ends with the statement refused. → [`Event::Ran`]s, then
	/// [`Reply::Paused`].
	RunCommit {
		/// Commit.
		allow: bool,
	},
	/// Ends the run between statements. → [`Reply::Paused`] with no step.
	RunStop,
	/// Runs a whole script (`run::batch`), setting an undo point
	/// first with `undo_point`. → [`Reply::Landed`] with the schema.
	Batch {
		/// The script.
		sql:        String,
		/// Whether it may be taken back.
		mode:       Batch,
		/// Set an undo point first, so Undo takes the script back.
		undo_point: bool,
	},
	/// Runs `sql` without a savepoint (`Conn::execute_clean`);
	/// refused on a read-only connection. → [`Reply::Landed`] with the
	/// schema.
	ExecClean {
		/// The statements.
		sql:    String,
		/// Whose SQL it is, for the log.
		source: crate::sqlite::conn::Source,
	},
	// Group 9: pragmas
	/// Sets each (name, value) on `main` in order. → [`Reply::Landed`]
	/// with the schema.
	SetPragmas {
		/// The pragmas.
		changes: Vec<(String, String)>,
	},
	// Group 10: tools
	/// Writes changes, then `VACUUM`s each schema. → [`Reply::Landed`] with
	/// the schema.
	Vacuum {
		/// The schemas.
		schemas: Vec<String>,
	},
	/// Loads the extension library at `path`. → [`Reply::Landed`] with the
	/// schema.
	LoadExtension {
		/// The library.
		path: PathBuf,
	},
	/// Writes changes, then attaches `path` as `alias`. →
	/// [`Reply::Landed`] with the schema.
	Attach {
		/// The database file.
		path:  PathBuf,
		/// Its name.
		alias: String,
	},
	/// Writes changes, then detaches `alias`. → [`Reply::Landed`] with the
	/// schema.
	Detach {
		/// Its name.
		alias: String,
	},
	/// Copies the database to `path` and continues there. →
	/// [`Reply::Landed`] with the schema.
	SaveAs {
		/// The new file.
		path: PathBuf,
	},
	// Group 11: project
	/// `project` as the XML of a project file at `path`, with what the
	/// connection holds (database, read-only, pragmas, attachments). →
	/// [`Reply::Text`].
	ProjectXml {
		/// The project.
		project: Box<Project>,
		/// The file it goes to (paths in it are relative to it).
		path:    PathBuf,
	},
	// Group 12: import
	/// The preview of `source` read with `opts`: its columns and first
	/// rows. → [`Reply::Csv`] with [`CsvReply::Preview`].
	CsvPreview {
		/// The CSV.
		source: import::Source,
		/// How to read it.
		opts:   ImportOptions,
	},
	/// Which of `sources` have columns named like `sources[selected]`'s
	/// (Match Similar). → [`Reply::Csv`] with [`CsvReply::Similar`].
	CsvSimilar {
		/// The files.
		sources:  Vec<import::Source>,
		/// How to read them.
		opts:     ImportOptions,
		/// The one the others are compared with.
		selected: usize,
	},
	/// How `source` goes into `table`, given the answers in `asked`. →
	/// [`Reply::Csv`] with [`CsvReply::Decided`].
	CsvDecide {
		/// The CSV.
		source: import::Source,
		/// How to read it.
		opts:   ImportOptions,
		/// The table it goes into.
		table:  String,
		/// The answers so far.
		asked:  import::Asked,
	},
	/// Imports `source` into `table` inside a savepoint, with
	/// [`Event::Progress`]; [`Engine::cancel`] stops it and takes its rows
	/// back. → [`Reply::Imported`].
	CsvImport {
		/// The CSV.
		source: import::Source,
		/// The table it goes into.
		table:  String,
		/// How to read it.
		opts:   ImportOptions,
	},
	/// Runs the SQL script from `source` in `mode` with foreign keys
	/// deferred, with [`Event::Progress`]; [`Engine::cancel`] stops it. →
	/// [`Reply::Imported`].
	SqlImport {
		/// The script.
		source: import::Source,
		/// Whether it may be taken back.
		mode:   Batch,
	},
	// Group 13: export
	/// Exports `given` in `format` to `dest`, with [`Event::Progress`];
	/// [`Engine::cancel`] stops it and writes nothing. →
	/// [`Reply::Exported`] with one entry.
	Export {
		/// What to export.
		given:  Given,
		/// The format.
		format: DataFormat,
		/// Where it goes.
		dest:   Dest,
	},
	/// Exports each table to its destination in `format`, with
	/// [`Event::Progress`]; a failure doesn't stop the others,
	/// [`Engine::cancel`] does. → [`Reply::Exported`], one entry per
	/// table until the stop.
	ExportTables {
		/// Each table and where it goes.
		files:  Vec<(ObjectId, Dest)>,
		/// The format.
		format: DataFormat,
	},
	/// Dumps tables as SQL to `dest`, with [`Event::Progress`];
	/// [`Engine::cancel`] stops it and writes nothing. →
	/// [`Reply::Exported`] with one entry.
	Dump {
		/// What to dump.
		options: DumpOptions,
		/// Where it goes.
		dest:    Dest,
	},
}

// Group 7: DDL and dialog transactions

/// The savepoints [`Op::Exec`] sets before it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Points {
	/// None.
	None,
	/// An undo point (Undo takes it back).
	Undo,
}

/// A flag Edit Table checks the data for before it goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataFlag {
	/// NOT NULL: no `NULL`s.
	NotNull,
	/// AUTOINCREMENT: only integers.
	AutoIncrement,
	/// UNIQUE: no duplicates.
	Unique,
}

/// Edit Table's Save ([`Op::TableCommit`]).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TableCommit {
	/// The table edited; `None`: Create Table.
	pub original:   Option<ObjectId>,
	/// The `CREATE TABLE` statement (Create Table runs it).
	pub create:     String,
	/// The schema it goes into.
	pub schema:     String,
	/// The table as edited.
	pub table:      Table,
	/// Old column → new column, for the rebuild.
	pub tracking:   Vec<Track>,
	/// Foreign keys were turned off for the dialog.
	pub fk_restore: bool,
}

/// What Edit Table's ops answer ([`Reply::Table`]).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum TableReply {
	/// [`Op::TableProbe`]: foreign keys are on; changes wait.
	Probed {
		/// Foreign keys are on.
		fk_on: bool,
		/// Changes wait for Write Changes.
		dirty: bool,
	},
	/// [`Op::TableBegin`].
	Begun {
		/// Why it couldn't start.
		failed:     Option<String>,
		/// The collations, sorted, with the empty one.
		collations: Vec<String>,
		/// The schema.
		schema:     Box<Schema>,
	},
	/// [`Op::DataCheck`]: the data allows the flag, or why not.
	Checked(Result<(), String>),
	/// [`Op::TableCommit`].
	Committed {
		/// The rebuild's leftovers (`None`: created), or the message.
		result:  Result<Option<Altered>, String>,
		/// The foreign key check's warning.
		warning: Option<String>,
	},
	/// [`Op::TableCancel`]: a warning to show, if any.
	Cancelled(Option<String>),
}

/// What an op produces.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Event {
	/// The op finished.
	Done(Box<Reply>),
	/// A long op (import, export) got `done` of `total` units (as
	/// `csv::Progress` counts them; `None`: unknown); sent when the
	/// permille changes.
	Progress {
		/// Units done.
		done:  u64,
		/// Units in all, when known.
		total: Option<u64>,
	},
	/// One Execute SQL statement ran without pausing the run (the run ops
	/// stream these before their [`Reply::Paused`]).
	Ran(Statement),
	/// The first rows of an [`Op::Page`] that asked for them ahead; its
	/// [`Reply::Paged`] holds the rest.
	Part(Box<Page>),
}

/// How an op ended.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Reply {
	/// [`Op::Open`]'s result.
	Opened(Result<Box<Opened>, String>),
	/// A lifecycle or status op's result.
	Landed(Landed),
	/// [`Op::Count`]'s result.
	Counted(Result<u64, Failed>),
	/// [`Op::Page`]'s result.
	Paged(Result<Page, Failed>),
	/// [`Op::Rows`]'s result.
	Rows(Result<Rows, String>),
	/// [`Op::Value`]'s result.
	Value(Result<Value, String>),
	/// [`Op::Pragmas`]' result.
	Values(Result<Vec<Value>, String>),
	/// A text result ([`Op::CheckFormat`], [`Op::Inserts`]).
	Text(Result<String, String>),
	/// [`Op::LoadCell`]'s result.
	Cell(Result<CellData, String>),
	/// [`Op::Databases`]' result.
	Databases(Result<Vec<(String, String)>, String>),
	/// [`Op::Verdicts`]' result.
	Verdicts(Vec<bool>),
	/// [`Op::Find`]'s result: the match (row, row value).
	Found(Result<Option<(usize, usize)>, String>),
	/// The run ops' result.
	Paused(Paused),
	// Group 6: record edits
	/// A record op's result: the rowid of the record it made, if any.
	Record(Result<Option<Value>, String>),
	// Group 7: DDL and dialog transactions
	/// An Edit Table op's result.
	Table(TableReply),
	// Group 12: import
	/// An Import CSV dialog question's answer.
	Csv(CsvReply),
	/// [`Op::CsvImport`]'s and [`Op::SqlImport`]'s result: `Err(None)`
	/// when it was stopped (nothing of it kept).
	Imported(Result<ImportOutcome, Option<String>>),
	// Group 13: export
	/// The export ops' result: rows written per file, in order (a dump
	/// counts none); `Err(None)` for the file a stop ended.
	Exported(Vec<Result<u64, Option<String>>>),
}

// Group 12: import

/// The answers to the Import CSV dialog's questions.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum CsvReply {
	/// [`Op::CsvPreview`]'s result.
	Preview(Result<Preview, String>),
	/// [`Op::CsvSimilar`]'s result: whether each file is similar.
	Similar(Vec<bool>),
	/// [`Op::CsvDecide`]'s result.
	Decided(Result<Decision, String>),
}

// Group 13: export

/// One result to export.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Given {
	/// A query, run again.
	Sql(String),
	/// Rows held (they can't be fetched again: `RETURNING` results).
	Rows {
		/// The columns' names.
		columns: Vec<String>,
		/// The rows.
		rows:    Vec<Vec<Value>>,
	},
}

/// Where export data goes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Dest {
	/// A file on the engine's host.
	File(PathBuf),
	/// The window, by transfer id: the host's daemon has the engine write a
	/// staged file and streams it back.
	Window(u64),
}

impl Dest {
	/// The file the engine writes; `Err` for a [`Self::Window`] its host
	/// didn't resolve to one.
	///
	/// # Errors
	/// For [`Self::Window`].
	pub fn path(&self) -> Result<&std::path::Path, String> {
		match self {
			Self::File(path) => Ok(path),
			Self::Window(_) => Err(stencil_i18n::tr!("export.unstaged").into_owned()),
		}
	}
}

/// Where an Execute SQL run paused.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Paused {
	/// The step it paused at: a statement returning rows (its first page
	/// is the view's to read) or failing, a commit question; `None` once
	/// the run ended. `Err`: the engine failed (no database, a savepoint
	/// SQLite refused) and the run ended.
	pub step:   Result<Option<Step>, String>,
	/// The connection's status after it.
	pub status: Status,
	/// The schema, once a run that changed it ended.
	pub schema: Option<Schema>,
}

/// An opened database.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Opened {
	/// The status.
	pub status:   Status,
	/// The schema.
	pub schema:   Schema,
	/// Problems that didn't stop the open (an extension that failed to
	/// load, the startup SQL failing, a project's attachment).
	pub warnings: Vec<String>,
	/// The project read with the database's columns, when one was applied.
	pub project:  Option<Project>,
	/// A large data file opened on its leading rows and is being read
	/// whole: [`Op::Loaded`] answers once it is.
	#[serde(default)]
	pub loading:  bool,
}

/// A job's result as a view applies it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Landed {
	/// A detail for the job's toast, or SQLite's message.
	pub result: Result<String, String>,
	/// The connection's status after it.
	pub status: Status,
	/// The schema after it, when read again.
	pub schema: Option<Schema>,
}

/// What the connection reports after each job.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
	/// Edits wait for Write Changes.
	pub dirty:      bool,
	/// Undo has a change to go back.
	pub can_undo:   bool,
	/// Opened read-only (asked for, or a file the engine can't write).
	pub read_only:  bool,
	/// An in-memory database.
	pub memory:     bool,
	/// A data file (Parquet, CSV) opened as its one read-only table, with
	/// no structure to edit ([`crate::sqlite::conn::Conn::data_file`]).
	/// Missing from older engines' replies: `false`.
	#[serde(default)]
	pub data_file:  bool,
	/// The database's text encoding (`UTF-8`, …).
	pub encoding:   String,
	/// The live values of the pragmas a project stores (DB4S counts a
	/// change to them as a project change).
	pub pragmas:    Pragmas,
	/// The attached databases, as a project stores them.
	pub attached:   Vec<Attached>,
	/// Collations the database asked for that SQLite doesn't know and the
	/// user hasn't allowed yet (DB4S's "Collation needed! Proceed?").
	pub collations: Vec<String>,
}

/// Why a paged read brought nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Failed {
	/// A newer start of its model made it pointless.
	Stale,
	/// SQLite's message.
	Sql(String),
}

/// Rows of a paged query.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Page {
	/// Its first row.
	pub start:     u64,
	/// The columns.
	pub columns:   Vec<String>,
	/// Their declared types.
	pub decltypes: Vec<Option<String>>,
	/// The rows.
	pub rows:      Vec<Vec<Value>>,
	/// The data ended inside this page (a page cut short by
	/// [`PageCaps::bytes`] has more).
	pub end:       bool,
	/// Cells sent shortened: (row in page, value in row, full byte length).
	pub cut:       Vec<(u32, u32, u64)>,
	/// Thumbnails of image blobs, by key.
	pub thumbs:    Vec<(u64, Thumb)>,
	/// The cells showing them: (row in page, value in row, key).
	pub thumb_of:  Vec<(u32, u32, u64)>,
}

/// A decoded thumbnail (premultiplied RGBA8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thumb {
	/// Width in px.
	pub width:  u32,
	/// Height in px.
	pub height: u32,
	/// Pixels.
	#[serde(serialize_with = "base64_bytes", deserialize_with = "bytes_base64")]
	pub bytes:  Vec<u8>,
}

/// Bytes as base64 text.
fn base64_bytes<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
	serializer.serialize_str(&STANDARD.encode(bytes))
}

/// Bytes from base64 text.
fn bytes_base64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
	let text = String::deserialize(deserializer)?;
	STANDARD.decode(text).map_err(serde::de::Error::custom)
}

/// How much one page may carry (an engine across a link sends less).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageCaps {
	/// Bytes of cell data per page at most (the page ends early).
	pub bytes:      Option<usize>,
	/// Bytes per text or blob cell at most (longer ones are cut).
	pub cell_bytes: Option<usize>,
}

/// A cell read by [`Op::LoadCell`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CellData {
	/// Its value.
	pub value: Value,
	/// Rows before its row (its row in the unsorted table).
	pub row:   u64,
}

/// The engine a view drives: in process, or a daemon session.
pub trait Engine {
	/// Queues `op` after the ops before it; its events come under the
	/// returned ticket.
	fn submit(&self, op: Op) -> Ticket;
	/// The events since the last drain, oldest first.
	fn drain(&self) -> Vec<(Ticket, Event)>;
	/// Interrupts the statement running now (and an Execute SQL run before
	/// its next statement); ops queued after it still run.
	fn interrupt(&self);
	/// Gives up on `ticket` (its op stops at its next check).
	fn cancel(&self, ticket: Ticket);
	/// [`Op::Page`] and [`Op::Count`] ops of `model` older than
	/// `generation` are skipped.
	fn stale(&self, model: u32, generation: u64);
	/// The statement log.
	fn log(&self) -> &Log;
	/// Rows per page this engine wants for `preferred` (the preference).
	fn chunk(&self, preferred: usize) -> usize;
	/// Whether ops are queued or running.
	fn busy(&self) -> bool;
}

impl Op {
	/// Whether this op may change the database, or reports what others
	/// changed ([`Self::Refresh`]): until its reply nobody knows what closing
	/// the connection loses.
	pub const fn may_change(&self) -> bool {
		!matches!(
			self,
			Self::Open { .. }
				| Self::Close
				| Self::Configure { .. }
				| Self::Loaded
				| Self::AllowCollation(_)
				| Self::Count { .. }
				| Self::Page { .. }
				| Self::Value { .. }
				| Self::Rows { .. }
				| Self::LoadCell { .. }
				| Self::Databases
				| Self::Pragmas { .. }
				| Self::CheckFormat { .. }
				| Self::Verdicts { .. }
				| Self::Find { .. }
				| Self::Inserts { .. }
				| Self::TableProbe
				| Self::DataCheck { .. }
				| Self::ProjectXml { .. }
				| Self::CsvPreview { .. }
				| Self::CsvSimilar { .. }
				| Self::CsvDecide { .. }
				| Self::Export { .. }
				| Self::ExportTables { .. }
				| Self::Dump { .. }
		)
	}

	/// The reply this op gets when it fails as a whole with `why` before
	/// the engine ran it (a host out of reach, a reply too large to send);
	/// `status` stands for the connection's.
	pub fn failed(&self, why: String, status: Status) -> Reply {
		match self {
			Self::Open { .. } => Reply::Opened(Err(why)),
			Self::Count { .. } => Reply::Counted(Err(Failed::Sql(why))),
			Self::Page { .. } => Reply::Paged(Err(Failed::Sql(why))),
			Self::Value { .. } => Reply::Value(Err(why)),
			Self::Rows { .. } => Reply::Rows(Err(why)),
			Self::LoadCell { .. } => Reply::Cell(Err(why)),
			Self::Databases => Reply::Databases(Err(why)),
			Self::Pragmas { .. } => Reply::Values(Err(why)),
			Self::CheckFormat { .. } | Self::Inserts { .. } | Self::ProjectXml { .. } => {
				Reply::Text(Err(why))
			},
			Self::Verdicts { .. } => Reply::Verdicts(Vec::new()),
			Self::Find { .. } => Reply::Found(Err(why)),
			Self::AddRecord { .. } | Self::DeleteRecords { .. } | Self::DuplicateRecords { .. } => {
				Reply::Record(Err(why))
			},
			Self::TableProbe => Reply::Table(TableReply::Probed { fk_on: false, dirty: status.dirty }),
			Self::TableBegin { .. } => Reply::Table(TableReply::Begun {
				failed:     Some(why),
				collations: Vec::new(),
				schema:     Box::default(),
			}),
			Self::DataCheck { .. } => Reply::Table(TableReply::Checked(Err(why))),
			Self::TableCommit(_) => {
				Reply::Table(TableReply::Committed { result: Err(why), warning: None })
			},
			Self::TableCancel { .. } => Reply::Table(TableReply::Cancelled(Some(why))),
			Self::RunStart { .. } | Self::RunContinue | Self::RunCommit { .. } | Self::RunStop => {
				Reply::Paused(Paused { step: Err(why), status, schema: None })
			},
			Self::CsvPreview { .. } => Reply::Csv(CsvReply::Preview(Err(why))),
			Self::CsvSimilar { .. } => Reply::Csv(CsvReply::Similar(Vec::new())),
			Self::CsvDecide { .. } => Reply::Csv(CsvReply::Decided(Err(why))),
			Self::CsvImport { .. } | Self::SqlImport { .. } => Reply::Imported(Err(Some(why))),
			Self::Export { .. } | Self::Dump { .. } => Reply::Exported(vec![Err(Some(why))]),
			Self::ExportTables { files, .. } => {
				Reply::Exported(files.iter().map(|_| Err(Some(why.clone()))).collect())
			},
			Self::Close
			| Self::Configure { .. }
			| Self::Refresh { .. }
			| Self::Loaded
			| Self::Write
			| Self::Revert
			| Self::Undo
			| Self::AllowCollation(_)
			| Self::ReplaceAll { .. }
			| Self::SetCells { .. }
			| Self::Insert { .. }
			| Self::Exec { .. }
			| Self::Drop { .. }
			| Self::Savepoint { .. }
			| Self::IndexSave { .. }
			| Self::RevertTo { .. }
			| Self::Batch { .. }
			| Self::ExecClean { .. }
			| Self::SetPragmas { .. }
			| Self::Vacuum { .. }
			| Self::LoadExtension { .. }
			| Self::Attach { .. }
			| Self::Detach { .. }
			| Self::SaveAs { .. } => Reply::Landed(Landed { result: Err(why), status, schema: None }),
		}
	}
}
