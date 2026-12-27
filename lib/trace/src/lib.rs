//! Diagnostics for every Stencil process: a log file by default, profiles on
//! demand.
//!
//! Crates log and mark spans through the [`tracing`] facade; a binary calls
//! [`init`] once, first thing in `main`, with a [`Config`] naming the app,
//! the process's role, the app's own log targets, the prefix of the
//! variables below and its profiles' defaults (`stencil_window::cli::run`
//! and `stencil_harness::cli::run` do for every app's window, `serve` and
//! `shot`; an app's helper
//! processes, such as a daemon, do for theirs; the WebAssembly modules in
//! `mount`). Without it, in tests and libraries' examples, nothing listens
//! and every callsite costs one relaxed load.
//!
//! # Outputs
//!
//! - **Log file** `<dir>/<role>.log`: our targets (`stencil_*` and the app's
//!   own, [`Config::with_targets`]) from `info`, dependencies from `warn`.
//!   `<dir>` is `~/Library/Logs/<App>` on Apple systems,
//!   `%LOCALAPPDATA%\<App>\Logs` on Windows, `$XDG_STATE_HOME/<app>/logs`
//!   elsewhere, the app's own ([`Config::with_log_dir`]), or `STENCIL_LOG_DIR`.
//!   A line is formatted on the thread that logs it into memory; a background
//!   thread writes it (at once for warnings and errors, within a second
//!   otherwise), and [`flush`] does on demand: the panic hook and process exit
//!   call it ([`flush_soon`] asks the thread without waiting). The file moves
//!   to `<role>.1.log` at 16 MiB (`<role>.2.log` is the oldest kept). Each line
//!   carries local time and the process id.
//! - **Standard error**: warnings and errors. A command's own output for the
//!   person running it (a server's per-connection lines among them) stays
//!   [`errln!`], with an `info!` of the same line for the file.
//! - **Profile** ([`profile`]): spans and events as a Chrome trace,
//!   `<dir>/<role>-<time>-<pid>.trace.json`, to open in
//!   <https://ui.perfetto.dev> or `chrome://tracing`; from launch with
//!   `STENCIL_TRACE`, or between the control protocol's `trace start` and
//!   `trace stop`.
//! - **Recent log** ([`ring`]): the last few thousand events the log file lets
//!   through, in memory, for viewers inside the process (the devtools Console).
//! - **Panics** log their message, thread, location, [`image_base`] and full
//!   backtrace (each frame's address, for the symbols of a stripped build) as
//!   an error, then run the previous hook. With [`Config::with_crash_reports`]
//!   a panic also leaves a bounded crash report for the app to send
//!   ([`crash`]): `<dir>/crashes/<ms>-<pid>.json`.
//! - **`log` records** (naga, ureq, rustls) arrive as events of their module's
//!   target.
//!
//! In a browser the log is the console (`localStorage.STENCIL_LOG` sets its
//! directives) and there is no file or profile.
//!
//! CI shipping builds omit automatic tracing file/line/module metadata and
//! location-derived event names. Default targets become crate names, so use
//! `stencil_harness=trace`, not `stencil_harness::control=trace`, in their
//! filters.
//! Explicit semantic targets, span names, messages and fields remain intact;
//! private debug-symbol sidecars still resolve crash addresses. Developer
//! builds retain module-level targets and source locations.
//!
//! # Environment
//!
//! The variables below are named `STENCIL_*` by default; an app's
//! [`Config::with_env_prefix`] renames them (`MYAPP_LOG`).
//!
//! - `STENCIL_LOG=DIRECTIVES` replaces the filter of the log file and standard
//!   error: comma-separated `target=level` (a target prefix: `stencil` is every
//!   workspace crate, `stencil_term::vt` one module) and a bare level for the
//!   rest. `STENCIL_LOG=debug`,
//!   `STENCIL_LOG=warn,stencil_harness::control=trace`.
//! - `STENCIL_TRACE=1` records a profile from launch with the default
//!   directives ([`profile::start`]); `STENCIL_TRACE=DIRECTIVES` chooses what.
//! - `STENCIL_LOG_DIR=DIR` moves the log files and profiles.
//!
//! # Conventions
//!
//! Every crate uses `tracing`'s macros (never `log`, never `eprintln!` for
//! diagnostics). The target is the module path, so a message needs no
//! `crate:` prefix.
//!
//! | Level | For | Budget |
//! |---|---|---|
//! | `error!` | A failure that loses work or breaks a feature: a save failed, the daemon died, the GPU device was lost. | Rare |
//! | `warn!` | Degraded but going on: a fallback taken, an unexpected error handled or swallowed, bad input from outside. | Rare |
//! | `info!` | Lifecycle: process, window, daemon, server, connection start and end; the GPU adapter; settings loaded; updates. | ≤ 1/s |
//! | `debug!` | What a person debugging needs: requests and replies (kinds, not payloads), processes spawned and how they ended, state transitions, cache resets. | ≤ 100/s |
//! | `trace!` | High-frequency detail, one per batch (a read, a message), never per byte, cell, glyph or element. | Batches |
//!
//! Spans are for profiles. `trace_span!` for anything that can run per frame
//! or more often (a frame's phases, a pass, a pane's paint); `debug_span!`
//! only for coarse work, a few a second at most (open a file, a git
//! snapshot, a highlight job, an index build). Never `info_span!` or above:
//! the log file would build every span.
//!
//! ```ignore
//! let _span = tracing::trace_span!("layout", boxes = dirty.len()).entered();
//! tracing::warn!(path = %path.display(), error = %e, "cannot save the session");
//! ```
//!
//! - Names are short `snake_case` nouns of the work (`frame`, `style`,
//!   `git_status`); messages are lowercase, without a trailing period, and say
//!   what happened.
//! - Fields are `snake_case`: `error = %e`, `path = %path.display()`, `bytes`,
//!   `count`, `elapsed = ?duration`, `pid`, `program`, `status`. Field values
//!   are evaluated only when the callsite is enabled, so they may compute; but
//!   `Span::record` evaluates its value always: guard expensive ones with
//!   `span.is_disabled()`.
//! - `#[tracing::instrument]` always with `skip_all` (and `level = "trace"` or
//!   `"debug"`, explicit `fields(...)`); never `ret` or `err`: log an error
//!   where it is handled, not on its way up.
//! - Futures take a span with `.instrument(span)`; an entered guard never lives
//!   across an `.await`.
//! - Threads are named (`stencil_thread::Builder::new` takes the name; pool
//!   threads are `stencil-<class>-N`): profiles and log lines show the name.
//! - Never log secrets or people's content: tokens, keys, passwords, cookies,
//!   clipboard, terminal input and output, file contents, environment values,
//!   command lines of the user's own commands (their program name is fine),
//!   URLs' queries.
//! - What a person running a command reads (usage, results, prompts, a server's
//!   banner) goes to standard output or error with [`outln!`]/[`errln!`]: their
//!   reader may leave first (a closed pipe, terminal or SSH session), which
//!   drops the line where `println!`/`eprintln!` panic.

