//! The tray: the helper process that shows the daemon in the menu bar or
//! system tray (`tern tray`, see the [module docs](super::super#tray)), and
//! what it asks of this machine's windows
//! ([`Request::Show`](super::Request::Show)).
//!
//! The daemon starts the helper and looks after it from its loop
//! ([`Daemon::tray_due`], every [`LOOK_EVERY`]): a helper that exited is
//! started again unless helpers keep dying young ([`Attempts`]), and a tray
//! attached while the setting is off is told to quit. The loop never reads
//! the setting: a watch of `settings.json` reads it on its own thread when
//! the file changes and notes the loop ([`Note::TrayIcon`]). Only a
//! `tern daemon` process serving its user's own socket in a graphical
//! session has a helper ([`Tray::of`]); a daemon inside another program
//! never starts any ([`Tray::none`]).

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use std::sync::Arc;
use std::{
	io,
	path::{Path, PathBuf},
	process::{Child, Command, Stdio},
	time::{Duration, Instant},
};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use stencil_os::watch::FileWatch;

#[cfg(doc)]
use super::Note;
use super::{
	ClientKind, Daemon, Reply,
	wire::{QUICK_LEVEL, Show, TRAY_LEVEL},
};

/// How often the daemon looks whether its helper still runs.
const LOOK_EVERY: Duration = Duration::from_secs(2);

/// How long `settings.json` rests after a change before it is read: a
/// save replaces it once, an editor may write it in pieces.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
const SETTLE: Duration = Duration::from_millis(200);

/// How long a helper runs before its end stops counting against the next
/// start: one that lived this long showed its icon.
const SETTLED: Duration = Duration::from_secs(30);

/// How many helpers in a row may end before [`SETTLED`]; after that many
/// the daemon starts no more until the setting is turned off and on.
const TRIES: u32 = 4;

/// How long the daemon waits before starting a helper after the first that
/// ended before [`SETTLED`]; twice as long after each further one.
const RETRY_FIRST: Duration = Duration::from_secs(1);

/// The helpers that ended young in a row, and when the next may start.
#[derive(Debug, Default)]
struct Attempts {
	/// How many ended before [`SETTLED`] since one last outlived it.
	failed: u32,
	/// No helper starts before then.
	next:   Option<Instant>,
}

impl Attempts {
	/// A helper that ran for `lived` ended at `now` (`lived` zero: it did
	/// not even start).
	fn ended(&mut self, lived: Duration, now: Instant) {
		if lived >= SETTLED {
			*self = Self::default();
			return;
		}
		self.next = Some(now + RETRY_FIRST * 2u32.saturating_pow(self.failed));
		self.failed += 1;
	}

	/// Whether too many ended young: no more are started.
	const fn gave_up(&self) -> bool {
		self.failed >= TRIES
	}

	/// Whether a helper may start at `now`.
	fn may_start(&self, now: Instant) -> bool {
		!self.gave_up() && self.next.is_none_or(|at| now >= at)
	}
}

/// The daemon's tray helper.
pub(super) struct Tray {
	/// The executable a helper is started with; `None`: this daemon starts
	/// none.
	launch:    Option<PathBuf>,
	/// The helper started last and when, until it is seen to have exited.
	helper:    Option<(Child, Instant)>,
	/// The helpers that ended young.
	attempts:  Attempts,
	/// When the daemon last looked.
	looked:    Option<Instant>,
	/// The tray told to quit because the setting is off, so that it hears
	/// it once.
	dismissed: Option<u64>,
	/// The daemon stops: it starts no helper any more.
	retired:   bool,
	/// Settings › Sessions › Show in the menu bar, as `settings.json` last
	/// said.
	wanted:    bool,
	/// Watches `settings.json` for that setting.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	_watch:    Option<FileWatch>,
}

impl Tray {
	/// No helper, ever: a daemon inside another program (tests, stand-ins).
	pub(super) const fn none() -> Self {
		Self {
			launch: None,
			helper: None,
			attempts: Attempts { failed: 0, next: None },
			looked: None,
			dismissed: None,
			retired: false,
			wanted: false,
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			_watch: None,
		}
	}

