//! The Execute area's part of closing its database (DB4S
//! `MainWindow::closeFiles` → `askSaveSqlTab`, then `fileClose`'s running
//! check): before the block closes, each SQL tab whose file has unsaved
//! changes asks Save / Don't Save / Cancel; tabs without a file ask once,
//! together, whether to save them into the project (only while the
//! preference `ask_sql_tabs` is on, and only for a database a project can
//! name); statements still running ask whether to stop them. Cancel stops
//! the close; anything else goes on with the next question and, after the
//! last one, with the close.

use std::{collections::VecDeque, path::Path};

use stencil_i18n::tr;
use stencil_window::system::{MessageBox, MessageKind};

use super::{Asked, run, tabs};
use crate::{
	session::{Pane, sqlite::Target},
	view::{Tern, ask::Question, sqlite::project},
};

/// One question before the close.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
	/// Tab `key`'s file has unsaved changes.
	File(u32),
	/// Tabs without a file have unsaved SQL (asked once for all of them).
	Buffers,
	/// Statements are running.
	Running,
}

/// What a close waits for after an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
	/// Tab `key`'s file save the answer started.
	File(u32),
	/// The project save the answer started.
	Project,
	/// The running statements to stop.
	Stop,
}

/// A close waiting on the area's questions.
pub struct Guard {
	/// The questions still to ask, in order.
	steps:   VecDeque<Step>,
	/// Goes on with the close.
	then:    Box<dyn FnOnce(&mut Tern)>,
	/// Work an answer started that the close waits for.
	waiting: Option<Wait>,
	/// The tabs the open question is about, each with its document's version
	/// as it asked.
	asked:   Vec<(u32, u64)>,
}

/// What a tab says to the close: whether it has a file, whether it is
/// modified, whether it holds SQL.
#[derive(Clone, Copy, Debug)]
struct TabFacts {
	/// The tab's key.
	key:      u32,
	/// It edits a file.
	file:     bool,
	/// Its text changed since it was opened or saved.
	modified: bool,
	/// Its text holds more than whitespace.
	text:     bool,
}

/// The questions closing asks for `tabs` (DB4S's order: every tab, then
/// the running statements). `buffers`: unsaved tabs without a file ask
/// (the preference is on and a project can hold them).
fn steps(tabs: &[TabFacts], buffers: bool, running: bool) -> VecDeque<Step> {
	let mut steps = VecDeque::new();
	for tab in tabs.iter().filter(|t| t.modified) {
		if tab.file {
			steps.push_back(Step::File(tab.key));
		} else if buffers && tab.text && !steps.contains(&Step::Buffers) {
			steps.push_back(Step::Buffers);
		}
	}
	if running {
		steps.push_back(Step::Running);
	}
	steps
}

/// The questions closing block `id` asks now: a tab whose loss was accepted
/// asks again only once it was edited since.
fn due(app: &Tern, id: u64) -> VecDeque<Step> {
	let block = app.session.pane(id).and_then(Pane::sqlite);
	let project_capable = block.is_some_and(|b| !matches!(b.target, Target::Memory));
	let buffers = app.session.settings.sqlite.ask_sql_tabs && project_capable;
	let Some(x) = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map(|v| &v.execute)
	else {
		return VecDeque::new();
	};
	let facts: Vec<TabFacts> = x
		.tabs
		.iter()
		.map(|t| {
			let doc = t.doc.borrow();
			TabFacts {
				key:      t.key,
				file:     t.file.is_some(),
				modified: t.modified && t.let_go != Some(doc.version),
				text:     !doc.text.to_string().trim().is_empty(),
			}
		})
		.collect();
	steps(&facts, buffers, x.running.is_some())
}

/// Whether [`guard_close`] would ask about block `id`, or does.
pub fn asks_close(app: &Tern, id: u64) -> bool {
	app.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(|v| v.execute.guard.is_some())
		|| !due(app, id).is_empty()
}

impl super::ExecuteView {
	/// Forgets the tabs whose loss earlier closes accepted.
	pub fn start_over(&mut self) {
		for tab in &mut self.tabs {
			tab.let_go = None;
		}
	}
}

