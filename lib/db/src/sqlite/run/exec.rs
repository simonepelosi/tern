//! Running scripts on a connection (native only).

use std::{
	ffi::CString,
	ops::Range,
	sync::LazyLock,
	time::{Duration, Instant},
};

use super::{Batch, Outcome, Progress, Statement, Step};
use crate::sqlite::{
	Error, Result,
	conn::{Conn, RESTOREPOINT, Rows, Source, UNDOPOINT, generate_savepoint_name},
	lexer::{self, Kind, StatementKind},
};

/// SQL text and where its statements may end.
#[derive(Debug)]
struct Script {
	/// The text.
	text:       String,
	/// Byte offsets of the semicolons outside strings and comments: the
	/// candidate statement ends.
	semicolons: Vec<usize>,
}

impl Script {
	/// `text`, its semicolons found.
	fn new(text: String) -> Self {
		let semicolons = lexer::lex(&text)
			.filter(|t| t.kind == Kind::Semi)
			.map(|t| t.span.start)
			.collect();
		Self { text, semicolons }
	}

	/// The end of the statement starting at `from`: just after the first
	/// semicolon that completes it (`sqlite3_complete`, so trigger bodies
	/// stay whole), else the end of the text.
	fn statement_end(&self, from: usize) -> usize {
		let first = self.semicolons.partition_point(|&s| s < from);
		for &semi in &self.semicolons[first..] {
			if complete(&self.text[from..=semi]) {
				return semi + 1;
			}
		}
		self.text.len()
	}
}

/// A script being executed.
#[derive(Debug)]
pub struct Run {
	/// The editor buffer (cut at the selection's end for selections), with
	/// a leading `BEGIN TRANSACTION;` and a trailing `COMMIT;` blanked out.
	script:            Script,
	/// Where the next statement starts.
	pos:               usize,
	/// The run ends once a statement ends at or after this.
	end:               usize,
	/// Whether the database had changes before the run.
	was_dirty:         bool,
	/// Whether this run set its savepoints.
	savepoint_created: bool,
	/// Whether a statement may have changed data.
	modified:          bool,
	/// Whether a statement changed the schema.
	structure_changed: bool,
	/// The statement start the user allowed to commit.
	commit_allowed:    Option<usize>,
	/// Whether the run is over.
	done:              bool,
}

/// A leading `BEGIN TRANSACTION;`, which DB4S blanks out.
static LEADING_BEGIN: LazyLock<regex::Regex> =
	LazyLock::new(|| regex::Regex::new(r"(?i)\A\s*(BEGIN TRANSACTION;)").expect("valid regex"));

/// A trailing `COMMIT;`, which DB4S blanks out.
static TRAILING_COMMIT: LazyLock<regex::Regex> =
	LazyLock::new(|| regex::Regex::new(r"(?i)(COMMIT;)\s*\z").expect("valid regex"));

/// `text` with capture group 1 of `regex` (if it matches) replaced by as
/// many spaces, so byte offsets stay put.
fn blank(text: &mut String, regex: &regex::Regex) {
	if let Some(group) = regex.captures(text).and_then(|c| c.get(1)) {
		let range = group.range();
		text.replace_range(range.clone(), &" ".repeat(range.len()));
	}
}

impl Run {
	/// Executes the whole buffer `text` (Execute all).
	pub fn all(conn: &Conn, text: &str) -> Self {
		Self::new(conn, text.to_owned(), 0, text.len())
	}

	/// Executes the selected bytes `range` of `text` (Execute selection):
	/// nothing after the selection runs, offsets stay those of `text`.
	pub fn selection(conn: &Conn, text: &str, range: Range<usize>) -> Self {
		// Only execute complete characters inside the selection.
		let end = text.floor_char_boundary(range.end);
		let start = text.ceil_char_boundary(range.start).min(end);
		Self::new(conn, text[..end].to_owned(), start, end)
	}

