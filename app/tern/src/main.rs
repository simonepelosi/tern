//! `tern`: Tern's command line and window, and what each `tern …` runs.
//!
//! `tern [DIR]`: the terminal, with a tab in `DIR` beside the sessions the
//! daemon keeps. Without `DIR` a `tern` typed in a shell (on Windows also in
//! Explorer's address bar or Run) takes the current directory as `DIR`, and
//! on Linux so does the folder a file manager starts it in; started any
//! other way the window shows the kept sessions, a fresh one at home.
//! `tern -e COMMAND [ARGS…]` runs `COMMAND` in that tab. On Windows and
//! Linux a window launch while Tern runs (or starts) goes to that Tern,
//! which comes to the front and opens what the launch asked for
//! (`tern::view::world::hand_over`). On the generic runtime and its
//! harness (`stencil_harness::cli`):
//!
//! - `tern --control EP [DIR]` also serves the automation endpoint (a socket
//!   path or a TCP port; 0 = any, printed as
//!   `{"control":{"host":…,"port":N}}`).
//! - `tern shot [SCENARIO…] [--dir DIR] [--size WxH] [--theme light|dark|both]
//!   [--out DIR]` renders scenarios (`goldens/<name>.txt`) offscreen to PNGs
//!   instead.
//! - `tern serve` runs a headless session behind the control endpoint (a dev
//!   tool, not the network server: on a terminal it points at `tern remote
//!   serve`); `tern ctl` talks to one.
//! - `tern daemon [--socket PATH]` runs the session daemon that keeps panes'
//!   programs alive between windows (windows start it themselves); `tern daemon
//!   --login` (what Start at login runs) starts it unless it runs.
//! - `tern tray` (the daemon starts it) shows the daemon's icon in the menu bar
//!   or system tray until that daemon lets it go (`tern::tray`).
//! - `tern remote serve|install|update|login|trust|hosts|discover` is remoting:
//!   the network service in front of session daemons and its tools
//!   (`tern::daemon::remote`).
//! - `tern web serve [--listen ADDR:PORT] [--token FILE] [--assets DIR]
//!   [--allow-origin ORIGIN]… [--access FILE]` serves the web client and the
//!   daemon to browsers: its wire protocol and the scripting commands as JSON,
//!   over `WebSockets` (`tern::daemon::web`).
//! - `tern cloud apply DIR` rebuilds a checkout a window sent to this cloud
//!   machine (`tern::cloud`).
//! - `tern --version` (`-V`) prints this build's version and commit
//!   (`tern::this_build`).
//! - `tern whoami [--json]` prints the identity chain of the pane it runs in.
//! - `tern acp AGENT [--resume|--fork SESSION|--continue|--sessions] [--model
//!   M] [--mode M] [--prompt TEXT]` opens an ACP agent's (Claude Code, Codex,
//!   Gemini, …) native chat in the pane it runs in; integrated shells run a
//!   typed agent CLI as `tern acp --typed=CLI ARGS…` (`tern::acp`).
//! - `tern ssh [SSH ARGUMENTS…]` is ssh as integrated shells' `ssh` runs it,
//!   carrying Tern's terminfo entry to the host (`tern::ssh`), for scripts and
//!   other places without that function (Unix).
//! - `tern plain COMMAND [ARGS…]` runs `COMMAND` with its own terminal
//!   interface rather than Tern's native one (`TERN_TSP=0`), in any shell
//!   (`tern::plain`).
//! - `tern plugin list|reload|dir|install|remove|link|unlink|types …` manages
//!   the plugins in the plugins directory (`tern::plugins::cli`).
//! - `tern ls|inspect|new|split|run|move|rename|focus|close|kill|wait|
//!   keep-open|send|capture|process|events …` script the sessions through the
//!   daemon; every window follows live (`tern ls --help`, `tern::daemon::cli`).
//! - `tern restart` restarts Tern as installed now: every window opens again
//!   and the daemon becomes a build installed over its own in place, every
//!   program running on (`tern::daemon::cli`).
//! - `tern reopen [KEY]…` opens again, in place, the windows whose sessions the
//!   daemon keeps while no window shows them (`""` is the first window's), as
//!   the tray's Reopen Window does (`tern::daemon::cli`).
//! - `tern quick` shows the quick terminal, or hides it while it has focus,
//!   starting Tern when none runs: a key bound to it where Tern's own global
//!   shortcut can't reach (Linux) (`tern::daemon::cli`).
//! - `tern __complete WORD…` answers the integrated shells' completion of
//!   `tern`'s own command line (`tern::completion`).
//! - `tern debug crash-pane` (hidden) crashes the invoking pane's surface view
//!   through its normal panic boundary (`tern::daemon::open`).
//! - `tern crash-report send` (hidden: a crash starts it, detached) sends the
//!   pending crash reports and exits (`tern::crash`).
//! - `tern open [--split right|down|--tab|--preview] [--wait]
//!   PATH[:LINE[:COL]]…` shows files in file blocks beside the block it runs
//!   in, starting Tern when none runs; `--wait` returns once they close, so
//!   `EDITOR='tern open --wait'` works for `git commit` (`tern::daemon::open`).
//!
//! On Windows `tern.exe` is a GUI-subsystem program, so launching Tern opens
//! no console window. Its command-line modes print through the handles they
//! were given (pipes, or the console `tern.com` hands down: the launcher in
//! `app/tern-console` that a typed `tern` runs, which waits for them);
//! run as `tern.exe` from a console without any, they borrow that console
//! (`stencil_os::console::attach_parent`). A window opened through
//! `tern.com` in a console is handed to a fresh `tern.exe` (`hand_off`), so
//! the console gets its prompt back and closing it leaves the window open;
//! typed anywhere else, `tern.com` waits for nothing and the `tern.exe` it
//! starts opens the window itself. With
//! no console to print to, a panic goes to `crash.log` in Tern's state
//! directory (`tern::crashlog`), and a window launch
//! that cannot start says why in a message box.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::process::ExitCode;

