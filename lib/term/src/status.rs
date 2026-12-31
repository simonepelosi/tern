//! OSC 7501, the Program Status Protocol: what a program says it is doing.
//!
//! A program tells the terminal whether it is idle, working, waiting on the
//! user, finished or failed, and why
//! (<https://mitchellh.com/writing/program-status-osc7501>).
//!
//! A terminal holds a set of [`Record`]s, one per id ([`Records`]). Each
//! report (`OSC 7501 ; state=blocked:kind=permission:app=terraform:msg=… ST`)
//! replaces its record whole; `state=clear` removes the record and every
//! record under it, or all of them without an id. A report is checked whole
//! before it touches a record: one past a limit, with base64 that does not
//! decode, or with a control character in its text changes nothing. Text is
//! kept without bidirectional overrides and other invisible formatting, as
//! the embedder shows it outside the grid.
//!
//! **Lifetime.** A new shell prompt (`OSC 133;A`) and the program's exit
//! ([`crate::Screen::program_exited`]) drop every record but `done` and
//! `error` ones, which wait for the embedder to decide the user has seen
//! them. Those go once the shell started another command and a program
//! reports, with either protocol: they are not its outcomes. Only a command
//! mark with a command line (`OSC 133;C;cmdline…`, as Tern's shell
//! integration writes it) counts as a start: programs mark their own
//! messages with bare `133` marks (omp a whole `A`, `B`, `C`, `D` per
//! message), and keep their children's outcomes across them. A background
//! job reporting while a later command runs loses its earlier outcomes, as
//! nothing tells the two apart. A full reset drops every record.
//!
//! **`OSC 9;4` standing in.** Until a program reports with OSC 7501, its
//! `ConEmu` progress report maps onto the root record (the spec allows it):
//! progress, indeterminate or not, is `working`, a paused one `blocked`, a
//! failed one `error`, and clearing it drops the record. The first OSC 7501
//! report ends the mapping, so a real report's `kind` and `msg` never give
//! way to a progress update. The protocol ends it until the next full reset;
//! here a new shell prompt ends it too, since the next command (a different
//! program) may only speak OSC 9;4.
//!
//! [`Records::current`] is the record that says most: the one the embedder
//! shows when it shows one. [`crate::Event::Status`] reports changes to its
//! contents, distinguishing a new id or state from a metadata update.

use std::{
	iter::once,
	sync::atomic::{AtomicU64, Ordering},
};

use stencil_encoding::base64::{Engine as _, STANDARD, decode_forgiving};

use crate::notify::ProgressState;

/// Most bytes of a whole report sequence, `OSC` through `ST`.
pub(crate) const MAX_SEQUENCE: usize = 4096;
/// Most records a terminal keeps; a report creating one more removes the
/// record updated least recently. The protocol caps at 256 and asks for at
/// least 64: the lower bound keeps a hostile program's records small.
const MAX_RECORDS: usize = 64;
/// Most bytes of a key.
const MAX_KEY: usize = 16;
/// Most bytes of an id, of one of its segments, and most segments.
const MAX_ID: (usize, usize, usize) = (128, 32, 8);
/// Most bytes of `app`.
const MAX_APP: usize = 32;
/// Most bytes of `model`.
const MAX_MODEL: usize = 96;
/// Most bytes of `tokens` (`u64::MAX` in decimal).
const MAX_TOKENS: usize = 20;
/// Most bytes of `msg`, encoded and decoded.
const MAX_MSG: (usize, usize) = (2732, 2048);
/// Most bytes of `title`, encoded and decoded.
const MAX_TITLE: (usize, usize) = (256, 192);

/// What a program says a record is doing (`state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
	/// At rest, waiting for the user's next instruction.
	Idle,
	/// Running.
	Working,
	/// Finished a piece of work; the result is ready and the user has not
	/// seen it yet.
	Done,
	/// Cannot continue until the user does something.
	Blocked,
	/// Failed and stopped.
	Error,
}

impl State {
	/// How much the user needs to hear of it, most first: what waits on
	/// them, then what failed, what works, what finished, what rests.
	const fn urgency(self) -> u8 {
		match self {
			Self::Blocked => 4,
			Self::Error => 3,
			Self::Working => 2,
			Self::Done => 1,
			Self::Idle => 0,
		}
	}

	/// The `state` value naming it.
	const fn key(self) -> &'static str {
		match self {
			Self::Idle => "idle",
			Self::Working => "working",
			Self::Done => "done",
			Self::Blocked => "blocked",
			Self::Error => "error",
		}
	}

	/// Whether a run is under way: working, or blocked on the user partway
	/// through (an agent mid-turn waiting for an approval or an answer).
	#[must_use]
	pub const fn under_way(self) -> bool {
		matches!(self, Self::Working | Self::Blocked)
	}

	/// Whether it survives a shell prompt and the program's exit.
	const fn lasts(self) -> bool {
		matches!(self, Self::Done | Self::Error)
	}
}

