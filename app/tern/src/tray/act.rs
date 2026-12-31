//! The helper's threads: one follows the daemon's summaries ([`follow`]),
//! one does what the menu's rows ask ([`Worker`]): the daemon's requests,
//! and the settings and system state behind the menu's check marks. The
//! loop that owns the icon never waits on a socket, a file or the system:
//! it reads the newest summary from [`Shared`] and what the worker found
//! out from its [`Note`]s.

use std::{
	process::{Command, Stdio},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::{Duration, Instant},
};

use parking_lot::{Condvar, Mutex};
use stencil_platform::AgentError;
use stencil_thread::{Builder, Qos, Wake};

use super::{
	has_window,
	menu::{Login, Shown},
};
use crate::{
	daemon::{
		self,
		client::{AttentionFeed, Client, Programs, RestartError, Restarted},
		wire::{Show, Stop, Summary},
	},
	settings::Settings,
};

/// How long a Tern the helper (or `tern quick`) started gets to attach a
/// window before the row (or command) that needed one gives up.
pub const LAUNCH_WAIT: Duration = Duration::from_secs(10);

/// What the loop asks of the worker: a row of the menu, mostly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Job {
	/// Have a window show this, starting Tern when none is attached.
	Show(Show),
	/// Restart to Update: Tern again, as installed now.
	Update,
	/// Restart Session Daemon: as this build, doing to its programs only
	/// this. Answered with [`Note::Kept`] when it ran on unchanged.
	RestartDaemon(Programs),
	/// Stop Sessions…: ask the daemon to stop, `confirmed` once its user
	/// answered the question. Answered with [`Note::Stop`].
	Stop {
		/// The user said Stop to the question naming what ends.
		confirmed: bool,
	},
	/// Share Sessions: save the setting as on or off. Answered with
	/// [`Note::Shown`].
	ShareSessions(bool),
	/// Start at Login: have the system start the daemon at login, or stop
	/// doing so. Answered with [`Note::Shown`].
	StartAtLogin(bool),
	/// `settings.json` changed: read what the check marks show again.
	/// Answered with [`Note::Shown`].
	Refresh,
}

/// What the worker tells the loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Note {
	/// What the menu's check marks show now.
	Shown(Shown),
	/// The daemon's answer to a [`Job::Stop`]; `None`: it gave none in the
	/// time a request gets.
	Stop(Option<Stop>),
	/// A [`Job::RestartDaemon`] that could only keep the programs found
	/// the daemon could not become this build in place, and left it
	/// running unchanged: why.
	Kept(String),
}

/// What the daemon last said.
struct News {
	/// Its newest summary.
	summary: Summary,
	/// The connection ended, or the daemon told the helper to quit.
	ended:   bool,
}

/// What the helper's threads and its loop share.
pub(super) struct Shared {
	/// What the daemon last said.
	news:       Mutex<News>,
	/// Signalled whenever [`Self::news`] changes.
	changed:    Condvar,
	/// Restart Session Daemon is under way: the connection ending is the
	/// old daemon stopping, and the helper stays until the new one started.
	restarting: AtomicBool,
	/// Wakes the loop.
	wake:       Wake,
}

impl Shared {
	/// The state before the daemon said more than `summary`.
	pub(super) const fn new(summary: Summary, wake: Wake) -> Self {
		Self {
			news: Mutex::new(News { summary, ended: false }),
			changed: Condvar::new(),
			restarting: AtomicBool::new(false),
			wake,
		}
	}

	/// The daemon's newest summary.
	pub(super) fn summary(&self) -> Summary {
		self.news.lock().summary.clone()
	}

	/// Whether the helper is done: its connection ended (or the daemon said
	/// quit) and no restart of the daemon is under way.
	pub(super) fn over(&self) -> bool {
		self.news.lock().ended && !self.restarting.load(Ordering::Acquire)
	}

	/// Waits until a summary lists a window on the daemon's machine; false
	/// when none came within `wait` or the connection ended first.
	fn await_window(&self, wait: Duration) -> bool {
		let deadline = Instant::now() + wait;
		let mut news = self.news.lock();
		while !news.ended && !has_window(&news.summary) {
			if self.changed.wait_until(&mut news, deadline).timed_out() {
				break;
			}
		}
		!news.ended && has_window(&news.summary)
	}
}

/// The thread that does the loop's [`Job`]s, one after the other.
struct Worker {
	/// The helper's connection to the daemon.
	client:  Client,
	/// The daemon's protocol level.
	version: u32,
	/// What the daemon last said, and the loop's wake.
	shared:  Arc<Shared>,
	/// What the loop hears back.
	notes:   flume::Sender<Note>,
}

