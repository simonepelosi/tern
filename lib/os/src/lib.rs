//! OS primitives with no windowing host attached: other [`mod@process`]es
//! (signals, exits, sessions) and child processes' pipes, owner-only files,
//! unfollowed opens and symlinks ([`fs`]), the [`user`]'s ids, account,
//! name, host and directories, the Windows [`console`] of a GUI-subsystem
//! program, Windows user SIDs ([`sid`], which [`fs`] needs), the user's
//! [`trash`], the heap's free [`memory`], async I/O in a `stencil-thread`
//! quality of service class (a shared tokio runtime per class, [`io`], with
//! [`unblock`], [`block_on`] and [`lookup`]; [`bounded`] helper output),
//! Unix [`signal`]s as events and the terminal going away ([`hangup`]),
//! [`errno`], descriptor flags and passing descriptors to another process
//! ([`fd`]), program lookup, raw path bytes and `file://` URLs ([`path`]),
//! interface addresses ([`net`]), the process's open-file limit on Unix
//! ([`open_files`]), the process macOS holds responsible for a program's
//! privacy permissions ([`responsibility`]), desktop [`sleep`] assertions,
//! the phone or tablet the process runs on (`device`), sshd's `StrictModes`
//! rule for who could have written a file ([`strict`]) and file system
//! [`watch`]es.
//!
//! None needs a main thread or an event loop: every call runs on any thread,
//! and watches deliver on threads of their own.

#[cfg(not(any(
	target_os = "macos",
	target_os = "ios",
	target_os = "android",
	windows,
	target_os = "linux",
	wasm
)))]
compile_error!("stencil-os supports macOS, iOS, Android, Windows, Linux and wasm32 only");

#[cfg(native)]
pub mod bounded;
pub mod console;
#[cfg(any(target_os = "ios", target_os = "android"))]
pub mod device;
#[cfg(unix)]
pub mod errno;
#[cfg(unix)]
pub mod fd;
pub mod fs;
#[cfg(native)]
pub mod hangup;
/// Translations for OS, file and trash errors and permission warnings.
pub mod i18n;
pub mod memory;
#[cfg(native)]
pub mod net;
#[cfg(unix)]
pub mod open_files;
pub mod path;
pub mod process;
#[cfg(target_os = "macos")]
pub mod responsibility;
#[cfg(native)]
mod runtime;
#[cfg(windows)]
pub mod sid;
#[cfg(unix)]
pub mod signal;
#[cfg(desktop)]
pub mod sleep;
#[cfg(all(unix, hosts))]
pub mod strict;
pub mod trash;
pub mod user;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub mod watch;

#[cfg(native)]
pub use runtime::{block_on, io, lookup, unblock, unblock_long};