#[cfg(all(native, not(target_os = "android")))]
use mimalloc::MiMalloc;

/// Every allocation Tern's Rust code makes (window, daemon and every
/// command-line mode); `lib.rs` declares the same for Android's library.
#[cfg(all(native, not(target_os = "android")))]
#[global_allocator]
static ALLOC: MiMalloc = MiMalloc;

/// Tags mimalloc's OS memory `VM_MEMORY_APPLICATION_SPECIFIC_1` (240):
/// its default tag, 100, is `VM_MEMORY_IOACCELERATOR`, so `vmmap`,
/// `footprint` and Instruments would count the Rust heap as GPU memory.
/// mimalloc reads the tag on every mmap, so it must be set before the
/// first arena is reserved, i.e. before the first Rust allocation. That
/// can precede `main` (std runtime setup, other crates' static
/// initializers), so this runs as a Mach-O static initializer of the
/// executable; mimalloc's own constructor reserves nothing by default.
#[cfg(target_vendor = "apple")]
#[used]
#[unsafe(link_section = "__DATA,__mod_init_func")]
static TAG_MIMALLOC_MEMORY: extern "C" fn() = {
	extern "C" fn tag_mimalloc_memory() {
		// SAFETY: `mi_option_set` only stores an option value; it is
		// safe to call at any time, including before mimalloc's init.
		unsafe { libmimalloc_sys::mi_option_set(libmimalloc_sys::mi_option_os_tag, 240) };
	}
	tag_mimalloc_memory
};