/// What a `blocked` record waits on (`kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Blocker {
	/// Approval to do something.
	Permission,
	/// An answer the user must type.
	Question,
	/// A login, token or credential.
	Auth,
}

impl Blocker {
	/// The `kind` value naming it.
	const fn key(self) -> &'static str {
		match self {
			Self::Permission => "permission",
			Self::Question => "question",
			Self::Auth => "auth",
		}
	}
}

/// One record: what the last report with its id said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
	/// `/`-separated segments; empty for the root record.
	pub id:       String,
	/// What it is doing.
	pub state:    State,
	/// What a `blocked` record waits on, when it says.
	pub blocker:  Option<Blocker>,
	/// How far a `working` or `blocked` record got, 0–100; `None`:
	/// indeterminate.
	pub progress: Option<u8>,
	/// The program's stable machine-readable name as reported (an ancestor's
	/// stands in when absent: [`Records::app`]).
	pub app:      Option<String>,
	/// A short label for the record.
	pub title:    Option<String>,
	/// One line: what it is doing, waiting for, or finished.
	pub msg:      Option<String>,
	/// The active model id or name, when reported.
	pub model:    Option<String>,
	/// Token count for the active or finished turn, when reported.
	pub tokens:   Option<u64>,
}

impl Record {
	/// The report that sets this record again.
	fn report(&self) -> String {
		let mut out = format!("state={}", self.state.key());
		let mut put = |key: &str, value: &str| {
			out.push(':');
			out.push_str(key);
			out.push('=');
			out.push_str(value);
		};
		if !self.id.is_empty() {
			put("id", &self.id);
		}
		if let Some(blocker) = self.blocker {
			put("kind", blocker.key());
		}
		if let Some(progress) = self.progress {
			put("progress", &progress.to_string());
		}
		if let Some(app) = &self.app {
			put("app", app);
		}
		if let Some(title) = &self.title {
			put("title", &STANDARD.encode(title));
		}
		if let Some(msg) = &self.msg {
			put("msg", &STANDARD.encode(msg));
		}
		if let Some(model) = &self.model {
			put("model", model);
		}
		if let Some(tokens) = self.tokens {
			put("tokens", &tokens.to_string());
		}
		out
	}

	/// Whether it is `id` or under it.
	fn within(&self, id: &str) -> bool {
		self
			.id
			.strip_prefix(id)
			.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
	}
}

/// What one valid report does.
enum Report {
	/// Sets this record.
	Set(Record),
	/// Removes the record with this id and those under it; `None`: every
	/// record.
	Clear(Option<String>),
}

/// A changed current record for an embedder's chrome and attention policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Update {
	/// The current record; `None` when none remain.
	pub record:  Option<Record>,
	/// Its id or state changed, rather than only its metadata. Count
	/// completions and raise attention only when this is true.
	pub entered: bool,
	/// The record is `OSC 9;4` progress standing in: the program reported no
	/// status itself.
	pub mapped:  bool,
}

/// Whether the displayed record changed, and whether it entered another id
/// or state rather than only changing its metadata.
#[derive(Default)]
pub(crate) struct Change {
	/// The current record's contents changed.
	pub changed: bool,
	/// The current record's id or state changed.
	pub entered: bool,
}

impl Change {
	fn between(was: Option<&Record>, now: Option<&Record>) -> Self {
		Self {
			changed: was != now,
			entered: was.map(|r| (&r.id, r.state)) != now.map(|r| (&r.id, r.state)),
		}
	}
}

/// A terminal's records (see the module docs). Equal when they hold the same
/// ones in the same standing, whatever their [revisions](Self::revision).
#[derive(Clone, Debug, Default)]
pub struct Records {
	/// Least recently updated first.
	list:       Vec<Record>,
	/// An OSC 7501 report arrived since the last shell prompt or full reset:
	/// `OSC 9;4` no longer maps onto the root record.
	reported:   bool,
	/// The root record is `OSC 9;4` progress standing in.
	mapped:     bool,
	/// The shell started a command since the last report: the outcomes held
	/// are an earlier command's.
	superseded: bool,
	/// See [`Self::revision`].
	revision:   u64,
}

impl PartialEq for Records {
	fn eq(&self, other: &Self) -> bool {
		let Self { list, reported, mapped, superseded, revision: _ } = self;
		(list, reported, mapped, superseded)
			== (&other.list, &other.reported, &other.mapped, &other.superseded)
	}
}

impl Eq for Records {}