/// Starts the two threads on `client`: `feed`'s summaries go to `shared`,
/// and `jobs` are done in order, their [`Note`]s sent to `notes`.
/// `version` is the daemon's protocol level.
///
/// # Errors
/// A thread could not start.
pub(super) fn start(
	client: Client,
	feed: AttentionFeed,
	version: u32,
	shared: &Arc<Shared>,
	jobs: flume::Receiver<Job>,
	notes: flume::Sender<Note>,
) -> std::io::Result<()> {
	let news = Arc::clone(shared);
	Builder::new("tern-tray-feed", Qos::Utility).spawn(move || follow(&feed, &news))?;
	let worker = Worker { client, version, shared: Arc::clone(shared), notes };
	Builder::new("tern-tray-act", Qos::User).spawn(move || worker.run(&jobs))?;
	Ok(())
}

/// Hands each summary of `feed` to the loop, and says so when the feed
/// ends: the connection is gone, or the daemon told the helper to quit.
fn follow(feed: &AttentionFeed, shared: &Shared) {
	while let Some(summary) = feed.recv() {
		shared.news.lock().summary = summary;
		shared.changed.notify_all();
		shared.wake.wake();
	}
	tracing::info!("the session daemon's summaries ended");
	shared.news.lock().ended = true;
	shared.changed.notify_all();
	shared.wake.wake();
}

impl Worker {
	/// Does `jobs` one after the other until the helper drops their sender.
	fn run(&self, jobs: &flume::Receiver<Job>) {
		while let Ok(job) = jobs.recv() {
			let _span = tracing::debug_span!("tray_job", ?job).entered();
			match job {
				Job::Show(what) => show(&self.client, &self.shared, what),
				Job::Update => update(&self.client),
				Job::RestartDaemon(programs) => {
					if let Some(why) = restart_daemon(&self.client, self.version, &self.shared, programs)
					{
						self.tell(Note::Kept(why));
					}
				},
				Job::Stop { confirmed } => {
					let answer = self.client.shutdown(confirmed);
					if let Some(note) = stop_note(answer, self.client.quit_requested()) {
						self.tell(note);
					}
				},
				Job::ShareSessions(on) => {
					share_sessions(on);
					self.tell(Note::Shown(shown()));
				},
				Job::StartAtLogin(on) => {
					start_at_login(on);
					self.tell(Note::Shown(shown()));
				},
				Job::Refresh => self.tell(Note::Shown(shown())),
			}
		}
	}

	/// Hands `note` to the loop and wakes it.
	fn tell(&self, note: Note) {
		if self.notes.send(note).is_ok() {
			self.shared.wake.wake();
		}
	}
}

/// What the loop hears of the daemon's `answer` to a request to stop.
/// Nothing when the request failed with the connection `gone` (it ended,
/// or the daemon told the helper to quit): the helper ends with it, and
/// nobody is left to tell. Any other failure is no answer.
fn stop_note(answer: Result<Stop, String>, gone: bool) -> Option<Note> {
	match answer {
		Ok(outcome) => {
			tracing::info!(?outcome, "the session daemon answered the request to stop");
			Some(Note::Stop(Some(outcome)))
		},
		Err(error) if gone => {
			tracing::info!(error = %error, "the session daemon went away before it answered");
			None
		},
		Err(error) => {
			tracing::warn!(error = %error, "the session daemon did not answer the request to stop");
			Some(Note::Stop(None))
		},
	}
}

/// What the menu's check marks show: [`Settings::share_sessions`] as saved
/// now, and whether the system starts the daemon at login. Reads a file
/// and asks the system, so not for the loop's thread once it runs.
pub(super) fn shown() -> Shown {
	Shown { share_sessions: Settings::saved_share_sessions(), login: login() }
}

/// Whether the system starts the daemon at login ([`daemon::LOGIN`]), as
/// Settings › Sessions › Start at login reads it.
fn login() -> Login {
	match stencil_platform::login_agent_registered(&daemon::LOGIN) {
		Ok(true) => Login::On,
		Ok(false) => Login::Off,
		Err(AgentError::Unavailable | AgentError::Disabled) => Login::Unavailable,
		Err(AgentError::Failed(error)) => {
			tracing::warn!(error = %error, "cannot read whether Tern starts at login");
			Login::Off
		},
	}
}

/// Share Sessions: saves [`Settings::share_sessions`] as `on` in this
/// machine's settings, through the settings' own writer (unknown and
/// unreadable entries of the file are kept).
fn share_sessions(on: bool) {
	let mut settings = Settings::load();
	if settings.share_sessions == on {
		return;
	}
	let previous = crate::settings::Preferences::from(&settings);
	settings.share_sessions = on;
	match settings.save_now(previous) {
		Ok(()) => tracing::info!(on, "share sessions changed"),
		Err(error) => tracing::warn!(on, error = %error, "cannot save the settings"),
	}
}