/// Before block `id` closes: asks about unsaved SQL tabs and running
/// statements.
///
/// Then runs `then` unless a question was cancelled. Nothing
/// to ask: runs `then` at once and returns false; else returns true (the
/// last answer runs it).
pub fn guard_close(app: &mut Tern, id: u64, then: impl FnOnce(&mut Tern) + 'static) -> bool {
	let steps = due(app, id);
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
	else {
		then(app);
		return false;
	};
	let x = &mut view.execute;
	if let Some(guard) = x.guard.as_mut() {
		// Asked already: the newest close goes on once it's answered.
		guard.then = Box::new(then);
		return true;
	}
	if steps.is_empty() {
		then(app);
		return false;
	}
	tracing::debug!(block = id, questions = steps.len(), "sql close asks first");
	x.guard = Some(Guard { steps, then: Box::new(then), waiting: None, asked: Vec::new() });
	next(app, id);
	true
}

/// Asks block `id`'s next question, or goes on with the close after the
/// last.
fn next(app: &mut Tern, id: u64) {
	let Some(x) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.map(|v| &mut v.execute)
	else {
		return;
	};
	let Some(guard) = x.guard.as_mut() else {
		return;
	};
	let Some(step) = guard.steps.pop_front() else {
		let Some(guard) = x.guard.take() else {
			return;
		};
		tracing::debug!(block = id, "sql close answered");
		(guard.then)(app);
		return;
	};
	match step {
		Step::File(key) => {
			let Some((path, version)) = x.index(key).and_then(|i| {
				let tab = &x.tabs[i];
				let path = tab.file.clone().filter(|_| tab.modified)?;
				Some((path, tab.doc.borrow().version))
			}) else {
				// Saved or closed since: nothing to ask.
				return next(app, id);
			};
			if let Some(guard) = x.guard.as_mut() {
				guard.asked = vec![(key, version)];
			}
			super::ask(
				app,
				id,
				Question::safe(MessageBox {
					kind:     MessageKind::Warning,
					title:    Some(tr!("sqlite.execute_close.unsaved_sql_file").into_owned()),
					message:  tr!(
						"sqlite.execute_close.do_you_want_to_save_the_changes",
						value = stencil_i18n::Arg::display(&(file_name(&path)))
					),
					detail:   Some(
						tr!("sqlite.execute_close.don_t_save_leaves_the_file_as").into_owned(),
					),
					buttons:  answers(),
					default:  0,
					cancel:   Some(2),
					checkbox: None,
				}),
				Asked::GuardFile(key),
			);
		},
		Step::Buffers => {
			let asked = x
				.tabs
				.iter()
				.filter(|t| t.modified && t.file.is_none())
				.map(|t| (t.key, t.doc.borrow().version))
				.collect();
			if let Some(guard) = x.guard.as_mut() {
				guard.asked = asked;
			}
			let project = app
				.session
				.pane(id)
				.and_then(Pane::sqlite)
				.and_then(|b| b.project_file.clone());
			let message = match &project {
				Some(path) => tr!(
					"sqlite.execute_close.do_you_want_to_save_the_changes_2",
					value = stencil_i18n::Arg::display(&(file_name(path)))
				),
				None => tr!("sqlite.execute_close.do_you_want_to_save_the_changes_3").into_owned(),
			};
			super::ask(
				app,
				id,
				Question::safe(MessageBox {
					kind: MessageKind::Warning,
					title: Some(tr!("sqlite.execute_close.unsaved_sql_tabs").into_owned()),
					message,
					detail: Some(
						tr!("sqlite.execute_close.tabs_that_aren_t_saved_to_files").into_owned(),
					),
					buttons: answers(),
					default: 0,
					cancel: Some(2),
					checkbox: None,
				}),
				Asked::GuardBuffers,
			);
		},
		Step::Running => {
			if x.running.is_none() {
				return next(app, id);
			}
			super::ask(
				app,
				id,
				MessageBox {
					kind:     MessageKind::Warning,
					title:    Some(tr!("sqlite.execute_close.stop_executing").into_owned()),
					message:  tr!("sqlite.execute_close.you_are_still_executing_sql_statements_closing")
						.into_owned(),
					detail:   None,
					buttons:  vec![
						tr!("sqlite.execute_close.stop_and_close").into_owned(),
						tr!("sqlite.execute_close.cancel").into_owned(),
					],
					default:  1,
					cancel:   Some(1),
					checkbox: None,
				},
				Asked::GuardRunning,
			);
		},
	}
}

