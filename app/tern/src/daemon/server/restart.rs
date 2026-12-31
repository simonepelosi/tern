//! Restarting Tern for a command line (`tern restart`,
//! [`Request::Restart`](super::Request::Restart)).
//!
//! Every local window that starts Tern again when asked
//! ([`Request::Relaunches`](super::Request::Relaunches)) hears
//! [`Reply::Relaunch`]. Once those windows left, or [`RESTART_WAIT`]
//! passed, the command line hears how many left to start again and how
//! many did not: a window still attached then hangs (its main thread, or
//! its process's exit), and the daemon ends its process
//! ([`Signal::Kill`]) rather than leave it running unseen, holding on to
//! Tern's launches; Tern started again shows its windows. Then, when the
//! executable this daemon started from changed on disk since (a build
//! installed over it), the daemon becomes that build keeping every program
//! ([`Daemon::become_build`]), so none of the windows sees its daemon go
//! away: the Tern each starts attaches only after it exited.
//!
//! Stopping for the user ([`Request::Shutdown`](super::Request::Shutdown),
//! see the [module docs](super::super#tray)) waits the same way: the
//! windows on this machine hear [`Reply::Quit`], and the daemon stops once
//! they left or the same wait passed. The daemon decides whether it stops
//! ([`Stop`]): not unconfirmed while programs run, and not when it could
//! not make the stop hold, since a daemon something starts again by itself
//! was never stopped. From then until it is gone it becomes no other
//! build, and a window that attaches is told to quit too.
//!
//! The same look at the executable tells the attention summaries that an
//! update is installed ([`Daemon::outdated`]).

use std::time::{Duration, Instant};
#[cfg(unix)]
use std::{
	os::unix::fs::MetadataExt as _,
	path::{Path, PathBuf},
	time::SystemTime,
};

use stencil_os::process::Signal;

use super::{
	ClientKind, Daemon, FIRST_CLIENT, IDLE_EXIT, Lifecycle, Reply, state,
	wire::{RELAUNCHED_LEVEL, RESTART_WAIT, Stop, TRAY_LEVEL},
};

/// How long the daemon trusts its last look at its executable
/// ([`Daemon::outdated`]): summaries are compared several times a second,
/// and each look reads the file's metadata.
pub(super) const INSTALLED_EVERY: Duration = Duration::from_secs(5);

/// A restart or a stop waiting for the windows it told to leave before the
/// daemon goes.
pub(super) struct Restarting {
	/// The windows told to leave.
	windows:  Vec<u64>,
	/// When the daemon goes whether or not they left.
	deadline: Instant,
	/// What it does then.
	then:     Then,
}

/// What the daemon does once the windows it told to leave are gone.
enum Then {
	/// Ends the windows that hang, answers, and becomes the build installed
	/// in place, if any ([`Request::Restart`](super::Request::Restart)).
	Restart {
		/// The client that asked.
		from:      u64,
		/// Its question's id.
		id:        u64,
		/// It hears the answer then; else it heard it at once (a client
		/// before [`RELAUNCHED_LEVEL`]).
		answers:   bool,
		/// The build to become, else why the daemon keeps its own.
		installed: Result<String, String>,
	},
	/// Stops, its state saved ([`Request::Shutdown`](super::Request::Shutdown)).
	Stop,
}

/// Whether a build was installed over the daemon's, as it last looked.
#[derive(Default)]
pub(super) struct Outdated {
	/// One was.
	known:  bool,
	/// When it looked.
	looked: Option<Instant>,
}

impl Restarting {
	/// Whether the daemon goes at `now`: no window told is `attached` any
	/// more, or the wait is over.
	fn due(&self, attached: impl Fn(u64) -> bool, now: Instant) -> bool {
		now >= self.deadline || !self.windows.iter().any(|&w| attached(w))
	}
}

impl Lifecycle {
	/// Whether the daemon idles out at `now`, `idle` (no client but the
	/// tray attached, no program running) or not: once that held for
	/// [`IDLE_EXIT`], or [`FIRST_CLIENT`] while no client has connected
	/// yet; the idle stretch starts at the first call that finds it so.
	pub(super) fn idle(&mut self, idle: bool, now: Instant) -> bool {
		if !idle {
			self.idle_since = None;
			return false;
		}
		let since = *self.idle_since.get_or_insert(now);
		let linger = if self.joined { IDLE_EXIT } else { FIRST_CLIENT };
		now.saturating_duration_since(since) >= linger
	}

	/// What the restart or stop under way does once its windows left,
	/// `None` while none is.
	fn under_way(&self) -> Option<&Then> {
		self.restarting.as_ref().map(|r| &r.then)
	}

	/// Whether the daemon stops for its user and waits for this machine's
	/// windows to leave ([`Daemon::stopping_for_user`]).
	const fn stopping_for_user(&self) -> bool {
		matches!(self.restarting, Some(Restarting { then: Then::Stop, .. }))
	}

	/// Waits for `windows` to leave, at most [`RESTART_WAIT`] from now,
	/// then does `then` ([`Daemon::restart_due`]).
	fn wait(&mut self, windows: Vec<u64>, then: Then) {
		let deadline = Instant::now() + RESTART_WAIT;
		self.restarting = Some(Restarting { windows, deadline, then });
	}

	/// The restart or stop under way, taken once it is due at `now`
	/// ([`Restarting::due`]: no window told is `attached`, or the wait is
	/// over).
	fn due(&mut self, attached: impl Fn(u64) -> bool, now: Instant) -> Option<Restarting> {
		self.restarting.take_if(|r| r.due(attached, now))
	}

	/// The windows a stop for the user waits for, which a window joining
	/// meanwhile joins; `None` unless the daemon stops for its user.
	const fn stop_waits(&mut self) -> Option<&mut Vec<u64>> {
		match &mut self.restarting {
			Some(Restarting { windows, then: Then::Stop, .. }) => Some(windows),
			_ => None,
		}
	}

	/// Whether the executable this daemon started from changed on disk
	/// since, as it stood at most [`INSTALLED_EVERY`] before `now`
	/// ([`Daemon::outdated`]): each look reads the file's metadata.
	fn outdated(&mut self, now: Instant) -> bool {
		let fresh = self
			.outdated
			.looked
			.is_some_and(|at| now.saturating_duration_since(at) < INSTALLED_EVERY);
		if !fresh {
			self.outdated = Outdated { known: self.installed().is_ok(), looked: Some(now) };
		}
		self.outdated.known
	}

	/// The build installed where this daemon started from, when it is
	/// another file than the one it runs; else why the daemon keeps its
	/// build.
	#[cfg(unix)]
	fn installed(&self) -> Result<String, String> {
		self.exe.as_ref().map_err(Clone::clone)?.replaced()
	}

	/// A daemon on Windows keeps its build: it cannot become another in
	/// place.
	#[cfg(windows)]
	#[expect(clippy::unused_self, reason = "the Unix `installed`'s signature")]
	fn installed(&self) -> Result<String, String> {
		Err(String::from("a daemon on Windows cannot upgrade in place"))
	}
}