/// Runs `tern` with this process's arguments.
///
/// `tern daemon`, `tern remote …`, `tern whoami` and the scripting
/// commands serve, inspect and drive sessions ([`tern::daemon`]),
/// `tern cloud` applies a transferred checkout ([`tern::cloud`]),
/// `tern sandbox` holds a pane to its tab's limits
/// ([`tern::sandbox`]); everything else is the app's command line.
fn main() -> ExitCode {
	let command = std::env::args().nth(1);
	// An extension owns this process and its inherited pipes. Never detach
	// it, hand its arguments to another Tern, or start a daemon or pane.
	#[cfg(desktop)]
	if command
		.as_deref()
		.is_some_and(stencil_window::cli::child_flag)
	{
		return tern::view::app::main();
	}
	// The launch timing starts here, not in the runtime's `main`: the
	// window's startup timeline counts the waits below too
	// (`stencil_window::perf`).
	stencil_window::perf::launch_mark("main");
	// Every mode is Tern: the daemon, the remote tools and the scripting
	// commands name launch agents, secrets and data folders after its
	// identity, as the window does.
	{
		use stencil_window::App as _;
		stencil_platform::set_app_identity(tern::view::Tern::identity());
	}
	// A `tern` typed in a shell leaves it: its window runs as a process of
	// its own, as `tern.com` has it on Windows.
	#[cfg(any(target_os = "linux", target_os = "macos"))]
	{
		let detached = std::env::var_os(DETACHED_ENV).is_some();
		// SAFETY: no other thread runs yet. The marker is for this process
		// alone, not the daemon, windows and shells it starts.
		unsafe { std::env::remove_var(DETACHED_ENV) };
		if detached {
			tern::view::world::mark_typed();
		} else {
			let args: Vec<String> = std::env::args().skip(1).collect();
			if detaches(&args, std::io::IsTerminal::is_terminal(&std::io::stdin())) && detach() {
				return ExitCode::SUCCESS;
			}
		}
	}
	#[cfg(windows)]
	tern::crashlog::install(!command.as_deref().is_some_and(is_command_line));
	// Mesa reads its software switch from the environment, which only a
	// process without other threads may change: before diagnostics start
	// their writer thread.
	#[cfg(target_os = "linux")]
	{
		let window = !command.as_deref().is_some_and(is_command_line);
		let headless = matches!(command.as_deref(), Some("shot" | "film" | "serve"));
		// SAFETY: no other thread runs yet.
		unsafe { tern::gpu::prepare_environment(window, headless) };
	}
	trace(command.as_deref());
	#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
	if command
		.as_deref()
		.is_some_and(|cmd| !matches!(cmd, "shot" | "film") && (cmd == "ssh" || is_command_line(cmd)))
	{
		tern::i18n::init_locale(&tern::settings::Settings::saved_language());
	}
	#[cfg(hosts)]
	tern::update::take_restart_marker();
	// Panes keep the relocations Tern honors (its settings directory and
	// daemon socket), so a `tern` run in one finds the same; the programs
	// Tern starts have the folder of this build's `tern` (a macOS bundle's
	// `Contents/MacOS`) first on `PATH` unless it runs this build already, so
	// `tern` there is this build even when no folder on the login shell's
	// `PATH` took the command-line link (`tern::firstrun`) or one
	// holds a link to another. The login shell asked for its environment can
	// tell it is not a prompt (`TERN_ENV_CAPTURE`).
	stencil_login::env::configure(stencil_login::env::App {
		kept:    &[tern::settings::CONFIG_DIR_ENV, tern::daemon::SOCKET_ENV],
		own_bin: true,
		capture: Some(tern::settings::ENV_CAPTURE_ENV),
	});
	// Git blocks and pane headers run the first `git` that works, the login
	// shell's first: an app started from the Dock has only the system's
	// `PATH`, where `/usr/bin/git` is the Xcode shim. The login's fallback
	// (the Nix profiles on Linux) comes last, for a login shell that never
	// answers.
	#[cfg(all(unix, hosts))]
	stencil_vcs::git::program::set_login_path(
		stencil_login::env::shell_path,
		stencil_login::env::fallback_path,
	);
	// Video playback and thumbnails look up optional `ffmpeg`/`ffprobe` on the
	// login shell's `PATH` too.
	#[cfg(all(unix, hosts))]
	stencil_av::set_login_path(stencil_login::env::shell_path, stencil_login::env::fallback_path);
	// Plugins' and Carly's programs (`tern.process`) start on the login
	// shell's `PATH` too.
	#[cfg(all(unix, hosts))]
	tern_plugins::api::set_login_path(stencil_login::env::shell_path);
	#[cfg(windows)]
	{
		let launcher = std::env::var_os(LAUNCHER_ENV);
		// SAFETY: no other thread runs yet. The marker is for this process
		// alone, not the daemon, windows and shells it starts.
		unsafe { std::env::remove_var(LAUNCHER_ENV) };
		if command.as_deref().is_some_and(is_command_line) {
			stencil_os::console::attach_parent();
		} else if let Some(launcher) = launcher {
			if launcher != DETACHED && hand_off() {
				return ExitCode::SUCCESS;
			}
			tern::view::world::mark_typed();
		}
	}
	// The runtime's `serve` is a headless dev session on a local control
	// endpoint, easily taken for the network server; say so to a person
	// (stderr, and only on a terminal: tools driving it ignore or pipe it).
	if command.as_deref() == Some("serve") && std::io::IsTerminal::is_terminal(&std::io::stderr()) {
		stencil_trace::errln!(
			"{}",
			stencil_i18n::tr!(
				@tern::i18n, "daemon.main.serve_headless_dev_session_accept_connections",
			)
		);
	}
	// The window, the session daemon and the servers hold descriptors for
	// every pane and connection, past the 256 a launchd service may open:
	// they raise their open-file limit (and give shells the one they found,
	// `stencil_os::open_files`). Commands that run and exit keep it.
	// Keep services out of Launch Services. Even TransformProcessType to
	// BackgroundOnly checks in as this bundle's app, so Finder delivers
	// subsequent opens to a process that never runs an AppKit event loop.
	let outcome = match command.as_deref() {
		Some("daemon") => {
			#[cfg(unix)]
			stencil_os::open_files::raise();
			tern::daemon::main()
		},
		// An accessory app of its own, without Tern's window, GPU or runtime.
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		Some(tern::tray::COMMAND) => tern::tray::main(),
		Some("remote") => {
			#[cfg(unix)]
			stencil_os::open_files::raise();
			tern::daemon::remote::main()
		},
		#[cfg(hosts)]
		Some("web") => {
			#[cfg(unix)]
			stencil_os::open_files::raise();
			tern::daemon::web::main()
		},
		#[cfg(hosts)]
		Some("--version" | "-V") => {
			stencil_trace::outln!("tern {}", tern::this_build());
			ExitCode::SUCCESS
		},
		Some("whoami") => tern::daemon::whoami(),
		Some("themes") => tern::themes::main(),
		#[cfg(all(unix, hosts))]
		Some("ssh") => tern::ssh::main(),
		#[cfg(hosts)]
		Some("cloud") => tern::cloud::main(),
		#[cfg(hosts)]
		Some("acp") => tern::acp::main(),
		#[cfg(desktop)]
		Some("mcp") => tern::mcp::main(),
		#[cfg(hosts)]
		Some("ask") => tern::ask::main(),
		#[cfg(hosts)]
		Some("docs") => tern::docs::main(),
		#[cfg(hosts)]
		Some("perf") => tern::background_profile::report::main(),
		#[cfg(desktop)]
		Some("report") => tern::report::cli::main(),
		#[cfg(hosts)]
		Some("sandbox") => tern::sandbox::main(),
		#[cfg(hosts)]
		Some("plain") => tern::plain::main(),
		#[cfg(hosts)]
		Some("__complete") => tern::completion::main(),
		#[cfg(hosts)]
		Some(tern::crash::COMMAND) => tern::crash::main(),
		Some(command) if tern::daemon::cli::handles(command) => tern::daemon::cli::main(),
		_ => {
			// A restart's duplicate (the window that quit started Tern more
			// than once) leaves the window to the first, which opens once
			// the Tern that quit is gone.
			#[cfg(hosts)]
			{
				if tern::update::superseded() {
					return ExitCode::SUCCESS;
				}
				let alone = tern::update::await_predecessor();
				// A window launch while Tern runs goes to that Tern. A restart
				// whose predecessor is still quitting takes the launches that
				// follow once that one exited: it would take this launch and
				// vanish.
				#[cfg(any(windows, target_os = "linux"))]
				if !command.as_deref().is_some_and(is_command_line) {
					if alone {
						if tern::view::world::hand_over() {
							return ExitCode::SUCCESS;
						}
					} else {
						tern::update::after_predecessor(tern::view::world::take_over);
					}
				}
				#[cfg(not(any(windows, target_os = "linux")))]
				let _ = alone;
			}
			// A restart's wait for its predecessor and the claim of the launches
			// in the launch timing.
			stencil_window::perf::launch_mark("instance");
			#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
			if command.as_deref().is_none_or(|cmd| !is_command_line(cmd))
				&& !std::env::args_os()
					.skip(1)
					.any(|arg| arg == "--exit-after-first-frame")
			{
				tern::launch_guard::start();
			}
			#[cfg(unix)]
			stencil_os::open_files::raise();
			// The window's plugins and Carly start programs on the login
			// shell's `PATH` (above): have it asked while the window opens, so
			// the first of them need not wait for it on the UI thread.
			#[cfg(any(target_os = "macos", target_os = "linux"))]
			if command.as_deref().is_none_or(|cmd| !is_command_line(cmd)) {
				stencil_login::env::warm();
			}
			tern::view::app::main()
		},
	};
	stencil_trace::flush();
	outcome
}

