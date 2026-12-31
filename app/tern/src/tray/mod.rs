//! `tern tray`: the session daemon's icon in the menu bar (macOS) or the
//! system tray (Windows, and Linux desktops with a status notifier tray,
//! such as KDE Plasma).
//!
//! The daemon keeps programs running with no window open, and then nothing
//! on screen says so. This helper is its face: a process whose only UI is a
//! tray icon ([`stencil_platform::WindowOptions::accessory`]), which shows
//! what the daemon's panes do and reaches Tern, and the daemon itself,
//! without a window.
//!
//! # What starts it
//!
//! The daemon does, never a window or a person: it runs its own executable
//! as `tern tray`, or in a macOS bundle the helper app Tern Tray's,
//! `tern-tray` (`app/tern-tray`, this module alone), with
//! [`daemon::SOCKET_ENV`] unset, as the daemon's own is, while
//! [`settings::Settings::tray_icon`] is on and it has a desktop to show an
//! icon on, and again when the helper dies. The helper connects to its
//! user's own daemon ([`daemon::socket_path`]) as the daemon's tray
//! ([`Client::connect_tray`]) and follows its summaries
//! ([`Client::attend`]). It never starts a daemon: with none answering
//! there it logs that and exits ([`main`]).
//!
//! # What it shows
//!
//! Tern's mark as a template image, with a dot while a pane waits on its
//! user (`icon`); beside it on macOS how many wait; as its tooltip (on
//! macOS only its `VoiceOver` name) what the panes do (`Tern: 2 working, 1
//! needs you`); and a menu (`menu`):
//! that line again, the panes that wait (the latest first; choosing one
//! brings Tern to the front on it), Open Tern, New Window, beside an open
//! window the ones whose sessions the daemon keeps (with none open, Open
//! Tern brings them all back), Connect from Mobile…, Share Sessions
//! and Start at Login with their check marks, Restart to Update beside a
//! daemon an update left behind, Settings…, Restart Session Daemon and Stop
//! Sessions…. On Windows and Linux a left click on the icon shows Tern, or
//! hides it while it is in front; the right button opens the menu. The
//! tray is rebuilt from each summary and set again only when it differs.
//!
//! What a row asks is done on a thread of its own (`act`), so the loop
//! that owns the icon waits on nothing: a window on the daemon's machine
//! does the showing, and with none attached the helper starts Tern, waits
//! for its window and asks that one. Share Sessions is saved by the
//! settings' own writer, and the check marks follow `settings.json` as any
//! Tern changes it. Stop Sessions… asks the daemon, which says whether
//! programs run; then the helper asks its user, naming what the daemon
//! said ends, before it asks the daemon again, confirmed (`stop`). Restart
//! Session Daemon keeps every program running: the daemon becomes this
//! build in place, or else runs on unchanged and the helper asks its user
//! whether to restart it ending them ([`menu::restart_question`]).
//!
//! # How it ends
//!
//! With its connection: when the daemon stops, when it says quit (the
//! setting turned off, Stop Sessions…, a newer build's daemon taking over
//! with a helper of its own), or when the socket drops. The one exception
//! is Restart Session Daemon its user let end the programs, where the
//! daemon cannot become the new build in place: the helper outlives the
//! daemon it stopped until the new one runs, then leaves the tray to that
//! one's helper.

use std::{process::ExitCode, sync::Arc, time::Duration};

use stencil_os::watch::FileWatch;
use stencil_platform::{
	App, DialogId, DialogResult, Event, FrameTime, Host, Size, Tray, WindowOptions,
};
use stencil_thread::{Later, Wake};

use self::{
	act::{Job, Note, Shared},
	icon::Icons,
	menu::{Choice, Login, Platform, Shown},
	stop::{Flow, Step},
};
use crate::{
	daemon::{
		self,
		client::{Client, Programs},
		wire::{ClientKind, Show, Summary},
	},
	settings,
};

mod act;
mod icon;
mod menu;
mod stop;

pub(crate) use act::{LAUNCH_WAIT, launch};

/// `tern tray`'s command word: what the daemon runs the tray with.
pub const COMMAND: &str = "tray";

/// The tray's diagnostics role: it logs to `tern-tray.log`.
pub const LOG: &str = "tern-tray";

/// How long the daemon gets to send its first summary before the icon
/// shows without one (it answers a subscription at once).
const FIRST_SUMMARY: Duration = Duration::from_secs(2);