impl Daemon {
	/// Client `from`'s [`Request::Restart`](super::Request::Restart) `id`:
	/// tells the windows and leaves a [`Restarting`] for
	/// [`Daemon::restart_due`], which answers how many restarted and
	/// whether the daemon follows (a client before [`RELAUNCHED_LEVEL`],
	/// and any when a window told runs this daemon in its own process,
	/// hears at once how many were told). Only a command line or the tray
	/// on this machine may, one restart at a time and none while the daemon
	/// stops.
	pub(super) fn restart(&mut self, from: u64, id: u64) {
		let may = self
			.clients
			.get(&from)
			.is_some_and(|c| matches!(c.conn.kind, ClientKind::Cli | ClientKind::Tray));
		let refused = match self.life.under_way() {
			_ if !may => Some("only a command line on this machine may restart Tern"),
			Some(Then::Restart { .. }) => Some("Tern is restarting already"),
			Some(Then::Stop) => Some("Tern is stopping"),
			None => None,
		};
		if let Some(error) = refused {
			self.send(from, &Reply::Error { id, error: error.to_owned() });
			return;
		}
		let windows: Vec<u64> = self
			.clients
			.iter()
			.filter(|(_, c)| c.conn.ready && c.offers.relaunches)
			.map(|(&conn, _)| conn)
			.collect();
		for &window in &windows {
			self.send(window, &Reply::Relaunch);
		}
		let installed = self.life.installed();
		tracing::info!(windows = windows.len(), kept = ?installed.as_ref().err(), "restarting Tern");
		// A window running this daemon in its own process (for its panes)
		// takes the daemon along as it restarts: the asker hears at once, as
		// one before the count does.
		let own = Some(std::process::id());
		let hosted = windows
			.iter()
			.any(|w| self.clients.get(w).is_some_and(|c| c.conn.pid == own));
		let answers = !hosted
			&& self
				.clients
				.get(&from)
				.is_some_and(|c| c.conn.version >= RELAUNCHED_LEVEL);
		if !answers {
			self.send(from, &Reply::Restart {
				id,
				windows: count(windows.len()),
				failed: 0,
				kept: installed.as_ref().err().cloned(),
			});
		}
		self
			.life
			.wait(windows, Then::Restart { from, id, answers, installed });
	}

	/// Client `from`'s [`Request::Shutdown`](super::Request::Shutdown) `id`,
	/// `confirmed` by its user or not: answers what the daemon makes of it
	/// ([`Daemon::stop_for_user`]) and, when it stops, tells this machine's
	/// windows and the tray to quit and leaves a [`Restarting`] for
	/// [`Daemon::restart_due`] to stop the daemon. Only a client on this
	/// machine may ask.
	pub(super) fn shutdown(&mut self, from: u64, id: u64, confirmed: bool) {
		if !self
			.clients
			.get(&from)
			.is_some_and(|c| c.conn.kind != ClientKind::Remote)
		{
			let error = String::from("only its user at this machine may stop the session daemon");
			self.send(from, &Reply::Error { id, error });
			return;
		}
		let stopping = self.stopping_for_user();
		let outcome = self.stop_for_user(confirmed);
		let stops = matches!(outcome, Stop::Stopping { .. });
		if let Stop::Refused { reason } = &outcome {
			tracing::warn!(reason = %reason, "not stopping for the user");
		}
		self.send(from, &Reply::Shutdown { id, outcome });
		// Asked again while it stops, it goes on waiting as it was.
		if !stops || stopping {
			return;
		}
		// Becoming another build would start the daemon it just stopped.
		if let Some(super::Upgrading { from, id, .. }) = self.life.upgrade.take() {
			let error = String::from("the session daemon stops instead");
			self.send(from, &Reply::Error { id, error });
		}
		let windows = self.local_windows();
		let trays = self
			.clients
			.iter()
			.filter(|(_, c)| c.conn.ready && c.conn.kind == ClientKind::Tray)
			.map(|(&conn, _)| conn);
		let told: Vec<u64> = windows.iter().copied().chain(trays).collect();
		for to in told {
			self.send(to, &Reply::Quit);
		}
		self.tray.retire();
		tracing::info!(windows = windows.len(), "stopping for the user");
		self.life.wait(windows, Then::Stop);
	}

	/// What the daemon makes of its user's wish to stop it, `confirmed` or
	/// not. Nothing changes unless it answers [`Stop::Stopping`], and then
	/// only the held marker, written here before any client hears a word.
	///
	/// It refuses whatever would have the daemon start again by itself and
	/// undo the stop: a window of a build before the tray, which would
	/// ignore [`Reply::Quit`] and start a daemon that knows no marker once
	/// this one is gone; a restart under way, whose windows start Tern
	/// again; a marker it cannot write. While programs run it stops only
	/// when their user confirmed ([`Stop::Confirm`]).
	fn stop_for_user(&self, confirmed: bool) -> Stop {
		let (programs, working) = self.running();
		match self.life.under_way() {
			Some(Then::Stop) => return Stop::Stopping { programs, working },
			Some(Then::Restart { .. }) => {
				return Stop::Refused {
					reason: String::from("Tern is restarting. Stop the sessions again once it is back."),
				};
			},
			None => {},
		}
		let outdated = self
			.clients
			.values()
			.any(|c| c.conn.ready && c.conn.kind == ClientKind::Window && c.conn.version < TRAY_LEVEL);
		if outdated {
			return Stop::Refused {
				reason: String::from(
					"A Tern window opened before the last update is still open, and it would start the \
					 sessions again. Close or restart the Tern windows opened before the update, then \
					 stop the sessions again.",
				),
			};
		}
		let Some(marker) = self.saves.store.marker() else {
			return Stop::Refused {
				reason: String::from(
					"Tern has nowhere to record that the sessions were stopped, so they would start \
					 again on their own.",
				),
			};
		};
		if !confirmed && programs > 0 {
			return Stop::Confirm { programs, working };
		}
		if let Err(error) = state::hold(&marker) {
			tracing::warn!(path = %marker.display(), error = %error, "cannot write the held marker");
			return Stop::Refused {
				reason: format!(
					"Tern could not record that the sessions were stopped, so they would start again \
					 on their own ({}: {error}). Make that folder writable, then stop the sessions \
					 again.",
					marker.display()
				),
			};
		}
		Stop::Stopping { programs, working }
	}

	/// Whether the daemon stops for its user
	/// ([`Request::Shutdown`](super::Request::Shutdown)) and waits for this
	/// machine's windows to leave: until it is gone it becomes no other
	/// build.
	pub(super) const fn stopping_for_user(&self) -> bool {
		self.life.stopping_for_user()
	}