impl Records {
	/// Which contents these are: every change to any record, or to whether
	/// the program [reported](Self::reported), takes a number no records of
	/// this process had before, restored ones too. 0 until the first.
	#[must_use]
	pub const fn revision(&self) -> u64 {
		self.revision
	}

	/// Takes the next [`Self::revision`].
	fn touch(&mut self) {
		static LAST: AtomicU64 = AtomicU64::new(0);
		self.revision = LAST.fetch_add(1, Ordering::Relaxed) + 1;
	}

	/// The current record as an [`Update`] that `entered` its state or only
	/// changed.
	#[must_use]
	pub fn update(&self, entered: bool) -> Update {
		Update { record: self.current().cloned(), entered, mapped: self.stands_in() }
	}

	/// Whether the current record is `OSC 9;4` progress standing in.
	fn stands_in(&self) -> bool {
		self.mapped && self.current().is_some_and(|r| r.id.is_empty())
	}

	/// The record that says most: the most urgent state (blocked, then
	/// error, working, done, idle), the most recently updated among equals.
	#[must_use]
	pub fn current(&self) -> Option<&Record> {
		// `max_by_key` keeps the last of equals: the newest.
		self.list.iter().max_by_key(|r| r.state.urgency())
	}

	/// The record with id `id` (empty: the root record).
	#[must_use]
	pub fn get(&self, id: &str) -> Option<&Record> {
		self.list.iter().find(|r| r.id == id)
	}

	/// Every record, least recently updated first.
	pub fn iter(&self) -> impl Iterator<Item = &Record> {
		self.list.iter()
	}

	/// Whether there are none.
	#[must_use]
	pub const fn is_empty(&self) -> bool {
		self.list.is_empty()
	}

	/// `record`'s program name: its own `app`, else its nearest ancestor's.
	#[must_use]
	pub fn app<'a>(&'a self, record: &'a Record) -> Option<&'a str> {
		let mut id = record.id.as_str();
		if let Some(app) = &record.app {
			return Some(app);
		}
		while !id.is_empty() {
			id = id.rfind('/').map_or_default(|at| &id[..at]);
			if let Some(app) = self.get(id).and_then(|r| r.app.as_deref()) {
				return Some(app);
			}
		}
		None
	}

	/// Whether the program reported with OSC 7501 since the last shell
	/// prompt or full reset (until then `OSC 9;4` stands in).
	#[must_use]
	pub const fn reported(&self) -> bool {
		self.reported
	}

	/// Applies report `body` (what follows `7501;`); one that is malformed,
	/// past a limit or of an unknown state changes nothing.
	pub(crate) fn report(&mut self, body: &[u8]) -> Change {
		let Some(report) = parse(body) else {
			tracing::debug!(bytes = body.len(), "ignored program status report");
			return Change::default();
		};
		self.reported = true;
		let change = self.supersede(|records| {
			let stood_in = records.stands_in();
			let mut change = records.apply(report);
			records.mapped = false;
			// The same contents, now the program's own word.
			change.changed |= stood_in;
			change
		});
		self.touch();
		change
	}

	/// Applies a program's first word (`apply`) since the shell started a
	/// command: the outcomes an earlier command left go, and what then stands
	/// is entered anew, even in the state one of them had.
	fn supersede(&mut self, apply: impl FnOnce(&mut Self) -> Change) -> Change {
		if !std::mem::take(&mut self.superseded) {
			return apply(self);
		}
		let left = self.current().is_some_and(|r| r.state.lasts());
		self.list.retain(|r| !r.state.lasts());
		self.mapped &= self.get("").is_some();
		let change = apply(self);
		if left {
			Change { changed: true, entered: true }
		} else {
			change
		}
	}

	/// The shell started a command: the next report is another program's.
	pub(crate) const fn command(&mut self) {
		self.superseded = !self.list.is_empty();
	}

	/// `OSC 9;4` reported progress: the root record stands in for it until
	/// the program reports with OSC 7501.
	pub(crate) fn progress(&mut self, state: ProgressState, percent: u8) -> Change {
		if self.reported {
			return Change::default();
		}
		let (state, progress) = match state {
			ProgressState::Unset => {
				return if std::mem::take(&mut self.mapped) {
					self.touch();
					self.retain(|r| !r.id.is_empty())
				} else {
					Change::default()
				};
			},
			ProgressState::Set => (State::Working, Some(percent)),
			ProgressState::Indeterminate => (State::Working, None),
			ProgressState::Paused => (State::Blocked, None),
			ProgressState::Error => (State::Error, None),
		};
		let record = Record {
			id: String::new(),
			state,
			blocker: None,
			progress,
			app: None,
			title: None,
			msg: None,
			model: None,
			tokens: None,
		};
		let change = self.supersede(|records| records.apply(Report::Set(record)));
		self.mapped = true;
		self.touch();
		change
	}