#[cfg(wasm)]
mod console;
#[cfg(native)]
pub mod crash;
#[cfg(native)]
mod file;
#[cfg(desktop)]
pub mod freeze;
mod i18n;
#[cfg(native)]
mod native;
#[cfg(native)]
pub mod profile;
#[cfg(native)]
pub mod ring;
#[cfg(native)]
mod sample;
#[cfg(native)]
pub mod summary;

#[cfg(native)]
pub use crash::crash_context;
#[cfg(native)]
pub use native::image_base;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::filter::Targets;

/// `println!` that drops the line when nobody reads standard output any more
/// (a closed pipe, terminal or SSH session), where `println!` panics: a
/// command's results, a server's banner.
#[macro_export]
macro_rules! outln {
	($($arg:tt)*) => {{
		use ::std::io::Write as _;
		let _ = ::std::writeln!(::std::io::stdout().lock(), $($arg)*);
	}};
}

/// `eprintln!` that drops the line when nobody reads standard error any more,
/// like [`outln!`]: usage, failures and a server's per-connection lines.
#[macro_export]
macro_rules! errln {
	($($arg:tt)*) => {{
		use ::std::io::Write as _;
		let _ = ::std::writeln!(::std::io::stderr().lock(), $($arg)*);
	}};
}

/// The framework's target prefix (`stencil_ui::paint`): every [`Config`]
/// counts it among its own.
const FRAMEWORK: &str = "stencil";