	/// The helper of the `tern daemon` process serving `socket`: started
	/// only for its user's own daemon (the socket windows find it on,
	/// [`crate::daemon::socket_path`], unmoved by
	/// [`crate::daemon::SOCKET_ENV`], so that no daemon a test runs shows an
	/// icon) in a graphical session ([`graphical`]), as the
	/// executable this process runs now, while the setting is on: `wanted`
	/// as the daemon read its settings starting up, then as a watch of
	/// `settings.json` tells the loop through `notes`
	/// ([`Note::TrayIcon`]). In a macOS bundle Tern's helper app `Tern Tray`
	/// runs it, `tern-tray` ([`stencil_platform::helper_program`]): the tray
	/// uses `AppKit`, so run as Tern.app it would check in with Launch Services
	/// as Tern, and opening Tern would activate it instead of opening a window.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	pub(super) fn of(socket: &Path, wanted: bool, notes: &Arc<super::Notes>) -> Self {
		let own = crate::daemon::is_own_daemon(
			socket,
			stencil_os::user::Env::current(),
			crate::daemon::elevated(),
		);
		let launch = (own && graphical())
			.then(std::env::current_exe)
			.and_then(|exe| {
				exe.inspect_err(|error| {
					tracing::warn!(error = %error, "no tray: the daemon cannot tell where it is installed");
				})
				.ok()
			})
			.map(|exe| {
				let tern = <crate::view::Tern as stencil_window::App>::identity();
				stencil_platform::helper_program(&tern, &exe)
			});
		let watch = launch.as_ref().and_then(|_| watch_setting(notes));
		Self { launch, wanted, _watch: watch, ..Self::none() }
	}

	/// The setting is `on` now: the loop's next look
	/// ([`Daemon::tray_due`]) starts a helper or tells the tray to quit
	/// without waiting out [`LOOK_EVERY`].
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	pub(super) const fn want(&mut self, on: bool) {
		if self.wanted != on {
			self.wanted = on;
			self.looked = None;
		}
	}

	/// The daemon stops for its user: no helper is started any more.
	pub(super) const fn retire(&mut self) {
		self.retired = true;
	}

	/// Ends the helper process now and waits for it: a daemon about to
	/// become another build leaves it neither running nor unreaped, and
	/// the new image starts its own build's.
	#[cfg(unix)]
	pub(super) fn stop(&mut self) {
		if let Some((mut child, _)) = self.helper.take() {
			let _ = child.kill();
			let _ = child.wait();
		}
	}
}

impl Daemon {
	/// Looks after the tray helper at `now`, at most once per
	/// [`LOOK_EVERY`]: notes that it exited, tells an attached tray to quit
	/// while Settings › Sessions › Show in the menu bar is off, and starts
	/// one while it is on, none is attached and none is starting.
	pub(super) fn tray_due(&mut self, now: Instant) {
		let tray = &mut self.tray;
		if tray.launch.is_none() || tray.retired {
			return;
		}
		let soon = tray
			.looked
			.is_some_and(|at| now.saturating_duration_since(at) < LOOK_EVERY);
		if soon {
			return;
		}
		tray.looked = Some(now);
		let ended = tray
			.helper
			.as_mut()
			.and_then(|(child, started)| match child.try_wait() {
				Ok(None) => None,
				Ok(Some(status)) => {
					tracing::info!(status = %status, "tray helper exited");
					Some(now.saturating_duration_since(*started))
				},
				Err(error) => {
					tracing::warn!(error = %error, "cannot wait for the tray helper");
					Some(now.saturating_duration_since(*started))
				},
			});
		if let Some(lived) = ended {
			tray.helper = None;
			tray.attempts.ended(lived, now);
			if tray.attempts.gave_up() {
				tracing::warn!(tries = TRIES, "the tray helper keeps exiting: not starting it again");
			}
		}
		let attached = self
			.clients
			.iter()
			.find(|(_, c)| c.conn.ready && c.conn.kind == ClientKind::Tray)
			.map(|(&conn, _)| conn);
		if !self.tray.wanted {
			// Turned on again, it gets its tries afresh.
			self.tray.attempts = Attempts::default();
			if let Some(conn) = attached.filter(|&conn| self.tray.dismissed != Some(conn)) {
				tracing::info!(conn, "tray icon turned off: telling the tray to quit");
				self.tray.dismissed = Some(conn);
				self.send(conn, &Reply::Quit);
			}
			return;
		}
		let tray = &mut self.tray;
		if attached.is_some() || tray.helper.is_some() || !tray.attempts.may_start(now) {
			return;
		}
		let Some(exe) = &tray.launch else {
			return;
		};
		match launch(exe) {
			Ok(child) => {
				tracing::info!(pid = child.id(), "tray helper started");
				tray.helper = Some((child, now));
			},
			Err(error) => {
				tracing::warn!(error = %error, "cannot start the tray helper");
				tray.attempts.ended(Duration::ZERO, now);
			},
		}
	}