	/// A new shell prompt: the program is gone, so only its `done` and
	/// `error` records stay, and `OSC 9;4` maps again.
	pub(crate) fn prompt(&mut self) -> Change {
		let change = self.exited();
		self.reported = false;
		change
	}

	/// The program exited: only its `done` and `error` records stay.
	pub(crate) fn exited(&mut self) -> Change {
		self.touch();
		self.retain(|r| r.state.lasts())
	}

	/// A full reset: no records, and `OSC 9;4` maps again.
	pub(crate) fn reset(&mut self) -> Change {
		let change = Change::between(self.current(), None);
		*self = Self::default();
		self.touch();
		change
	}

	/// The records as reports [`Records::restore`] reads back, least
	/// recently updated first, and whether the program reported, the root
	/// record stands in for progress and the shell started a command since.
	pub(crate) fn save(&self) -> (Vec<String>, [bool; 3]) {
		let reports = self.list.iter().map(Record::report).collect();
		(reports, [self.reported, self.mapped, self.superseded])
	}

	/// Records from [`Records::save`]'s reports; a report that no longer
	/// parses is skipped.
	pub(crate) fn restore(reports: &[String], [reported, mapped, superseded]: [bool; 3]) -> Self {
		let mut records = Self::default();
		for report in reports {
			if let Some(report) = parse(report.as_bytes()) {
				records.apply(report);
			}
		}
		records.reported = reported;
		records.mapped = mapped && records.get("").is_some();
		records.superseded = superseded;
		records.touch();
		records
	}

	/// Applies a valid report, replacing any root record standing in for
	/// progress. Compares the selected records before moving either, so
	/// metadata updates need no copy until the embedder receives an event.
	fn apply(&mut self, report: Report) -> Change {
		let change = match report {
			Report::Set(record) => {
				let evict =
					self.list.len() >= MAX_RECORDS && !self.mapped && self.get(&record.id).is_none();
				let next = self
					.list
					.iter()
					.enumerate()
					.filter(|(at, r)| {
						!(r.id == record.id || self.mapped && r.id.is_empty() || evict && *at == 0)
					})
					.map(|(_, r)| r)
					.chain(once(&record))
					.max_by_key(|r| r.state.urgency());
				let change = Change::between(self.current(), next);
				if self.mapped {
					self.list.retain(|r| !r.id.is_empty());
				}
				if let Some(at) = self.list.iter().position(|r| r.id == record.id) {
					self.list.remove(at);
				} else if self.list.len() >= MAX_RECORDS {
					self.list.remove(0);
				}
				self.list.push(record);
				change
			},
			Report::Clear(id) => {
				let mapped = self.mapped;
				self.retain(|r| {
					!(mapped && r.id.is_empty()) && id.as_ref().is_some_and(|id| !r.within(id))
				})
			},
		};
		self.mapped &= self.get("").is_some();
		change
	}

	/// Keeps the accepted records, reporting a newly selected record even
	/// when it has the same state as the one removed.
	fn retain(&mut self, keep: impl Fn(&Record) -> bool) -> Change {
		let next = self
			.list
			.iter()
			.filter(|r| keep(r))
			.max_by_key(|r| r.state.urgency());
		let change = Change::between(self.current(), next);
		self.list.retain(keep);
		self.mapped &= self.get("").is_some();
		change
	}
}