/// Starts diagnostics ([`stencil_trace`]) for the commands this `main`
/// serves itself.
///
/// The daemon logs to `tern-daemon.log`, `tern remote serve` and
/// `tern web serve` to `tern-remote.log` and `tern-web.log` (their
/// operator's lines, which they print themselves, included), the PAM helper
/// `tern remote login` to `tern-login.log`, `tern acp` and `tern ask` (whose
/// chat and answer own the terminal) to `tern-acp.log` and `tern-ask.log`
/// alone, the tray helper `tern tray` to
/// `tern-tray.log`, `tern sandbox` (a pane's launcher)
/// nowhere; the other remote tools and the
/// scripting commands to standard error only. The window and the runtime's
/// commands start theirs in `stencil_harness::cli::run`.
fn trace(command: Option<&str>) {
	use stencil_trace::init;
	let config = |role: &'static str| tern::trace(stencil_trace::Config::new("Tern", role));
	let remote = |role: &'static str, subcommand: &str| {
		let cfg = config(role);
		#[cfg(not(target_os = "macos"))]
		let _ = subcommand;
		#[cfg(target_os = "macos")]
		if uses_system_remote_log(
			subcommand,
			&std::env::args().skip(3).collect::<Vec<_>>(),
			stencil_os::user::is_root(),
		) {
			return cfg.with_log_dir(std::path::Path::new(tern::daemon::remote::MACOS_SYSTEM_LOG_DIR));
		}
		cfg
	};
	match command {
		Some("daemon") => init(config("tern-daemon")),
		// The servers print their operator's lines themselves.
		Some("remote") => match std::env::args().nth(2).as_deref() {
			Some("serve") => init(remote("tern-remote", "serve")),
			Some("login") => init(remote("tern-login", "login")),
			_ => init(config("tern-remote").without_file()),
		},
		Some("web") => init(config("tern-web")),
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		Some(tern::tray::COMMAND) => init(config(tern::tray::LOG)),
		Some("cloud" | "ssh") => init(config("tern").without_file()),
		// The chat (an answer) owns the terminal: its diagnostics go to the
		// file only.
		Some("acp") => init(config("tern-acp").without_stderr()),
		Some("ask") => init(config("tern-ask").without_stderr()),
		// A pane's sandbox launcher prints only its own messages on the pane;
		// its siblings of every pane would share one log file. `tern plain`
		// becomes the program it runs.
		Some("sandbox" | "plain") => {},
		// The crash report sender logs to a file of its own and writes no
		// crash report: one that crashed would start another sender.
		#[cfg(hosts)]
		Some(tern::crash::COMMAND) => {
			init(stencil_trace::Config::new("Tern", "tern-crash-report"));
		},
		Some(command)
			if matches!(command, "whoami" | "themes" | "docs" | "perf" | "report" | "mcp")
				|| tern::daemon::cli::handles(command) =>
		{
			init(config("tern").without_file());
		},
		_ => {},
	}
}

