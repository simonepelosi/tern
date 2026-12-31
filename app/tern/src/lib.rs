//! Tern: a native multiplexing terminal on the Stencil engine and design
//! system.
//!
//! Tabs of split panes, each a shell on a pseudoterminal parsed by
//! `stencil-term` and drawn by `stencil-termview`, the window the terminal
//! under a tab bar (four layouts: rail, float, tiles, studio), the focused
//! pane's directory, running command, the machine's meters and AI usage in
//! a widget bar on request ([`widgets`], [`usage`]), a
//! ⌘K palette over every command, find in
//! scrollback, shell-integration alerts (bells and long commands finishing
//! out of sight), a native zsh prompt (the user's powerlevel10k config or a
//! built-in style, drawn as a bar that never wraps on resize) and keyboard
//! control of splits, focus and zoom.
//!
//! [`daemon`] keeps the programs running between windows; [`device`] is the
//! key a client without `~/.ssh` (iOS) signs in to remote hosts with
//! (`stencil-sshkey` reads and checks the OpenSSH keys and signatures);
//! `account` is the Stencil account a desktop window may sign in with
//! (OAuth with PKCE, the session in the secret store; `view::account`
//! shows it), and `update` keeps a packaged desktop
//! Tern on the newest build.stencil.so build (`view::update` shows it),
//! and `cloud` sends a checkout to a cloud.stencil.so machine and
//! connects to it (`view::cloud` shows it);
//! `managed` installs omp, ovnfs and ABKit, keeps them updated and puts
//! them on `PATH` (ABKit where omp and Tern look for it) once the user asks
//! (`view::managed` shows them), and `omp` runs omp for Tern's programs;
//! `acp` is `tern acp`, the native chat with an ACP agent in a pane;
//! `mcp` is `tern mcp`, the tool those agents draft feedback to Tern with;
//! `firstrun` moves a downloaded macOS bundle to Applications
//! (`view::relocate` asks) and integrates a Linux tarball with the desktop;
//! `crashlog` writes a Windows panic where the user can find it;
//! `crash` fills and sends crash reports (Settings › Advanced › Send crash
//! reports);
//! `tray` is `tern tray`, the daemon's icon in the menu bar or system tray
//! with no window open;
//! [`changelog`] the release notes a launch shows after an update.
//! [`layout`] is the split tree, [`session`] the tabs, panes and their
//! programs, [`profile`] the baked-in setup (font, glass, shell),
//! [`themes`] omp's themes that tint the terminal and the chrome,
//! [`settings`] what persists, [`paste`] what a paste sends (kitty's
//! `paste_actions`), [`inbox`] what panes did out of
//! sight (the needs-attention inbox), [`gitinfo`] the branch and changes of
//! each visible pane's directory (read off the UI thread), [`view`] the
//! document; `web` boots it in a browser tab (wasm32), its panes in the
//! daemon `tern web serve` fronts.

// The phone shell's `state` JSON (`view/world.rs`) nests deeper than
// `json!`'s default limit.
#![recursion_limit = "256"]
// Settings structs give each field's default after `=` (`#[settings]`).
#![feature(default_field_values)]

#[cfg(desktop)]
pub mod account;
#[cfg(desktop)]
pub mod acp;
#[cfg(native)]
pub mod activity;
pub mod agent_snapshot;
#[cfg(desktop)]
pub mod agents;
#[cfg(desktop)]
pub mod ask;
pub mod attention;
#[cfg(desktop)]
pub mod background_profile;
pub mod browse;
pub mod canvas;
#[cfg(native)]
pub mod caps;
pub mod changelog;
#[cfg(desktop)]
pub mod cloud;
#[cfg(desktop)]
pub mod completion;
#[cfg(desktop)]
pub mod crash;
#[cfg(windows)]
pub mod crashlog;
pub mod daemon;
#[cfg(native)]
pub mod device;
#[cfg(desktop)]
pub mod docs;
#[cfg(desktop)]
mod exec;
#[cfg(native)]
pub(crate) mod facts;
pub mod files;
pub mod filetree;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub mod firstrun;
pub mod github;
pub mod gitinfo;
pub mod gitremotes;
#[cfg(native)]
pub mod gitwatch;
#[cfg(native)]
pub mod gpu;
pub mod i18n;
pub mod inbox;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub mod launch_guard;
pub mod layout;
pub mod limits;
#[cfg(desktop)]
pub mod live_audio;
pub mod loopback;
#[cfg(desktop)]
pub mod managed;
#[cfg(desktop)]
pub mod manual;
#[cfg(desktop)]
pub mod mcp;
pub mod needs;
pub mod notebook;
#[cfg(desktop)]
pub mod omp;
pub mod paste;
pub mod pathlink;
mod pb;
#[cfg(desktop)]
pub mod plain;
pub mod plugins;
pub mod profile;
pub mod profiling;
pub mod program;
pub mod pulls;
#[cfg(native)]
pub mod push;
pub mod record;
#[cfg(native)]
pub mod report;
pub mod reviews;
#[cfg(desktop)]
pub mod sandbox;
#[cfg(native)]
pub mod sealed;
#[cfg(native)]
pub mod service;
pub mod session;
pub mod settings;
#[cfg(desktop)]
pub mod signed;
#[cfg(all(unix, hosts))]
pub mod snippet;
#[cfg(all(unix, hosts))]
pub mod ssh;
#[cfg(native)]
pub mod syntaxes;
pub mod themes;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub mod tray;
pub mod unwind;
#[cfg(desktop)]
pub mod update;
pub mod usage;
pub mod view;
#[cfg(wasm)]
pub mod web;
#[cfg(target_os = "macos")]
pub mod webext;
pub mod widgets;

