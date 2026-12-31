//! The `tern-settings` thread: writes `settings.json` off the window's
//! thread, where a read, write and rename can stall the UI (on Windows a
//! virus scanner opens every new file). A save replaces only pending edits
//! to the same preferences; a failed write is kept for [`take_failure`] and
//! wakes the window that saved. Every window of the process shares the thread.

use std::{path::PathBuf, sync::LazyLock};

use parking_lot::{Condvar, Mutex, MutexGuard};
use serde_json::Value;
use stencil_thread::Wake;

use super::ui_state::{self, Edits, RELAY};

/// One save: the changed settings for `dir`, and the window to wake should
/// it fail.
pub(super) struct Save {
	/// The folder `settings.json` goes in.
	pub dir:   PathBuf,
	/// Edits to apply to the latest file, including resets.
	pub edits: Edits,
	/// Woken when the write fails.
	pub wake:  Wake,
}

/// What the savers and the thread share.
#[derive(Default)]
struct State {
	/// The newest save the thread has not taken yet.
	queued:  Option<Save>,
	/// The relay switch no write has put in the file yet. Unlike other edits
	/// it goes with the save after a failed one too: the file would go on
	/// allowing what the user turned off.
	relay:   Option<bool>,
	/// How many saves turned the relay switch.
	turns:   u64,
	/// The thread is writing a save it took.
	writing: bool,
	/// Why the last write failed, until a window takes it.
	failure: Option<String>,
}

/// The shared state and its signal (a save queued, a write done).
static STATE: LazyLock<(Mutex<State>, Condvar)> = LazyLock::new(Default::default);

/// Whether the thread runs, started by the first save (`false`: it could
/// not start, saves write on the saver's thread).
static STARTED: LazyLock<bool> = LazyLock::new(|| {
	stencil_thread::Builder::new("tern-settings", stencil_thread::Qos::Background)
		.spawn(run)
		.inspect_err(|error| tracing::warn!(%error, "cannot start the settings writer"))
		.is_ok()
});

/// Hands `save` to the thread.
pub(super) fn queue(save: Save) {
	if let Some(relay) = save.edits.get(RELAY) {
		let mut state = STATE.0.lock();
		// Only off is saved: taken out of the file, it is on.
		state.relay = Some(relay.is_none());
		state.turns += 1;
	}
	if !*STARTED {
		write(save);
		return;
	}
	let (state, signal) = &*STATE;
	let mut guard = state.lock();
	if let Some(pending) = &mut guard.queued {
		debug_assert_eq!(pending.dir, save.dir);
		pending.edits.extend(save.edits);
		pending.wake = save.wake;
	} else {
		guard.queued = Some(save);
	}
	signal.notify_all();
}

/// Waits until every queued save is written.
pub(super) fn flush() {
	let (state, signal) = &*STATE;
	let mut state = state.lock();
	while state.queued.is_some() || state.writing {
		signal.wait(&mut state);
	}
}

/// How many saves turned the relay switch, while the file holds them all
/// (`None`: one is not written yet). The same count before and after a read
/// of the file means no switch of this process's own outdates it.
pub(super) fn relay_turns() -> Option<u64> {
	let state = STATE.0.lock();
	state.relay.is_none().then_some(state.turns)
}

/// Why the last write failed, once.
pub(super) fn take_failure() -> Option<String> {
	STATE.0.lock().failure.take()
}

/// Thread body: writes each save it takes.
fn run() {
	let (state, signal) = &*STATE;
	let mut guard = state.lock();
	loop {
		let Some(save) = guard.queued.take() else {
			signal.wait(&mut guard);
			continue;
		};
		guard.writing = true;
		MutexGuard::unlocked(&mut guard, || write(save));
		guard.writing = false;
		signal.notify_all();
	}
}

/// Writes `save`, keeping and reporting a failure.
fn write(mut save: Save) {
	let relay = STATE.0.lock().relay;
	if let Some(on) = relay {
		let off = (!on).then_some(Value::Bool(false));
		save.edits.insert(RELAY.to_owned(), off);
	}
	let Err(error) = ui_state::save(&save.dir, save.edits) else {
		let mut state = STATE.0.lock();
		// Turned again during the write: the next save's to write.
		if state.relay == relay {
			state.relay = None;
		}
		return;
	};
	tracing::error!(%error, "cannot save settings");
	STATE.0.lock().failure = Some(error.to_string());
	save.wake.wake();
}