/// The report `body` makes, `None` when it is ignored or discarded.
fn parse(body: &[u8]) -> Option<Report> {
	let mut state = None;
	let mut id = None;
	let mut kind = None;
	let mut progress = None;
	let mut app = None;
	let mut title = None;
	let mut msg = None;
	let mut model = None;
	let mut tokens = None;
	for pair in body.split(|&b| b == b':') {
		// A pair without `=` is malformed and skipped.
		let Some(eq) = pair.iter().position(|&b| b == b'=') else {
			continue;
		};
		let key = pair[..eq].trim_ascii();
		let value = pair[eq + 1..].trim_ascii();
		if key.len() > MAX_KEY {
			return None;
		}
		let limit = match key {
			b"id" => MAX_ID.0,
			b"app" => MAX_APP,
			b"model" => MAX_MODEL,
			b"tokens" => MAX_TOKENS,
			b"title" => MAX_TITLE.0,
			b"msg" => MAX_MSG.0,
			_ => usize::MAX,
		};
		if value.len() > limit {
			return None;
		}
		if key == b"id"
			&& (value.split(|&b| b == b'/').count() > MAX_ID.2
				|| value.split(|&b| b == b'/').any(|s| s.len() > MAX_ID.1))
		{
			return None;
		}
		if key.is_empty()
			|| !key.iter().all(u8::is_ascii_lowercase)
			|| !value.iter().all(|&b| is_value(b))
		{
			continue;
		}
		let slot = match key {
			b"state" => &mut state,
			b"id" => &mut id,
			b"kind" => &mut kind,
			b"progress" => &mut progress,
			b"app" => &mut app,
			b"model" => &mut model,
			b"tokens" => &mut tokens,
			b"title" => {
				title = Some(text(value, MAX_TITLE)?).filter(|t| !t.is_empty());
				continue;
			},
			b"msg" => {
				msg = Some(text(value, MAX_MSG)?).filter(|m| !m.is_empty());
				continue;
			},
			// Unknown keys extend the protocol.
			_ => continue,
		};
		*slot = Some(value);
	}
	let id = match id {
		Some(id) => Some(path(id)?),
		None => None,
	};
	let state = match state? {
		b"idle" => State::Idle,
		b"working" => State::Working,
		b"done" => State::Done,
		b"blocked" => State::Blocked,
		b"error" => State::Error,
		b"clear" => return Some(Report::Clear(id)),
		_ => return None,
	};
	let app = app
		.filter(|app| !app.is_empty() && app.iter().all(|&b| is_name(b)))
		.map(|app| String::from_utf8(app.to_vec()))
		.transpose()
		.ok()?;
	let blocker = match kind.filter(|_| state == State::Blocked) {
		Some(b"permission") => Some(Blocker::Permission),
		Some(b"question") => Some(Blocker::Question),
		Some(b"auth") => Some(Blocker::Auth),
		_ => None,
	};
	let progress = progress
		.filter(|_| matches!(state, State::Working | State::Blocked))
		.filter(|p| !p.is_empty() && p.iter().all(u8::is_ascii_digit))
		.and_then(|p| std::str::from_utf8(p).ok()?.parse::<u8>().ok())
		.filter(|&p| p <= 100);
	let model = model
		.filter(|m| !m.is_empty() && m.iter().all(|&b| is_model(b)))
		.map(|m| String::from_utf8(m.to_vec()))
		.transpose()
		.ok()?;
	let tokens = tokens
		.filter(|_| matches!(state, State::Working | State::Blocked | State::Done | State::Error))
		.filter(|t| !t.is_empty() && t.iter().all(u8::is_ascii_digit))
		.and_then(|t| std::str::from_utf8(t).ok()?.parse::<u64>().ok());
	Some(Report::Set(Record {
		id: id.unwrap_or_default(),
		state,
		blocker,
		progress,
		app,
		title,
		msg,
		model,
		tokens,
	}))
}

/// The id `value` names; `None` when it breaks the grammar or a limit
/// (either way the report is not applied).
fn path(value: &[u8]) -> Option<String> {
	let (most, segment, levels) = MAX_ID;
	let ok = value.len() <= most
		&& value.split(|&b| b == b'/').count() <= levels
		&& value
			.split(|&b| b == b'/')
			.all(|s| (1..=segment).contains(&s.len()) && s.iter().all(|&b| is_name(b)));
	ok.then(|| String::from_utf8(value.to_vec()).ok()).flatten()
}

/// The text base64 `value` encodes, at most `max` bytes (encoded, decoded),
/// possibly empty; `None` when the report must be discarded (past a limit,
/// not base64, not UTF-8, or holding a control character).
fn text(value: &[u8], (encoded, decoded): (usize, usize)) -> Option<String> {
	if value.len() > encoded {
		return None;
	}
	let bytes = decode_forgiving(value).ok()?;
	if bytes.len() > decoded {
		return None;
	}
	let text = String::from_utf8(bytes).ok()?;
	if text.chars().any(char::is_control) {
		return None;
	}
	Some(text.chars().filter(|&c| !invisible(c)).collect())
}

/// Whether `c` is a direction override or another invisible formatting
/// character that could disguise text shown outside the grid. Joiners stay:
/// emoji sequences and some scripts need them.
///
/// This list is for dropping them from a line the embedder shows.
/// `stencil_text::is_hidden` is the wider one, for drawing them as markers; a
/// character added here belongs there too.
#[must_use]
pub const fn invisible(c: char) -> bool {
	matches!(
		c,
		'\u{061c}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}'
			| '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
	)
}

/// Whether `b` may appear in a value.
const fn is_value(b: u8) -> bool {
	b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b',' | b'+' | b'/' | b'=' | b'-')
}

/// Whether `b` may appear in an id segment or `app`.
const fn is_name(b: u8) -> bool {
	b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-')
}

/// Whether `b` may appear in `model`.
const fn is_model(b: u8) -> bool {
	is_name(b) || b == b'/'
}