	/// Client `id` of `kind` said hello: while the daemon stops for its
	/// user, a window on this machine or a tray is told to quit at once,
	/// and the daemon waits for that window to leave as for the others.
	pub(super) fn joined_while_stopping(&mut self, id: u64, kind: ClientKind) {
		if !matches!(kind, ClientKind::Window | ClientKind::Tray) {
			return;
		}
		let Some(windows) = self.life.stop_waits() else {
			return;
		};
		if kind == ClientKind::Window {
			windows.push(id);
		}
		self.send(id, &Reply::Quit);
	}

	/// Does what the restart or stop under way waits for once it is due
	/// ([`Restarting`]): ends the windows told to restart that hang,
	/// answers how many left and how many hung, and hands the daemon over
	/// (back only when that failed: the client that asked, and every window
	/// told to relaunch still attached, hear why), or has the loop end as on
	/// a stop signal.
	pub(super) fn restart_due(&mut self, now: Instant) {
		if self.life.restarting.is_some() && self.sleep_changing() {
			return;
		}
		let clients = &self.clients;
		let Some(restarting) = self.life.due(|w| clients.contains_key(&w), now) else {
			return;
		};
		match restarting.then {
			Then::Restart { from, id, answers, installed } => {
				let hung = self.end_hung(&restarting.windows);
				if answers {
					// Its writer sends it while the handover saves the state.
					self.send(from, &Reply::Restart {
						id,
						windows: count(restarting.windows.len() - hung),
						failed: count(hung),
						kept: installed.as_ref().err().cloned(),
					});
				}
				let Ok(exe) = installed else {
					return;
				};
				let error = self.become_build(&exe);
				tracing::warn!(error = %error, "cannot restart the daemon");
				let failed = Reply::RestartFailed { error: error.clone() };
				for &window in &restarting.windows {
					if self.clients.contains_key(&window) {
						self.send(window, &failed);
					}
				}
				self.send(from, &Reply::Error { id, error });
			},
			Then::Stop => self.life.stopping = true,
		}
	}

	/// Becomes the build at `exe` keeping every program running: on macOS
	/// through a new process ([`Daemon::hand_on`]), the only one to hold the
	/// build's code identity, which macOS privacy holds against the programs
	/// it starts; elsewhere, or when that failed, in place
	/// ([`Daemon::hand_over`]). Returns only when it could not, with why.
	fn become_build(&mut self, exe: &str) -> String {
		#[cfg(target_os = "macos")]
		{
			let error = self.hand_on(exe);
			tracing::warn!(error = %error, "cannot hand the daemon on; becoming the build in place");
		}
		self.hand_over(exe)
	}

	/// Ends the processes of `windows` still attached: told to start again,
	/// they did not leave within [`RESTART_WAIT`], so their main thread or
	/// their exit hangs. How many there were; one whose process the system
	/// did not say, or that runs inside this daemon's, stays.
	fn end_hung(&self, windows: &[u64]) -> usize {
		let hung: Vec<_> = windows.iter().filter_map(|w| self.clients.get(w)).collect();
		let mut pids: Vec<u32> = hung
			.iter()
			.filter_map(|c| c.conn.pid)
			.filter(|&pid| pid != std::process::id())
			.collect();
		pids.sort_unstable();
		pids.dedup();
		for pid in pids {
			match stencil_os::process::signal(pid, Signal::Kill) {
				Ok(()) => tracing::warn!(pid, "ended a window process that did not restart"),
				Err(error) => {
					tracing::warn!(pid, error = %error, "cannot end a window process that hangs");
				},
			}
		}
		hung.len()
	}

	/// The windows of the daemon's own user attached now, by connection:
	/// the ones a stop tells to quit and the tray's asks go to.
	pub(super) fn local_windows(&self) -> Vec<u64> {
		let mut windows: Vec<u64> = self
			.clients
			.iter()
			.filter(|(_, c)| c.conn.ready && c.conn.kind == ClientKind::Window && !c.key.closed)
			.map(|(&conn, _)| conn)
			.collect();
		windows.sort_unstable();
		windows
	}

	/// Whether the executable this daemon started from changed on disk
	/// since (an update is installed, which a restart has it become), as
	/// it stood at most [`INSTALLED_EVERY`] before `now`. Never for a
	/// daemon that cannot become another build (in process, on Windows).
	pub(super) fn outdated(&mut self, now: Instant) -> bool {
		self.life.outdated(now)
	}
}

/// A count of windows as the wire carries it.
fn count(windows: usize) -> u32 {
	u32::try_from(windows).unwrap_or(u32::MAX)
}

/// The executable a `tern daemon` process started from, as it was on disk
/// then.
#[cfg(unix)]
pub(super) struct Exe {
	/// Where it is installed.
	path: PathBuf,
	/// The file it was.
	file: Stamp,
}

/// What tells one file at a path from another: a build copied, renamed or
/// unpacked into place is another file, or the same one rewritten.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
	/// The device and inode.
	node:     (u64, u64),
	/// Its size.
	len:      u64,
	/// When it was last written.
	modified: Option<SystemTime>,
}

#[cfg(unix)]
impl Stamp {
	/// The file at `path` now.
	fn of(path: &Path) -> std::io::Result<Self> {
		let meta = std::fs::metadata(path)?;
		Ok(Self {
			node:     (meta.dev(), meta.ino()),
			len:      meta.len(),
			modified: meta.modified().ok(),
		})
	}
}

#[cfg(unix)]
impl Exe {
	/// This process's executable as it is on disk now.
	///
	/// # Errors
	/// When the process cannot tell where it is installed, or the file
	/// there does not read.
	pub(super) fn current() -> Result<Self, String> {
		let path = std::env::current_exe().map_err(|e| {
			stencil_i18n::tr!(
				"daemon.server_restart.tell_where_installed",
				e = stencil_i18n::Arg::display(&e),
			)
		})?;
		Self::at(path)
	}

	/// The executable at `path` as it is on disk now.
	///
	/// # Errors
	/// When the file there does not read.
	fn at(path: PathBuf) -> Result<Self, String> {
		let file = Stamp::of(&path).map_err(|e| {
			stencil_i18n::tr!(
				"daemon.server_restart.read",
				path = stencil_i18n::Arg::display(&path.display()),
				e = stencil_i18n::Arg::display(&e),
			)
		})?;
		Ok(Self { path, file })
	}

	/// The build installed at this path since, else why there is none to
	/// become: the same file is there, or none is.
	fn replaced(&self) -> Result<String, String> {
		match Stamp::of(&self.path) {
			Ok(file) if file == self.file => {
				Err(String::from("its executable has not changed since it started"))
			},
			Ok(_) => Ok(self.path.to_string_lossy().into_owned()),
			Err(error) => Err(stencil_i18n::tr!(
				"daemon.server_restart.nothing_run",
				path = stencil_i18n::Arg::display(&self.path.display()),
				error = stencil_i18n::Arg::display(&error),
			)),
		}
	}
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	#[cfg(unix)]
	use bytes::Bytes;