/// The prefix of the variables that steer diagnostics without
/// [`Config::with_env_prefix`] (`STENCIL_LOG`).
const ENV_PREFIX: &str = "STENCIL";

/// Who logs: the app, which names the log directory, and this process's part
/// in it, which names its files; the app's own log targets, the variables
/// that steer it and its profiles' defaults.
#[derive(Clone, Copy, Debug)]
pub struct Config<'a> {
	/// The app's display name (`Example`).
	app:     &'a str,
	/// The process's part (`example`, `example-daemon`).
	role:    &'a str,
	/// The app's own target prefixes besides [`FRAMEWORK`].
	targets: &'a [&'a str],
	/// The prefix of the variables that steer diagnostics (`STENCIL`).
	env:     &'a str,
	/// The log directory instead of the system's one for the app.
	#[cfg_attr(wasm, expect(dead_code, reason = "a browser has no files"))]
	log_dir: Option<&'a std::path::Path>,
	/// Directives a default profile records besides the own targets' spans.
	#[cfg_attr(wasm, expect(dead_code, reason = "a browser records no profiles"))]
	profile: Option<&'a str>,
	/// Whether the process writes a log file.
	#[cfg_attr(wasm, expect(dead_code, reason = "a browser has no files"))]
	file:    bool,
	/// Whether the process logs to standard error.
	#[cfg_attr(wasm, expect(dead_code, reason = "a browser logs to its console"))]
	stderr:  bool,
	/// Crash reports, when the app wants them.
	#[cfg_attr(wasm, expect(dead_code, reason = "a browser has no files"))]
	crash:   Option<CrashHooks>,
}

/// What the app does around its crash reports
/// ([`Config::with_crash_reports`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct CrashHooks {
	/// Runs once, right after the subscriber is installed, when reports are
	/// on (a log file in a log directory): where the app fills
	/// [`crash_context`].
	pub start:   Option<fn()>,
	/// Runs with a crash or freeze report's path once it is written.
	/// It must not panic and should be quick (the process may be going down).
	pub written: Option<fn(&std::path::Path)>,
}

impl<'a> Config<'a> {
	/// `app` names the log directory (its display name, `Example`), `role`
	/// the process's log file and profiles (`example`, `example-daemon`).
	/// Own targets are the framework's (`stencil`), the variables
	/// `STENCIL_*`.
	pub const fn new(app: &'a str, role: &'a str) -> Self {
		Self {
			app,
			role,
			targets: &[],
			env: ENV_PREFIX,
			log_dir: None,
			profile: None,
			file: true,
			stderr: true,
			crash: None,
		}
	}