/// Start at Login: has the system start the daemon at login
/// ([`daemon::LOGIN`]) when `on`, or stop doing so, as Settings › Sessions ›
/// Start at login does.
fn start_at_login(on: bool) {
	let done = if on {
		stencil_platform::register_login_agent(&daemon::LOGIN)
	} else {
		stencil_platform::unregister_login_agent(&daemon::LOGIN)
	};
	match done {
		Ok(()) => tracing::info!(on, "start at login changed"),
		Err(error) => {
			tracing::warn!(on, error = %error, "cannot change whether Tern starts at login");
		},
	}
}

/// Has a window show `what`. With none attached, starts Tern, waits for
/// its window ([`LAUNCH_WAIT`]) and asks that one ([`after_launch`]).
fn show(client: &Client, shared: &Shared, what: Show) {
	match client.show(what.clone()) {
		Ok(true) => {},
		Ok(false) => {
			if let Err(error) = launch() {
				tracing::warn!(error = %error, "cannot start Tern");
				return;
			}
			if !shared.await_window(LAUNCH_WAIT) {
				tracing::warn!(?what, "no Tern window attached in time");
				return;
			}
			match client.show(after_launch(what)) {
				Ok(true) => {},
				Ok(false) => tracing::warn!("the Tern window left before it was asked"),
				Err(error) => tracing::warn!(error = %error, "the window was not asked"),
			}
		},
		Err(error) => tracing::warn!(error = %error, ?what, "no window was asked"),
	}
}

/// What to ask of the window a launch just opened, for a row that asked
/// `what` of none: the same, except that a toggle must not hide the window
/// that came to the front for it.
fn after_launch(what: Show) -> Show {
	match what {
		Show::Toggle => Show::Front,
		what => what,
	}
}

/// Restart to Update, as `tern restart`: the daemon's windows start again
/// and the daemon becomes the build installed now (which starts a tray of
/// its own; this one ends with its connection).
fn update(client: &Client) {
	match client.restart() {
		Ok(Restarted { windows, failed, kept: None }) => {
			tracing::info!(windows, failed, "the session daemon became the build installed now");
		},
		Ok(Restarted { windows, failed, kept: Some(why) }) => {
			tracing::warn!(windows, failed, why = %why, "the session daemon kept its build");
		},
		Err(error) => tracing::warn!(error = %error, "cannot restart to update"),
	}
}

/// Restart Session Daemon, as the palette's command for this machine's
/// daemon, doing to its programs only what `programs` allows: it becomes
/// this build keeping them, else, where they may end, stops and this
/// build's starts and restores what it saved. Either ends this connection;
/// the helper outlives it until the new daemon runs ([`Shared::over`]),
/// which starts a tray of its own. Why the daemon runs on unchanged, when
/// [`Programs::Keep`] allowed nothing but keeping them, which could not be.
fn restart_daemon(
	client: &Client,
	version: u32,
	shared: &Shared,
	programs: Programs,
) -> Option<String> {
	shared.restarting.store(true, Ordering::Release);
	let kept = match client.restart_unattached(version, programs) {
		Ok(how) => {
			tracing::info!(?how, "session daemon restarted");
			None
		},
		Err(RestartError::Kept(why)) => {
			tracing::warn!(why = %why, "the session daemon kept running its build");
			Some(why)
		},
		Err(error) => {
			tracing::warn!(error = %error, "cannot restart the session daemon");
			None
		},
	};
	shared.restarting.store(false, Ordering::Release);
	shared.wake.wake();
	kept
}

/// Starts Tern, detached from this process (the helper, `tern quick`), so
/// that a window attaches to the daemon: an installed macOS app through
/// its bundle ([`crate::firstrun::open`]), as the Dock would; else Tern's
/// executable, which on Windows and Linux hands the launch to a Tern that
/// already runs. From Tern's macOS helper app `Tern Tray`, whose executable
/// is the tray's own, Tern.app's starts ([`stencil_platform::app_program`]).
///
/// # Errors
/// Tern could not start; the message to log.
pub fn launch() -> Result<(), String> {
	let exe = std::env::current_exe().map_err(|e| {
		stencil_i18n::tr!(
			"core.tray_act.tern_can_t_find_itself_e",
			e = stencil_i18n::Arg::display(&e)
		)
	})?;
	let tern = <crate::view::Tern as stencil_window::App>::identity();
	let exe = stencil_platform::app_program(&tern, &exe);
	#[cfg(target_os = "macos")]
	if let Some(bundle) = bundle(&exe) {
		return crate::firstrun::open(&bundle);
	}
	let mut command = Command::new(&exe);
	// Home, where launchers start Tern: on Linux any other directory would
	// get a tab of its own.
	command
		.current_dir(crate::session::home_dir())
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null());
	#[cfg(unix)]
	{
		use std::os::unix::process::CommandExt as _;
		command.process_group(0);
	}
	// Responsible for itself, as a Tern Launch Services opens is, rather
	// than answering for its privacy permissions as the daemon that started
	// this helper.
	#[cfg(target_os = "macos")]
	stencil_os::responsibility::disclaim(&mut command).map_err(|e| {
		stencil_i18n::tr!(
			"core.tray_act.couldn_t_start_value1_e",
			value1 = stencil_i18n::Arg::display(&(exe.display())),
			e = stencil_i18n::Arg::display(&e)
		)
	})?;
	let mut child = command.spawn().map_err(|e| {
		stencil_i18n::tr!(
			"core.tray_act.couldn_t_start_value1_e",
			value1 = stencil_i18n::Arg::display(&(exe.display())),
			e = stencil_i18n::Arg::display(&e)
		)
	})?;
	tracing::debug!(program = "tern", pid = child.id(), "window process spawned");
	// A launch handed to a running Tern exits at once: reaped, it leaves no
	// zombie for as long as the helper runs.
	let _ = Builder::new("tern-tray-reap", Qos::Background).spawn(move || child.wait());
	Ok(())
}