#[cfg(test)]
mod tests {
	use super::*;

	/// `text` in base64.
	fn b64(text: &str) -> String {
		STANDARD.encode(text)
	}

	/// Records after `reports`, each what follows `7501;`.
	fn after(reports: &[&str]) -> Records {
		let mut records = Records::default();
		for report in reports {
			records.report(report.as_bytes());
		}
		records
	}

	/// The `(id, state)` of every record, least recently updated first.
	fn states(records: &Records) -> Vec<(&str, State)> {
		records.iter().map(|r| (r.id.as_str(), r.state)).collect()
	}

	#[test]
	fn a_report_replaces_its_record_whole() {
		let msg = b64("Apply 3 to add, 1 to change, 0 to destroy?");
		let records = after(&[&format!(
			" state = blocked :kind=permission:app=terraform:msg={msg}:progress=40:x=y"
		)]);
		let root = records.get("").expect("the root record");
		assert_eq!(root.state, State::Blocked);
		assert_eq!(root.blocker, Some(Blocker::Permission));
		assert_eq!(root.progress, Some(40));
		assert_eq!(root.app.as_deref(), Some("terraform"));
		assert_eq!(root.msg.as_deref(), Some("Apply 3 to add, 1 to change, 0 to destroy?"));
		// The next report leaves out what it does not say.
		let records =
			after(&[&format!("state=blocked:kind=permission:app=tf:msg={msg}"), "state=working"]);
		assert_eq!(
			records.get(""),
			Some(&Record {
				id:       String::new(),
				state:    State::Working,
				blocker:  None,
				progress: None,
				app:      None,
				title:    None,
				msg:      None,
				model:    None,
				tokens:   None,
			})
		);
	}

	#[test]
	fn keys_apply_only_where_the_state_takes_them() {
		let records =
			after(&["state=working:kind=question:progress=101", "state=done:id=a:progress=5"]);
		let root = records.get("").expect("root");
		assert_eq!((root.blocker, root.progress), (None, None));
		assert_eq!(records.get("a").and_then(|r| r.progress), None);
		let records =
			after(&["state=blocked:kind=vote:progress=x", "state=working:id=b:progress=100"]);
		assert_eq!(records.get("").and_then(|r| r.blocker), None);
		assert_eq!(records.get("b").and_then(|r| r.progress), Some(100));
		// A repeated key: the last one wins.
		let records = after(&["state=idle:state=error"]);
		assert_eq!(states(&records), [("", State::Error)]);
	}

	#[test]
	fn malformed_pairs_are_skipped_and_the_rest_applies() {
		let records = after(&["state=done:nonsense:=x:Key=v:app=a b:app=ok"]);
		let root = records.get("").expect("root");
		assert_eq!(root.state, State::Done);
		assert_eq!(root.app.as_deref(), Some("ok"));
		// An app outside its character set is absent.
		let records = after(&["state=done:app=a,b"]);
		assert_eq!(records.get("").and_then(|r| r.app.as_deref()), None);
	}

	#[test]
	fn reports_without_a_known_state_or_with_a_bad_id_change_nothing() {
		for report in ["app=x", "state=paused", "state=done:id=a//b", "state=done:id=a,b", ""] {
			let records = after(&["state=working", report]);
			assert_eq!(states(&records), [("", State::Working)], "{report}");
		}
	}

	#[test]
	fn a_report_past_a_limit_or_with_bad_text_changes_nothing() {
		let long = |n: usize| "a".repeat(n);
		let bad = [
			format!("state=done:{}=1", long(17)),
			format!("state=done:app={}", long(33)),
			format!("state=done:id={}", long(33)),
			format!("state=done:id={}", ["a"; 9].join("/")),
			format!("state=done:msg={}", b64(&long(2049))),
			format!("state=done:title={}", b64(&long(193))),
			String::from("state=done:msg=a"),
			String::from("state=done:msg=Zh=="),
			format!("state=done:msg={}", b64("two\nlines")),
			format!("state=done:title={}", b64("bell\u{7}")),
			format!("state=done:msg={}", STANDARD.encode([0xff, 0xfe])),
		];
		for report in &bad {
			for report in [
				report.clone(),
				report.replacen("state=done", "state=clear", 1),
				format!("{report}:app=ok:id=ok:msg=b2s=:title=b2s="),
			] {
				let records = after(&["state=working", &report]);
				assert_eq!(states(&records), [("", State::Working)], "{report}");
			}
		}
		// Just inside every limit, unpadded base64 included.
		let fine = after(&[&format!(
			"state=done:{}=1:app={}:id={}:msg={}:title={}",
			long(16),
			long(32),
			[long(15).as_str(); 8].join("/"),
			b64(&long(2048)).trim_end_matches('='),
			b64(&long(192)),
		)]);
		assert_eq!(fine.iter().count(), 1);
	}