/// How long after `settings.json` changes the helper reads it: a save
/// replaces the file in two steps.
const SETTLE: Duration = Duration::from_millis(200);

/// The helper: the tray icon's state on the main thread.
struct Helper {
	/// What the daemon said, and what wakes this loop.
	shared:  Arc<Shared>,
	/// Where [`Shared::wake`] goes, set once the loop has a proxy.
	later:   Later,
	/// What the menu's rows ask, for the worker.
	jobs:    flume::Sender<Job>,
	/// What the worker found out.
	notes:   flume::Receiver<Note>,
	/// The icon, plain and with its dot.
	icons:   Icons,
	/// The summary the tray shows.
	summary: Summary,
	/// The settings its check marks show.
	shown:   Shown,
	/// The tray as last set.
	tray:    Option<Tray>,
	/// Where Stop Sessions… stands.
	stop:    Flow,
	/// The box [`Self::stop`] has up.
	dialog:  Option<DialogId>,
	/// The question whether to restart the daemon ending its programs
	/// ([`menu::restart_question`]), while it is up.
	restart: Option<DialogId>,
	/// Watches `settings.json` for as long as the helper runs.
	_watch:  Option<FileWatch>,
}

/// `tern tray`: shows the tray icon of the daemon on this process's socket
/// ([`daemon::socket_path`]) until that daemon lets it go.
///
/// Returns only when there is no tray to show: no daemon answers on the
/// socket (the helper starts none), or it is too old to say what its
/// panes do. Otherwise the process ends from its event loop.
pub fn main() -> ExitCode {
	let Some(socket) = daemon::socket_path() else {
		tracing::warn!("no directory for the session daemon's socket");
		return ExitCode::FAILURE;
	};
	let (client, welcome) = match Client::connect_tray(&socket) {
		Ok(connected) => connected,
		Err(error) => {
			tracing::warn!(
				socket = %socket.display(),
				error = %error,
				"no session daemon to show a tray icon for"
			);
			return ExitCode::FAILURE;
		},
	};
	let Some(feed) = client.attend() else {
		tracing::warn!(
			version = welcome.version,
			"the session daemon does not say what its panes do"
		);
		return ExitCode::FAILURE;
	};
	let summary = feed.recv_timeout(FIRST_SUMMARY).unwrap_or_default();
	let later = Later::default();
	let shared = Arc::new(Shared::new(summary.clone(), Wake::Later(later.clone())));
	let (jobs, queue) = flume::unbounded();
	let (told, notes) = flume::unbounded();
	if let Err(error) = act::start(client, feed, welcome.version, &shared, queue, told) {
		tracing::error!(error = %error, "cannot start the tray's threads");
		return ExitCode::FAILURE;
	}
	tracing::info!(socket = %socket.display(), "tray attached to the session daemon");
	let helper = Helper {
		_watch: watch_settings(&jobs),
		shared,
		later,
		jobs,
		notes,
		icons: Icons::new(),
		summary,
		// Read here once, before the loop runs; from then on the worker's.
		shown: act::shown(),
		tray: None,
		stop: Flow::default(),
		dialog: None,
		restart: None,
	};
	// The window is the tray's anchor and is never shown.
	let options = WindowOptions {
		title: String::from(menu::NAME),
		accessory: true,
		visible: false,
		..WindowOptions::default()
	};
	stencil_platform::run(options, helper)
}

/// Watches `settings.json`, having the worker read what the check marks
/// show again ([`Job::Refresh`]) when it changes; `None` when it cannot be
/// watched, and the check marks then show what the helper started with and
/// changed itself.
fn watch_settings(jobs: &flume::Sender<Job>) -> Option<FileWatch> {
	let path = settings::file()?;
	let jobs = jobs.clone();
	let watch = stencil_os::watch::files(SETTLE, move |_| {
		let _ = jobs.send(Job::Refresh);
	})
	.inspect_err(|error| tracing::warn!(error = %error, "cannot watch the settings"))
	.ok()?;
	watch.add(&path);
	Some(watch)
}

/// Whether a window on the daemon's machine is attached: one that can show
/// what a row asks for.
fn has_window(summary: &Summary) -> bool {
	summary
		.clients
		.iter()
		.any(|client| client.kind == ClientKind::Window)
}

