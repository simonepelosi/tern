//! Watching the tmux sessions panes' tmux clients show ([`super::tmux`]).
//!
//! One control client ("helper") per tmux server and session while a pane's
//! client shows it or programs of it are mirrored, with the session's user
//! option `@tern-tsp` set meanwhile, so programs inside know to speak TSP.
//!
//! A tmux pane whose output starts a TSP message gets a mirror: a daemon
//! pane ([`Shadow`]) fed that pane's output from the message on, whose
//! screen answers the program through `send-keys` ([`TmuxLink`]); windows
//! get it like any pane, at [`wire::TMUX_LEVEL`] only. Each pane a tmux
//! client runs in ("host") gets what that client shows ([`Reply::Tmux`]):
//! the session's windows, its status line, the mirrors and where the
//! visible ones sit, recomputed after each refresh the session's
//! notifications ask for.

use std::{
	collections::{BTreeMap, HashMap},
	ops::Range,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::Instant,
};

use stencil_term::{Inbox, Link, Terminal};

use super::{
	Daemon, FollowedTmux, ID_BLOCK, KeyState, Note, Pane, Reply, attention::Attention,
	replay::Replay, wire,
};
use crate::{
	daemon::{
		tmux::{
			self, Server,
			control::{Control, Event, Kind, Writer},
			tsp::{self, First, Probe, Scanner},
			view::{self, Session},
		},
		wire::TmuxView,
	},
	profile,
	session::shell_events::HandleTracker,
};

/// Whether a window at protocol level `level` takes tmux views and mirrors.
pub(super) const fn takes_tmux(level: u32) -> bool {
	level >= wire::TMUX_LEVEL
}

/// The tmux sessions the daemon watches.
#[derive(Default)]
pub(super) struct Watch {
	/// Helpers by their own id.
	helpers:          HashMap<u64, Helper>,
	/// Panes a tmux client runs in, by pane.
	hosts:            HashMap<u64, Host>,
	/// The looks for the panes' tmux clients.
	#[cfg(windows)]
	pub(super) looks: Looks,
	/// The next helper's id.
	next_helper:      u64,
	/// Pane ids left for mirrors (a block of the daemon's own).
	ids:              Range<u64>,
	/// Panes a `tmux -CC` client runs in, in control mode, by pane.
	pub(super) gates: HashMap<u64, super::cc::Gateway>,
}

/// The looks for the panes' tmux clients ([`Note::TmuxClients`]), one at a
/// time. Each takes a snapshot of the system's processes, so none is due
/// while nothing can have changed.
#[cfg(windows)]
#[derive(Default)]
pub(super) struct Looks {
	/// When the one that is out started.
	out:   Option<Instant>,
	/// When the last one that saw the system's processes started.
	since: Option<Instant>,
	/// That one found a client.
	found: bool,
}

#[cfg(windows)]
impl Looks {
	/// Whether to look now, the panes having last written at `wrote`. A
	/// client writes to its pane as it attaches; one that is there is looked
	/// for each time, to ask its server where it is and to see it leave.
	pub(super) fn due(&self, mut wrote: impl Iterator<Item = Instant>) -> bool {
		self.out.is_none()
			&& (self.found
				|| self
					.since
					.is_none_or(|since| wrote.any(|wrote| wrote >= since)))
	}

	/// One starts at `now`.
	pub(super) const fn start(&mut self, now: Instant) {
		self.out = Some(now);
	}

	/// The one that is out ended: whether it found a client, `None` when it
	/// could not see the system's processes.
	pub(super) fn end(&mut self, found: Option<bool>) {
		let started = self.out.take();
		if let Some(found) = found {
			self.since = started;
			self.found = found;
		}
	}
}