/// The app bundle to open in place of `exe`: the one enclosing it, when
/// the Tern it starts would reach this helper's daemon. A bundle opened
/// through Launch Services gets none of this process's environment, so
/// beside a daemon on a socket of its own (`TERN_DAEMON_SOCKET`) the
/// executable starts instead and inherits it.
#[cfg(target_os = "macos")]
fn bundle(exe: &std::path::Path) -> Option<std::path::PathBuf> {
	use crate::daemon::{default_socket_path_in, socket_path};

	let default = default_socket_path_in(stencil_os::user::Env::current());
	crate::firstrun::bundle_of(exe).filter(|_| default.is_some() && default == socket_path())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::daemon::wire::{ClientKind, ClientSummary};

	/// A summary listing one attached client of `kind`.
	fn attached(kind: ClientKind) -> Summary {
		Summary {
			clients: vec![ClientSummary {
				conn: 1,
				kind,
				window: String::new(),
				focused: true,
				label: None,
			}],
			..Summary::default()
		}
	}

	#[test]
	fn a_stop_request_that_failed_is_no_answer_unless_the_connection_went_with_it() {
		let confirm = Stop::Confirm { programs: 2, working: 1 };
		assert_eq!(stop_note(Ok(confirm.clone()), false), Some(Note::Stop(Some(confirm.clone()))));
		// The answer came before the daemon told the helper to quit.
		assert_eq!(stop_note(Ok(confirm.clone()), true), Some(Note::Stop(Some(confirm))));
		let failed = || Err(String::from("the session daemon did not answer"));
		assert_eq!(stop_note(failed(), false), Some(Note::Stop(None)));
		assert_eq!(stop_note(failed(), true), None, "the helper is on its way out");
	}

	#[test]
	fn a_toggle_asked_of_no_window_does_not_hide_the_one_it_opened() {
		assert_eq!(after_launch(Show::Toggle), Show::Front);
		for what in [Show::Front, Show::Pane(7), Show::NewWindow, Show::Window(String::from("2"))] {
			assert_eq!(after_launch(what.clone()), what);
		}
	}

	#[test]
	fn only_a_window_on_the_daemon_s_machine_ends_the_wait() {
		let shared = Shared::new(attached(ClientKind::Remote), Wake::Noop);
		assert!(!shared.await_window(Duration::ZERO), "a remote window shows nothing here");
		shared.news.lock().summary = attached(ClientKind::Window);
		assert!(shared.await_window(Duration::ZERO));
		shared.news.lock().ended = true;
		assert!(!shared.await_window(Duration::ZERO), "nobody is left to ask");
	}

	#[test]
	fn a_window_that_attaches_later_ends_the_wait() {
		let shared = Arc::new(Shared::new(Summary::default(), Wake::Noop));
		let waiter = Arc::clone(&shared);
		let waiting = Builder::new("test-wait", Qos::User)
			.spawn(move || waiter.await_window(Duration::from_secs(30)))
			.expect("a thread");
		shared.news.lock().summary = attached(ClientKind::Window);
		shared.changed.notify_all();
		assert!(waiting.join().expect("the wait"));
	}

	#[test]
	fn the_helper_outlives_its_connection_while_it_restarts_the_daemon() {
		let shared = Shared::new(Summary::default(), Wake::Noop);
		assert!(!shared.over());
		shared.restarting.store(true, Ordering::Release);
		shared.news.lock().ended = true;
		assert!(!shared.over(), "the new daemon is not started yet");
		shared.restarting.store(false, Ordering::Release);
		assert!(shared.over());
	}
}