	use super::{
		super::{
			Note, Store, Wakeup, channel,
			tests::{Frames, fed_pane, heard, join, written},
		},
		*,
	};
	#[cfg(unix)]
	use crate::daemon::wire::{Handoff, PaneState, Showing, State};
	use crate::daemon::{
		identity::{Hop, Identity, Method},
		wire::{self, Request},
	};

	#[test]
	fn a_restart_waits_for_its_windows_until_the_deadline() {
		let now = Instant::now();
		let restarting =
			Restarting { windows: vec![2, 3], deadline: now + RESTART_WAIT, then: Then::Stop };
		assert!(!restarting.due(|w| w == 3, now), "window 3 is still there");
		assert!(restarting.due(|_| false, now), "both left");
		assert!(restarting.due(|_| true, now + RESTART_WAIT), "out of time");
		let alone = Restarting { windows: Vec::new(), ..restarting };
		assert!(alone.due(|_| true, now), "no window to wait for");
	}

	#[test]
	#[cfg(unix)]
	fn only_another_file_at_the_path_is_a_build_to_become() {
		let dir = tempfile::tempdir().expect("temp dir");
		let path = dir.path().join("tern");
		std::fs::write(&path, b"old build").expect("write");
		let exe = Exe::at(path.clone()).expect("reads");
		assert!(exe.replaced().is_err(), "the file it started from");
		// Installed over it as an update or `ditto` does: another file.
		let staged = dir.path().join("tern.new");
		std::fs::write(&staged, b"new build").expect("write");
		std::fs::rename(&staged, &path).expect("rename");
		assert_eq!(exe.replaced(), Ok(path.to_string_lossy().into_owned()));
		std::fs::remove_file(&path).expect("remove");
		assert!(exe.replaced().is_err(), "nothing installed there");
	}

	/// Connection `conn` of `daemon` says hello as `kind` (with an
	/// `identity`: through the network service) and, when `relaunches`, that
	/// it starts again when asked; its frames arrive on the receiver.
	fn client(
		daemon: &mut Daemon,
		conn: u64,
		kind: ClientKind,
		identity: Option<Identity>,
		relaunches: bool,
	) -> Frames {
		let rx = join(daemon, conn);
		let hello = Request::Hello {
			version: wire::VERSION,
			identity,
			kind,
			window: String::new(),
			fresh: false,
			every: false,
			native: false,
		};
		daemon.note(Note::Request(conn, hello));
		if relaunches {
			daemon.note(Note::Request(conn, Request::Relaunches));
		}
		heard(&rx);
		rx
	}

	/// A daemon keeping its state, and so its held marker, in `dir`.
	fn daemon_in(dir: &Path) -> (Wakeup, Daemon) {
		let (wakeup, notes) = channel().expect("channel");
		let store = Store::new(Some(dir.join("daemon.state")));
		(wakeup, Daemon::new(Path::new("daemon.sock"), store, notes))
	}

	#[test]
	fn a_stop_for_the_user_holds_the_sessions_and_waits_for_this_machines_windows() {
		let dir = tempfile::tempdir().expect("temp dir");
		let marker = dir.path().join("held");
		let (_wakeup, mut daemon) = daemon_in(dir.path());
		let remote = Identity {
			hops: vec![Hop::new("alice@github", Method::Tailscale, "laptop", "desk", "alice")],
		};
		let first = client(&mut daemon, 1, ClientKind::Window, None, false);
		let second = client(&mut daemon, 2, ClientKind::Window, None, true);
		let network = client(&mut daemon, 3, ClientKind::Window, Some(remote), false);
		let tray = client(&mut daemon, 4, ClientKind::Tray, None, false);
		let script = client(&mut daemon, 5, ClientKind::Cli, None, false);

		// Another machine's client may not: nothing is held, nobody hears,
		// nothing stops.
		daemon.note(Note::Request(3, Request::Shutdown { id: 1, confirmed: true }));
		assert!(matches!(&heard(&network)[..], [Reply::Error { id: 1, .. }]));
		daemon.restart_due(Instant::now() + RESTART_WAIT);
		assert!(!daemon.life.stopping);
		assert!(daemon.life.restarting.is_none());
		assert!(!state::is_held(&marker));
		assert!(heard(&first).is_empty());
		assert!(heard(&tray).is_empty());

		// The tray may: the sessions are held before anyone hears, this
		// machine's windows and the tray are told to quit, and the upgrade
		// a window had just asked for does not happen.
		let upgrade = |id| Request::Upgrade {
			id,
			exe: String::from("/new/tern"),
			handover: crate::daemon::wire::Handover::Successor,
		};
		daemon.note(Note::Request(1, upgrade(9)));
		daemon.note(Note::Request(4, Request::Shutdown { id: 2, confirmed: false }));
		assert!(state::is_held(&marker));
		let nothing_runs = Stop::Stopping { programs: 0, working: 0 };
		assert_eq!(heard(&tray), [Reply::Shutdown { id: 2, outcome: nothing_runs }, Reply::Quit]);
		assert!(matches!(&heard(&first)[..], [Reply::Error { id: 9, .. }, Reply::Quit]));
		assert!(daemon.life.upgrade.is_none());
		assert_eq!(heard(&second), [Reply::Quit]);
		assert!(heard(&network).is_empty(), "another machine's window stays open");
		assert!(heard(&script).is_empty());

		// Until it is gone it neither restarts nor becomes another build,
		// which would serve again without the marker.
		daemon.note(Note::Request(5, Request::Restart { id: 3 }));
		assert!(matches!(&heard(&script)[..], [Reply::Error { id: 3, .. }]));
		daemon.note(Note::Request(1, upgrade(4)));
		assert!(matches!(&heard(&first)[..], [Reply::Error { id: 4, .. }]));
		assert!(daemon.life.upgrade.is_none());
		assert!(state::is_held(&marker));

		// It stops once this machine's windows left, whoever else stays.
		let now = Instant::now();
		daemon.restart_due(now);
		assert!(!daemon.life.stopping);
		daemon.note(Note::Gone(1));
		daemon.restart_due(now);
		assert!(!daemon.life.stopping, "window 2 is still there");
		daemon.note(Note::Gone(2));
		daemon.restart_due(now);
		assert!(daemon.life.stopping, "as a window's Stop has it stop");
		assert!(state::is_held(&marker));
	}

	#[test]
	fn a_stop_for_the_user_does_not_wait_for_a_window_that_never_leaves() {
		let dir = tempfile::tempdir().expect("temp dir");
		let (_wakeup, mut daemon) = daemon_in(dir.path());
		let window = client(&mut daemon, 1, ClientKind::Window, None, false);
		let script = client(&mut daemon, 2, ClientKind::Cli, None, false);
		let stopping = || Stop::Stopping { programs: 0, working: 0 };
		let asked = Instant::now();
		daemon.note(Note::Request(2, Request::Shutdown { id: 1, confirmed: true }));
		assert_eq!(heard(&script), [Reply::Shutdown { id: 1, outcome: stopping() }]);
		assert_eq!(heard(&window), [Reply::Quit]);
		daemon.restart_due(asked + RESTART_WAIT.saturating_sub(Duration::from_millis(1)));
		assert!(!daemon.life.stopping, "the window still has time");
		// Asked again, it says so again and keeps the wait it began.
		daemon.note(Note::Request(2, Request::Shutdown { id: 2, confirmed: false }));
		assert_eq!(heard(&script), [Reply::Shutdown { id: 2, outcome: stopping() }]);
		assert!(heard(&window).is_empty(), "told once");
		daemon.restart_due(Instant::now() + RESTART_WAIT);
		assert!(daemon.life.stopping);
	}