/// A control client on one session, and what it learned.
struct Helper {
	/// The server.
	server:     Server,
	/// The session (`$N`'s number).
	session:    u32,
	/// The client.
	control:    Control,
	/// What its queries answered.
	state:      Session,
	/// Its queries answered once: views can be told.
	ready:      bool,
	/// A batch of queries is on its way.
	refreshing: bool,
	/// Something changed since that batch was sent.
	dirty:      bool,
	/// The window key its mirrors join: its last host's.
	window:     String,
	/// Mirrors by tmux pane.
	shadows:    BTreeMap<u32, u64>,
	/// Looking for TSP in the output of tmux panes not mirrored yet.
	scans:      HashMap<u32, Scanner>,
}

impl Drop for Helper {
	fn drop(&mut self) {
		// Before its input closes: nobody watches the session now.
		let unset = format!("set-option -u -t '${}' @tern-tsp", self.session);
		self.control.writer().command(Kind::Ignored, &unset);
	}
}

/// A pane a tmux client runs in.
struct Host {
	/// The client's process.
	pid:    u32,
	/// The helper on the session it shows.
	helper: u64,
	/// What its windows were told last.
	view:   Option<TmuxView>,
}

/// What makes a daemon pane a mirror of a tmux pane.
pub(super) struct Shadow {
	/// Its helper.
	pub(super) helper: u64,
	/// The tmux pane (`%N`'s number).
	pub(super) tmux:   u32,
	/// Reading how its program started, until known.
	probe:             Option<Probe>,
	/// Its tmux pane is gone: its link reports an exit.
	gone:              Arc<AtomicBool>,
	/// Its helper's commands.
	writer:            Writer,
}

/// The link of a mirror's terminal: input goes to the tmux pane as raw
/// bytes, sizes are tmux's own, and the program has exited once the tmux
/// pane is gone.
struct TmuxLink {
	/// The helper's commands.
	writer: Writer,
	/// The tmux pane.
	pane:   u32,
	/// The tmux pane is gone.
	gone:   Arc<AtomicBool>,
}

impl Link for TmuxLink {
	fn write(&mut self, bytes: &[u8]) {
		self.writer.send_keys(self.pane, bytes);
	}

	fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

	fn paste(&mut self, text: &str, _: Vec<(String, Vec<u8>)>) {
		// Bracketed, so the program takes it as one paste; an end marker
		// inside cannot cut it short.
		let text = text.replace("\x1b[201~", "");
		let mut bytes = Vec::with_capacity(text.len() + 12);
		bytes.extend_from_slice(b"\x1b[200~");
		bytes.extend_from_slice(text.as_bytes());
		bytes.extend_from_slice(b"\x1b[201~");
		self.writer.send_keys(self.pane, &bytes);
	}

	fn exit_status(&mut self) -> Option<i32> {
		self.gone.load(Ordering::Relaxed).then_some(0)
	}

	fn clear(&mut self) {}

	fn answers_surfaces(&self) -> bool {
		true
	}
}

impl Daemon {
	/// Whether pane `id` is a mirror of a tmux pane.
	pub(super) fn is_shadow(&self, id: u64) -> bool {
		self.panes.get(&id).is_some_and(|p| p.shadow.is_some())
	}

	/// Pane `pane`'s tmux client (`client`) shows session `$session`:
	/// watched from now on.
	pub(super) fn tmux_host(&mut self, pane: u64, client: &tmux::Client, session: u32) {
		self.tmux_host_at(pane, client.pid, client.server(), session);
	}

