//! Background threads the process's exit waits for.
//!
//! The thread that drops a device's last handle destroys it. Once `exit`
//! runs, so do the graphics driver's exit handlers, and a driver called while
//! or after they run can crash. So whatever hands a [`gpu::Device`] to a
//! thread nothing joins gives it a [`DeviceUse`] too, to let go of last.
//!
//! [`gpu::Device`]: crate::gpu::Device

#[cfg(target_os = "linux")]
use std::sync::Once;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

/// How many [`DeviceUse`]s there are.
static HELD: Mutex<usize> = Mutex::new(0);
/// Notified as [`HELD`] drops to none.
static FREE: Condvar = Condvar::new();

/// Longest an exit waits, so a hung GPU cannot keep the process from ending.
const EXIT_WAIT: Duration = Duration::from_secs(5);

/// A background thread's use of a device: the process's exit waits until it
/// drops.
#[derive(Debug)]
#[must_use = "the exit waits only while it is held"]
pub struct DeviceUse(());

impl DeviceUse {
	/// Begins a use of a device already open. Drop it after the thread's last
	/// handle of the device.
	pub fn begin() -> Self {
		// Exit handlers run last registered first: with the device open, its
		// driver has registered its own, and this one runs before them.
		#[cfg(target_os = "linux")]
		{
			static AT_EXIT: Once = Once::new();
			AT_EXIT.call_once(|| {
				// SAFETY: `settle_at_exit` is an `extern "C" fn()` that never
				// unwinds (it only locks and waits).
				unsafe { libc::atexit(settle_at_exit) };
			});
		}
		*HELD.lock() += 1;
		Self(())
	}
}

impl Drop for DeviceUse {
	fn drop(&mut self) {
		let mut held = HELD.lock();
		*held -= 1;
		if *held == 0 {
			FREE.notify_all();
		}
	}
}

/// Waits until no [`DeviceUse`] is left, for at most five seconds.
///
/// An app calls this once its windows are gone, before it exits: a driver
/// loaded after the first use registered its exit handlers later than ours,
/// so they would run first.
pub fn finish_device_uses() {
	if !settle() {
		tracing::warn!("a background thread did not let go of its GPU device");
	}
}

/// Waits up to [`EXIT_WAIT`] for every use to end; whether they did.
fn settle() -> bool {
	let deadline = Instant::now() + EXIT_WAIT;
	let mut held = HELD.lock();
	while *held > 0 && !FREE.wait_until(&mut held, deadline).timed_out() {}
	*held == 0
}

/// [`settle`] for a process that exits any other way: a headless run, a test.
/// Logs nothing: the main thread's thread-locals are gone by now.
#[cfg(target_os = "linux")]
extern "C" fn settle_at_exit() {
	settle();
}