/// The release this build is, else the crate's version.
///
/// `TERN_VERSION` is baked in by
/// `tools/build/package-tern.sh` from the release tag. It is what Preferences,
/// the update toast, `TERM_PROGRAM_VERSION` and the `User-Agent` name.
pub const VERSION: &str = match option_env!("TERN_VERSION") {
	Some(version) if !version.is_empty() => version,
	_ => env!("CARGO_PKG_VERSION"),
};

/// The commit this build was made from (`TERN_BUILD_COMMIT`); `None` for a
/// development build.
///
/// Baked in by
/// `tools/build/package-tern.sh`. The
/// updater asks for other commits' builds, and the session daemon tells
/// windows its own ([`daemon::wire::Reply::Welcome`]).
pub fn commit() -> Option<&'static str> {
	option_env!("TERN_BUILD_COMMIT").filter(|c| !c.is_empty())
}

/// The release this build is ([`VERSION`]); `None` for a development build
/// ([`commit`]), whose version names no release: what a remote host's Tern
/// is compared with to offer it an update.
pub fn release() -> Option<&'static str> {
	commit().map(|_| VERSION)
}

/// 128 bits from the system's randomness; `None` when it has none to give.
///
/// Callers: session keys (`session::webdata::space_key`) and the welcome
/// intro a chat draws (`settings::random_intro`).
#[cfg(native)]
pub fn random() -> Option<u128> {
	let mut bytes = [0u8; 16];
	getrandom::fill(&mut bytes).ok()?;
	Some(u128::from_le_bytes(bytes))
}

/// 128 bits from the browser's randomness (`crypto.getRandomValues`); `None`
/// outside a window or when the browser refuses.
#[cfg(wasm)]
pub fn random() -> Option<u128> {
	let crypto = web_sys::window()?.crypto().ok()?;
	let mut bytes = [0u8; 16];
	crypto.get_random_values_with_u8_array(&mut bytes).ok()?;
	Some(u128::from_le_bytes(bytes))
}

/// A commit's first seven characters.
pub fn short_commit(commit: &str) -> &str {
	commit.get(..7).unwrap_or(commit)
}

/// This build: `0.1.0 (abc1234)`, or `0.1.0 · Development build` without a
/// baked commit ([`commit`]).
pub fn this_build() -> String {
	commit().map_or_else(
		|| {
			stencil_i18n::tr!(
				"cli.lib.development_build",
				VERSION = stencil_i18n::Arg::display(&VERSION),
			)
		},
		|commit| format!("{VERSION} ({})", short_commit(commit)),
	)
}

/// The path a shell runs this build of `tern` by; `None` when the system
/// can't say or it isn't UTF-8.
///
/// The `tern acp` chats Tern starts in panes run it, so they need no `tern`
/// on the pane's `PATH` (a local or development build puts none there) and
/// are this build. It is this executable, except on Windows when the
/// console launcher `tern.com` is beside it: `tern.exe` is a GUI-subsystem
/// program that cmd and PowerShell neither wait for nor hand their console
/// (`app/tern-console`), so a chat run as `tern.exe` ends at once.
pub fn exe() -> Option<&'static str> {
	static EXE: std::sync::LazyLock<Option<String>> = std::sync::LazyLock::new(|| {
		let exe = std::env::current_exe().ok()?;
		#[cfg(windows)]
		let exe = {
			let launcher = exe.with_file_name("tern.com");
			if launcher.is_file() { launcher } else { exe }
		};
		exe.into_string().ok()
	});
	EXE.as_deref()
}

/// Tern's diagnostics identity on top of `config`.
///
/// A profile records gitoxide's coarse spans too, and a desktop Tern's
/// panics leave crash reports (`crash`). Every Tern process starts its
/// diagnostics with it (`#[app(trace)]`, which the web client's shares,
/// `main.rs` and tern-tray's `tern-tray`).
pub const fn trace(config: stencil_trace::Config<'_>) -> stencil_trace::Config<'_> {
	crash_reports(config.with_targets(&["tern"]).with_profile("gix=info"))
}

/// `config` with Tern's crash reports, except in developer harness processes.
#[cfg(desktop)]
const fn crash_reports(config: stencil_trace::Config<'_>) -> stencil_trace::Config<'_> {
	if crash::qa_role(config.role()) {
		config
	} else {
		config.with_crash_reports(crash::hooks())
	}
}

/// `config`: no crash reports where Tern can't send them.
#[cfg(not(desktop))]
const fn crash_reports(config: stencil_trace::Config<'_>) -> stencil_trace::Config<'_> {
	config
}

/// The allocator of Tern's Android library (`libtern.so`), as `main.rs`
/// declares it for the `tern` binary.
#[cfg(target_os = "android")]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Tern on Android: the `NativeActivity` loads this library as `libtern.so`
/// (`tools/android/build.sh`) and calls this on a thread of its own, which
/// runs Tern's window as `tern` with no arguments does.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
#[expect(
	clippy::no_mangle_with_rust_abi,
	reason = "android-activity declares it `extern \"Rust\"`"
)]
fn android_main(activity: stencil_platform::android::AndroidApp) {
	stencil_platform::android::init(activity, c"tern");
	let _ = view::app::main();
}