	/// Pane `pane`'s tmux client, process `pid` of `server`, shows session
	/// `$session`: its host goes to that session's helper, attached first
	/// when there is none.
	fn tmux_host_at(&mut self, pane: u64, pid: u32, server: Server, session: u32) {
		let Some(window) = self.panes.get(&pane).map(|p| p.window.clone()) else {
			return;
		};
		let found = self
			.watch
			.helpers
			.iter()
			.find(|(_, h)| h.server == server && h.session == session)
			.map(|(&id, _)| id);
		let before = self.watch.hosts.get(&pane).map(|h| h.helper);
		if let (Some(found), Some(before)) = (found, before)
			&& found == before
		{
			if let Some(host) = self.watch.hosts.get_mut(&pane) {
				host.pid = pid;
			}
			return;
		}
		let Some(helper) = found.or_else(|| self.tmux_attach(server, session)) else {
			self.tmux_unhost(pane);
			return;
		};
		if let Some(h) = self.watch.helpers.get_mut(&helper) {
			h.window = window;
		}
		let host = self
			.watch
			.hosts
			.entry(pane)
			.or_insert(Host { pid, helper, view: None });
		host.pid = pid;
		host.helper = helper;
		tracing::debug!(pane, pid, session, helper, "tmux client watched");
		if let Some(before) = before {
			self.tmux_retire_idle(before);
		}
		self.tmux_views(helper);
	}

	/// No tmux client runs in pane `pane` any more: its windows hear so
	/// when they were shown one, and a helper nothing needs now detaches.
	pub(super) fn tmux_unhost(&mut self, pane: u64) {
		let Some(host) = self.watch.hosts.remove(&pane) else {
			return;
		};
		tracing::debug!(pane, helper = host.helper, "tmux client left");
		if host.view.is_some() {
			self.tell_pane_at(pane, &Reply::Tmux { pane, view: None }, takes_tmux);
		}
		self.tmux_retire_idle(host.helper);
	}

	/// Attaches a helper to session `$session` of `server`: it sets
	/// `@tern-tsp` there and queries the session.
	fn tmux_attach(&mut self, server: Server, session: u32) -> Option<u64> {
		let id = self.watch.next_helper;
		self.watch.next_helper += 1;
		let notes = Arc::clone(&self.notes);
		let deliver = move |events| notes.send(Note::TmuxControl { helper: id, events });
		let control = Control::attach(&server, session, deliver)
			.inspect_err(|error| {
				tracing::warn!(session, error = %error, "cannot attach to the tmux session");
			})
			.ok()?;
		let set = format!("set-option -t '${session}' @tern-tsp 1");
		control.writer().command(Kind::Ignored, &set);
		tracing::debug!(helper = id, session, exe = %server.exe.display(), "tmux session watched");
		self.watch.helpers.insert(id, Helper {
			server,
			session,
			control,
			state: Session::default(),
			ready: false,
			refreshing: false,
			dirty: false,
			window: String::new(),
			shadows: BTreeMap::new(),
			scans: HashMap::new(),
		});
		self.tmux_refresh(id);
		Some(id)
	}

	/// Helper `id`'s mirrors that are still panes.
	fn tmux_shadows(&self, id: u64) -> BTreeMap<u32, u64> {
		self.watch.helpers.get(&id).map_or_default(|h| {
			h.shadows
				.iter()
				.filter(|&(_, pane)| self.panes.contains_key(pane))
				.map(|(&tmux, &pane)| (tmux, pane))
				.collect()
		})
	}

	/// Detaches helper `id` when no host shows its session and it mirrors
	/// nothing.
	fn tmux_retire_idle(&mut self, id: u64) {
		let hosted = self.watch.hosts.values().any(|h| h.helper == id);
		if hosted || !self.tmux_shadows(id).is_empty() {
			return;
		}
		if self.watch.helpers.remove(&id).is_some() {
			tracing::debug!(helper = id, "tmux session no longer watched");
		}
	}

	/// Queries helper `id`'s session again: at once, or after the batch on
	/// its way.
	fn tmux_refresh(&mut self, id: u64) {
		let Some(helper) = self.watch.helpers.get_mut(&id) else {
			return;
		};
		if helper.refreshing {
			helper.dirty = true;
			return;
		}
		let writer = helper.control.writer();
		let session = helper.session;
		let sent = writer.command(Kind::Clients, view::CLIENTS)
			&& writer.command(Kind::Session, &view::session_query(session))
			&& writer.command(Kind::Windows, &view::windows_query(session))
			&& writer.command(Kind::Panes, &view::panes_query(session));
		helper.refreshing = sent;
		helper.dirty = false;
	}

