//! Process-owned idle sleep assertions, independent of any window or display.

#[cfg(not(target_os = "linux"))]
use std::future::{Ready, ready};
use std::io;

#[cfg(target_os = "macos")]
use objc2_foundation::NSString;

#[cfg_attr(target_os = "linux", path = "sleep/linux.rs")]
#[cfg_attr(target_os = "macos", path = "sleep/macos.rs")]
#[cfg_attr(windows, path = "sleep/windows.rs")]
mod imp;

#[cfg(target_os = "macos")]
pub use imp::AssertionKind;

/// Outstanding OS power assertion. Dropping it lets the original sleep policy
/// apply again.
#[must_use]
pub struct SleepInhibitor {
	_guard: imp::Inhibitor,
}

/// Requests that the OS keep the system awake without keeping the display
/// awake.
///
/// # Errors
/// The session or system power manager is unavailable or refuses the assertion.
#[cfg(target_os = "linux")]
pub async fn inhibit(reason: &str) -> io::Result<SleepInhibitor> {
	imp::inhibit(reason)
		.await
		.map(|guard| SleepInhibitor { _guard: guard })
}

/// Requests that the OS keep the system awake without keeping the display
/// awake.
///
/// # Errors
/// The OS refuses the assertion.
#[cfg(not(target_os = "linux"))]
pub fn inhibit(reason: &str) -> Ready<io::Result<SleepInhibitor>> {
	ready(imp::inhibit(reason).map(|guard| SleepInhibitor { _guard: guard }))
}

/// A macOS window's choice of system or display assertion.
///
/// # Errors
/// IOKit refuses the assertion.
#[cfg(target_os = "macos")]
pub fn assert_idle(kind: AssertionKind, reason: &NSString) -> io::Result<SleepInhibitor> {
	imp::acquire(kind, reason).map(|guard| SleepInhibitor { _guard: guard })
}