	/// Executes the line holding byte `cursor` of `text` (Execute current
	/// line): from just after the last `;` before the line (or the start
	/// of the buffer) to the line's end; a statement running past the line
	/// still runs to its end.
	pub fn line(conn: &Conn, text: &str, cursor: usize) -> Self {
		let cursor = text.floor_char_boundary(cursor);
		let line_start = text[..cursor].rfind('\n').map_or_default(|i| i + 1);
		let line_end = text[cursor..].find('\n').map_or(text.len(), |i| cursor + i);
		let line_end = if text[..line_end].ends_with('\r') {
			line_end - 1
		} else {
			line_end
		};
		let from = text[..line_start].rfind(';').map_or_default(|i| i + 1);
		Self::new(conn, text.to_owned(), from, line_end)
	}

	/// A run of `text` from byte `from` until a statement ends at or after
	/// `to` (DB4S `RunSql`'s constructor).
	fn new(conn: &Conn, mut text: String, from: usize, to: usize) -> Self {
		let range = text.get(from..to).unwrap_or("").trim();
		let nothing = from >= to
			|| range.is_empty()
			|| range == ";"
			|| text.trim().is_empty()
			|| text.trim() == ";";
		blank(&mut text, &LEADING_BEGIN);
		blank(&mut text, &TRAILING_COMMIT);
		Self {
			script:            Script::new(text),
			pos:               from,
			end:               to,
			was_dirty:         conn.dirty(),
			savepoint_created: false,
			modified:          false,
			structure_changed: false,
			commit_allowed:    None,
			done:              nothing,
		}
	}

	/// Whether the run is over.
	pub const fn done(&self) -> bool {
		self.done
	}

	/// Whether a statement of the run changed the schema.
	pub const fn structure_changed(&self) -> bool {
		self.structure_changed
	}

	/// Lets the statement [`Step::NeedsCommit`] stopped at commit the
	/// outstanding changes; the next [`Run::step`] commits and runs it.
	pub const fn allow_commit(&mut self) {
		self.commit_allowed = Some(self.pos);
	}

	/// Refuses the commit [`Step::NeedsCommit`] asked for: the run ends
	/// with that statement failing "Execution aborted by user", its keyword
	/// marked.
	pub fn refuse_commit(&mut self, conn: &mut Conn) -> Result<Statement> {
		let pending = &self.script.text[self.pos..];
		let token = lexer::lex(pending)
			.find(|t| !t.is_trivia())
			.ok_or(Error::Interrupted)?;
		let keyword = self.pos + token.span.start..self.pos + token.span.end;
		let sql = token.text(pending);
		let statement = Statement {
			line:              self.line_of(keyword.start),
			sql:               sql.to_owned(),
			kind:              lexer::statement_kind(sql),
			outcome:           Outcome::Error {
				message: stencil_i18n::tr!("run.aborted").into_owned(),
				offset:  None,
			},
			elapsed:           Duration::ZERO,
			structure_changed: self.structure_changed,
			range:             keyword,
		};
		self.finish(conn)?;
		Ok(statement)
	}

	/// Stops the run between statements (the Stop button while the grid
	/// pages a result); rereads the schema if the run changed it.
	pub fn stop(&mut self, conn: &mut Conn) -> Result<()> {
		if self.done {
			return Ok(());
		}
		self.finish(conn)
	}

	/// Ends the run.
	fn finish(&mut self, conn: &mut Conn) -> Result<()> {
		tracing::debug!(
			modified = self.modified,
			structure_changed = self.structure_changed,
			"sql run finished"
		);
		self.done = true;
		if self.structure_changed {
			conn.reload_schema()?;
		}
		Ok(())
	}

	/// The range `from..to` without surrounding whitespace, and its text.
	fn trimmed(&self, from: usize, to: usize) -> (Range<usize>, String) {
		let chunk = &self.script.text[from..to];
		let start = from + (chunk.len() - chunk.trim_start().len());
		let end = from + chunk.trim_end().len();
		let end = end.max(start);
		(start..end, self.script.text[start..end].to_owned())
	}

	/// The 1-based line of byte `at`.
	fn line_of(&self, at: usize) -> usize {
		self.script.text[..at]
			.bytes()
			.filter(|&b| b == b'\n')
			.count()
			+ 1
	}