	/// Stops watching every session as the daemon stops: `@tern-tsp` is
	/// unset and each control client has left when this returns.
	pub(super) fn tmux_stop(&mut self) {
		for (_, mut helper) in self.watch.helpers.drain() {
			let unset = format!("set-option -u -t '${}' @tern-tsp", helper.session);
			helper.control.writer().command(Kind::Ignored, &unset);
			helper.control.leave();
		}
		self.watch.hosts.clear();
	}

	/// Every [`super::FOLLOW_EVERY`]: hosts whose pane ended go, and every
	/// session is queried again (not every change has a notification).
	pub(super) fn tmux_sweep(&mut self) {
		let ended: Vec<u64> = self
			.watch
			.hosts
			.keys()
			.copied()
			.filter(|pane| self.panes.get(pane).is_none_or(|p| p.exited.is_some()))
			.collect();
		for pane in ended {
			self.tmux_unhost(pane);
		}
		let ids: Vec<u64> = self.watch.helpers.keys().copied().collect();
		for id in ids {
			self.tmux_retire_idle(id);
			self.tmux_refresh(id);
		}
	}

	/// Applies what helper `id`'s control client heard ([`Note::TmuxControl`]).
	pub(super) fn tmux_control(&mut self, id: u64, events: Vec<Event>) {
		for event in events {
			if !self.watch.helpers.contains_key(&id) {
				return;
			}
			match event {
				Event::Output { pane, bytes } => self.tmux_output(id, pane, bytes),
				Event::Notify(note) => {
					tracing::trace!(helper = id, ?note, "tmux session changed");
					self.tmux_refresh(id);
				},
				Event::Reply { kind, ok, lines } => self.tmux_reply(id, kind, ok, &lines),
				Event::Exit => self.tmux_ended(id),
			}
		}
	}

	/// Helper `id`'s control client ended: its mirrors end, its hosts'
	/// windows lose their views (the next follow attaches again while a
	/// client shows the session).
	fn tmux_ended(&mut self, id: u64) {
		let Some(helper) = self.watch.helpers.remove(&id) else {
			return;
		};
		tracing::debug!(helper = id, session = helper.session, "tmux control client ended");
		for pane in helper.shadows.values() {
			if let Some(shadow) = self.panes.get(pane).and_then(|p| p.shadow.as_ref()) {
				shadow.gone.store(true, Ordering::Relaxed);
			}
		}
		let hosts: Vec<u64> = self
			.watch
			.hosts
			.iter()
			.filter(|(_, h)| h.helper == id)
			.map(|(&pane, _)| pane)
			.collect();
		for pane in hosts {
			self.tmux_unhost(pane);
		}
	}

	/// An answer to one of helper `id`'s queries.
	fn tmux_reply(&mut self, id: u64, kind: Kind, ok: bool, lines: &[String]) {
		let Some(helper) = self.watch.helpers.get_mut(&id) else {
			return;
		};
		if !ok {
			tracing::debug!(helper = id, ?kind, error = %lines.join(" "), "tmux query failed");
		}
		match kind {
			Kind::Ignored => {},
			Kind::Session if ok => helper.state.set_session(lines),
			Kind::Windows if ok => helper.state.set_windows(lines),
			Kind::Clients if ok => {
				helper.state.set_clients(lines);
				self.tmux_follow_clients(id);
			},
			Kind::Panes => {
				helper.refreshing = false;
				if ok {
					helper.state.set_panes(lines);
					helper.ready = true;
					let Helper { state, scans, .. } = helper;
					scans.retain(|&pane, _| state.pane(pane).is_some());
					self.tmux_fit_shadows(id);
				}
				self.tmux_views(id);
				if self.watch.helpers.get(&id).is_some_and(|h| h.dirty) {
					self.tmux_refresh(id);
				}
			},
			Kind::Session | Kind::Windows | Kind::Clients => {},
		}
	}

