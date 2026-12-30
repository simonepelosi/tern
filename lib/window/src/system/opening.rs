//! Serial external opens and reveals. Only the target travels through the
//! blocking call; the window, its wake and the rest of the queue belong to the
//! document.

use std::{collections::VecDeque, fmt, sync::Arc};

use parking_lot::Mutex;
use stencil_platform::HostError;
#[cfg(any(target_os = "macos", windows))]
use stencil_platform::OpenTarget;
use stencil_thread::{Qos, Wake, blocking};

use super::{Call, SystemEvent, shell_failure};

/// The blocking part of an open, including URL and filesystem checks.
#[cfg(any(target_os = "macos", windows))]
pub(super) fn open(call: &Call) -> Result<(), HostError> {
	match call {
		Call::OpenUrl(url) => OpenTarget::Url(url),
		Call::OpenPath(path) => OpenTarget::Path(path),
		Call::RevealPath(path) => OpenTarget::Reveal(path),
		Call::PermissionSettings(permission) => {
			OpenTarget::Url(permission.settings_url().ok_or(HostError::Unsupported)?)
		},
		_ => unreachable!("only external opens and reveals run on a worker"),
	}
	.open()
}

/// Pending work is owned here, not by the closure the OS may refuse to start.
enum State {
	Queued(Call),
	Running,
	Finished(Option<SystemEvent>),
}

struct Opening {
	state: Mutex<State>,
	wake:  Wake,
}

impl Opening {
	/// The worker takes the request once, or its caller recovers it on spawn
	/// failure.
	fn take(&self) -> Call {
		let State::Queued(call) = std::mem::replace(&mut *self.state.lock(), State::Running) else {
			unreachable!("the launch has exactly one owner");
		};
		call
	}
}

/// One document's shell calls. A blocked launch never holds the result lock
/// or forces another document's launches to wait behind it.
#[derive(Default)]
pub(super) struct Shell {
	active:  Option<Arc<Opening>>,
	waiting: VecDeque<Call>,
}

impl fmt::Debug for Shell {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Shell")
			.field("busy", &self.busy())
			.field("waiting", &self.waiting.len())
			.finish()
	}
}

impl Shell {
	pub(super) const fn busy(&self) -> bool {
		self.active.is_some()
	}

	pub(super) fn defer(&mut self, call: Call) {
		self.waiting.push_back(call);
	}

	/// Take a finished request before issuing any later shell call, even if it
	/// ran successfully and produced no event.
	pub(super) fn next(&mut self, events: &mut Vec<SystemEvent>) -> Option<Call> {
		if let Some(active) = &self.active {
			let mut state = active.state.lock();
			let State::Finished(failure) = &mut *state else {
				return None;
			};
			if let Some(event) = failure.take() {
				events.push(event);
			}
			drop(state);
			self.active = None;
		}
		self.waiting.pop_front()
	}

	/// Runs `call` on a worker when it waits on another app, which may never
	/// answer. Gives back a call the window's host has to run itself.
	pub(super) fn submit(
		&mut self,
		call: Call,
		wake: impl Fn() + Send + Sync + 'static,
		launch: impl FnOnce(&Call) -> Result<(), HostError> + Send + 'static,
		events: &mut Vec<SystemEvent>,
	) -> Option<Call> {
		match call {
			Call::OpenUrl(_)
			| Call::OpenPath(_)
			| Call::RevealPath(_)
			| Call::PermissionSettings(_) => {
				self.start(call, wake, launch, events);
				None
			},
			call => Some(call),
		}
	}

