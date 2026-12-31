//! Holds one host sleep assertion while any remote connection is active.

use std::{
	collections::{HashMap, hash_map::Entry},
	future::pending,
	time::{Duration, Instant},
};

use tokio::task::AbortHandle;

use super::{Request, screen};
use crate::settings::RemoteSleepSettings;

/// How long [`RemoteSleep::release`] waits for the OS assertion to be gone.
const RELEASE_LIMIT: Duration = Duration::from_secs(1);

/// Per-connection activity and the daemon's single outstanding power assertion.
#[derive(Default)]
pub(super) struct RemoteSleep {
	// Keep idle connections here too: their next input reactivates them.
	last_input: HashMap<u64, Instant>,
	latest:     Option<Instant>,
	window:     Option<Duration>,
	inhibitor:  Option<Inhibitor>,
}

impl RemoteSleep {
	/// Re-evaluates the window without replacing any client's last input time.
	pub(super) fn configure(&mut self, settings: RemoteSleepSettings) {
		self.window = settings
			.enabled
			.then(|| Duration::from_mins(u64::from(settings.idle_minutes.max(1))));
	}

	/// The initial hello counts once, not again when a window changes what it
	/// shows. A new connection also asks the OS again after a refusal, which
	/// input does not: it would ask at every key.
	pub(super) fn joined(&mut self, id: u64, now: Instant) {
		if let Entry::Vacant(slot) = self.last_input.entry(id) {
			slot.insert(now);
			self.latest = Some(now);
			self.inhibitor.take_if(|held| held.task.is_finished());
		}
	}

	/// Removes a disconnected client from the policy.
	pub(super) fn left(&mut self, id: u64) {
		if let Some(last) = self.last_input.remove(&id)
			&& self.latest == Some(last)
		{
			self.latest = self.last_input.values().copied().max();
		}
	}

	/// Renews the window for a known remote connection.
	pub(super) fn input(&mut self, id: u64, now: Instant) {
		if let Some(last) = self.last_input.get_mut(&id) {
			*last = now;
			self.latest = Some(now);
		}
	}

	/// How long at least one remote client remains active without more input.
	pub(super) fn active_for(&self, now: Instant) -> Option<Duration> {
		let left = self
			.window?
			.saturating_sub(now.duration_since(self.latest?));
		(!left.is_zero()).then_some(left)
	}

	/// Applies the current policy and wakes the daemon at the last active
	/// client's deadline.
	pub(super) fn wait(&mut self, now: Instant, timeout_ms: i32) -> i32 {
		if let Some(left) = self.active_for(now) {
			self.inhibitor.get_or_insert_with(Inhibitor::start);
			timeout_ms.min(i32::try_from(left.as_millis()).unwrap_or(i32::MAX).max(1))
		} else {
			self.inhibitor = None;
			timeout_ms
		}
	}

	/// Releases the OS assertion even if clients still appear active, and
	/// waits until it is gone: the process exits, becomes another image or
	/// stops its other threads next, and nothing would release it then.
	pub(super) fn release(&mut self) {
		if let Some(inhibitor) = self.inhibitor.take() {
			inhibitor.task.abort();
			// Nothing is ever sent: the task's end disconnects the channel.
			let _ = inhibitor.released.recv_timeout(RELEASE_LIMIT);
		}
	}
}

/// A pending or held assertion, cancelled by its drop without waiting for the
/// OS to hear.
struct Inhibitor {
	task:     AbortHandle,
	/// Disconnects once the task has let go of the assertion.
	released: flume::Receiver<()>,
}

impl Inhibitor {
	fn start() -> Self {
		let (done, released) = flume::bounded(0);
		let task = stencil_os::io(stencil_thread::Qos::Utility).spawn(async move {
			// Bound first, so it drops after the assertion below.
			let _done = done;
			match stencil_os::sleep::inhibit("Tern remote client active").await {
				Ok(_held) => pending::<()>().await,
				Err(error) => tracing::warn!(%error, "cannot inhibit sleep for active remote clients"),
			}
		});
		Self { task: task.abort_handle(), released }
	}
}

impl Drop for Inhibitor {
	fn drop(&mut self) {
		self.task.abort();
	}
}

/// Only interactive requests count, not frame credits, focus reports or other
/// viewer traffic.
pub(super) fn user_input(request: &Request, acted: bool) -> bool {
	match request {
		Request::Input { bytes, .. } => {
			!bytes.is_empty()
				&& (acted || bytes.starts_with(b"\x1b[<") || bytes.starts_with(b"\x1b[M"))
		},
		Request::Key { .. }
		| Request::Paste { .. }
		| Request::Mouse { .. }
		| Request::PluginUiInput { .. }
		| Request::File(crate::files::wire::Request::Edit { .. }) => true,
		Request::Screen {
			request:
				screen::Request::Pointer { .. }
				| screen::Request::Wheel { .. }
				| screen::Request::Key { .. }
				| screen::Request::Text(_)
				| screen::Request::Clipboard(_),
			..
		} => true,
		_ => false,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn remote_sleep_tracks_the_last_active_connection_without_dropping_idle_ones() {
		let start = Instant::now();
		let at = |minutes| start + Duration::from_mins(minutes);
		let mut sleep = RemoteSleep::default();
		sleep.joined(1, at(0));
		assert_eq!(sleep.active_for(at(0)), None);

		sleep.configure(RemoteSleepSettings { enabled: true, ..Default::default() });
		assert_eq!(sleep.active_for(at(0)), Some(Duration::from_mins(45)));
		sleep.joined(2, at(20));
		sleep.joined(1, at(25)); // Another hello isn't another connection.
		assert_eq!(sleep.active_for(at(44)), Some(Duration::from_mins(21)));
		sleep.left(2);
		assert_eq!(sleep.active_for(at(44)), Some(Duration::from_mins(1)));
		assert_eq!(sleep.active_for(at(45)), None);

		sleep.input(2, at(46)); // A disconnected connection cannot reactivate it.
		assert_eq!(sleep.active_for(at(46)), None);
		sleep.input(1, at(46));
		assert_eq!(sleep.active_for(at(46)), Some(Duration::from_mins(45)));
		sleep.configure(RemoteSleepSettings { enabled: true, idle_minutes: 5 });
		assert_eq!(sleep.active_for(at(50)), Some(Duration::from_mins(1)));
		sleep.configure(RemoteSleepSettings::default());
		assert_eq!(sleep.active_for(at(50)), None);
		sleep.configure(RemoteSleepSettings { enabled: true, idle_minutes: 0 });
		assert_eq!(sleep.active_for(at(46)), Some(Duration::from_mins(1)));
		sleep.left(1);
		assert_eq!(sleep.active_for(at(50)), None);
	}
}