	/// Helper `id`'s hosts as its client listing has them: one whose client
	/// moved to another session goes to that session's helper, one whose
	/// client is gone stops being a host.
	fn tmux_follow_clients(&mut self, id: u64) {
		let Some(helper) = self.watch.helpers.get(&id) else {
			return;
		};
		let moves: Vec<(u64, u32, Option<u32>)> = self
			.watch
			.hosts
			.iter()
			.filter(|(_, h)| h.helper == id)
			.filter_map(|(&pane, h)| {
				let client = helper.state.clients.iter().find(|c| c.pid == h.pid);
				let session = client.map(|c| c.session);
				(session != Some(helper.session)).then_some((pane, h.pid, session))
			})
			.collect();
		let server = helper.server.clone();
		for (pane, pid, session) in moves {
			match session {
				Some(session) => self.tmux_host_at(pane, pid, server.clone(), session),
				None => self.tmux_unhost(pane),
			}
		}
	}

	/// Helper `id`'s mirrors as its panes listing has them: one whose tmux
	/// pane is gone ends, the rest take the tmux pane's size.
	fn tmux_fit_shadows(&mut self, id: u64) {
		let Some(helper) = self.watch.helpers.get(&id) else {
			return;
		};
		let sizes: Vec<(u64, Option<(u16, u16)>)> = helper
			.shadows
			.iter()
			.map(|(&tmux, &pane)| (pane, helper.state.pane(tmux).map(|p| (p.width, p.height))))
			.collect();
		for (pane, size) in sizes {
			let Some(p) = self.panes.get_mut(&pane) else {
				continue;
			};
			match size {
				Some((cols, rows)) => {
					let screen = p.term.screen();
					if (screen.cols(), screen.rows()) != (cols, rows) {
						p.term.resize(cols, rows);
						self.saves.dirty = true;
					}
				},
				None => {
					if let Some(shadow) = &p.shadow {
						shadow.gone.store(true, Ordering::Relaxed);
					}
				},
			}
		}
	}

	/// Tells helper `id`'s hosts' windows what their clients show now, each
	/// when it changed.
	fn tmux_views(&mut self, id: u64) {
		let shadows = self.tmux_shadows(id);
		let Some(helper) = self.watch.helpers.get(&id).filter(|h| h.ready) else {
			return;
		};
		let views: Vec<(u64, TmuxView)> = self
			.watch
			.hosts
			.iter()
			.filter(|(_, h)| h.helper == id)
			.filter_map(|(&pane, h)| {
				let client = helper.state.clients.iter().find(|c| c.pid == h.pid)?;
				(client.session == helper.session)
					.then(|| (pane, view::view(&helper.state, client, &shadows)))
			})
			.collect();
		for (pane, view) in views {
			let Some(host) = self.watch.hosts.get_mut(&pane) else {
				continue;
			};
			if host.view.as_ref() == Some(&view) {
				continue;
			}
			host.view = Some(view.clone());
			self.tell_pane_at(pane, &Reply::Tmux { pane, view: Some(view) }, takes_tmux);
		}
	}

	/// What each host among the panes a window of `key` sees shows, for
	/// that window saying hello.
	pub(super) fn tmux_views_of(&self, key: &KeyState) -> Vec<Reply> {
		self
			.watch
			.hosts
			.iter()
			.filter(|(pane, _)| self.panes.get(pane).is_some_and(|p| key.sees(&p.window)))
			.filter_map(|(&pane, h)| Some(Reply::Tmux { pane, view: Some(h.view.clone()?) }))
			.collect()
	}

	/// What pane `pane`'s tmux client shows, if it runs one that showed
	/// anything yet, for a window bringing its mirror into sync.
	pub(super) fn tmux_view_of(&self, pane: u64) -> Option<Reply> {
		let view = self.watch.hosts.get(&pane)?.view.clone()?;
		Some(Reply::Tmux { pane, view: Some(view) })
	}