/// Save / Don't Save / Cancel.
fn answers() -> Vec<String> {
	vec![
		tr!("sqlite.execute_close.save").into_owned(),
		tr!("sqlite.execute_close.don_t_save").into_owned(),
		tr!("sqlite.execute_close.cancel").into_owned(),
	]
}

/// `path`'s file name for a question.
fn file_name(path: &Path) -> String {
	path
		.file_name()
		.map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// The close of block `id` stops: the questions end, `then` never runs.
pub fn cancel(app: &mut Tern, id: u64) {
	if let Some(x) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.map(|v| &mut v.execute)
		&& x.guard.take().is_some()
	{
		tracing::debug!(block = id, "sql close cancelled");
		crate::view::sqlite::stay(app, id);
	}
}

/// Don't Save: closing may lose the tabs the question was about, as they
/// were when it asked; the close goes on.
fn let_go(app: &mut Tern, id: u64) {
	let mut asked = Vec::new();
	if let Some(x) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.map(|v| &mut v.execute)
		&& let Some(guard) = x.guard.as_mut()
	{
		asked = std::mem::take(&mut guard.asked);
		for &(key, version) in &asked {
			if let Some(i) = x.index(key) {
				x.tabs[i].let_go = Some(version);
			}
		}
	}
	for (key, _) in asked {
		tabs::discard(app, id, key);
	}
	next(app, id);
}

/// Tab `key`'s unsaved-file question answered with `button`: Save writes
/// the file and the close goes on once it is written (a failed write
/// stops it), Don't Save goes on.
pub fn answer_file(app: &mut Tern, id: u64, key: u32, button: usize) {
	match button {
		0 => {
			let path = app
				.stage
				.registered::<crate::view::sqlite::SqliteView>(id)
				.and_then(|v| v.execute.index(key).map(|i| v.execute.tabs[i].file.clone()))
				.flatten();
			let Some(path) = path else {
				// Closed since: nothing to save.
				return next(app, id);
			};
			if let Some(guard) = app
				.stage
				.registered_mut::<crate::view::sqlite::SqliteView>(id)
				.and_then(|v| v.execute.guard.as_mut())
			{
				guard.waiting = Some(Wait::File(key));
			}
			if !tabs::save_to(app, id, key, path) {
				file_unsaved(app, id, key);
			}
		},
		1 => let_go(app, id),
		_ => cancel(app, id),
	}
}

/// The unsaved-tabs question answered with `button`: Save saves the
/// project (asking where when it has no file yet) and the close goes on
/// once it is saved, Don't Save goes on.
pub fn answer_buffers(app: &mut Tern, id: u64, button: usize) {
	match button {
		0 => {
			if let Some(guard) = app
				.stage
				.registered_mut::<crate::view::sqlite::SqliteView>(id)
				.and_then(|v| v.execute.guard.as_mut())
			{
				guard.waiting = Some(Wait::Project);
			}
			project::save(app, id, false);
		},
		1 => let_go(app, id),
		_ => cancel(app, id),
	}
}

/// The running question answered with `button`: Stop and Close stops the
/// statements and the close goes on once they stopped.
pub fn answer_running(app: &mut Tern, id: u64, button: usize) {
	if button != 0 {
		cancel(app, id);
		return;
	}
	let running = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.is_some_and(|v| v.execute.running.is_some());
	if !running {
		next(app, id);
		return;
	}
	if let Some(guard) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.guard.as_mut())
	{
		guard.waiting = Some(Wait::Stop);
	}
	run::stop(app, id);
}