	/// Tray `id` says hello: one attached before it is told to quit, so
	/// that the daemon shows one icon, its newest helper's.
	pub(super) fn replace_tray(&self, id: u64) {
		for (&conn, client) in &self.clients {
			if conn != id && client.conn.ready && client.conn.kind == ClientKind::Tray {
				self.send(conn, &Reply::Quit);
			}
		}
	}

	/// Client `from`'s [`Request::Show`](super::Request::Show) `id`: tells a
	/// window on this machine to show `what` ([`Daemon::show_window`]) and
	/// answers whether there was one. Only the tray and command lines on
	/// this machine may ask, and a window to reopen
	/// ([`Show::Window`]) must be one the daemon keeps or a window shows.
	pub(super) fn show(&self, from: u64, id: u64, what: Show) {
		if !self
			.clients
			.get(&from)
			.is_some_and(|c| matches!(c.conn.kind, ClientKind::Tray | ClientKind::Cli))
		{
			let error = String::from(
				"only the tray or a command line on this machine may have a window show something",
			);
			self.send(from, &Reply::Error { id, error });
			return;
		}
		if let Show::Window(key) = &what
			&& !self.windows.layouts.contains_key(key)
			&& !self.shows(key)
		{
			let error =
				format!("no window of key {key:?}: the session daemon keeps no sessions for it");
			self.send(from, &Reply::Error { id, error });
			return;
		}
		let to = self.show_window(&what);
		if let Some(to) = to {
			self.send(to, &Reply::Show(what));
		}
		self.send(from, &Reply::Shown { id, window: to.is_some() });
	}

	/// The window on this machine that shows `what`: among those of the
	/// key holding the pane it names (or of the window key it reopens,
	/// which brings that window forward), when a window shows that key,
	/// else among all, the one focused last, else the first attached.
	/// `None` when none is attached, or only ones of a build from before
	/// the tray ([`TRAY_LEVEL`]), or for the quick terminal from before it
	/// ([`QUICK_LEVEL`]), which would ignore the ask.
	fn show_window(&self, what: &Show) -> Option<u64> {
		let level = match what {
			Show::Quick => QUICK_LEVEL,
			_ => TRAY_LEVEL,
		};
		let windows: Vec<u64> = self
			.local_windows()
			.into_iter()
			.filter(|conn| {
				self
					.clients
					.get(conn)
					.is_some_and(|c| c.conn.version >= level)
			})
			.collect();
		let key = match what {
			Show::Pane(pane) => self.panes.get(pane).map(|p| p.window.as_str()),
			Show::Window(key) => Some(key.as_str()),
			_ => None,
		};
		let holding: Vec<u64> = windows
			.iter()
			.copied()
			.filter(|conn| {
				key.is_some_and(|key| self.clients.get(conn).is_some_and(|c| c.key.window == key))
			})
			.collect();
		let among = if holding.is_empty() {
			&windows
		} else {
			&holding
		};
		self
			.windows
			.focused
			.filter(|focused| among.contains(focused))
			.or_else(|| among.first().copied())
	}
}

/// Watches `settings.json` for the tray setting: each time the file
/// changes it is read on the watch's own thread and the loop told what it
/// says ([`Note::TrayIcon`]). `None` when it cannot be watched: the helper
/// then follows what the daemon read starting up.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn watch_setting(notes: &Arc<super::Notes>) -> Option<FileWatch> {
	let path = crate::settings::file()?;
	let notes = Arc::clone(notes);
	let watch = stencil_os::watch::files(SETTLE, move |_| {
		notes.send(super::Note::TrayIcon(crate::settings::Settings::saved_tray_icon()));
	})
	.inspect_err(|error| tracing::warn!(error = %error, "cannot watch the settings for the tray"))
	.ok()?;
	watch.add(&path);
	Some(watch)
}

/// `exe`'s `tern tray`, with no stdio. It finds this daemon as windows do
/// ([`crate::daemon::socket_path`]), for only the user's own daemon starts
/// one ([`Tray::of`]). [`crate::daemon::SOCKET_ENV`] stays unset: a daemon
/// or window the helper starts would inherit it, and that daemon would take
/// itself for one moved elsewhere and show no tray.
fn helper_command(exe: &Path) -> Command {
	let mut command = Command::new(exe);
	command
		.arg("tray")
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null());
	command
}