	/// Tmux pane `%pane` of helper `id`'s session wrote `bytes`: to its
	/// mirror, else looked through for a TSP message, which starts one.
	fn tmux_output(&mut self, id: u64, pane: u32, bytes: Vec<u8>) {
		let Some(helper) = self.watch.helpers.get_mut(&id) else {
			return;
		};
		if let Some(&shadow) = helper.shadows.get(&pane) {
			if self.panes.contains_key(&shadow) {
				self.tmux_feed(shadow, &bytes);
				return;
			}
			// Closed with its window key: looked for afresh.
			helper.shadows.remove(&pane);
		}
		let found = helper.scans.entry(pane).or_default().scan(&bytes);
		if let Some(start) = found {
			helper.scans.remove(&pane);
			self.tmux_shadow(id, pane, &start);
		}
	}

	/// Mirror `id`'s tmux pane wrote `bytes`: to its screen, and while its
	/// program's start is not known, to its probe; a program found drawing a
	/// surface opened before is told it is gone, so it opens it again.
	fn tmux_feed(&mut self, id: u64, bytes: &[u8]) {
		let Some(pane) = self.panes.get_mut(&id) else {
			return;
		};
		if let Some(inbox) = &pane.inbox {
			inbox.push(bytes);
		}
		if let Some(shadow) = &mut pane.shadow
			&& let Some(probe) = &mut shadow.probe
		{
			match probe.feed(bytes) {
				First::Pending => {},
				First::Fresh | First::Unknown => shadow.probe = None,
				First::Reopen(sf) => {
					tracing::debug!(id, sf = %sf, "tmux pane drew a surface opened before; reopening");
					shadow.writer.send_keys(shadow.tmux, &tsp::gone(&sf));
					shadow.probe = None;
				},
			}
		}
		self.output(id);
	}

	/// The next mirror's (or `tmux -CC` pane's) pane id, from a block of
	/// the daemon's own.
	pub(super) fn tmux_id(&mut self) -> u64 {
		if self.watch.ids.is_empty() {
			let start = self.windows.block();
			self.watch.ids = start..start + ID_BLOCK;
		}
		self.watch.ids.next().unwrap_or_default()
	}

	/// Tmux pane `%tmux` of helper `id`'s session started speaking TSP
	/// (`start`: its output from the first message on): a mirror for it, at
	/// its size, whose blank screen reaches the windows before its output
	/// and the views naming it.
	fn tmux_shadow(&mut self, id: u64, tmux: u32, start: &[u8]) {
		let pane = self.tmux_id();
		let config = profile::daemon_config(
			self.defaults.looks.theme,
			self.defaults.looks.scrollback,
			self.mirror_lenses(),
		);
		let env = self.screen_env();
		let blind = self.blind();
		let Some(helper) = self.watch.helpers.get_mut(&id) else {
			return;
		};
		let (cols, rows) = helper
			.state
			.pane(tmux)
			.map_or((80, 24), |p| (p.width.max(1), p.height.max(1)));
		let mut screen = stencil_term::Screen::with_config(cols, rows, config);
		screen.set_surface_env(env);
		screen.set_surface_blind(blind);
		let inbox = Inbox::new();
		let gone = Arc::new(AtomicBool::new(false));
		let writer = helper.control.writer().clone();
		let link = TmuxLink { writer: writer.clone(), pane: tmux, gone: Arc::clone(&gone) };
		let term = Terminal::remote(screen, link, &inbox);
		helper.shadows.insert(tmux, pane);
		let window = helper.window.clone();
		tracing::debug!(id = pane, helper = id, tmux, cols, rows, "tmux pane mirrored");
		self.panes.insert(pane, Pane {
			term,
			open: true,
			exited: None,
			identity: self.local.clone(),
			cwd: crate::session::home_dir(),
			program: String::from("tmux"),
			pixels: (0, 0),
			args: vec![format!("%{tmux}")],
			keep_open: false,
			prompt: None,
			wrote_at: Instant::now(),
			last_input_at: Instant::now(),
			typist: None,
			completion: None,
			window,
			handles: HandleTracker::new(),
			resume: Vec::new(),
			resume_file: None,
			typed: None,
			plugin: None,
			inbox: Some(inbox),
			running: None,
			cut_off: None,
			moved_to: None,
			tmux: FollowedTmux::default(),
			password: None,
			front: None,
			front_due: false,
			shadow: Some(Shadow { helper: id, tmux, probe: Some(Probe::default()), gone, writer }),
			cc: None,
			limits: None,
			seq: 0,
			sent: Replay::default(),
			attention: Attention::new(),
			state_dirty: false,
			persisted: false,
			sleep: super::Sleep::Awake,
			keep_awake: false,
			instance: 1,
			last_cpu: None,
			session_env: None,
		});
		self.announce(pane, None, takes_tmux);
		self.tmux_feed(pane, start);
		self.tmux_views(id);
	}