	#[test]
	fn an_unconfirmed_stop_only_says_what_would_end_while_programs_run() {
		let dir = tempfile::tempdir().expect("temp dir");
		let marker = dir.path().join("held");
		let (_wakeup, mut daemon) = daemon_in(dir.path());
		fed_pane(&mut daemon, 7, "");
		fed_pane(&mut daemon, 8, "");
		written(&mut daemon, 8, b"\x1b]7501;state=working:app=omp\x07");
		let window = client(&mut daemon, 1, ClientKind::Window, None, false);
		let tray = client(&mut daemon, 2, ClientKind::Tray, None, false);

		// Whatever the asker believes runs, the daemon counts.
		daemon.note(Note::Request(2, Request::Shutdown { id: 1, confirmed: false }));
		let confirm = Stop::Confirm { programs: 2, working: 1 };
		assert_eq!(heard(&tray), [Reply::Shutdown { id: 1, outcome: confirm }]);
		assert!(heard(&window).is_empty(), "nobody is told to quit");
		assert!(!state::is_held(&marker));
		daemon.restart_due(Instant::now() + RESTART_WAIT);
		assert!(!daemon.life.stopping);
		assert!(daemon.life.restarting.is_none());
		assert_eq!(daemon.panes.len(), 2, "nothing ends");

		// Their user said yes.
		daemon.note(Note::Request(2, Request::Shutdown { id: 2, confirmed: true }));
		let stopping = Stop::Stopping { programs: 2, working: 1 };
		assert_eq!(heard(&tray), [Reply::Shutdown { id: 2, outcome: stopping }, Reply::Quit]);
		assert_eq!(heard(&window), [Reply::Quit]);
		assert!(state::is_held(&marker));
	}

	#[test]
	fn an_unconfirmed_stop_stops_at_once_when_no_program_runs() {
		let dir = tempfile::tempdir().expect("temp dir");
		let (_wakeup, mut daemon) = daemon_in(dir.path());
		// One whose program exited is nothing to ask about.
		fed_pane(&mut daemon, 7, "");
		daemon.panes.get_mut(&7).expect("the pane").exited = Some(0);
		let tray = client(&mut daemon, 1, ClientKind::Tray, None, false);
		daemon.note(Note::Request(1, Request::Shutdown { id: 1, confirmed: false }));
		let stopping = Stop::Stopping { programs: 0, working: 0 };
		assert_eq!(heard(&tray), [Reply::Shutdown { id: 1, outcome: stopping }, Reply::Quit]);
		assert!(state::is_held(&dir.path().join("held")));
		daemon.restart_due(Instant::now());
		assert!(daemon.life.stopping, "no window to wait for");
	}

	/// Connection `conn` of `daemon` says hello as a window of this machine
	/// at protocol level `version`; what it then hears arrives on the
	/// receiver.
	fn window_at(daemon: &mut Daemon, conn: u64, version: u32) -> Frames {
		let rx = join(daemon, conn);
		let hello = Request::Hello {
			version,
			identity: None,
			kind: ClientKind::Window,
			window: String::new(),
			fresh: false,
			every: false,
			native: false,
		};
		daemon.note(Note::Request(conn, hello));
		rx
	}

	#[test]
	fn a_stop_is_refused_while_a_window_from_before_the_tray_is_attached() {
		let dir = tempfile::tempdir().expect("temp dir");
		let marker = dir.path().join("held");
		let (_wakeup, mut daemon) = daemon_in(dir.path());
		fed_pane(&mut daemon, 7, "");
		let old = window_at(&mut daemon, 1, wire::TRAY_LEVEL - 1);
		heard(&old);
		let new = client(&mut daemon, 2, ClientKind::Window, None, false);
		let tray = client(&mut daemon, 3, ClientKind::Tray, None, false);

		// It would ignore the quit and start a daemon that knows no marker:
		// said before the user is asked anything, and again if they
		// confirmed all the same.
		for (id, confirmed) in [(1, false), (2, true)] {
			daemon.note(Note::Request(3, Request::Shutdown { id, confirmed }));
			let replies = heard(&tray);
			assert!(
				matches!(&replies[..], [Reply::Shutdown { outcome: Stop::Refused { .. }, .. }]),
				"{replies:?}"
			);
		}
		assert!(heard(&old).is_empty());
		assert!(heard(&new).is_empty(), "nobody is told to quit");
		assert!(!state::is_held(&marker));
		daemon.restart_due(Instant::now() + RESTART_WAIT);
		assert!(!daemon.life.stopping);
		assert!(daemon.life.restarting.is_none());
		assert_eq!(daemon.panes.len(), 1, "nothing ends");

		// That window closed, it stops.
		daemon.note(Note::Gone(1));
		daemon.note(Note::Request(3, Request::Shutdown { id: 3, confirmed: true }));
		let stopping = Stop::Stopping { programs: 1, working: 0 };
		assert_eq!(heard(&tray), [Reply::Shutdown { id: 3, outcome: stopping }, Reply::Quit]);
		assert!(state::is_held(&marker));
	}

	#[test]
	fn a_stop_is_refused_when_the_sessions_cannot_be_marked_held() {
		let dir = tempfile::tempdir().expect("temp dir");
		// Where a folder should be, a file: nothing can be written there.
		let blocked = dir.path().join("state");
		std::fs::write(&blocked, b"").expect("write");
		let nowhere = || {
			let (wakeup, notes) = channel().expect("channel");
			(wakeup, Daemon::new(Path::new("daemon.sock"), Store::new(None), notes))
		};
		let daemons = [daemon_in(&blocked), nowhere()];
		for (_wakeup, mut daemon) in daemons {
			let window = client(&mut daemon, 1, ClientKind::Window, None, false);
			let tray = client(&mut daemon, 2, ClientKind::Tray, None, false);
			daemon.note(Note::Request(2, Request::Shutdown { id: 1, confirmed: true }));
			let replies = heard(&tray);
			assert!(
				matches!(&replies[..], [Reply::Shutdown { id: 1, outcome: Stop::Refused { .. } }]),
				"a stop that would not hold is no stop: {replies:?}"
			);
			assert!(heard(&window).is_empty(), "nobody is told to quit");
			daemon.restart_due(Instant::now() + RESTART_WAIT);
			assert!(!daemon.life.stopping);
			assert!(daemon.life.restarting.is_none());
		}
	}

