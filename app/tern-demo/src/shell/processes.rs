//! The programs running on the demo computer, for `ps`, `top` and `kill`.

use std::{
	collections::BTreeMap,
	sync::{Arc, LazyLock},
	time::Instant,
};

use parking_lot::Mutex;

use super::io::Cancel;

/// A running program.
#[derive(Clone)]
pub(super) struct Process {
	/// Which terminal it runs in.
	pub(super) place:   u32,
	/// Its command line.
	pub(super) line:    String,
	/// When it started.
	pub(super) started: Instant,
	/// Stops it; a shell has none.
	pub(super) cancel:  Option<Arc<Cancel>>,
}

/// All running programs and the next number.
struct Table {
	/// By number.
	running: BTreeMap<u32, Process>,
	/// The number of the next program.
	next:    u32,
	/// The terminal of the next shell.
	place:   u32,
}

/// When the first shell of this run of the app started.
static STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);

/// The programs running now.
static TABLE: Mutex<Table> =
	Mutex::new(Table { running: BTreeMap::new(), next: 101, place: 0 });

/// A program's place in the table, given back when dropped.
pub(super) struct Entry(pub(super) u32);

impl Drop for Entry {
	fn drop(&mut self) {
		TABLE.lock().running.remove(&self.0);
	}
}

/// Enters a shell called `line`, on a terminal of its own.
pub(super) fn enter_shell(line: String) -> Entry {
	LazyLock::force(&STARTED);
	let mut table = TABLE.lock();
	let place = table.place;
	table.place += 1;
	table.enter(Process { place, line, started: Instant::now(), cancel: None })
}

/// Enters the command `line` run by the shell `parent`, stopped by `cancel`.
pub(super) fn enter(parent: u32, line: String, cancel: Arc<Cancel>) -> Entry {
	let mut table = TABLE.lock();
	let place = table.running.get(&parent).map_or(0, |shell| shell.place);
	table.enter(Process { place, line, started: Instant::now(), cancel: Some(cancel) })
}

impl Table {
	/// Adds `process`.
	fn enter(&mut self, process: Process) -> Entry {
		let pid = self.next;
		self.next += 1;
		self.running.insert(pid, process);
		Entry(pid)
	}
}

/// The programs running now, by number.
pub(super) fn running() -> Vec<(u32, Process)> {
	TABLE
		.lock()
		.running
		.iter()
		.map(|(&pid, process)| (pid, process.clone()))
		.collect()
}

/// When the demo computer started.
pub(super) fn started() -> Instant {
	*STARTED
}