/// Starts `exe`'s `tern tray` ([`helper_command`]) as the daemon itself is
/// started (`client::start_daemon`): on Unix in its own process group, on
/// Windows with no console.
///
/// # Errors
/// When the process cannot start.
fn launch(exe: &Path) -> io::Result<Child> {
	let mut command = helper_command(exe);
	#[cfg(unix)]
	{
		use std::os::unix::process::CommandExt as _;
		command.process_group(0);
		// SAFETY: `restore` is async-signal-safe. A Tern the helper opens
		// gets the user's open-file limit, not the one this process raised
		// to.
		unsafe { command.pre_exec(stencil_os::open_files::restore) };
	}
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt as _;

		use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, DETACHED_PROCESS};
		command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
	}
	command.spawn()
}

/// Whether this process may show a tray icon: on macOS its security
/// session has access to the window server (the user's Aqua session, not a
/// login over SSH or a service started before anyone logged in).
#[cfg(target_os = "macos")]
fn graphical() -> bool {
	/// `callerSecuritySession`: the calling process's own session.
	const CALLER: u32 = u32::MAX;
	/// `sessionHasGraphicAccess`.
	const GRAPHIC: u32 = 0x0010;
	#[link(name = "Security", kind = "framework")]
	unsafe extern "C" {
		/// `SessionGetInfo` (`Security/AuthSession.h`): the id and
		/// attribute bits of security session `session`; 0 when it did.
		fn SessionGetInfo(session: u32, id: *mut u32, attributes: *mut u32) -> i32;
	}
	let (mut id, mut attributes) = (0u32, 0u32);
	// SAFETY: both pointers are valid for the write of one `u32`, all the
	// call does with them.
	let status = unsafe { SessionGetInfo(CALLER, &raw mut id, &raw mut attributes) };
	status == 0 && attributes & GRAPHIC != 0
}

/// Whether this process may show a tray icon: on Windows always (a daemon
/// runs in its user's session).
#[cfg(windows)]
const fn graphical() -> bool {
	true
}