impl Helper {
	/// Sets the tray for what the helper knows now, unless it shows that
	/// already.
	fn show(&mut self, host: &mut Host) {
		let tray = menu::tray(&self.summary, self.shown, Platform::HERE, &self.icons);
		if self.tray.as_ref() != Some(&tray) {
			host.set_tray(Some(&tray));
			self.tray = Some(tray);
		}
	}

	/// Hands `job` to the worker; false when it is gone.
	fn ask(&self, job: Job) -> bool {
		let sent = self.jobs.send(job).is_ok();
		if !sent {
			tracing::warn!("the tray's worker is gone");
		}
		sent
	}

	/// Does what the menu's row `choice` stands for.
	fn choose(&mut self, host: &mut Host, choice: Choice) {
		tracing::info!(?choice, "tray menu row chosen");
		let job = match choice {
			Choice::Pane(pane) => Job::Show(Show::Pane(pane)),
			Choice::Open => Job::Show(Show::Front),
			Choice::NewWindow => Job::Show(Show::NewWindow),
			Choice::Window(key) => Job::Show(Show::Window(key)),
			Choice::Pairing => Job::Show(Show::Pairing),
			Choice::Settings => Job::Show(Show::Settings),
			// The opposite of what the row showed when it was chosen.
			Choice::ShareSessions => Job::ShareSessions(!self.shown.share_sessions),
			Choice::StartAtLogin => Job::StartAtLogin(self.shown.login != Login::On),
			Choice::Update => Job::Update,
			// The row says nothing of programs ending: only once asked.
			Choice::RestartDaemon => Job::RestartDaemon(Programs::Keep),
			Choice::Stop => {
				let step = self.stop.chosen();
				self.step(host, step);
				return;
			},
		};
		self.ask(job);
	}

	/// Takes Stop Sessions…'s next `step`: the request goes to the worker,
	/// the box on screen.
	fn step(&mut self, host: &mut Host, step: Option<Step>) {
		match step {
			Some(Step::Request { confirmed }) => {
				if !self.ask(Job::Stop { confirmed }) {
					self.stop = Flow::default();
				}
			},
			Some(Step::Show(message)) => self.dialog = Some(host.message_box(&message)),
			None => {},
		}
	}
}

impl App for Helper {
	fn attached(&mut self, host: &mut Host) {
		let proxy = host.proxy();
		self.later.set(Wake::new(move || proxy.wake()));
		self.show(host);
	}

	fn resized(&mut self, _host: &mut Host, _size: Size, _scale: f64) {}

	fn frame(&mut self, _host: &mut Host, _time: FrameTime) {}

	fn event(&mut self, host: &mut Host, event: Event) -> bool {
		match event {
			Event::Menu(id) => {
				if let Some(choice) = Choice::parse(&id) {
					self.choose(host, choice);
				} else {
					tracing::debug!(id = %id, "not a row of the tray's menu");
				}
				true
			},
			Event::TrayClick => {
				self.ask(Job::Show(Show::Toggle));
				true
			},
			Event::Dialog { id, result } if self.dialog == Some(id) => {
				self.dialog = None;
				// The box made the helper the active app: the front goes back
				// to the app the user was in.
				#[cfg(target_os = "macos")]
				host.hide_app();
				if result == DialogResult::Unshown {
					tracing::warn!("the box could not be shown: the sessions keep running");
				}
				let step = self.stop.answered(&result);
				self.step(host, step);
				true
			},
			Event::Dialog { id, result } if self.restart == Some(id) => {
				self.restart = None;
				#[cfg(target_os = "macos")]
				host.hide_app();
				if menu::restart_confirmed(&result) {
					self.ask(Job::RestartDaemon(Programs::MayEnd));
				}
				true
			},
			_ => false,
		}
	}

	fn wake(&mut self, host: &mut Host) {
		if self.shared.over() {
			tracing::info!("the session daemon let its tray go");
			stencil_trace::flush();
			host.quit();
			return;
		}
		while let Ok(note) = self.notes.try_recv() {
			match note {
				Note::Shown(shown) => self.shown = shown,
				Note::Stop(answer) => {
					let step = self.stop.heard(answer);
					self.step(host, step);
				},
				Note::Kept(why) if self.restart.is_none() => {
					self.restart = Some(host.message_box(&menu::restart_question(&why)));
				},
				Note::Kept(_) => {},
			}
		}
		self.summary = self.shared.summary();
		self.show(host);
	}
}
