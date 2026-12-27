//! A native window command can synchronously enter *another* window's app.
//! Hold it until every app on the thread returned its client, not just its
//! target.

use std::{
	cell::{Cell, RefCell},
	collections::VecDeque,
};

#[cfg(target_os = "linux")]
use crate::linux::QueuedCommand;
#[cfg(target_os = "macos")]
use crate::mac::QueuedCommand;
#[cfg(windows)]
use crate::win::QueuedCommand;

/// Concrete native commands live inline in the reusable queue.
enum Job {
	#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
	Native(QueuedCommand),
	#[cfg(test)]
	Test(Box<dyn FnOnce()>),
}

impl Job {
	fn run(self) {
		match self {
			#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
			Self::Native(command) => command.apply(),
			#[cfg(test)]
			Self::Test(run) => run(),
		}
	}
}

thread_local! {
	static DEPTH: Cell<usize> = const { Cell::new(0) };
	static DRAINING: Cell<bool> = const { Cell::new(false) };
	static QUEUE: RefCell<VecDeque<Job>> = const { RefCell::new(VecDeque::new()) };
}

/// Held until the platform restores the client borrowed by this callback.
pub(crate) struct Callback;

impl Callback {
	pub(crate) fn enter() -> Self {
		DEPTH.set(DEPTH.get() + 1);
		Self
	}
}

impl Drop for Callback {
	fn drop(&mut self) {
		DEPTH.set(DEPTH.get() - 1);
		if DEPTH.get() == 0 && !DRAINING.get() && !QUEUE.with_borrow(VecDeque::is_empty) {
			if std::thread::panicking() {
				QUEUE.with_borrow_mut(VecDeque::clear);
			} else {
				drain(|| {});
			}
		}
	}
}

/// Native effects can themselves run app callbacks. Don't let those drain
/// past the command that caused them; if a callback unwinds, discard work
/// issued against a client that did not return.
fn drain(run: impl FnOnce()) {
	struct Draining;
	impl Drop for Draining {
		fn drop(&mut self) {
			DRAINING.set(false);
			if std::thread::panicking() {
				QUEUE.with_borrow_mut(VecDeque::clear);
			}
		}
	}
	DRAINING.set(true);
	let _guard = Draining;
	run();
	while let Some(job) = QUEUE.with_borrow_mut(VecDeque::pop_front) {
		job.run();
	}
}

fn schedule(job: Job) {
	if DEPTH.get() != 0 || DRAINING.get() {
		QUEUE.with_borrow_mut(|q| q.push_back(job));
	} else if QUEUE.with_borrow(VecDeque::is_empty) {
		drain(|| job.run());
	} else {
		QUEUE.with_borrow_mut(|q| q.push_back(job));
		drain(|| {});
	}
}

/// Whether commands wait: a callback or another command is running.
#[cfg(target_os = "macos")]
pub(crate) fn is_held() -> bool {
	DEPTH.get() != 0 || DRAINING.get()
}

/// A system tracking/modal loop starts a new event turn. App callbacks it
/// delivers still release their borrows before their commands run, but do
/// not wait until a drag or modal dialog has closed.
#[cfg(any(test, windows, target_os = "macos"))]
pub(crate) fn native_loop<R>(run: impl FnOnce() -> R) -> R {
	struct Resume(bool);
	impl Drop for Resume {
		fn drop(&mut self) {
			DRAINING.set(self.0);
		}
	}
	let _resume = Resume(DRAINING.replace(false));
	run()
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub(crate) fn submit(command: QueuedCommand) {
	schedule(Job::Native(command));
}

#[cfg(test)]
mod tests {
	use std::{cell::RefCell, rc::Rc};

	use super::*;

	fn submit<T: Clone + 'static>(target: &T, f: impl FnOnce(&T) + 'static) {
		let target = target.clone();
		schedule(Job::Test(Box::new(move || f(&target))));
	}

	#[test]
	fn a_native_tracking_loop_delivers_commands_before_it_returns() {
		let log = Rc::new(RefCell::new(Vec::new()));
		let callback = Callback::enter();
		submit(&log, |log| {
			native_loop(|| {
				let callback = Callback::enter();
				submit(log, |log| log.borrow_mut().push(2));
				drop(callback);
				assert_eq!(*log.borrow(), [1, 2]);
			})
		});
		submit(&log, |log| log.borrow_mut().push(1));
		drop(callback);
	}

	#[test]
	fn nested_window_commands_run_after_callbacks_in_submission_order() {
		let log = Rc::new(RefCell::new(Vec::new()));
		let outer = Callback::enter();
		submit(&log, |log| {
			log.borrow_mut().push(1);
			let _callback = Callback::enter();
			submit(log, |log| log.borrow_mut().push(3));
		});
		{
			let _nested = Callback::enter();
			submit(&log, |log| log.borrow_mut().push(2));
		}
		assert!(log.borrow().is_empty());
		drop(outer);
		assert_eq!(*log.borrow(), [1, 2, 3]);
	}
}