/// Whether `tern remote <subcommand> <args…>` uses the macOS system log
/// directory ([`tern::daemon::remote::MACOS_SYSTEM_LOG_DIR`]) instead of
/// `$HOME/Library/Logs/Tern`: launchd starts system daemons as root without
/// `HOME`, and `sudo` may keep the invoking user's `HOME`. Crash reports from
/// the root service stay local under `/Library/Logs/Tern/crashes` (capped at
/// 10), since `tern crash-report send` does not use this directory.
#[cfg(target_os = "macos")]
fn uses_system_remote_log(subcommand: &str, args: &[String], root: bool) -> bool {
	root
		&& match subcommand {
			"serve" => !args.iter().any(|arg| arg == "--user"),
			"login" => true,
			_ => false,
		}
}

/// Set by `tern.com` (`app/tern-console`, which names it and its values
/// too) on the `tern.exe` it starts for a typed `tern`: `waited` when it
/// waits for it in a console, [`DETACHED`] when nobody does. A window
/// launch it starts is a typed `tern`
/// ([`tern::view::world::mark_typed`]); a waited one restarts first
/// ([`hand_off`]).
#[cfg(windows)]
const LAUNCHER_ENV: &str = "TERN_CONSOLE_LAUNCHER";
/// [`LAUNCHER_ENV`] on a `tern.exe` nobody waits for: `tern.com` typed
/// outside a console, or the window [`hand_off`] starts.
#[cfg(windows)]
const DETACHED: &str = "detached";