/// Whether this process may show a tray icon: on Linux it was started with
/// a display to reach (`DISPLAY` or `WAYLAND_DISPLAY`; a daemon started
/// over SSH or by the system service has neither).
#[cfg(target_os = "linux")]
fn graphical() -> bool {
	["DISPLAY", "WAYLAND_DISPLAY"]
		.iter()
		.any(|key| std::env::var_os(key).is_some_and(|display| !display.is_empty()))
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use super::{
		super::{
			Note, Store, channel,
			tests::{Frames, fed_pane, heard, join},
		},
		*,
	};
	use crate::daemon::{
		identity::{Hop, Identity, Method},
		wire::{self, Request},
	};

	#[test]
	fn helpers_that_end_young_start_later_each_time_and_then_no_more() {
		let now = Instant::now();
		let mut attempts = Attempts::default();
		assert!(attempts.may_start(now));
		attempts.ended(Duration::from_secs(1), now);
		assert!(!attempts.may_start(now), "not at once");
		assert!(attempts.may_start(now + RETRY_FIRST));
		attempts.ended(Duration::ZERO, now);
		assert!(!attempts.may_start(now + RETRY_FIRST), "twice as long after the second");
		assert!(attempts.may_start(now + RETRY_FIRST * 2));
		// One that showed its icon for a while wipes the slate.
		attempts.ended(SETTLED, now);
		assert!(attempts.may_start(now));
		for _ in 0..TRIES {
			assert!(!attempts.gave_up());
			attempts.ended(SETTLED.saturating_sub(Duration::from_millis(1)), now);
		}
		assert!(attempts.gave_up());
		assert!(!attempts.may_start(now + Duration::from_secs(3600)), "never again");
	}

	/// A daemon the tray helper starts inherits the helper's environment: it
	/// shows a tray again on the user's own socket, elevated or not, and one
	/// moved with [`crate::daemon::SOCKET_ENV`] shows none.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	#[test]
	fn a_daemon_the_helper_starts_shows_a_tray_of_its_own() {
		use std::ffi::{OsStr, OsString};

		use stencil_os::user::Env;

		use crate::daemon::{SOCKET_ENV, is_own_daemon, own_socket_path_in};

		let user = |key: &str| match key {
			"USERNAME" => Some(OsString::from("alice")),
			"HOME" => Some(OsString::from("/home/alice")),
			"XDG_RUNTIME_DIR" => Some(OsString::from("/run/user/1000")),
			_ => None,
		};
		let command = helper_command(Path::new("tern"));
		// The daemon's environment, with what the command changes in it.
		let helper = |key: &str| match command.get_envs().find(|(name, _)| *name == key) {
			Some((_, value)) => value.map(OsStr::to_owned),
			None => user(key),
		};
		for elevated in [false, true] {
			let own = own_socket_path_in(Env::new(&user), elevated).expect("the user's own socket");
			if cfg!(windows) {
				let pipe = if elevated {
					r"\\.\pipe\tern-alice-admin"
				} else {
					r"\\.\pipe\tern-alice"
				};
				assert_eq!(own, Path::new(pipe));
			}
			assert!(is_own_daemon(&own, Env::new(&helper), elevated), "elevated: {elevated}");
			let moved = |key: &str| {
				if key == SOCKET_ENV {
					Some(own.clone().into_os_string())
				} else {
					user(key)
				}
			};
			assert!(!is_own_daemon(&own, Env::new(&moved), elevated), "moved, elevated: {elevated}");
		}
	}

	/// Connection `conn` of `daemon` says hello as `kind` for window key
	/// `window` (with an `identity`: through the network service); its
	/// frames arrive on the receiver.
	fn client(
		daemon: &mut Daemon,
		conn: u64,
		kind: ClientKind,
		window: &str,
		identity: Option<Identity>,
	) -> Frames {
		let rx = join(daemon, conn);
		let hello = Request::Hello {
			version: wire::VERSION,
			identity,
			kind,
			window: window.to_owned(),
			fresh: false,
			every: false,
			native: false,
		};
		daemon.note(Note::Request(conn, hello));
		heard(&rx);
		rx
	}

	/// What the window behind `rx` was asked to show since it was last
	/// read.
	fn shows(rx: &Frames) -> Vec<Show> {
		heard(rx)
			.into_iter()
			.filter_map(|reply| match reply {
				Reply::Show(what) => Some(what),
				_ => None,
			})
			.collect()
	}

	#[test]
	fn a_show_goes_to_the_window_holding_the_pane_else_the_focused_one_else_the_first() {
		let (_wakeup, notes) = channel().expect("channel");
		let mut daemon = Daemon::new(Path::new("daemon.sock"), Store::new(None), notes);
		let tray = client(&mut daemon, 1, ClientKind::Tray, "", None);

		// No window on this machine: the tray hears so, and opens Tern.
		daemon.note(Note::Request(1, Request::Show { id: 1, what: Show::Front }));
		assert_eq!(heard(&tray), [Reply::Shown { id: 1, window: false }]);

		let first = client(&mut daemon, 2, ClientKind::Window, "", None);
		let second = client(&mut daemon, 3, ClientKind::Window, "2", None);
		let remote = Identity {
			hops: vec![Hop::new("alice@github", Method::Tailscale, "laptop", "desk", "alice")],
		};
		let network = client(&mut daemon, 4, ClientKind::Window, "2", Some(remote));
		fed_pane(&mut daemon, 7, "2");

		// Nobody focused yet: the first attached.
		daemon.note(Note::Request(1, Request::Show { id: 2, what: Show::Settings }));
		assert_eq!(shows(&first), [Show::Settings]);
		assert_eq!(heard(&tray), [Reply::Shown { id: 2, window: true }]);

		// The pane's key wins over the focus.
		daemon.note(Note::Request(2, Request::Focus));
		daemon.note(Note::Request(1, Request::Show { id: 3, what: Show::Pane(7) }));
		assert_eq!(shows(&second), [Show::Pane(7)]);
		assert!(shows(&first).is_empty());
		assert_eq!(heard(&tray), [Reply::Shown { id: 3, window: true }]);

		// Anything else goes to the focused window; another machine's
		// focus does not count.
		daemon.note(Note::Request(3, Request::Focus));
		daemon.note(Note::Request(1, Request::Show { id: 4, what: Show::Toggle }));
		assert_eq!(shows(&second), [Show::Toggle]);
		daemon.note(Note::Request(4, Request::Focus));
		daemon.note(Note::Request(1, Request::Show { id: 5, what: Show::NewWindow }));
		assert_eq!(shows(&first), [Show::NewWindow]);
		assert!(shows(&network).is_empty(), "never another machine's window");
		heard(&tray);

		// A pane no window on this machine shows: Tern comes forward all
		// the same.
		daemon.note(Note::Gone(3));
		daemon.note(Note::Request(1, Request::Show { id: 6, what: Show::Pane(7) }));
		assert_eq!(shows(&first), [Show::Pane(7)]);
		assert_eq!(heard(&tray), [Reply::Shown { id: 6, window: true }]);

		// Neither a window nor another machine's client drives windows.
		let refused = |replies: Vec<Reply>, asked: u64| {
			replies
				.iter()
				.any(|r| matches!(r, Reply::Error { id, .. } if *id == asked))
		};
		daemon.note(Note::Request(2, Request::Show { id: 7, what: Show::Front }));
		assert!(refused(heard(&first), 7));
		daemon.note(Note::Request(4, Request::Show { id: 8, what: Show::Front }));
		assert!(refused(heard(&network), 8));
		assert!(shows(&first).is_empty());
	}

	/// `tern reopen` and the tray's Reopen Window: a kept key goes to the
	/// focused window to open it, one a window shows to that window to come
	/// forward, and a key the daemon keeps nothing for is refused.
	#[test]
	fn a_window_to_reopen_must_be_kept_and_goes_to_the_window_showing_it() {
		let (_wakeup, notes) = channel().expect("channel");
		let mut daemon = Daemon::new(Path::new("daemon.sock"), Store::new(None), notes);
		let cli = client(&mut daemon, 1, ClientKind::Cli, "", None);
		// The first window's sessions run on with no window showing them.
		let _gone = client(&mut daemon, 2, ClientKind::Window, "", None);
		let kept = String::from(r#"{"panes":[{"id":7}],"spaces":[1]}"#);
		daemon.note(Note::Request(2, Request::Layout(kept)));
		daemon.note(Note::Gone(2));
		let first = client(&mut daemon, 3, ClientKind::Window, "3", None);
		let second = client(&mut daemon, 4, ClientKind::Window, "4", None);
		daemon.note(Note::Request(3, Request::Focus));

		// Kept: the focused window reopens it.
		let reopen = |id, key: &str| Request::Show { id, what: Show::Window(key.to_owned()) };
		daemon.note(Note::Request(1, reopen(1, "")));
		assert_eq!(shows(&first), [Show::Window(String::new())]);
		assert_eq!(heard(&cli), [Reply::Shown { id: 1, window: true }]);

		// Shown: the window showing it comes forward, focused or not.
		daemon.note(Note::Request(1, reopen(2, "4")));
		assert_eq!(shows(&second), [Show::Window(String::from("4"))]);
		assert!(shows(&first).is_empty());
		assert_eq!(heard(&cli), [Reply::Shown { id: 2, window: true }]);

		// Neither: refused, and no window hears of it.
		daemon.note(Note::Request(1, reopen(3, "9")));
		assert!(matches!(&heard(&cli)[..], [Reply::Error { id: 3, .. }]));
		assert!(shows(&first).is_empty());
		assert!(shows(&second).is_empty());
	}

	#[test]
	fn a_second_tray_replaces_the_first_and_no_client_list_names_one() {
		let (_wakeup, notes) = channel().expect("channel");
		let mut daemon = Daemon::new(Path::new("daemon.sock"), Store::new(None), notes);
		let window = client(&mut daemon, 1, ClientKind::Window, "", None);
		daemon.note(Note::Request(1, Request::Subscribe { events: wire::Events::ALL }));
		let old = client(&mut daemon, 2, ClientKind::Tray, "", None);
		let new = client(&mut daemon, 3, ClientKind::Tray, "", None);
		assert_eq!(heard(&old), [Reply::Quit]);
		assert!(heard(&new).is_empty());
		daemon.note(Note::Gone(2));
		let events = heard(&window);
		assert!(
			!events.iter().any(|r| matches!(r, Reply::Event(_))),
			"no client event names a tray: {events:?}"
		);
		daemon.note(Note::Request(1, Request::Inspect { id: 9 }));
		let replies = heard(&window);
		let [Reply::Inspect { inspect, .. }] = &replies[..] else {
			panic!("an inspection: {replies:?}");
		};
		assert_eq!(inspect.clients.iter().map(|c| c.conn).collect::<Vec<_>>(), [1]);
	}
}