	#[test]
	fn a_window_that_attaches_while_the_daemon_stops_is_told_to_quit_and_waited_for() {
		let dir = tempfile::tempdir().expect("temp dir");
		let (_wakeup, mut daemon) = daemon_in(dir.path());
		let script = client(&mut daemon, 1, ClientKind::Cli, None, false);
		daemon.note(Note::Request(1, Request::Shutdown { id: 1, confirmed: true }));
		heard(&script);

		// Tern opened in that moment: welcomed, then told to quit.
		let late = window_at(&mut daemon, 2, wire::VERSION);
		let replies = heard(&late);
		assert!(matches!(replies.first(), Some(Reply::Welcome { .. })), "{replies:?}");
		assert_eq!(replies.last(), Some(&Reply::Quit));
		// So is a tray, which the daemon does not wait for; a script is
		// left alone.
		let tray = join(&mut daemon, 3);
		let hello = |kind| Request::Hello {
			version: wire::VERSION,
			identity: None,
			kind,
			window: String::new(),
			fresh: false,
			every: false,
			native: false,
		};
		daemon.note(Note::Request(3, hello(ClientKind::Tray)));
		assert_eq!(heard(&tray).last(), Some(&Reply::Quit));
		let other = join(&mut daemon, 4);
		daemon.note(Note::Request(4, hello(ClientKind::Cli)));
		assert!(!heard(&other).contains(&Reply::Quit));

		let now = Instant::now();
		daemon.restart_due(now);
		assert!(!daemon.life.stopping, "the late window has not left");
		daemon.note(Note::Gone(2));
		daemon.restart_due(now);
		assert!(daemon.life.stopping);
	}

	#[test]
	#[cfg(unix)]
	fn a_stop_is_refused_while_a_restart_is_under_way() {
		let dir = tempfile::tempdir().expect("temp dir");
		let (_wakeup, mut daemon) = daemon_in(dir.path());
		let window = client(&mut daemon, 1, ClientKind::Window, None, true);
		let script = client(&mut daemon, 2, ClientKind::Cli, None, false);
		let path = dir.path().join("tern");
		std::fs::write(&path, b"old build").expect("write");
		daemon.life.exe = Exe::at(path.clone());
		let staged = dir.path().join("tern.new");
		std::fs::write(&staged, b"new build").expect("write");
		std::fs::rename(&staged, &path).expect("rename");
		daemon.note(Note::Request(2, Request::Restart { id: 1 }));
		assert!(heard(&script).is_empty(), "it answers once the window left");
		assert_eq!(heard(&window), [Reply::Relaunch]);

		// The windows it told start Tern again, which would start the
		// daemon again: the restart goes on, and nothing is held.
		daemon.note(Note::Request(2, Request::Shutdown { id: 2, confirmed: true }));
		let replies = heard(&script);
		assert!(
			matches!(&replies[..], [Reply::Shutdown { id: 2, outcome: Stop::Refused { .. } }]),
			"{replies:?}"
		);
		assert!(heard(&window).is_empty());
		assert!(!state::is_held(&dir.path().join("held")));
		assert!(!daemon.stopping_for_user());
		assert!(daemon.life.restarting.is_some(), "still restarting");
	}

	#[test]
	#[cfg(unix)]
	fn a_summary_says_outdated_once_a_build_is_installed_over_the_daemons() {
		use super::super::attention::SUMMARY_EVERY;

		let dir = tempfile::tempdir().expect("temp dir");
		let path = dir.path().join("tern");
		std::fs::write(&path, b"old build").expect("write");
		let (_wakeup, notes) = channel().expect("channel");
		let mut daemon = Daemon::new(Path::new("daemon.sock"), Store::new(None), notes);
		daemon.life.exe = Exe::at(path.clone());
		let tray = client(&mut daemon, 1, ClientKind::Tray, None, false);
		let outdated = |replies: Vec<Reply>| -> Vec<bool> {
			replies
				.into_iter()
				.filter_map(|reply| match reply {
					Reply::Attention(summary) => Some(summary.outdated),
					_ => None,
				})
				.collect()
		};
		let at = Instant::now();
		daemon.follow_attention(1, true, at);
		assert_eq!(outdated(heard(&tray)), [false]);

		let staged = dir.path().join("tern.new");
		std::fs::write(&staged, b"new build").expect("write");
		std::fs::rename(&staged, &path).expect("rename");
		// The file is looked at again only once the last look is old.
		daemon.attention_due(at + INSTALLED_EVERY.saturating_sub(SUMMARY_EVERY));
		assert!(outdated(heard(&tray)).is_empty());
		daemon.attention_due(at + INSTALLED_EVERY);
		assert_eq!(outdated(heard(&tray)), [true]);
	}

	/// The daemon served on a private socket, the tray and a window through
	/// [`Client`](crate::daemon::client::Client): the stop reaches the
	/// window as its quit, the daemon goes once that window left, and the
	/// marker it left stays until a daemon serves there again.
	#[test]
	#[cfg(unix)]
	fn a_served_daemon_stops_for_its_tray_and_stays_held_until_one_serves_again() {
		use crate::daemon::{
			client::{Client, Update},
			held_on, private_socket, serve, transport,
		};

		/// Waits up to ten seconds for `done`.
		fn within(what: &str, mut done: impl FnMut() -> bool) {
			let deadline = Instant::now() + Duration::from_secs(10);
			while !done() {
				assert!(Instant::now() < deadline, "{what}");
				std::thread::sleep(Duration::from_millis(10));
			}
		}

		let tmp = tempfile::tempdir().expect("tmp");
		let socket = private_socket(&tmp.path().join("d"));
		let start = |socket: &Path| {
			let path = socket.to_path_buf();
			stencil_thread::Builder::new("test-daemon", stencil_thread::Qos::User)
				.spawn(move || serve(&path))
				.expect("spawn");
		};
		start(&socket);
		let mut tray = None;
		within("the daemon serves", || {
			tray = Client::connect_tray(&socket).ok();
			tray.is_some()
		});
		let (tray, _) = tray.expect("the tray attached");
		let (window, _) = Client::connect_to(&socket).expect("a window");
		assert!(!held_on(&socket));

		assert_eq!(tray.show(wire::Show::Front), Ok(true), "the window is there to show it");
		within("the window is asked to come forward", || {
			window.updates().contains(&Update::Show(wire::Show::Front))
		});

		let nothing_runs = Stop::Stopping { programs: 0, working: 0 };
		assert_eq!(tray.shutdown(false), Ok(nothing_runs), "nothing to ask about");
		assert!(held_on(&socket), "held before the answer");
		within("the window is told to quit", || window.updates().contains(&Update::Quit));
		within("the tray is told to quit", || tray.quit_requested());
		window.detach();
		within("the daemon stops once its window left", || {
			transport::connect(&socket).is_err() && transport::released(&socket)
		});
		assert!(held_on(&socket), "stopped stays stopped");

		// Someone opens Tern: a daemon serves there again.
		start(&socket);
		let mut window = None;
		within("the next daemon serves", || {
			window = Client::connect_to(&socket).ok();
			window.is_some()
		});
		assert!(!held_on(&socket), "released as it started serving");
	}