	/// Mirror `pane` ended (its tmux pane or its helper is gone, the
	/// loop reaped it with `status`): its windows hear so, and it goes.
	pub(super) fn tmux_shadow_ended(&mut self, pane: u64, status: i32) {
		let Some(helper) = self
			.panes
			.get(&pane)
			.and_then(|p| p.shadow.as_ref())
			.map(|s| s.helper)
		else {
			return;
		};
		tracing::debug!(id = pane, helper, "tmux pane mirror ended");
		self.tell_pane_at(pane, &Reply::Exited { pane, status }, takes_tmux);
		self.drop_pane(pane);
		if let Some(h) = self.watch.helpers.get_mut(&helper) {
			h.shadows.retain(|_, &mut p| p != pane);
		}
		self.tmux_views(helper);
		self.tmux_retire_idle(helper);
	}

	/// [`wire::Request::TmuxWindow`]: host `pane`'s session goes to window
	/// `@window`.
	pub(super) fn tmux_select_window(&self, pane: u64, window: u32) {
		let Some(helper) = self
			.watch
			.hosts
			.get(&pane)
			.and_then(|h| self.watch.helpers.get(&h.helper))
		else {
			return;
		};
		let select = format!("select-window -t '${}:@{window}'", helper.session);
		helper.control.writer().command(Kind::Ignored, &select);
	}

	/// [`wire::Request::TmuxPane`]: the tmux pane mirror `pane` mirrors
	/// becomes its window's active pane.
	pub(super) fn tmux_select_pane(&self, pane: u64) {
		let Some(shadow) = self.panes.get(&pane).and_then(|p| p.shadow.as_ref()) else {
			return;
		};
		shadow
			.writer
			.command(Kind::Ignored, &format!("select-pane -t %{}", shadow.tmux));
	}
}

#[cfg(all(test, windows))]
mod tests {
	use std::time::Duration;

	use super::*;

	#[test]
	fn a_look_waits_for_output_unless_a_client_is_there_or_the_last_one_failed() {
		let start = Instant::now();
		let at = |s| start + Duration::from_secs(s);
		let mut looks = Looks::default();
		assert!(looks.due([at(0)].into_iter()), "the first");
		looks.start(at(1));
		assert!(!looks.due([at(2)].into_iter()), "one at a time");
		looks.end(Some(false));
		assert!(!looks.due([at(0), at(0)].into_iter()), "nothing written since");
		assert!(looks.due([at(0), at(2)].into_iter()), "written while it was out");
		looks.start(at(3));
		looks.end(Some(true));
		assert!(looks.due([at(0)].into_iter()), "a client may leave without a word");
		looks.start(at(4));
		looks.end(Some(false));
		assert!(!looks.due([at(3)].into_iter()), "it left");
		looks.start(at(6));
		looks.end(None);
		assert!(looks.due([at(5)].into_iter()), "the failed one saw nothing");
	}
}