	#[test]
	fn text_loses_direction_overrides_but_keeps_joiners() {
		let records = after(&[&format!("state=done:msg={}", b64("ok \u{202e}txt.exe 👨\u{200d}💻"))]);
		assert_eq!(records.get("").and_then(|r| r.msg.as_deref()), Some("ok txt.exe 👨\u{200d}💻"));
	}

	#[test]
	fn clear_removes_a_record_and_everything_under_it() {
		let all = [
			"state=working",
			"state=done:id=build",
			"state=error:id=build/test",
			"state=idle:id=builder",
		];
		let records = after(&[&all[..], &["state=clear:id=build"]].concat());
		assert_eq!(states(&records), [("", State::Working), ("builder", State::Idle)]);
		let records = after(&[&all[..], &["state=clear"]].concat());
		assert!(records.is_empty());
	}

	#[test]
	fn the_current_record_is_the_most_urgent_then_the_newest() {
		let records =
			after(&["state=working", "state=done:id=a", "state=blocked:id=b", "state=error:id=c"]);
		assert_eq!(records.current().map(|r| r.id.as_str()), Some("b"));
		let records = after(&["state=working:id=a", "state=working:id=b", "state=done:id=c"]);
		assert_eq!(records.current().map(|r| r.id.as_str()), Some("b"));
		let records = after(&["state=working:id=a", "state=working:id=b", "state=working:id=a"]);
		assert_eq!(records.current().map(|r| r.id.as_str()), Some("a"));
	}

	#[test]
	fn a_record_takes_its_app_from_its_nearest_ancestor() {
		let records = after(&[
			"state=working:app=deploy",
			"state=working:id=us/east",
			"state=done:id=eu:app=eu",
		]);
		let app = |id: &str| records.get(id).and_then(|r| records.app(r));
		assert_eq!(app("us/east"), Some("deploy"));
		assert_eq!(app("eu"), Some("eu"));
	}

	#[test]
	fn the_least_recently_updated_record_makes_room() {
		let mut records = Records::default();
		for n in 0..MAX_RECORDS {
			records.report(format!("state=working:id=r{n}").as_bytes());
		}
		records.report(b"state=done:id=r0");
		records.report(b"state=done:id=new");
		assert_eq!(records.iter().count(), MAX_RECORDS);
		assert!(records.get("r1").is_none(), "r1 was updated least recently");
		assert!(records.get("r0").is_some() && records.get("new").is_some());
	}

	#[test]
	fn a_prompt_or_an_exit_keeps_only_done_and_error() {
		let mut records = after(&[
			"state=working",
			"state=blocked:id=a",
			"state=idle:id=b",
			"state=done:id=c",
			"state=error:id=d",
		]);
		records.exited();
		assert_eq!(states(&records), [("c", State::Done), ("d", State::Error)]);
		records.prompt();
		assert_eq!(states(&records), [("c", State::Done), ("d", State::Error)]);
		records.reset();
		assert!(records.is_empty());
	}

	#[test]
	fn a_new_commands_report_drops_the_outcomes_left_before_it() {
		let old = || {
			let mut records = after(&["state=done", "state=error:id=a", "state=working:id=b"]);
			records.prompt();
			records
		};
		for (report, left) in [
			("state=working", vec![("", State::Working)]),
			("state=error:id=a", vec![("a", State::Error)]),
			("state=clear", Vec::new()),
		] {
			let mut records = old();
			records.command();
			let change = records.report(report.as_bytes());
			assert_eq!(states(&records), left, "{report}");
			assert!(change.changed && change.entered, "{report}");
		}
		// The rest of the command's reports keep its own outcomes, across
		// the prompt marks it prints around its messages too.
		let mut records = old();
		records.command();
		records.report(b"state=working");
		records.report(b"state=error:id=c");
		records.prompt();
		records.report(b"state=working");
		assert_eq!(states(&records), [("c", State::Error), ("", State::Working)]);

		// Progress is a program's word as well; an ignored report is not.
		let mut records = old();
		records.command();
		records.report(b"state=nonsense");
		assert_eq!(states(&records), [("", State::Done), ("a", State::Error)]);
		records.progress(ProgressState::Set, 5);
		assert_eq!(states(&records), [("", State::Working)]);
		// No command started: the same program speaks on.
		let mut records = old();
		records.report(b"state=working:id=b");
		assert_eq!(states(&records), [("", State::Done), ("a", State::Error), ("b", State::Working)]);
	}