	/// The process role used to name its diagnostic files.
	pub const fn role(&self) -> &'a str {
		self.role
	}

	/// The app's own target prefixes besides the framework's `stencil`
	/// (`myapp` for a crate `myapp`): the log keeps their events from `info`,
	/// a default profile records their spans.
	pub const fn with_targets(self, targets: &'a [&'a str]) -> Self {
		Self { targets, ..self }
	}

	/// The prefix of the variables that steer diagnostics: `<prefix>_LOG`,
	/// `<prefix>_TRACE`, `<prefix>_LOG_DIR` (`STENCIL` without it).
	pub const fn with_env_prefix(self, prefix: &'a str) -> Self {
		Self { env: prefix, ..self }
	}

	/// The log directory instead of the system's one for the app;
	/// `<prefix>_LOG_DIR` still moves it.
	pub const fn with_log_dir(self, dir: &'a std::path::Path) -> Self {
		Self { log_dir: Some(dir), ..self }
	}

	/// Directives a profile records by default besides every span and event
	/// of the own targets (`hyper=info`: a dependency's coarse spans).
	pub const fn with_profile(self, directives: &'a str) -> Self {
		Self { profile: Some(directives), ..self }
	}

	/// No standard error output: a process whose standard error is a screen
	/// it draws (a chat in a terminal pane).
	pub const fn without_stderr(self) -> Self {
		Self { stderr: false, ..self }
	}

	/// No log file: a short command whose standard error is read at once.
	pub const fn without_file(self) -> Self {
		Self { file: false, ..self }
	}

	/// Panics also write a crash report ([`crash`]) when the process has a
	/// log file, with the app's `hooks`.
	pub const fn with_crash_reports(self, hooks: CrashHooks) -> Self {
		Self { crash: Some(hooks), ..self }
	}
}

/// Installs the process's subscriber for `config` (see the crate docs); later
/// calls, and calls after another subscriber was installed, do nothing.
pub fn init(config: Config<'_>) {
	static ONCE: std::sync::Once = std::sync::Once::new();
	ONCE.call_once(|| {
		#[cfg(native)]
		native::install(config);
		#[cfg(wasm)]
		console::install(config);
	});
}

/// The folder this process writes its log file and profiles to (`None`
/// before [`init`], and without a home directory or `STENCIL_LOG_DIR`).
/// Apps show it to people (an Open logs command).
#[cfg(native)]
pub fn log_dir() -> Option<&'static std::path::Path> {
	native::HOME.get().and_then(|home| home.dir.as_deref())
}

/// Writes what the log file and a recording profile hold in memory, from
/// the calling thread, waiting for their writer threads' writes under way.
///
/// For a process about to end without running `atexit` handlers
/// (`std::process::exit` on Windows, `abort`); a running one asks with
/// [`flush_soon`]. A no-op before [`init`].
#[cfg(native)]
pub fn flush() {
	profile::flush();
	file::flush();
}

/// Has the log file's and a recording profile's writer threads write what
/// they hold now, without waiting for them.
///
/// For a running process that wants its lines on disk soon (a slow
/// launch's, the logs someone is about to open), even on its UI thread. A
/// no-op before [`init`].
#[cfg(native)]
pub fn flush_soon() {
	profile::flush_soon();
	file::flush_soon();
}

/// The target prefixes `config` counts as its own: [`FRAMEWORK`] and the
/// app's.
fn ours(config: &Config<'_>) -> Vec<String> {
	std::iter::once(FRAMEWORK)
		.chain(config.targets.iter().copied())
		.map(str::to_owned)
		.collect()
}

/// Default profile directives: `warn` for dependencies, `level` for every
/// target in `ours`, then the app's `extra` directives.
#[cfg(any(native, test))]
fn directives(ours: &[String], level: &str, extra: Option<&str>) -> String {
	let mut directives = String::from("warn");
	for target in ours {
		directives.push(',');
		directives.push_str(target);
		directives.push('=');
		directives.push_str(level);
	}
	if let Some(extra) = extra.filter(|extra| !extra.trim().is_empty()) {
		directives.push(',');
		directives.push_str(extra.trim());
	}
	directives
}

/// The log's filter without `<prefix>_LOG`: our targets from `info`,
/// dependencies from `warn`.
fn log_default(ours: &[String]) -> Targets {
	Targets::new()
		.with_default(LevelFilter::WARN)
		.with_targets(ours.iter().map(|target| (target, LevelFilter::INFO)))
}