/// The close of block `id` goes on when it waited for `wait`.
fn resume(app: &mut Tern, id: u64, wait: Wait) {
	let waited = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.guard.as_mut())
		.is_some_and(|g| {
			let hit = g.waiting == Some(wait);
			if hit {
				g.waiting = None;
			}
			hit
		});
	if waited {
		next(app, id);
	}
}

/// Block `id`'s run ended: a close waiting for it to stop goes on.
pub fn stopped(app: &mut Tern, id: u64) {
	resume(app, id, Wait::Stop);
}

/// Tab `key`'s file was saved: a close waiting for it goes on.
pub fn file_saved(app: &mut Tern, id: u64, key: u32) {
	resume(app, id, Wait::File(key));
}

/// Tab `key`'s file save failed: a close waiting for it stops (the
/// changes would be lost).
pub fn file_unsaved(app: &mut Tern, id: u64, key: u32) {
	let waiting = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.guard.as_ref())
		.is_some_and(|g| g.waiting == Some(Wait::File(key)));
	if waiting {
		tracing::warn!(block = id, "sql file not saved; close stopped");
		cancel(app, id);
	}
}

/// Block `id`'s SQL tabs without a file, each with its document's version:
/// what a project saved now holds of them.
pub fn fileless(app: &Tern, id: u64) -> Vec<(u32, u64)> {
	app.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.map_or_default(|v| {
			v.execute
				.tabs
				.iter()
				.filter(|t| t.file.is_none())
				.map(|t| (t.key, t.doc.borrow().version))
				.collect()
		})
}

/// Block `id`'s project was saved with `saved` ([`fileless`]): those SQL
/// tabs are saved with it (DB4S clears their modified mark) unless edited
/// since, and a close waiting for the save goes on.
pub fn project_saved(app: &mut Tern, id: u64, saved: &[(u32, u64)]) {
	if let Some(x) = app
		.stage
		.registered_mut::<crate::view::sqlite::SqliteView>(id)
		.map(|v| &mut v.execute)
	{
		for tab in x.tabs.iter_mut().filter(|t| t.file.is_none()) {
			let now = (tab.key, tab.doc.borrow().version);
			if saved.contains(&now) {
				tab.modified = false;
			}
		}
	}
	resume(app, id, Wait::Project);
}

/// Block `id`'s project save was cancelled or failed: a close waiting for
/// it stops (the SQL would be lost).
pub fn project_unsaved(app: &mut Tern, id: u64) {
	let waiting = app
		.stage
		.registered::<crate::view::sqlite::SqliteView>(id)
		.and_then(|v| v.execute.guard.as_ref())
		.is_some_and(|g| g.waiting == Some(Wait::Project));
	if waiting {
		cancel(app, id);
	}
	crate::view::sqlite::stay(app, id);
}

#[cfg(test)]
mod tests {
	use std::collections::VecDeque;

	use super::{Step, TabFacts, steps};

	/// A tab: key, file, modified, has text.
	const fn tab(key: u32, file: bool, modified: bool, text: bool) -> TabFacts {
		TabFacts { key, file, modified, text }
	}

	#[test]
	fn file_tabs_always_ask_and_buffers_ask_once() {
		let tabs = [
			tab(1, false, true, true),
			tab(2, true, true, true),
			tab(3, false, true, true),
			tab(4, true, false, true),
		];
		assert_eq!(steps(&tabs, true, false), VecDeque::from([Step::Buffers, Step::File(2)]));
	}

	#[test]
	fn buffers_ask_only_when_the_preference_says_so() {
		let tabs = [tab(1, false, true, true), tab(2, true, true, true)];
		assert_eq!(steps(&tabs, false, false), VecDeque::from([Step::File(2)]));
	}

	#[test]
	fn empty_or_unchanged_buffers_never_ask() {
		let tabs = [tab(1, false, true, false), tab(2, false, false, true)];
		assert!(steps(&tabs, true, false).is_empty());
	}

	#[test]
	fn running_statements_ask_last() {
		let tabs = [tab(1, true, true, true)];
		assert_eq!(steps(&tabs, true, true), VecDeque::from([Step::File(1), Step::Running]));
		assert_eq!(steps(&[], true, true), VecDeque::from([Step::Running]));
	}
}