	/// Runs the next statement (DB4S `RunSql::executeNextStatement`):
	/// `None` once the run is over. Errors are engine failures (no
	/// database, a savepoint SQLite refused); a failing statement is an
	/// [`Outcome::Error`] and ends the run.
	pub fn step(&mut self, conn: &mut Conn) -> Result<Option<Step>> {
		loop {
			if self.done {
				return Ok(None);
			}
			if self.pos >= self.script.text.len() {
				self.finish(conn)?;
				return Ok(None);
			}
			let start = self.pos;
			let stmt_end = self.script.statement_end(start);
			let chunk = &self.script.text[start..stmt_end];
			if is_blank(chunk) {
				self.pos = stmt_end;
				if self.pos >= self.end {
					self.finish(conn)?;
					return Ok(None);
				}
				continue;
			}
			return self.execute(conn, start, stmt_end).map(Some);
		}
	}

	/// Runs the statement `start..stmt_end`.
	fn execute(&mut self, conn: &mut Conn, start: usize, stmt_end: usize) -> Result<Step> {
		let _span = tracing::debug_span!("sqlite_statement").entered();
		let began = Instant::now();
		let (range, sql) = self.trimmed(start, stmt_end);
		let kind = lexer::statement_kind(&sql);
		if matches!(
			kind,
			StatementKind::Alter
				| StatementKind::Create
				| StatementKind::Drop
				| StatementKind::Rollback
				| StatementKind::Attach
				| StatementKind::Detach
				| StatementKind::Analyze
		) {
			self.structure_changed = true;
		}
		let mut statement = Statement {
			line: self.line_of(range.start),
			range: range.clone(),
			sql,
			kind,
			outcome: Outcome::Ok,
			elapsed: Duration::ZERO,
			structure_changed: self.structure_changed,
		};

		// A statement SQLite can't prepare fails before any savepoint.
		let prepared = conn
			.raw()?
			.prepare(&self.script.text[start..stmt_end])
			.map(drop);
		let outcome = if let Err(error) = prepared {
			failure(&error, start)
		} else {
			// Only pragma assignments and VACUUM commit first (DB4S
			// `RunSql`); ATTACH and DETACH run in the transaction like any
			// statement, their savepoint released below when unneeded.
			let lower = statement.sql.to_ascii_lowercase();
			let outside_transaction = (kind == StatementKind::Pragma
				&& statement.sql.contains('=')
				&& !lower.contains("defer_foreign_keys"))
				|| kind == StatementKind::Vacuum;
			if outside_transaction {
				if conn.dirty() {
					if self.commit_allowed != Some(start) {
						return Ok(Step::NeedsCommit { at: range });
					}
					conn.release_all()?;
					self.savepoint_created = false;
				}
			} else if !self.savepoint_created && !conn.read_only() {
				conn.set_undo_savepoint()?;
				conn.set_savepoint(RESTOREPOINT)?;
				self.savepoint_created = true;
			}
			self.commit_allowed = None;
			self.run_prepared(conn, start, stmt_end, kind)
		};
		statement.elapsed = began.elapsed();
		statement.outcome = outcome;

		conn.sync_transaction();
		if !conn.dirty() {
			self.savepoint_created = false;
		}
		// Savepoints a statement turned out not to need are released now,
		// so they can't make a later DETACH fail.
		if !self.modified && !self.was_dirty && self.savepoint_created {
			conn.release_savepoint(RESTOREPOINT)?;
			conn.release_savepoint(UNDOPOINT)?;
			self.savepoint_created = false;
		}
		if !statement.ok() {
			self.finish(conn)?;
			return Ok(Step::Statement(statement));
		}
		self.pos = stmt_end;
		if self.pos >= self.end {
			self.finish(conn)?;
		}
		Ok(Step::Statement(statement))
	}