	#[test]
	fn a_restart_tells_only_local_windows_that_relaunch_and_hands_over_once_they_left() {
		let (_wakeup, notes) = channel().expect("channel");
		let mut daemon = Daemon::new(Path::new("daemon.sock"), Store::new(None), notes);
		let remote = Identity {
			hops: vec![Hop::new("alice@github", Method::Tailscale, "laptop", "desk", "alice")],
		};
		let relaunching = client(&mut daemon, 1, ClientKind::Window, None, true);
		let staying = client(&mut daemon, 2, ClientKind::Window, None, false);
		let network = client(&mut daemon, 3, ClientKind::Window, Some(remote), true);
		let cli = client(&mut daemon, 4, ClientKind::Cli, None, false);

		// A window may not restart Tern.
		daemon.note(Note::Request(1, Request::Restart { id: 7 }));
		assert!(matches!(&heard(&relaunching)[..], [Reply::Error { id: 7, .. }]));

		// In process the daemon has nothing to become: the windows restart
		// alone, and the command line hears once the window left.
		daemon.note(Note::Request(4, Request::Restart { id: 8 }));
		assert_eq!(heard(&relaunching), [Reply::Relaunch]);
		assert!(heard(&staying).is_empty(), "it never said it relaunches");
		assert!(heard(&network).is_empty(), "another machine's window");
		daemon.note(Note::Request(4, Request::Restart { id: 9 }));
		assert!(matches!(&heard(&cli)[..], [Reply::Error { id: 9, .. }]), "one at a time");
		daemon.restart_due(Instant::now());
		assert!(heard(&cli).is_empty(), "the window is still there");
		daemon.note(Note::Gone(1));
		daemon.restart_due(Instant::now());
		let kept = Some(String::from("this daemon runs inside another program"));
		assert_eq!(heard(&cli), [Reply::Restart { id: 8, windows: 1, failed: 0, kept }]);
		assert!(daemon.life.restarting.is_none());

		// A build installed over the one it started from: it answers and
		// hands over once the window it told left (in process the handover
		// fails, and the command line hears why).
		#[cfg(unix)]
		{
			let relaunching = client(&mut daemon, 5, ClientKind::Window, None, true);
			let dir = tempfile::tempdir().expect("temp dir");
			let path = dir.path().join("tern");
			std::fs::write(&path, b"old build").expect("write");
			daemon.life.exe = Exe::at(path.clone());
			let staged = dir.path().join("tern.new");
			std::fs::write(&staged, b"new build").expect("write");
			std::fs::rename(&staged, &path).expect("rename");
			daemon.note(Note::Request(4, Request::Restart { id: 10 }));
			assert_eq!(heard(&relaunching), [Reply::Relaunch]);
			daemon.restart_due(Instant::now());
			assert!(heard(&cli).is_empty(), "the window is still there");
			daemon.note(Note::Gone(5));
			daemon.restart_due(Instant::now());
			let replies = heard(&cli);
			assert!(
				matches!(&replies[..], [
					Reply::Restart { id: 10, windows: 1, failed: 0, kept: None },
					Reply::Error { id: 10, .. }
				]),
				"{replies:?}"
			);
			assert!(daemon.life.restarting.is_none());
		}
	}

	/// A window told to restart that is still there once the wait passed
	/// hangs: the daemon ends its process and counts it apart from those
	/// that left to start again.
	#[test]
	#[cfg(unix)]
	fn a_restart_ends_and_counts_apart_a_window_that_does_not_leave() {
		use std::os::unix::process::ExitStatusExt as _;

		let (_wakeup, notes) = channel().expect("channel");
		let mut daemon = Daemon::new(Path::new("daemon.sock"), Store::new(None), notes);
		let leaving = client(&mut daemon, 1, ClientKind::Window, None, true);
		let hung = client(&mut daemon, 2, ClientKind::Window, None, true);
		let cli = client(&mut daemon, 3, ClientKind::Cli, None, false);
		// The hung window's process.
		let mut stuck = std::process::Command::new("sleep")
			.arg("600")
			.spawn()
			.expect("sleep starts");
		daemon.clients.get_mut(&2).expect("window 2").conn.pid = Some(stuck.id());
		daemon.note(Note::Request(3, Request::Restart { id: 4 }));
		assert_eq!(heard(&leaving), [Reply::Relaunch]);
		assert_eq!(heard(&hung), [Reply::Relaunch]);
		daemon.note(Note::Gone(1));
		daemon.restart_due(Instant::now());
		assert!(heard(&cli).is_empty(), "window 2 still has time");
		daemon.restart_due(Instant::now() + RESTART_WAIT);
		let kept = Some(String::from("this daemon runs inside another program"));
		assert_eq!(heard(&cli), [Reply::Restart { id: 4, windows: 1, failed: 1, kept }]);
		assert!(daemon.life.restarting.is_none());
		let status = stuck.wait().expect("its status");
		assert_eq!(status.signal(), Some(libc::SIGKILL), "its process was ended: {status:?}");
	}

	#[test]
	fn a_failed_handover_tells_the_windows_still_waiting_to_relaunch() {
		let (_wakeup, notes) = channel().expect("channel");
		let mut daemon = Daemon::new(Path::new("daemon.sock"), Store::new(None), notes);
		let lingering = client(&mut daemon, 1, ClientKind::Window, None, true);
		let cli = client(&mut daemon, 4, ClientKind::Cli, None, false);
		let now = Instant::now();
		daemon.life.restarting = Some(Restarting {
			windows:  vec![1, 2],
			deadline: now,
			then:     Then::Restart {
				from:      4,
				id:        9,
				answers:   false,
				installed: Ok(String::from("tern")),
			},
		});
		daemon.restart_due(now);
		let error = String::from("this daemon runs inside another program");
		assert_eq!(heard(&lingering), [Reply::RestartFailed { error: error.clone() }]);
		assert_eq!(heard(&cli), [Reply::Error { id: 9, error }]);
	}