/// Restarts a window launch `tern.com` waits for as a `tern.exe` of its own
/// and says whether it did: the launcher waits for its child and ends it
/// with the console, which suits commands but not windows. The new process
/// leaves the launcher's job (`SILENT_BREAKAWAY_OK`), starts in this one's
/// directory and gets [`LAUNCHER_ENV`] as [`DETACHED`], so it opens the
/// window of a typed `tern`. When it can't start, this process opens the
/// window itself.
#[cfg(windows)]
fn hand_off() -> bool {
	let Ok(exe) = std::env::current_exe() else {
		return false;
	};
	let mut command = std::process::Command::new(exe);
	command
		.args(std::env::args_os().skip(1))
		.env(LAUNCHER_ENV, DETACHED)
		.stdin(std::process::Stdio::null())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::null());
	command.spawn().is_ok()
}

/// Set on the window [`detach`] starts, which then opens the window of a
/// typed `tern` ([`tern::view::world::mark_typed`]) and never
/// detaches again.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const DETACHED_ENV: &str = "TERN_DETACHED";

/// Whether launch `args` (without the program) restarts detached from the
/// shell it was typed in ([`detach`]): a window launch from a terminal
/// (`typed`, which a Launch Services or desktop launch is not), unless it is
/// a command-line command ([`is_command_line`], `ssh`), runs a command (`-e`)
/// or is for automation and measurement (`--control`, `--out`,
/// `--exit-after-first-frame`), whose output and exit the caller follows.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn detaches(args: &[String], typed: bool) -> bool {
	typed
		&& !args
			.first()
			.is_some_and(|command| command == "ssh" || is_command_line(command))
		&& !args.iter().any(|arg| {
			arg == "-e"
				|| ["--control", "--out", "--exit-after-first-frame"]
					.iter()
					.any(|flag| {
						arg.strip_prefix(flag)
							.is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
					})
		})
}