	/// Steps the prepared statement as DB4S does: one returning rows is
	/// left to the grid unless it writes; anything else runs.
	fn run_prepared(
		&mut self,
		conn: &Conn,
		start: usize,
		stmt_end: usize,
		kind: StatementKind,
	) -> Outcome {
		let result = (|| -> rusqlite::Result<Outcome> {
			let db = conn.raw().map_err(|_| rusqlite::Error::InvalidQuery)?;
			let sql = &self.script.text[start..stmt_end];
			let mut stmt = db.prepare(sql)?;
			let dml =
				matches!(kind, StatementKind::Insert | StatementKind::Update | StatementKind::Delete);
			if kind != StatementKind::Alter && stmt.column_count() > 0 {
				if stmt.readonly() {
					return Ok(Outcome::Rows { sql: self.trimmed(start, stmt_end).1 });
				}
				// It writes: run it once here rather than in the grid.
				let columns: Vec<String> = stmt.column_names().map(str::to_owned).collect();
				let decltypes = stmt
					.columns()
					.map(|c| c.decl_type().map(str::to_owned))
					.collect();
				let mut rows = Rows { columns, decltypes, rows: Vec::new() };
				let width = rows.columns.len();
				let mut query = stmt.raw_query();
				while let Some(row) = query.next()? {
					let mut cells = Vec::with_capacity(width);
					for i in 0..width {
						cells.push(crate::sqlite::Value::from_ref(row.get_ref(i)?, None));
					}
					rows.rows.push(cells);
				}
				if dml {
					self.modified = true;
				}
				return Ok(Outcome::Returned { rows });
			}
			let returned = stmt.raw_query().next()?.is_some();
			drop(stmt);
			if matches!(kind, StatementKind::Select | StatementKind::Pragma) && !returned {
				return Ok(Outcome::Returned { rows: Rows::default() });
			}
			if !matches!(kind, StatementKind::Attach | StatementKind::Detach) {
				self.modified = true;
			}
			Ok(if dml {
				Outcome::Changed { rows_affected: db.changes() }
			} else {
				Outcome::Ok
			})
		})();
		result.unwrap_or_else(|error| failure(&error, start))
	}
}

/// The outcome of a statement SQLite refused, its error offset moved into
/// the buffer.
fn failure(error: &rusqlite::Error, start: usize) -> Outcome {
	if error.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) {
		return Outcome::Interrupted;
	}
	let (message, offset) = sqlite_message(error);
	Outcome::Error { message, offset: offset.map(|o| start + o) }
}

/// SQLite's own words for `error` (`sqlite3_errmsg`) and the byte offset
/// it reported, if any.
fn sqlite_message(error: &rusqlite::Error) -> (String, Option<usize>) {
	match error {
		rusqlite::Error::SqlInputError { msg, offset, .. } => {
			(msg.clone(), usize::try_from(*offset).ok())
		},
		rusqlite::Error::SqliteFailure(_, Some(msg)) => (msg.clone(), None),
		other => (other.to_string(), None),
	}
}

/// Whether `chunk` holds no statement: only whitespace, comments and
/// semicolons (SQLite prepares nothing from it).
fn is_blank(chunk: &str) -> bool {
	lexer::lex(chunk).all(|t| t.is_trivia() || t.kind == Kind::Semi)
}