	#[test]
	fn every_change_takes_a_new_revision_and_a_restore_never_an_old_one() {
		let mut records = Records::default();
		let mut seen = vec![records.revision()];
		let mut moved = |records: &Records, what: &str| {
			assert!(!seen.contains(&records.revision()), "{what}");
			seen.push(records.revision());
		};
		records.report(b"state=error:msg=T2s=");
		moved(&records, "a report");
		records.report(b"state=working:id=a:tokens=4");
		moved(&records, "one behind the current record");
		records.exited();
		moved(&records, "an exit");
		records.prompt();
		moved(&records, "a prompt");
		let (reports, flags) = records.save();
		let copy = Records::restore(&reports, flags);
		moved(&copy, "a restore");
		assert_eq!(copy, records);
		records.reset();
		moved(&records, "a reset");
		records.progress(ProgressState::Set, 5);
		moved(&records, "progress");
		records.progress(ProgressState::Unset, 0);
		moved(&records, "progress cleared");
		let still = records.revision();
		records.progress(ProgressState::Unset, 0);
		records.report(b"state=nonsense");
		assert_eq!(records.revision(), still, "nothing changed");
	}

	#[test]
	fn progress_stands_in_for_the_root_record_until_the_program_reports() {
		let mut records = Records::default();
		records.progress(ProgressState::Set, 30);
		let root = records.get("").expect("mapped");
		assert_eq!((root.state, root.progress), (State::Working, Some(30)));
		records.progress(ProgressState::Paused, 30);
		assert_eq!(records.current().map(|r| r.state), Some(State::Blocked));
		records.progress(ProgressState::Unset, 0);
		assert!(records.is_empty());
		// A real report ends the mapping and replaces what stood in.
		records.progress(ProgressState::Indeterminate, 0);
		records.report(b"state=done:id=child");
		assert_eq!(states(&records), [("child", State::Done)]);
		records.report(b"state=blocked:kind=question");
		records.progress(ProgressState::Unset, 0);
		records.progress(ProgressState::Set, 90);
		assert_eq!(records.get("").and_then(|r| r.blocker), Some(Blocker::Question));
		// The next prompt's command maps again.
		records.prompt();
		records.progress(ProgressState::Set, 10);
		assert_eq!(records.get("").map(|r| r.state), Some(State::Working));
	}

	#[test]
	fn model_and_tokens_parse_with_limits_and_state_filtering() {
		let records = after(&["state=working:app=omp:model=anthropic/claude-opus-4.5:tokens=182000"]);
		let root = records.get("").expect("root");
		assert_eq!(root.model.as_deref(), Some("anthropic/claude-opus-4.5"));
		assert_eq!(root.tokens, Some(182_000));

		// `tokens` is ignored on `idle`, accepted on `working`, `blocked`,
		// `done`, `error`.
		let records = after(&[
			"state=idle:id=a:model=gpt-5:tokens=42",
			"state=done:id=b:tokens=99",
			"state=error:id=c:tokens=7",
			"state=blocked:id=d:tokens=12",
		]);
		assert_eq!(records.get("a").and_then(|r| r.model.as_deref()), Some("gpt-5"));
		assert_eq!(records.get("a").and_then(|r| r.tokens), None);
		assert_eq!(records.get("b").and_then(|r| r.tokens), Some(99));
		assert_eq!(records.get("c").and_then(|r| r.tokens), Some(7));
		assert_eq!(records.get("d").and_then(|r| r.tokens), Some(12));

		// Invalid chars or non-numeric tokens drop just that field.
		let records = after(&["state=working:model=bad,model:tokens=12x"]);
		let root = records.get("").expect("root");
		assert_eq!((root.model.as_deref(), root.tokens), (None, None));

		// Past-limit values discard the whole report.
		let too_long_model = "a".repeat(MAX_MODEL + 1);
		let too_long_tokens = "9".repeat(MAX_TOKENS + 1);
		let records = after(&[
			&format!("state=working:model={too_long_model}"),
			&format!("state=working:tokens={too_long_tokens}"),
		]);
		assert!(records.is_empty());
	}

	#[test]
	fn saved_records_restore_in_order_with_their_flags() {
		let mut records = after(&[
			&format!(
				"state=blocked:kind=auth:app=brew:model=anthropic/opus-4.5:tokens=4200:msg={}",
				b64("Password needed")
			),
			&format!("state=working:id=us/east:progress=40:title={}", b64("US East")),
			"state=done:id=eu",
		]);
		let (reports, flags) = records.save();
		assert_eq!(Records::restore(&reports, flags), records);
		records.command();
		let (reports, flags) = records.save();
		assert_eq!(Records::restore(&reports, flags), records);
		records.reset();
		records.progress(ProgressState::Set, 5);
		let (reports, flags) = records.save();
		assert_eq!(Records::restore(&reports, flags), records);
	}
}