/// Restarts this window launch as a process of its own and says whether it
/// did: in a process group of its own, so the shell neither waits for it
/// nor ends it with its job, standard streams on `/dev/null`, in this one's
/// directory, with [`DETACHED_ENV`] set; on macOS responsible for itself
/// (`stencil_os::responsibility`), as Tern opened from the Dock is, so
/// that its shells hold Tern's privacy permissions, not the terminal's,
/// however long that terminal runs. When it can't start, this process
/// opens the window itself.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn detach() -> bool {
	use std::os::unix::process::CommandExt as _;
	let Ok(exe) = std::env::current_exe() else {
		return false;
	};
	let mut command = std::process::Command::new(exe);
	command
		.args(std::env::args_os().skip(1))
		.env(DETACHED_ENV, "1")
		.process_group(0)
		.stdin(std::process::Stdio::null())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::null());
	#[cfg(target_os = "macos")]
	if stencil_os::responsibility::disclaim(&mut command).is_err() {
		return false;
	}
	command.spawn().is_ok()
}

/// Whether `tern COMMAND …` runs on the command line rather than opening a
/// window: `--version`, [`tern::daemon`]'s commands and the runtime's
/// own (`stencil_harness::cli::run`: `shot`, `film`, `serve`, `ctl`,
/// `register`, `unregister`, `bundle`, `help`). On Windows these borrow the
/// console; they never go to a running Tern.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn is_command_line(command: &str) -> bool {
	matches!(
		command,
		"--version"
			| "-V"
			| "__complete"
			| "daemon"
			| "remote"
			| "web"
			| "whoami"
			| "themes"
			| "docs"
			| "perf"
			| "report"
			| "cloud"
			| "acp"
			| "mcp"
			| "ask"
			| "sandbox"
			| "plain"
			| "tray"
			| "shot"
			| "film"
			| "serve"
			| "audit"
			| "ctl"
			| "register"
			| "unregister"
			| "bundle"
			| "help"
			| "-h"
			| "--help"
	) || command == tern::crash::COMMAND
		|| tern::daemon::cli::handles(command)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
	use super::detaches;
	#[cfg(target_os = "macos")]
	use super::uses_system_remote_log;

	fn args(words: &[&str]) -> Vec<String> {
		words.iter().map(|word| (*word).to_owned()).collect()
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn system_remote_commands_use_system_log_dir_only_as_root_without_user_flag() {
		assert!(uses_system_remote_log("serve", &args(&[]), true));
		assert!(uses_system_remote_log("serve", &args(&["--state-dir", "/etc/tern"]), true));
		assert!(!uses_system_remote_log("serve", &args(&["--user"]), true));
		assert!(!uses_system_remote_log("serve", &args(&[]), false));
		assert!(uses_system_remote_log("login", &args(&["--user", "alice"]), true));
		assert!(!uses_system_remote_log("login", &args(&["--user", "alice"]), false));
	}

	#[test]
	fn typed_window_launches_detach() {
		for launch in [&[][..], &["~/src"], &["notes.md"], &["--new-window"]] {
			assert!(detaches(&args(launch), true), "{launch:?}");
			assert!(
				!detaches(&args(launch), false),
				"{launch:?} from Launch Services or a desktop launcher"
			);
		}
		for stays in [
			&["daemon"][..],
			&["--version"],
			&["help"],
			&["shot"],
			&["film"],
			&["ssh", "host"],
			&["-e", "htop"],
			&["~/src", "-e", "ls"],
			&["--control", "/tmp/s"],
			&["--control=/tmp/s"],
			&["--out=/tmp/o"],
			&["--exit-after-first-frame"],
		] {
			assert!(!detaches(&args(stays), true), "{stays:?}");
		}
	}
}