/// Whether `sql` ends a complete statement (`sqlite3_complete`).
fn complete(sql: &str) -> bool {
	let Ok(text) = CString::new(sql) else {
		return false;
	};
	// SAFETY: `text` is a valid NUL-terminated string that outlives the
	// call; `sqlite3_complete` only reads it.
	unsafe { rusqlite::ffi::sqlite3_complete(text.as_ptr()) != 0 }
}
/// Runs a whole script (DB4S `executeMultiSQL`).
///
/// Statement by statement, skipping the script's own `BEGIN`/`COMMIT`/`END`
/// (they open this run's savepoint instead), stopping at the first error with
/// "Error in statement #N: <message>.\nAborting execution[ and rolling back]."
/// and rolling back when revertible. `progress` gets called between
/// statements; returning false cancels (`Error::Interrupted`). The schema
/// is reread if the script changed it.
pub fn batch(
	conn: &mut Conn,
	sql: &str,
	mode: Batch,
	progress: &mut dyn FnMut(Progress) -> bool,
) -> Result<()> {
	let _span = tracing::debug_span!("sqlite_batch", bytes = sql.len()).entered();
	conn.log().push(Source::App, sql);
	let script = Script::new(sql.to_owned());
	let text = script.text.as_str();
	let mut savepoint: Option<String> = None;
	let mut dirty = false;
	let open_savepoint =
		|conn: &mut Conn, savepoint: &mut Option<String>, dirty: &mut bool| -> Result<()> {
			if savepoint.is_none() {
				let name = generate_savepoint_name("execmultisql");
				match conn.set_savepoint(&name) {
					Ok(()) => *savepoint = Some(name),
					Err(Error::ReadOnly) => {},
					Err(error) => return Err(error),
				}
				*dirty = true;
			}
			Ok(())
		};
	if mode == Batch::Revertible {
		open_savepoint(conn, &mut savepoint, &mut dirty)?;
	}
	let mut pos = 0;
	let mut number = 0usize;
	let mut structure_changed = false;
	while pos < text.len() {
		number += 1;
		if !progress(Progress { done: pos, total: text.len() }) {
			return Err(Error::Interrupted);
		}
		let end = script.statement_end(pos);
		let chunk = &text[pos..end];
		pos = end;
		if is_blank(chunk) {
			continue;
		}
		let keyword = lexer::first_keyword(chunk);
		if matches!(keyword.as_deref(), Some("BEGIN" | "COMMIT" | "END")) {
			open_savepoint(conn, &mut savepoint, &mut dirty)?;
			continue;
		}
		structure_changed |=
			matches!(keyword.as_deref(), Some("ALTER" | "CREATE" | "DROP" | "ROLLBACK"));
		let result = conn
			.raw()?
			.prepare(chunk)
			.and_then(|mut stmt| stmt.raw_query().next().map(drop));
		if let Err(error) = result {
			let message = stencil_i18n::tr!(
				"run.statement_failure",
				number = number,
				error = sqlite_message(&error).0,
				dirty = dirty
			);
			if let Some(name) = &savepoint {
				conn.revert_to_savepoint(name)?;
			}
			return Err(Error::Message(message));
		}
	}
	conn.sync_transaction();
	if structure_changed {
		conn.reload_schema()?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use crate::sqlite::{
		Value,
		conn::{Conn, OpenOptions, Source, Target},
		lexer::StatementKind,
		run::{Batch, Outcome, Run, Scope, Statement, Step, batch, finished_text},
	};

	fn memory(sql: &str) -> Conn {
		let mut conn = Conn::new();
		conn.open(Target::Memory, &OpenOptions::default()).unwrap();
		if !sql.is_empty() {
			conn.execute_clean(sql, Source::App).unwrap();
		}
		conn
	}

	/// Steps `run` to its end, collecting statements (panics on a commit
	/// question).
	fn all(conn: &mut Conn, make: impl FnOnce(&Conn) -> Run) -> Vec<Statement> {
		let mut run = make(conn);
		let mut out = Vec::new();
		while let Some(step) = run.step(conn).unwrap() {
			match step {
				Step::Statement(s) => out.push(s),
				Step::NeedsCommit { .. } => panic!("unexpected commit question"),
			}
		}
		out
	}

	fn count(conn: &Conn, sql: &str) -> i64 {
		match conn.query_value(sql).unwrap() {
			Value::Integer(i) => i,
			other => panic!("{other:?}"),
		}
	}

	#[test]
	fn scripts_stop_at_the_first_error_with_its_position() {
		let mut conn = memory("CREATE TABLE t(v);");
		let text = "INSERT INTO t VALUES (1);\n-- note\nSELECT * FROM t;\nINSERT INTO t VALUES \
		            (nowhere);\nINSERT INTO t VALUES (3);";
		let done = all(&mut conn, |c| Run::all(c, text));
		assert_eq!(done.len(), 3);
		assert_eq!(done[0].outcome, Outcome::Changed { rows_affected: 1 });
		assert_eq!(
			done[0].status(None, Duration::ZERO),
			format!(
				"query executed successfully. Took {}ms, 1 rows affected",
				done[0].elapsed.as_millis()
			)
		);
		assert_eq!(done[1].outcome, Outcome::Rows { sql: String::from("-- note\nSELECT * FROM t;") });
		assert_eq!(done[1].kind, StatementKind::Select);
		let Outcome::Error { message, offset } = &done[2].outcome else {
			panic!("{:?}", done[2].outcome)
		};
		assert_eq!(message, "no such column: nowhere");
		assert_eq!(&text[offset.unwrap()..offset.unwrap() + 7], "nowhere");
		assert_eq!(done[2].line, 4);
		assert_eq!(&text[done[2].range.clone()], "INSERT INTO t VALUES (nowhere);");
		assert_eq!(
			done[2].result_text(&done[2].status(None, Duration::ZERO)),
			"Result: no such column: nowhere\nAt line 4:\nINSERT INTO t VALUES (nowhere);"
		);
		assert!(
			finished_text(&done[2], "x").starts_with("Execution finished with errors.\nResult: x")
		);
		assert_eq!(count(&conn, "SELECT count(*) FROM t"), 1);
		assert!(conn.dirty());
		conn.undo().unwrap();
		assert_eq!(count(&conn, "SELECT count(*) FROM t"), 0);
		assert!(!conn.dirty());
	}

	#[test]
	fn reading_statements_leave_nothing_to_write() {
		let mut conn = memory("CREATE TABLE t(v); INSERT INTO t VALUES (1);");
		let done = all(&mut conn, |c| Run::all(c, "SELECT * FROM t; PRAGMA table_info(t);"));
		assert_eq!(done.len(), 2);
		assert!(!conn.dirty());
		assert_eq!(
			finished_text(&done[1], "1 rows returned in 0ms"),
			"Execution finished without errors.\nResult: 1 rows returned in 0ms\nAt line 1:\nPRAGMA \
			 table_info(t);"
		);
	}

	#[test]
	fn a_wrapping_transaction_is_blanked_and_inner_commits_end_the_savepoints() {
		let mut conn = memory("CREATE TABLE t(v);");
		let done = all(&mut conn, |c| {
			Run::all(c, "BEGIN TRANSACTION;\nINSERT INTO t VALUES (1);\nCOMMIT;\n")
		});
		assert_eq!(done.len(), 1);
		assert!(conn.dirty());
		conn.revert_all().unwrap();
		assert_eq!(count(&conn, "SELECT count(*) FROM t"), 0);

		let done = all(&mut conn, |c| {
			Run::all(c, "INSERT INTO t VALUES (1); COMMIT; INSERT INTO t VALUES (2);")
		});
		assert_eq!(done.len(), 3);
		assert!(done.iter().all(Statement::ok));
		conn.revert_all().unwrap();
		assert_eq!(count(&conn, "SELECT count(*) FROM t"), 1);

		let done = all(&mut conn, |c| Run::all(c, "BEGIN; INSERT INTO t VALUES (3);"));
		assert!(
			matches!(&done[0].outcome, Outcome::Error { message, .. } if message.contains("within a transaction"))
		);
	}

	#[test]
	fn pragma_assignments_ask_before_committing() {
		let mut conn = memory("CREATE TABLE t(v);");
		conn
			.execute("INSERT INTO t VALUES (1)", Source::App)
			.unwrap();
		let text = "SELECT 1;\nPRAGMA user_version = 3;\nSELECT 2;";
		let mut run = Run::all(&conn, text);
		assert!(matches!(run.step(&mut conn).unwrap(), Some(Step::Statement(_))));
		let Some(Step::NeedsCommit { at }) = run.step(&mut conn).unwrap() else {
			panic!("no question")
		};
		assert_eq!(&text[at], "PRAGMA user_version = 3;");
		let refused = run.refuse_commit(&mut conn).unwrap();
		assert_eq!(refused.status(None, Duration::ZERO), "Execution aborted by user");
		assert_eq!(refused.sql, "PRAGMA");
		assert!(run.step(&mut conn).unwrap().is_none());
		assert!(conn.dirty());

		let mut run = Run::all(&conn, text);
		run.step(&mut conn).unwrap();
		assert!(matches!(run.step(&mut conn).unwrap(), Some(Step::NeedsCommit { .. })));
		run.allow_commit();
		let Some(Step::Statement(set)) = run.step(&mut conn).unwrap() else {
			panic!()
		};
		assert!(set.ok(), "{set:?}");
		assert!(!conn.dirty());
		assert_eq!(conn.pragma("main", "user_version").unwrap(), Value::Integer(3));
		assert!(matches!(run.step(&mut conn).unwrap(), Some(Step::Statement(_))));
		assert!(run.step(&mut conn).unwrap().is_none());
	}

	#[test]
	fn declining_a_commit_marks_the_keyword_after_unicode_comments() {
		let mut conn = memory("CREATE TABLE t(v);");
		conn
			.execute("INSERT INTO t VALUES (1)", Source::App)
			.unwrap();
		for (sql, keyword, kind) in [
			("VaCuUm;", "VaCuUm", StatementKind::Vacuum),
			("pragma user_version = 3;", "pragma", StatementKind::Pragma),
		] {
			let text = format!("SELECT 1;\n/*ab€*/ -- résumé\n  {sql}");
			let mut run = Run::all(&conn, &text);
			assert!(matches!(run.step(&mut conn).unwrap(), Some(Step::Statement(_))));
			assert!(matches!(run.step(&mut conn).unwrap(), Some(Step::NeedsCommit { .. })));
			let refused = run.refuse_commit(&mut conn).unwrap();
			assert_eq!((refused.line, refused.kind), (3, kind));
			assert_eq!(&text[refused.range], keyword);
			assert_eq!(refused.sql, keyword);
			assert!(run.done() && conn.dirty());
		}
	}

	#[test]
	fn defer_foreign_keys_runs_inside_the_transaction() {
		let mut conn = memory("CREATE TABLE t(v);");
		conn
			.execute("INSERT INTO t VALUES (1)", Source::App)
			.unwrap();
		let done = all(&mut conn, |c| Run::all(c, "PRAGMA defer_foreign_keys = 1;"));
		assert!(done[0].ok());
		assert!(conn.dirty());
	}

	#[test]
	fn attach_and_detach_work_after_a_select() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("o.db");
		rusqlite::Connection::open(&path)
			.unwrap()
			.execute_batch("CREATE TABLE xy(a);")
			.unwrap();
		let mut conn = memory("");
		let text = format!("ATTACH '{}' AS db2;\nSELECT * FROM db2.xy;\nDETACH db2;", path.display());
		let done = all(&mut conn, |c| Run::all(c, &text));
		assert!(done.iter().all(Statement::ok), "{done:?}");
		assert!(done[0].structure_changed);
		assert!(!conn.dirty());
		assert!(conn.schema().objects("db2").is_none());
	}

	#[test]
	fn attach_and_detach_keep_outstanding_changes() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("kept.db");
		rusqlite::Connection::open(&path)
			.unwrap()
			.execute_batch("CREATE TABLE elsewhere(a);")
			.unwrap();
		let mut conn = memory("CREATE TABLE t(v);");
		conn
			.execute("INSERT INTO t VALUES (1)", Source::App)
			.unwrap();
		let text = format!("ATTACH '{}' AS aux;\nDETACH aux;", path.display());
		let done = all(&mut conn, |c| Run::all(c, &text));
		assert!(done.iter().all(Statement::ok), "{done:?}");
		assert!(conn.dirty() && conn.can_undo());
		conn.revert_all().unwrap();
		assert_eq!(count(&conn, "SELECT count(*) FROM t"), 0);
	}

	#[test]
	fn structure_changes_reload_the_schema_when_the_run_ends() {
		let mut conn = memory("");
		let done = all(&mut conn, |c| Run::all(c, "CREATE TABLE a(x); CREATE TABLE b(y);"));
		assert!(done[1].structure_changed);
		assert!(
			conn
				.schema()
				.table(&crate::sqlite::ObjectId::main("b"))
				.is_some()
		);
	}

	#[test]
	fn returning_statements_run_once_here() {
		let mut conn = memory("CREATE TABLE t(id INTEGER PRIMARY KEY, v);");
		let done =
			all(&mut conn, |c| Run::all(c, "INSERT INTO t(v) VALUES ('a'), ('b') RETURNING id;"));
		let Outcome::Returned { rows } = &done[0].outcome else {
			panic!("{:?}", done[0].outcome)
		};
		assert_eq!(rows.rows, vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]);
		assert!(
			done[0]
				.status(None, Duration::ZERO)
				.starts_with("2 rows returned in ")
		);
		assert_eq!(count(&conn, "SELECT count(*) FROM t"), 2);
		assert!(conn.dirty());
	}

	#[test]
	fn selection_and_line_scopes() {
		let mut conn = memory("CREATE TABLE t(v);");
		let text = "INSERT INTO t VALUES (1);\nINSERT INTO t VALUES (2); INSERT INTO t VALUES \
		            (3);\nINSERT INTO t VALUES (4);";
		let second = text.find("INSERT INTO t VALUES (2)").unwrap();
		let done = all(&mut conn, |c| Run::selection(c, text, second..second + 25));
		assert_eq!(done.len(), 1);
		assert_eq!(done[0].range.start, second);
		assert_eq!(done[0].line, 2);
		conn.revert_all().unwrap();

		let done = all(&mut conn, |c| Run::line(c, text, second + 3));
		assert_eq!(done.len(), 2);
		assert_eq!(count(&conn, "SELECT sum(v) FROM t"), 5);
		conn.revert_all().unwrap();

		let multi = "SELECT\n1;\nSELECT 2";
		let done = all(&mut conn, |c| Run::line(c, multi, 7));
		assert_eq!(done.len(), 1);
		assert_eq!(done[0].sql, "SELECT\n1;");
		assert_eq!(Scope::Line.header("Query 1"), "-- EXECUTING LINE IN 'Query 1'\n--");
		assert!(Run::all(&conn, " ; ").done());
	}

	#[test]
	fn selection_and_line_scopes_respect_multibyte_boundaries() {
		let mut conn = memory("");
		let text = "先SELECT 'é';後";
		let done = all(&mut conn, |c| Run::selection(c, text, 1..text.len() - 1));
		assert_eq!(done.len(), 1);
		assert_eq!(done[0].sql, "SELECT 'é';");
		assert_eq!(&text[done[0].range.clone()], done[0].sql);
		assert!(Run::selection(&conn, text, 1..2).done());

		let text = "SELECT 1;\nSELECT '€';\nSELECT 3;";
		let cursor = text.find('€').unwrap() + 1;
		let done = all(&mut conn, |c| Run::line(c, text, cursor));
		assert_eq!(done.len(), 1);
		assert_eq!(done[0].line, 2);
		assert_eq!(done[0].sql, "SELECT '€';");
	}

	#[test]
	fn trigger_bodies_stay_one_statement() {
		let mut conn = memory("CREATE TABLE t(v); CREATE TABLE log(v);");
		let text = "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES (NEW.v); \
		            SELECT 1; END; INSERT INTO t VALUES (9);";
		let done = all(&mut conn, |c| Run::all(c, text));
		assert_eq!(done.len(), 2, "{done:?}");
		assert_eq!(count(&conn, "SELECT count(*) FROM log"), 1);
	}

	#[test]
	fn interrupting_stops_the_run() {
		use std::sync::{
			Arc,
			atomic::{AtomicBool, Ordering},
		};
		let mut conn = memory("CREATE TABLE t(v);");
		let handle = conn.interrupt_handle().unwrap();
		let stopped = Arc::new(AtomicBool::new(false));
		// An interrupt before the statement starts is lost: repeat until the
		// run stops.
		let stopper = stencil_thread::Builder::new("interrupt", stencil_thread::Qos::User)
			.spawn({
				let stopped = Arc::clone(&stopped);
				move || {
					while !stopped.load(Ordering::Acquire) {
						handle.interrupt();
						std::thread::sleep(Duration::from_millis(10));
					}
				}
			})
			.unwrap();
		let text = "INSERT INTO t WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c) \
		            SELECT i FROM c; INSERT INTO t VALUES (1);";
		let done = all(&mut conn, |c| Run::all(c, text));
		stopped.store(true, Ordering::Release);
		stopper.join().unwrap();
		assert_eq!(done.len(), 1);
		assert_eq!(done[0].outcome, Outcome::Interrupted);
		assert_eq!(done[0].status(None, Duration::ZERO), "interrupted");
	}

	#[test]
	fn batches_skip_transaction_statements_and_roll_back_on_error() {
		let mut conn = memory("CREATE TABLE t(v);");
		batch(
			&mut conn,
			"BEGIN TRANSACTION; INSERT INTO t VALUES (1); COMMIT;",
			Batch::Clean,
			&mut |_| true,
		)
		.unwrap();
		assert!(conn.dirty());
		conn.release_all().unwrap();
		let error = batch(
			&mut conn,
			"INSERT INTO t VALUES (2);\nINSERT INTO nope VALUES (3);",
			Batch::Revertible,
			&mut |_| true,
		)
		.unwrap_err()
		.to_string();
		assert_eq!(
			error,
			"Error in statement #2: no such table: nope.\nAborting execution and rolling back."
		);
		assert_eq!(count(&conn, "SELECT count(*) FROM t"), 1);
		assert!(matches!(
			batch(&mut conn, "SELECT 1;", Batch::Clean, &mut |_| false),
			Err(crate::sqlite::Error::Interrupted)
		));
	}
}