	fn start(
		&mut self,
		call: Call,
		wake: impl Fn() + Send + Sync + 'static,
		launch: impl FnOnce(&Call) -> Result<(), HostError> + Send + 'static,
		events: &mut Vec<SystemEvent>,
	) {
		let job =
			Arc::new(Opening { state: Mutex::new(State::Queued(call)), wake: Wake::new(wake) });
		let reply = Arc::downgrade(&job);
		let spawned = blocking::run_long("stencil-open", Qos::User, move || {
			let Some(call) = reply.upgrade().map(|job| job.take()) else {
				return;
			};
			let result = launch(&call);
			// Closing the document releases its proxy even while the OS is stuck.
			if let Some(job) = reply.upgrade() {
				let failure = result.err().map(|error| shell_failure(call, error));
				*job.state.lock() = State::Finished(failure);
				job.wake.wake();
			}
		});
		match spawned {
			Ok(()) => self.active = Some(job),
			Err(error) => events.push(shell_failure(job.take(), HostError::Failed(error.to_string()))),
		}
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use parking_lot::Condvar;

	use super::*;

	#[derive(Default)]
	struct Signal(Mutex<bool>, Condvar);

	impl Signal {
		fn send(&self) {
			*self.0.lock() = true;
			self.1.notify_one();
		}

		fn wait(&self) {
			let mut ready = self.0.lock();
			let _ = self
				.1
				.wait_while_for(&mut ready, |ready| !*ready, Duration::from_secs(2));
			assert!(*ready, "worker did not signal");
		}
	}

	#[test]
	fn failed_open_releases_later_calls_in_order_with_the_original_error() {
		let mut shell = Shell::default();
		let mut events = Vec::new();
		let release = Arc::new(Signal::default());
		let blocked = Arc::clone(&release);
		let woken = Arc::new(Signal::default());
		let wake = Arc::clone(&woken);
		let first = Call::OpenPath("first".into());
		let second = Call::OpenUrl("mailto:second".into());
		let third = Call::TrashPath("first".into());
		shell.start(
			first.clone(),
			move || wake.send(),
			move |_| {
				blocked.wait();
				Err(HostError::Failed("launch refused".into()))
			},
			&mut events,
		);
		shell.defer(second.clone());
		shell.defer(third.clone());
		assert_eq!(shell.next(&mut events), None);
		assert!(events.is_empty());
		release.send();
		woken.wait();
		assert_eq!(shell.next(&mut events), Some(second.clone()));

		// A successful launch must also wake the document for its queued trash.
		let woken = Arc::new(Signal::default());
		let wake = Arc::clone(&woken);
		shell.start(second, move || wake.send(), |_| Ok(()), &mut events);
		woken.wait();
		assert_eq!(shell.next(&mut events), Some(third));
		assert_eq!(shell.next(&mut events), None);
		assert_eq!(events, [SystemEvent::Failed {
			call:  first,
			error: HostError::Failed("launch refused".into()),
		}]);
	}

	#[test]
	fn stuck_reveal_leaves_the_window_free_and_holds_back_a_later_trash() {
		let mut shell = Shell::default();
		let mut events = Vec::new();
		let release = Arc::new(Signal::default());
		let blocked = Arc::clone(&release);
		let woken = Arc::new(Signal::default());
		let wake = Arc::clone(&woken);
		let left = shell.submit(
			Call::RevealPath("shown".into()),
			move || wake.send(),
			move |_| {
				blocked.wait();
				Ok(())
			},
			&mut events,
		);
		assert_eq!(left, None, "the window's thread was left to wait for the file manager");
		let trash = Call::TrashPath("shown".into());
		shell.defer(trash.clone());
		assert_eq!(shell.next(&mut events), None);
		release.send();
		woken.wait();
		assert_eq!(shell.next(&mut events), Some(trash.clone()));
		// The Recycle Bin's prompts need the window as their owner.
		assert_eq!(shell.submit(trash.clone(), || {}, |_| Ok(()), &mut events), Some(trash));
		assert!(events.is_empty());
	}

	#[test]
	fn closing_while_opening_releases_the_window_before_launch_returns() {
		let mut shell = Shell::default();
		let window = Arc::new(Signal::default());
		let weak = Arc::downgrade(&window);
		let started = Arc::new(Signal::default());
		let entered = Arc::clone(&started);
		let release = Arc::new(Signal::default());
		let blocked = Arc::clone(&release);
		shell.start(
			Call::OpenPath("slow".into()),
			move || window.send(),
			move |_| {
				entered.send();
				blocked.wait();
				Ok(())
			},
			&mut Vec::new(),
		);
		started.wait();
		drop(shell);
		let released = weak.upgrade().is_none();
		release.send();
		assert!(released);
	}
}