/// The directives `var` (`STENCIL_LOG`) sets (`None` when unset or blank),
/// or why they do not parse.
fn custom(var: &str, directives: Option<&str>) -> Option<Result<Targets, String>> {
	let directives = directives?.trim();
	(!directives.is_empty()).then(|| {
		directives
			.parse::<Targets>()
			.map_err(|e| format!("{var}={directives:?}: {e}"))
	})
}

/// Standard error's filter without `STENCIL_LOG`.
#[cfg(native)]
const STDERR_DEFAULT: LevelFilter = LevelFilter::WARN;

/// The most verbose level `filter` lets through for any target outside
/// `ours`: what dependencies' `log` callsites must reach.
#[cfg(native)]
fn dependency_level(filter: &Targets, ours: &[String]) -> LevelFilter {
	filter
		.iter()
		.filter(|(target, _)| !ours.iter().any(|our| target.starts_with(our.as_str())))
		.map(|(_, level)| level)
		.chain(filter.default_level())
		.max()
		.unwrap_or(LevelFilter::OFF)
}

/// The most verbose level `filter` lets through for any target.
#[cfg(native)]
fn max_level(filter: &Targets) -> LevelFilter {
	filter
		.iter()
		.map(|(_, level)| level)
		.chain(filter.default_level())
		.max()
		.unwrap_or(LevelFilter::OFF)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	#[cfg(native)]
	fn dependency_level_ignores_our_targets() {
		let parse = |s: &str| s.parse::<Targets>().expect("directives");
		let ours = ours(&Config::new("App", "app").with_targets(&["myapp"]));
		assert_eq!(dependency_level(&log_default(&ours), &ours), LevelFilter::WARN);
		assert_eq!(dependency_level(&parse("stencil_term=trace"), &ours), LevelFilter::OFF);
		assert_eq!(dependency_level(&parse("myapp::net=trace"), &ours), LevelFilter::OFF);
		assert_eq!(dependency_level(&parse("error,naga=debug"), &ours), LevelFilter::DEBUG);
		assert_eq!(dependency_level(&parse("trace"), &ours), LevelFilter::TRACE);
	}

	#[test]
	fn defaults_name_every_own_target() {
		let framework = ours(&Config::new("App", "app"));
		assert_eq!(directives(&framework, "info", None), "warn,stencil=info");
		assert_eq!(
			directives(&framework, "trace", Some("hyper=info")),
			"warn,stencil=trace,hyper=info"
		);
		let app = ours(&Config::new("App", "app").with_targets(&["myapp"]));
		assert_eq!(directives(&app, "info", None), "warn,stencil=info,myapp=info");
	}

	#[test]
	fn log_default_treats_targets_as_literal_prefixes() {
		let config = Config::new("App", "app").with_targets(&["myapp", "app=debug", "a,b"]);
		let ours = ours(&config);
		let filter = log_default(&ours);
		assert_eq!(filter.default_level(), Some(LevelFilter::WARN));
		let mut targets = filter.iter().collect::<Vec<_>>();
		targets.sort_unstable();
		assert_eq!(targets, [
			("a,b", LevelFilter::INFO),
			("app=debug", LevelFilter::INFO),
			("myapp", LevelFilter::INFO),
			("stencil", LevelFilter::INFO),
		]);
		#[cfg(native)]
		assert_eq!(dependency_level(&filter, &ours), LevelFilter::WARN);
	}

	#[test]
	fn blank_or_bad_directives() {
		assert!(custom("STENCIL_LOG", None).is_none());
		assert!(custom("STENCIL_LOG", Some("  ")).is_none());
		assert!(custom("STENCIL_LOG", Some("stencil=verbose")).is_some_and(|r| r.is_err()));
		assert!(custom("STENCIL_LOG", Some("debug,naga=warn")).is_some_and(|r| r.is_ok()));
	}
}
