//! Windows: where a Tern that stops says why.
//!
//! `tern.exe` is a GUI-subsystem program, so a panic's message goes to a
//! standard error nobody has, and a launch that panics before its window
//! opens just ends (exit code 101; a panic in a window procedure cannot
//! unwind and aborts the process instead). [`install`] makes every panic of
//! the process append an entry to `crash.log` in the state directory
//! (`%LOCALAPPDATA%\Tern`, or `$TERN_CONFIG_DIR` when set), with the build, the
//! thread, the message and a backtrace with the executable's base address
//! ([`stencil_trace::image_base`]: a shipped build is stripped and shows
//! addresses only, which its symbols resolve, `tools/build/package-tern.sh`).
//! A window launch also says so in a message box when it is the main thread
//! that panicked, which no panic survives.

use std::{
	backtrace::Backtrace,
	fs::{self, OpenOptions},
	io::{self, Write as _},
	panic::PanicHookInfo,
	path::{Path, PathBuf},
};

/// The log's name in the state directory.
const FILE: &str = "crash.log";

/// The log starts over once it holds more than this many bytes: the newest
/// crashes are the ones reported.
const CAP: u64 = 512 << 10;

/// Where [`install`]'s entries go (`None` without a state directory).
pub fn path() -> Option<PathBuf> {
	crate::daemon::state_dir().map(|dir| dir.join(FILE))
}

/// Makes every panic of this process append an entry to [`path`].
///
/// With `window` (a window launch, not the daemon or a command line) the
/// main thread's panic also shows in a message box, since nothing else tells
/// the user why no window opened.
pub fn install(window: bool) {
	let previous = std::panic::take_hook();
	std::panic::set_hook(Box::new(move |info| {
		let logged = path().filter(|path| append(path, &entry(info)).is_ok());
		previous(info);
		// A pane restore's panic is caught ([`crate::unwind::isolate`]):
		// that pane is skipped and the window opens. A surface view's is
		// too: that view shows a notice instead.
		let caught = crate::unwind::isolating() || tern_surface::view::isolating();
		if window && !caught && std::thread::current().name() == Some("main") {
			let report = logged.map_or_default(|path| {
				stencil_i18n::tr!(
					"cli.crashlog.the_details_were_written_to",
					value_1 = stencil_i18n::Arg::display(&(path.display())),
				)
			});
			let message = stencil_i18n::tr!(
				"cli.crashlog.tern_stopped_unexpectedly",
				info = stencil_i18n::Arg::display(&info),
				report = stencil_i18n::Arg::display(&report),
			);
			// On a thread of its own: the box's message loop would run this
			// thread's window procedure, which the panic may have interrupted
			// with the window's state borrowed.
			let shown = stencil_thread::Builder::new("tern-crash-box", stencil_thread::Qos::User)
				.spawn(move || stencil_os::console::alert("Tern", &message));
			if let Ok(shown) = shown {
				let _ = shown.join();
			}
		}
	}));
}

/// One log entry for `info`: a header naming the build and the process,
/// then the panic and the backtrace.
fn entry(info: &PanicHookInfo<'_>) -> String {
	let thread = std::thread::current();
	let role = std::env::args()
		.nth(1)
		.unwrap_or_else(|| String::from("window"));
	format!(
		"[{time}] tern {version} ({commit}) pid {pid} ({role}) image base {base:#x}\nthread \
		 '{thread}' {info}\n{backtrace:#}\n\n",
		time = jiff::Timestamp::now(),
		version = crate::VERSION,
		commit = crate::commit().unwrap_or("development"),
		pid = std::process::id(),
		base = stencil_trace::image_base(),
		thread = thread.name().unwrap_or("<unnamed>"),
		backtrace = Backtrace::force_capture(),
	)
}

/// Appends `entry` to the log at `path`, creating it and its directory.
fn append(path: &Path, entry: &str) -> io::Result<()> {
	if let Some(dir) = path.parent() {
		fs::create_dir_all(dir)?;
	}
	if fs::metadata(path).is_ok_and(|meta| meta.len() > CAP) {
		let _ = fs::remove_file(path);
	}
	let mut file = OpenOptions::new().create(true).append(true).open(path)?;
	file.write_all(entry.as_bytes())
}