	#[test]
	#[cfg(unix)]
	fn the_state_file_is_still_saved_after_the_handoff_cannot_be_written() {
		let dir = tempfile::tempdir().expect("temp dir");
		let path = dir.path().join("daemon.state");
		let (_wakeup, notes) = channel().expect("channel");
		let mut daemon = Daemon::new(Path::new("daemon.sock"), Store::new(Some(path.clone())), notes);
		// A directory where the handoff goes: it cannot be written.
		let handoff = daemon.saves.store.handoff().expect("a handoff path");
		std::fs::create_dir_all(handoff.join("in the way")).expect("dir");
		daemon.life.held = Some((-1, -1));
		daemon
			.windows
			.layouts
			.insert(String::new(), String::from(r#"{"panes":[]}"#));
		let error = daemon.hand_over("tern");
		assert!(error.starts_with("cannot write the handoff"), "{error}");
		daemon.life.held = None;
		daemon.saves.store.close();
		std::fs::remove_file(&path).expect("saved before the handoff");
		let saved = daemon.state().expect("a structure to keep");
		daemon
			.saves
			.store
			.save(super::state::StateUpdate::full(saved, Vec::new()));
		daemon.saves.store.close();
		assert!(crate::daemon::state::read_state(&path).is_ok(), "saving goes on");
	}

	/// The handoff file tells a window the daemon is in its `exec`
	/// (`daemon::rescue`): the state file is saved in full before it is
	/// written, however long that takes.
	#[test]
	#[cfg(unix)]
	fn the_state_file_is_saved_before_the_handoff_is_written() {
		let dir = tempfile::tempdir().expect("temp dir");
		let path = dir.path().join("daemon.state");
		let (_wakeup, notes) = channel().expect("channel");
		let mut daemon = Daemon::new(Path::new("daemon.sock"), Store::new(Some(path.clone())), notes);
		// A directory where the handoff is written first: that fails at once.
		let handoff = daemon.saves.store.handoff().expect("a handoff path");
		std::fs::create_dir_all(handoff.with_added_extension("tmp").join("in the way")).expect("dir");
		daemon.life.held = Some((-1, -1));
		daemon
			.windows
			.layouts
			.insert(String::new(), String::from(r#"{"panes":[]}"#));
		let error = daemon.hand_over("tern");
		assert!(error.starts_with("cannot write the handoff"), "{error}");
		let saved = crate::daemon::state::read_state(&path).expect("saved before the handoff");
		assert!(saved.layouts.contains_key(""), "{:?}", saved.layouts);
	}

	/// A handover by `hand` that fails once the state file's writer closed
	/// loses no pane: the next save, of a structure alone, keeps the running
	/// pane it does not touch in the state file, with its screen.
	#[cfg(unix)]
	fn untouched_panes_stay_saved_after(hand: fn(&mut Daemon, &str) -> String) {
		use std::os::fd::AsRawFd as _;

		let dir = tempfile::tempdir().expect("temp dir");
		let path = dir.path().join("daemon.state");
		let (_wakeup, notes) = channel().expect("channel");
		let socket = dir.path().join("daemon.sock");
		let mut daemon = Daemon::new(&socket, Store::new(Some(path.clone())), notes);
		let window = join(&mut daemon, 1);
		daemon.note(Note::Request(1, Request::Hello {
			version:  wire::VERSION,
			identity: None,
			kind:     ClientKind::Window,
			window:   String::new(),
			fresh:    false,
			every:    false,
			native:   false,
		}));
		daemon.note(Note::Request(
			1,
			Request::Spawn(wire::Spawn {
				pane:      5,
				cwd:       dir.path().to_string_lossy().into_owned(),
				folder_of: None,
				program:   String::from("/bin/cat"),
				args:      Vec::new(),
				cols:      80,
				rows:      24,
				theme:     None,
				keep_open: false,
				prompt:    None,
				plugin:    None,
				limits:    None,
				reopens:   None,
			}),
		));
		assert!(daemon.panes.contains_key(&5), "{:?}", heard(&window));
		let layout = |json: &str| Note::Request(1, Request::Layout(json.to_owned()));
		daemon.note(layout(r#"{"panes":[{"id":5}]}"#));
		daemon.autosave();

		// What the build after would keep open: any descriptor does.
		let held = std::fs::File::open(dir.path()).expect("opens");
		daemon.life.held = Some((held.as_raw_fd(), held.as_raw_fd()));
		let exe = dir.path().join("no such build");
		let error = hand(&mut daemon, &exe.to_string_lossy());
		assert!(error.contains("no such build"), "{error}");

		// Its window moves a divider once structures are due again.
		daemon.saves.relaid_at = None;
		daemon.note(layout(r#"{"panes":[{"id":5}],"space":1}"#));
		daemon.autosave();
		daemon.saves.store.close();
		let saved = crate::daemon::state::read_state(&path).expect("reads");
		let pane = saved.panes.iter().find(|p| p.pane == 5);
		let pane = pane.expect("the pane stays in the state file");
		assert!(!pane.screen.is_empty(), "its shard too");
	}

	#[test]
	#[cfg(unix)]
	fn a_failed_upgrade_in_place_keeps_untouched_panes_saved() {
		untouched_panes_stay_saved_after(Daemon::hand_over);
	}

	#[test]
	#[cfg(unix)]
	fn a_failed_handing_on_keeps_untouched_panes_saved() {
		untouched_panes_stay_saved_after(Daemon::hand_on);
	}

	#[test]
	#[cfg(unix)]
	fn a_pane_not_taken_over_leaves_the_structure() {
		let (_wakeup, notes) = channel().expect("channel");
		let mut daemon = Daemon::new(Path::new("daemon.sock"), Store::new(None), notes);
		let pane = |pane: u64| PaneState {
			pane,
			program: String::from("/bin/sh"),
			args: Vec::new(),
			omp_session_file: None,
			acp_session: None,
			command: None,
			cut_off: false,
			resume: Vec::new(),
			saved_at_ms: None,
			cwd: String::from("/"),
			width: 0,
			height: 0,
			identity: Identity { hops: Vec::new() },
			cols: 80,
			rows: 24,
			exited: None,
			keep_open: false,
			prompt: None,
			screen: Bytes::new(),
			history: Bytes::new(),
			plugin: None,
			limits: None,
			hibernated: false,
			keep_awake: false,
			hibernate_snapshot: None,
			hibernate_draft: None,
		};
		let layout = r#"{"panes":[{"id":7},{"id":9}],"space":1,"reveal":9}"#;
		let left = Showing { space: 2, active: Some(22), recent: Vec::new() };
		let state = State {
			next_block: 0,
			layouts:    [(String::new(), String::from(layout))].into(),
			theme:      stencil_term::Theme::default(),
			surfaces:   None,
			// Pane 7's program did not come over (its master is gone).
			panes:      vec![pane(7)],
			showing:    [(Identity::local().actor(), left.clone())]
				.into_iter()
				.collect(),
		};
		daemon.take_over(Handoff {
			state,
			panes: Vec::new(),
			listener: -1,
			lock: -1,
			scrollback: 1000,
			open_files: None,
			children: Vec::new(),
		});
		assert!(!daemon.panes.contains_key(&7));
		let kept: serde_json::Value =
			serde_json::from_str(&daemon.windows.layouts[""]).expect("JSON");
		assert_eq!(kept["panes"], serde_json::json!([{ "id": 9 }]), "its leaf goes");
		assert_eq!(kept["space"], 1, "the rest stays");
		assert!(kept.get("reveal").is_none(), "an older build's focus is not asked again");
		assert_eq!(
			daemon.windows.showing.get(&Identity::local().actor()),
			Some(&left),
			"a phone's place comes over"
		);
	}
}
